"""用 Verve Console 在本机交错复测两版浏览器。每次进程内访问同一页面两次。"""

import argparse
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler
import json
import math
import os
from pathlib import Path
import platform
import re
from socketserver import ThreadingTCPServer
from statistics import median
import subprocess
from threading import Thread


ROOT = Path(__file__).resolve().parents[3] / "target/browser-bench/frameworks"
BASE_CASES = ("react", "vue", "js", "ts")
CASES = (*BASE_CASES, "hydrate")
COUNT, STEPS, BATCH = 192, 24, 12
FIELDS = (
    "package_ms", "mount_ms", "initial_layout_ms", "dispatch_ms", "model_ms", "update_ms",
    "layout_read_ms", "verify_ms", "update_p95_ms", "layout_read_p95_ms", "elapsed_ms",
)
CALLBACKS = ("script", "timers", "micro", "events", "frames")
BUSY = CALLBACKS + ("compile", "turn", "style_forced", "style_frame", "layout_forced", "layout_frame")
SUFFIX = ".exe" if os.name == "nt" else ""


def expected():
    """独立重放每帧点击、递增行和两次宽度读取。"""
    values, widths = [0] * COUNT, 0
    for step in range(STEPS):
        first = (17 * step + 3) % COUNT
        for j in range(BATCH):
            last = (first + 13 * j) % COUNT
            values[last] += 1
        widths += sum(160 + i % 11 + values[i] * 3 for i in (first, last))
    return [COUNT, STEPS, BATCH, STEPS, sum(i * v for i, v in enumerate(values, 1)), widths]


def suite(manifest):
    # 仅允许历史四项和含 React 水合的完整五项，不按磁盘上碰巧存在的文件筛选。
    files = manifest["files"]
    if not isinstance(files, dict) or set(files) not in (set(BASE_CASES), set(CASES)):
        raise ValueError("清单必须包含 react、vue、js、ts，可额外包含 hydrate")
    if "cases" in manifest and (manifest["cases"] != list(CASES) or "hydrate" not in files):
        raise ValueError("新清单声明的五项场景与实际页面不一致")
    return CASES if "hydrate" in files else BASE_CASES


def pages(folder):
    manifest = json.loads((folder / "manifest.json").read_bytes())
    if any(
        type(manifest[k]) is not int or manifest[k] != v
        for k, v in (("count", COUNT), ("rounds", STEPS), ("batch", BATCH))
    ):
        raise ValueError("框架类别或工作负载与本工具不一致")
    data = {}
    for case in suite(manifest):
        info = manifest["files"][case]
        html = (folder / f"{case}.html").read_bytes()
        if not html or len(html) != info["bytes"] or hashlib.sha256(html).hexdigest() != info["sha256"]:
            raise ValueError(f"{case} 页面与清单不符")
        data[f"/{case}.html"] = html
    return manifest, data


@contextmanager
def static_server(data):
    """只提供已校验的内存页面，不接受目录、查询串、代理地址或其他 Host。"""
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            body = data.get(self.requestline.split()[1])
            if self.headers.get_all("Host") != [authority] or body is None:
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    # 避免 HTTPServer 初始化时做本机名反查。
    with ThreadingTCPServer(("127.0.0.1", 0), Handler) as server:
        authority = f"127.0.0.1:{server.server_address[1]}"
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield "http://" + authority
        finally:
            server.shutdown()
            thread.join()


