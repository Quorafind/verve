#!/usr/bin/env python3
"""Run web-platform-tests testharness tests or reftests on Verve and summarise the results.

`wpt serve` must already be running from the checkout with `scripts/wpt/config.json`, and the
checkout's `resources/testharnessreport.js` must be `scripts/wpt/testharnessreport.js`. Tests come
from the checkout's MANIFEST.json (`wpt manifest`); each job runs `verve-wpt` over its share,
restarting it after a crash or a hang and recording the test it stopped on.

    python scripts/wpt/run.py --wpt E:/verve-test/wpt --runner target/wpt/verve-wpt.exe \
        --out E:/verve-test/wpt-results/run1 --jobs 4 dom css/selectors

With `--reftest` it runs the reftests instead: each test and its references drawn at 800 x 600
and compared as wptrunner compares them (references of references are not followed), the
pictures of failures kept under `<out>/failures`.
"""

import argparse
import json
import os
import subprocess
import sys
import threading
import time
from collections import defaultdict

HARNESS_TIMEOUT_MS = {"normal": 10_000, "long": 60_000}
SLACK_MS = 5_000          # beyond the harness's own timeout, before verve-wpt gives up
WATCHDOG_MS = 30_000      # beyond verve-wpt's timeout, before the driver kills it
SKIP_MARKERS = (".https.", "/https/", ".h2.", ".serviceworker.", ".sharedworker.", "/verve-smoke/")

TEST_STATUS = {0: "PASS", 1: "FAIL", 2: "TIMEOUT", 3: "NOTRUN", 4: "PRECONDITION_FAILED"}
HARNESS_STATUS = {0: "OK", 1: "ERROR", 2: "TIMEOUT", 3: "PRECONDITION_FAILED"}


def manifest_tests(wpt_root, includes, kind="testharness"):
    """(path, url, timeout ms, why skipped or None, list line) for every test of `kind` under
    `includes`."""
    with open(os.path.join(wpt_root, "MANIFEST.json"), encoding="utf-8") as f:
        items = json.load(f)["items"].get(kind, {})
    out = []

    def walk(node, prefix):
        for name, value in node.items():
            path = f"{prefix}/{name}" if prefix else name
            if isinstance(value, dict):
                walk(value, path)
                continue
            for item in value[1:]:
                out.append((path, item))

    walk(items, "")
    tests = []
    for path, item in out:
        if includes and not any(path == p or path.startswith(p.rstrip("/") + "/") for p in includes):
            continue
        url = item[0] or path
        url = url if url.startswith("/") else "/" + url
        extras = item[-1] or {}
        skip = None
        if any(m in url for m in SKIP_MARKERS):
            skip = "needs-https-or-unsupported-context"
        elif extras.get("testdriver"):
            skip = "testdriver"
        elif extras.get("jsshell"):
            skip = "jsshell"
        timeout = HARNESS_TIMEOUT_MS.get(extras.get("timeout", "normal"), 10_000) + SLACK_MS
        if kind == "reftest":
            refs = []
            for ref_url, relation in item[1]:
                (dmin, dmax), (pmin, pmax) = fuzzy_for(extras.get("fuzzy") or [], ref_url)
                reference = ref_url if ref_url.startswith("about:") else f"{{base}}{ref_url}"
                refs.append(f"{reference} {relation} {dmin} {dmax} {pmin} {pmax}")
            line = "\t".join([f"{{base}}{url}", str(timeout)] + refs)
        else:
            line = f"{{base}}{url}\t{timeout}"
        tests.append((path, url, timeout, skip, line))
    tests.sort(key=lambda t: t[1])
    return tests


def fuzzy_for(fuzzy, ref_url):
    """The fuzziness a reftest allows against `ref_url`: ((channel min, max), (pixels min, max))."""
    chosen = ((0, 0), (0, 0))
    for key, ranges in fuzzy:
        if key is None or (isinstance(key, list) and ref_url in key):
            chosen = (tuple(ranges[0]), tuple(ranges[1]))
    return chosen


