#!/usr/bin/env python3
"""Group the failures of a `run.py` testharness run by what they say, biggest first.

A cluster is a failure message with its numbers and quoted values blanked out; for each it prints
how many subtests and files it holds, the directories most of them are in and a sample test. One
fix often clears a whole cluster (a missing API, a CSSOM gap), so the list is a work queue.

    python scripts/wpt/triage.py E:/verve-test/wpt-results/run1 [--top 60] [--group css/cssom]
"""

import argparse
import json
import os
import re
from collections import Counter, defaultdict

NUMBER = re.compile(r"-?\d+(\.\d+)?(e[+-]?\d+)?")
QUOTED = re.compile(r'"(?:[^"\\]|\\.)*"')
SPACE = re.compile(r"\s+")


def normalise(message):
    message = (message or "").strip().split("\n")[0]
    message = QUOTED.sub('"..."', message)
    message = NUMBER.sub("N", message)
    message = SPACE.sub(" ", message)
    return message[:110] or "(no message)"


def group_of(path, depth):
    parts = path.split("/")
    return "/".join(parts[:depth])


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("out", help="a run.py output directory")
    parser.add_argument("--top", type=int, default=60)
    parser.add_argument("--group", default="", help="only tests under this path")
    args = parser.parse_args()

    clusters = defaultdict(lambda: {"subtests": 0, "files": set(), "dirs": Counter(), "sample": None})
    with open(os.path.join(args.out, "results.jsonl"), encoding="utf-8") as f:
        for line in f:
            r = json.loads(line)
            path = r["path"]
            if args.group and not path.startswith(args.group):
                continue
            report = r.get("report")
            found = []
            if r["outcome"] != "REPORTED":
                found.append((f"[{r['outcome']}] no report", 1))
            elif report["status"] != 0:
                kind = {1: "harness error", 2: "harness timeout", 3: "precondition"}.get(report["status"], "?")
                found.append((f"[{kind}] {normalise(report.get('message'))}", max(1, len(report["tests"]))))
            if report:
                for test in report["tests"]:
                    if test["status"] in (1, 2):
                        tag = "[subtest]" if test["status"] == 1 else "[subtest timeout]"
                        found.append((f"{tag} {normalise(test.get('message'))}", 1))
            for key, weight in found:
                c = clusters[key]
                c["subtests"] += weight
                c["files"].add(path)
                c["dirs"][group_of(path, 3 if path.startswith(("css/", "html/")) else 2)] += weight
                c["sample"] = c["sample"] or path

    ranked = sorted(clusters.items(), key=lambda kv: -kv[1]["subtests"])
    for key, c in ranked[: args.top]:
        dirs = ", ".join(f"{d} {n}" for d, n in c["dirs"].most_common(3))
        print(f"{c['subtests']:6} subtests {len(c['files']):5} files  {key}")
        print(f"{'':28}{dirs}  e.g. {c['sample']}")


if __name__ == "__main__":
    main()