def trace(block, visit, settle):
    def section(name):
        lines = re.findall(r"(?m)^\[trace\] " + name + r": (.+)$", block)
        if len(lines) != 1:
            raise ValueError(f"第 {visit} 次访问需要唯一的 {name} 记录")
        return lines[0]

    check = block.splitlines()[0]
    fields = dict(re.findall(r"\b(\w+)=(\d+)\b", check))
    if not check.startswith(f"{visit} ") or fields.get("settle_ms") != str(settle):
        raise ValueError(f"访次或观察时间不符 {check}")
    row = {k: int(fields[k]) for k in ("commit_ms", "first_text_list_ms", "load_ms", "display_revisions")}
    counters = dict(re.findall(r"(\w+)=(\d+)", section("counters")))
    for key in ("frames_fired", "style_restyled", "layout_nodes"):
        row[key] = int(counters[key])
    incremental = re.search(r"(?m)^\[trace\] style_incremental: .*?\bvisited=(\d+)\b", block)
    row["style_incremental_visited"] = int(incremental[1]) if incremental else 0
    spans = {k: (float(t), int(n)) for k, t, n in
             re.findall(r"(\w+)=(\d+(?:\.\d+)?)ms\((\d+)\)", section("accounts"))}
    if (row["frames_fired"] != STEPS or spans["frames"][1] != STEPS
            or not row["display_revisions"] or not row["layout_nodes"]):
        raise ValueError("帧回调、布局节点或绘制版本异常")
    # 未进入的计时区间会被省略。忙时用互斥账户汇总，排除 idle、ipc、file。
    for key in ("script", "micro", "events", "turn", "style_forced", "layout_forced"):
        if key not in spans:
            raise ValueError(f"缺少引擎账户 {key}")
    for k in BUSY:
        row[f"engine_{k}_ms"], row[f"engine_{k}_calls"] = spans.get(k, (0.0, 0))
    for key in ("style", "layout"):
        row[f"engine_{key}_ms"] = round(row[f"engine_{key}_frame_ms"] + row[f"engine_{key}_forced_ms"], 3)
    row["engine_dom_ms"] = round(row["engine_style_ms"] + row["engine_layout_ms"], 3)
    row["engine_callbacks_ms"] = round(sum(row[f"engine_{key}_ms"] for key in CALLBACKS), 3)
    row["engine_busy_ms"] = round(sum(row[f"engine_{key}_ms"] for key in BUSY), 3)
    return row


def parse(case, origin, text, log, settle):
    url = re.escape(f"{origin}/{case}.html")
    reports = re.findall(
        rf'^url={url} final_url={url} title="PASS {case} ([^"\n]+)" elapsed_ms=\d+ '
        r'paint_items=([1-9]\d*) sandbox_clean=true$', text, re.M)
    blocks = re.split(r"(?m)^\[check\] pass=", log)[1:]
    if len(reports) != 2 or len(blocks) != 2 or len(re.findall(r"(?m)^url=", text)) != 2:
        raise ValueError(f"{case} 需要两次完整访问，检查 URL、标题、绘制及沙箱")
    rows = []
    for visit, ((values, items), block) in enumerate(zip(reports, blocks), 1):
        raw = values.split(",")
        if len(raw) != 6 + len(FIELDS) or raw[:6] != list(map(str, expected())):
            raise ValueError(f"{case} 第 {visit} 次访问校验码不符")
        times = list(map(float, raw[6:]))
        if not all(math.isfinite(t) and t >= 0 for t in times) or times[-1] <= 0:
            raise ValueError(f"{case} 第 {visit} 次访问计时异常")
        row = dict(visit=visit, paint_items=int(items), **dict(zip(FIELDS, times)), **trace(block, visit, settle))
        row["event_update_ms"] = round(row["dispatch_ms"] + row["update_ms"], 3)
        row["page_active_ms"] = round(sum(row[key] for key in FIELDS[1:7]), 3)
        rows.append(row)
    return rows


def measure(release, origin, case, settle, out):
    out.mkdir()
    cmd = [str(release / ("verve-console" + SUFFIX)), "--launch", "--check", f"{origin}/{case}.html",
           "--timings", "--repeat-once", "--viewport", "1280x800", "--settle-ms", str(settle),
           "--timeout", "23", "--screenshot", "view.png"]
    stdout, stderr = out / "console.txt", out / "timing.log"
    with stdout.open("wb") as o, stderr.open("wb") as e:
        subprocess.run(cmd, cwd=out, stdout=o, stderr=e, timeout=59, check=True)
    with (out / "view.png").open("rb") as shot:
        if shot.read(8) != b"\x89PNG\r\n\x1a\n":
            raise ValueError("无效截图")
    return parse(case, origin, stdout.read_text("utf8", errors="replace"),
                 stderr.read_text("utf8", errors="replace"), settle)


def schedule(cases, rounds):
    for trial in range(1, rounds + 1):
        for pos in range(len(cases)):
            index = (trial - 1 + pos) % len(cases)
            yield trial, cases[index], "AB" if (trial + index) % 2 else "BA"