class Job(threading.Thread):
    """One verve-wpt process at a time over a share of the tests, restarted when it dies."""

    def __init__(self, index, tests, args, sink):
        super().__init__(daemon=True)
        self.index, self.tests, self.args, self.sink = index, tests, args, sink

    def run(self):
        pending = list(self.tests)
        while pending:
            pending = self.run_batch(pending)

    def run_batch(self, pending):
        list_path = os.path.join(self.args.out, f"job{self.index}.list")
        with open(list_path, "w", encoding="utf-8") as f:
            for test in pending:
                f.write(test[4].replace("{base}", self.args.base) + "\n")
        command = [self.args.runner]
        if self.args.reftest:
            command += ["--reftest", "--save-failures", os.path.join(self.args.out, "failures")]
        if self.args.headless_text:
            command.append("--headless-text")
        if self.args.classic_scrollbars:
            command.append("--classic-scrollbars")
        if self.args.web_fonts:
            command.append("--web-fonts")
        if self.args.install_fonts:
            command += ["--font", os.path.join(self.args.wpt, "fonts", "Ahem.ttf")]
        proc = subprocess.Popen(command + [list_path], stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, text=True, encoding="utf-8")
        lines = []
        reader = threading.Thread(target=lambda: [lines.append(l) for l in proc.stdout], daemon=True)
        reader.start()
        done = 0
        last = time.monotonic()
        while done < len(pending):
            if done < len(lines):
                self.record(pending[done], json.loads(lines[done]))
                done += 1
                last = time.monotonic()
                continue
            current = pending[done]
            if proc.poll() is not None and not reader.is_alive() and done >= len(lines):
                self.record(current, {"outcome": "CRASH", "ms": int((time.monotonic() - last) * 1000)})
                return pending[done + 1:]
            budget = current[2] * (1 + len(current[4].split("\t")) - 2 if self.args.reftest else 1)
            if (time.monotonic() - last) * 1000 > budget + WATCHDOG_MS:
                proc.kill()
                reader.join(5)
                while done < len(lines):  # anything it printed before it was stopped
                    self.record(pending[done], json.loads(lines[done]))
                    done += 1
                if done < len(pending):
                    self.record(pending[done], {"outcome": "HANG", "ms": budget + WATCHDOG_MS})
                return pending[done + 1:]
            time.sleep(0.05)
        proc.wait(30)
        return []

    def record(self, test, result):
        result["path"], result["url"] = test[0], test[1]
        if self.args.reftest:
            result["xml"] = is_xml_reftest(test[4])
        self.sink(result)


XML_SUFFIXES = (".xht", ".xhtml", ".xml", ".svg")


def is_xml_reftest(line):
    """Whether the test or one of its references is an XML document (XHTML, SVG), which Verve
    parses as HTML: such a pair says more about the missing XML parser than about layout."""
    urls = [field.split(" ")[0] for field in line.split("\t") if field and not field.isdigit()]
    return any(url.split("?")[0].split("#")[0].endswith(XML_SUFFIXES) for url in urls)


def group_of(path):
    parts = path.split("/")
    return "/".join(parts[:2]) if parts[0] in ("css", "html") and len(parts) > 2 else parts[0]