def summarize(pairs):
    """先按同一轮、同一框架、同一访次配对，差值为对照减基线。"""
    groups = {}
    for pair in pairs:
        for visit, (a, b) in enumerate(zip(pair["A"], pair["B"], strict=True), 1):
            if a["visit"] != visit or b["visit"] != visit:
                raise ValueError("配对访次不符")
            group = groups.setdefault(f"{pair['case']}-{visit}", {})
            for key in a:
                if key != "visit":
                    group.setdefault(key, []).append((a[key], b[key]))
    for metrics in groups.values():
        for key, samples in metrics.items():
            pct = [100 * (b - a) / a for a, b in samples if a]
            metrics[key] = dict(
                before=round(median(a for a, b in samples), 4),
                after=round(median(b for a, b in samples), 4),
                paired_delta=round(median(b - a for a, b in samples), 4),
                paired_pct=round(median(pct), 4) if pct else None,
                pct_pairs=len(pct), lower=sum(b < a for a, b in samples), pairs=len(samples))
    return groups


def fingerprint(folder):
    hashes = {}
    for name in ("verve-console", "verve-browser"):
        path = folder / (name + SUFFIX)
        digest = hashlib.sha256()
        with path.open("rb") as f:
            for chunk in iter(lambda: f.read(1024 * 1024), b""):
                digest.update(chunk)
        hashes[path.name] = digest.hexdigest()
    return dict(path=str(folder), hashes=hashes)


def inputs():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("label")
    parser.add_argument("--before", required=True, type=Path)
    parser.add_argument("--after", required=True, type=Path)
    parser.add_argument("--rounds", type=int, default=6)
    parser.add_argument("--settle-ms", type=int, default=1800)
    parser.add_argument("--case", choices=CASES)
    parser.add_argument("--pages", type=Path, default=ROOT / "pages", help="包含 manifest.json 的页面目录")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]*", args.label):
        parser.error("请使用全新标签，仅含字母、数字、下划线和连字符")
    if args.rounds < 1 or not 500 <= args.settle_ms <= 20000:
        parser.error("轮数必须为正，观察时间为 500–20000 ms")
    if os.environ.get("VERVE_JS_PROFILE"):
        parser.error("配对复测请关闭额外的 VERVE_JS_PROFILE 采样")
    args.pages = args.pages.resolve()
    manifest, data = pages(args.pages)
    if args.case and args.case not in manifest["files"]:
        parser.error(f"{args.pages} 的清单没有 {args.case}，请用 --pages 指定含该场景的页面目录")
    cases = (args.case,) if args.case else suite(manifest)
    return args, manifest, data, cases


def main():
    args, manifest, data, cases = inputs()
    releases = {"A": args.before.resolve(), "B": args.after.resolve()}
    versions = {k: fingerprint(v) for k, v in releases.items()}
    out = ROOT / "runs" / args.label
    out.mkdir(parents=True)
    summary = dict(complete=False, platform=platform.platform(), versions=versions, manifest=manifest,
                   pages=str(args.pages),
                   expected=expected(), rounds=args.rounds, settle_ms=args.settle_ms, cases=cases, pairs=[])
    try:
        with static_server(data) as origin:
            for trial, case, order in schedule(cases, args.rounds):
                name = f"{trial:02}-{case}-{order}"
                pair = dict(trial=trial, case=case, order=order)
                for side in order:
                    print(name, side, flush=True)
                    pair[side] = measure(releases[side], origin, case, args.settle_ms, out / f"{name}-{side}")
                summary["pairs"].append(pair)
        if versions != {k: fingerprint(v) for k, v in releases.items()}:
            raise ValueError("复测期间二进制文件已变化")
        summary["medians"] = summarize(summary["pairs"])
        summary["complete"] = True
    except (ValueError, KeyError, OSError, subprocess.SubprocessError) as error:
        summary["error"] = str(error)
        raise
    finally:
        (out / "summary.json").write_text(json.dumps(summary, indent=2, allow_nan=False), encoding="utf8")
        print(out / "summary.json")


if __name__ == "__main__":
    main()