def summarise_reftests(records, skipped, out_dir):
    """Per directory: how many reftests passed, failed, never finished drawing or crashed."""
    groups = defaultdict(lambda: defaultdict(int))
    for r in records:
        for key in (group_of(r["path"]), "TOTAL"):
            groups[key]["files"] += 1
            groups[key][r["outcome"].lower()] += 1
            if not r.get("xml", is_xml_reftest(r["url"])):
                groups[key]["html_files"] += 1
                groups[key]["html_pass"] += r["outcome"] == "PASS"
    for path, why in skipped:
        for key in (group_of(path), "TOTAL"):
            groups[key]["skipped"] += 1
    rows = []
    for key in sorted(groups, key=lambda k: (k == "TOTAL", k)):
        g = groups[key]
        files = g["files"]
        rows.append({
            "group": key, "files": files, "pass": g["pass"],
            "pass_pct": round(100 * g["pass"] / files, 1) if files else 0.0,
            "fail": g["fail"], "timeout": g["timeout"] + g["ref_timeout"],
            "crash": g["crash"] + g["hang"], "skipped": g["skipped"],
            "html_files": g["html_files"], "html_pass": g["html_pass"],
            "html_pass_pct": round(100 * g["html_pass"] / g["html_files"], 1) if g["html_files"] else 0.0,
        })
    with open(os.path.join(out_dir, "summary.json"), "w", encoding="utf-8") as f:
        json.dump(rows, f, indent=1)
    with open(os.path.join(out_dir, "summary.md"), "w", encoding="utf-8") as f:
        f.write("| group | reftests | pass | pass % | fail | not done | crash/hang | skipped "
                "| HTML-only pairs | their pass % |\n|---|---|---|---|---|---|---|---|---|---|\n")
        for r in rows:
            f.write(f"| {r['group']} | {r['files']} | {r['pass']} | {r['pass_pct']} | {r['fail']} | "
                    f"{r['timeout']} | {r['crash']} | {r['skipped']} | {r['html_files']} | "
                    f"{r['html_pass_pct']} |\n")
    return rows


def summarise(records, skipped, out_dir):
    """Per directory: files, harness outcomes, subtests passed, and wpt.fyi's per-file score."""
    groups = defaultdict(lambda: defaultdict(float))
    for r in records:
        for key in (group_of(r["path"]), "TOTAL"):
            g = groups[key]
            g["files"] += 1
            report = r.get("report")
            if r["outcome"] != "REPORTED":
                g[r["outcome"].lower()] += 1
                continue
            harness = HARNESS_STATUS.get(report["status"], "ERROR")
            if harness != "OK":
                g["harness_" + harness.lower()] += 1
            subtests = report["tests"]
            passed = sum(1 for t in subtests if t["status"] == 0)
            g["subtests"] += len(subtests)
            g["subtests_passed"] += passed
            if harness == "OK" and subtests and passed == len(subtests):
                g["files_all_pass"] += 1
            g["score"] += passed / len(subtests) if subtests and harness == "OK" else 0.0
    for path, why in skipped:
        for key in (group_of(path), "TOTAL"):
            groups[key]["skipped_" + why] += 1

    rows = []
    for key in sorted(groups, key=lambda k: (k == "TOTAL", k)):
        g = groups[key]
        files = int(g["files"])
        rows.append({
            "group": key, "files": files,
            "files_all_pass": int(g["files_all_pass"]),
            "score_pct": round(100 * g["score"] / files, 1) if files else 0.0,
            "subtests": int(g["subtests"]), "subtests_passed": int(g["subtests_passed"]),
            "subtest_pct": round(100 * g["subtests_passed"] / g["subtests"], 1) if g["subtests"] else 0.0,
            "harness_error": int(g["harness_error"]), "harness_timeout": int(g["harness_timeout"]),
            "timeout": int(g["timeout"]), "crash": int(g["crash"]), "hang": int(g["hang"]),
            "skipped": int(sum(v for k, v in g.items() if k.startswith("skipped_"))),
        })
    with open(os.path.join(out_dir, "summary.json"), "w", encoding="utf-8") as f:
        json.dump(rows, f, indent=1)
    header = ("| group | files | all pass | score % | subtests passed | subtest % | harness error "
              "| harness timeout | no report | crash/hang | skipped |\n|---|---|---|---|---|---|---|---|---|---|---|\n")
    with open(os.path.join(out_dir, "summary.md"), "w", encoding="utf-8") as f:
        f.write(header)
        for r in rows:
            f.write(f"| {r['group']} | {r['files']} | {r['files_all_pass']} | {r['score_pct']} | "
                    f"{r['subtests_passed']}/{r['subtests']} | {r['subtest_pct']} | {r['harness_error']} | "
                    f"{r['harness_timeout']} | {r['timeout']} | {r['crash'] + r['hang']} | {r['skipped']} |\n")
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--wpt", required=True, help="the web-platform-tests checkout")
    parser.add_argument("--runner", required=True, help="the verve-wpt binary")
    parser.add_argument("--out", required=True, help="directory for results")
    parser.add_argument(
        "--base", default="http://web-platform.test:8000", help="where wpt serve answers"
    )
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--limit", type=int, default=0, help="run only the first N tests")
    parser.add_argument("--summarise-only", action="store_true")
    parser.add_argument("--reftest", action="store_true", help="run reftests, not testharness tests")
    parser.add_argument("--headless-text", action="store_true",
                        help="measure text with fixed advances and draw none")
    parser.add_argument("--classic-scrollbars", action="store_true",
                        help="use classic scrollbars for every test and reference in this run")
    parser.add_argument("--web-fonts", action="store_true",
                        help="load pages' @font-face fonts (the browser does not)")
    parser.add_argument("--install-fonts", action="store_true",
                        help="give every page Ahem as a system font, as `wpt run --install-fonts` does")
    parser.add_argument("--include-from", metavar="FILE",
                        help="a file of test paths to run, one a line, beside the ones given")
    parser.add_argument("include", nargs="*", help="test paths to run (default: everything)")
    args = parser.parse_args()
    if args.include_from:
        # A long list does not fit on a Windows command line.
        with open(args.include_from, encoding="utf-8") as listed:
            args.include += [line.strip() for line in listed if line.strip()]
    os.makedirs(args.out, exist_ok=True)
    results_path = os.path.join(args.out, "results.jsonl")

    tests = manifest_tests(args.wpt, args.include, "reftest" if args.reftest else "testharness")
    skipped = [(t[0], t[3]) for t in tests if t[3]]
    runnable = [t for t in tests if not t[3]]
    if args.limit:
        runnable = runnable[: args.limit]

    if not args.summarise_only:
        lock = threading.Lock()
        out = open(results_path, "w", encoding="utf-8")
        count = [0]
        started = time.monotonic()

        def sink(result):
            with lock:
                out.write(json.dumps(result, ensure_ascii=False) + "\n")
                out.flush()
                count[0] += 1
                if count[0] % 100 == 0:
                    rate = count[0] / (time.monotonic() - started)
                    print(f"{count[0]}/{len(runnable)} tests, {rate:.1f}/s", flush=True)

        shares = [runnable[i:: args.jobs] for i in range(args.jobs)]
        jobs = [Job(i, share, args, sink) for i, share in enumerate(shares) if share]
        for job in jobs:
            job.start()
        for job in jobs:
            job.join()
        out.close()
        print(f"ran {count[0]} tests in {time.monotonic() - started:.0f} s", flush=True)

    with open(results_path, encoding="utf-8") as f:
        records = [json.loads(line) for line in f if line.strip()]
    if args.reftest:
        total = summarise_reftests(records, skipped, args.out)[-1]
        print(f"TOTAL reftests={total['files']} pass={total['pass']} ({total['pass_pct']}%) "
              f"fail={total['fail']} not-done={total['timeout']} crash={total['crash']} "
              f"skipped={total['skipped']} html-only={total['html_pass']}/{total['html_files']} "
              f"({total['html_pass_pct']}%)")
        return
    rows = summarise(records, skipped, args.out)
    total = rows[-1]
    print(f"TOTAL files={total['files']} all-pass={total['files_all_pass']} score={total['score_pct']}% "
          f"subtests={total['subtests_passed']}/{total['subtests']} ({total['subtest_pct']}%) "
          f"skipped={total['skipped']}")


if __name__ == "__main__":
    sys.exit(main())
