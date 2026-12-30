"""Windows 首屏样式专项。保留两访、Job、回环请求顺序与复访截图。

python -B -X utf8 scripts/browser-bench/renderer_css.py --baseline before.exe \
    --baseline-renderer-process --browser after.exe --rounds 3 --label css-ab --expect-release
不带 --expect-release 时也可记录未修复的在途失效场景，正常阻塞和 print 始终校验。
"""

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import secrets
from statistics import median
import subprocess
import threading
from time import perf_counter, sleep

from github_home import digest, execute, label
from renderer_process import Handler, SIZE, TARGET, sample_pixels
from renderer_table import respond, verify_visits
from renderer_workload import ThreadingHTTPServer, baseline_option, metric_cells

SETTLE_MS = 450
EXPECTED = {
    "blocking": (224, [221, 68, 0]),
    "print": (160, [34, 85, 136]),
    "media": (160, [34, 85, 136]),
    "href": (128, [119, 34, 204]),
}
SHEETS = {
    "base.css": b"body{margin:0}#base{width:192px;height:32px;background:#116633}"
                b"#sample{width:160px;height:32px;background:#225588}",
    "slow.css": b"#sample{width:224px;background:#dd4400}",
    "next.css": b"#sample{width:128px;background:#7722cc}",
}
DELAYS = {"base.css": 0.18, "slow.css": 0.85, "next.css": 0.12}


def fixture(case):
    media = ' media="print"' if case == "print" else ""
    change = ""
    if case in ("media", "href"):
        field, value = ("media", "print") if case == "media" else ("href", "next.css")
        change = f""" onload="document.getElementById('late').setAttribute('{field}','{value}');fetch('changed')" """
    # 正常情况下后面的经典脚本只能在阻塞样式应用后运行。宽度记录脚本执行时的样式，
    # 两个色块则检查旧响应迟到后仍保留正确结果。
    return f"""<!doctype html><meta charset=utf-8><title>Pending</title>
<link rel="stylesheet" href="base.css"{change}>
<link rel="stylesheet" id="late" href="slow.css"{media}>
<body><div id="base"></div><div id="sample"></div>CSS ready
<script>
document.title = "CSS " + document.getElementById("base").offsetWidth
    + " " + document.getElementById("sample").offsetWidth;
fetch("ran");
</script></body>""".encode()


class Site(Handler):
    def do_GET(self):
        site = self.server
        name = self.path.removeprefix(site.prefix)
        with site.lock:
            if name == "1" and self.path.startswith(site.prefix):
                site.start = perf_counter()
                site.visits.append({})
            if (not self.path.startswith(site.prefix) or not site.visits or
                    name not in site.files or name in site.visits[-1]):
                site.unexpected = True
                return self.send_error(404)
            row = site.visits[-1]
            start = site.start
            row[name] = round(1000 * (perf_counter() - start), 3)
        if name in DELAYS:
            sleep(DELAYS[name])
            with site.lock:
                row[name + ".send"] = round(1000 * (perf_counter() - start), 3)
        respond(self, *site.files[name])


def verify_order(case, row, first_text_ms, expect_release):
    # 两个计时器不直接相减。首段文字由导航开始计时，服务端以收到 HTML 请求为零。
    # 浏览器用时小于慢表的服务端发出时刻，即可证明文字早于该响应出现。
    base, slow = row["base.css.send"], row["slow.css.send"]
    if not row["slow.css"] < base < slow:
        raise ValueError("慢表未在关键表响应时处于在途状态")
    if case in ("media", "href") and not base <= row["changed"] < slow:
        raise ValueError("样式变更未在慢响应前完成")
    if case == "href" and not base <= row["next.css"] <= row["next.css.send"] < slow:
        raise ValueError("替换表没有在旧表之前返回")
    needed = slow if case == "blocking" else base
    if case == "href":
        needed = row["next.css.send"]
    if row["ran"] < needed or first_text_ms < int(needed):
        raise ValueError("仍需要的阻塞样式返回之前已经执行脚本或绘制文字")
    early = row["ran"] < slow and first_text_ms < int(slow)
    if not early and (case == "print" or expect_release and case != "blocking"):
        raise ValueError("未能证明脚本和首段文字都早于非阻塞慢表，请核对回环时序")
    return early


def measure(folder, exe, mode, case, html, record, expect_release):
    folder.mkdir()
    with ThreadingHTTPServer(("127.0.0.1", 0), Site) as site:
        site.prefix = "/" + secrets.token_hex(8) + "/"
        site.files = {"1": ("text/html", html), "ran": ("text/plain", b"ok")}
        for name, data in SHEETS.items():
            if name != "next.css" or case == "href":
                site.files[name] = ("text/css", data)
        if case in ("media", "href"):
            site.files["changed"] = ("text/plain", b"ok")
        site.lock, site.unexpected, site.visits = threading.Lock(), False, []
        url = f"http://127.0.0.1:{site.server_port}{site.prefix}1"
        cmd = [str(exe), "--check", url, "--timings", "--repeat-once", "--web-fonts",
               "--viewport", f"{SIZE[0]}x{SIZE[1]}", "--timeout", "8", "--settle-ms", str(SETTLE_MS),
               "--screenshot", "final.png"]
        threading.Thread(target=site.serve_forever, args=(0.05,), daemon=True).start()
        try:
            stdout, stderr = execute(folder, case, cmd, process_stats=record, samples=True)
        finally:
            site.shutdown()
            record.update(events=site.visits, unexpected=site.unexpected)
        required = set(site.files) | {name + ".send" for name in site.files if name in SHEETS}
        if site.unexpected or len(site.visits) != 2 or any(set(r) != required for r in site.visits):
            raise ValueError("回环请求重复、缺失或未按两次导航分组")
    width, color = EXPECTED[case]
    record["paint_items"] = verify_visits(
        f"CSS 192 {width}", stdout, stderr, url, record, mode, settle_ms=SETTLE_MS)
    lines = [line for line in stderr.splitlines() if line.strip().startswith("[check] pass=")]
    for log, row, timing in zip(lines, site.visits, record["timings"], strict=True):
        matches = re.findall(r"\bfirst_text_list_ms=(\d+)\b", log)
        if len(matches) != 1 or int(matches[0]) > timing["elapsed_ms"]:
            raise ValueError("没有唯一有效的首段文字计时")
        timing["first_text_ms"] = int(matches[0])
        timing["before_slow"] = verify_order(case, row, timing["first_text_ms"], expect_release)
    png = folder / "final.png"
    record["screenshot_sha256"] = digest(png)
    record["colors"] = sample_pixels(png.read_bytes(), [(32, 16), (32, 48)])
    if record["colors"] != [[17, 102, 51], color]:
        raise ValueError("复访截图的关键样式或最终主题色不符")


def report(result):
    lines = ["# 首屏 CSS 回环对照", "",
             "blocking 为正常阻塞，print 为初始不匹配屏幕的慢表。media 在请求途中切换到打印媒体，"
             "href 在请求途中改用替代表。脚本读取元素宽度，复访截图复核迟到响应后的颜色。", "",
             "首段文字耗时单位为 ms。分别取两版中位数、逐对候选减基线的中位数。"
             "提前次数要求脚本发信和首段文字都在慢表响应之前。", "",
             "| 场景 | 访问 | 基线 | 候选 | 配对差 | 基线提前 | 候选提前 |",
             "|---|---|---:|---:|---:|---:|---:|"]
    for case, pairs in result["runs"].items():
        for i, visit in enumerate(("首访", "复访")):
            cols = [[pair[role]["timings"][i] for pair in pairs] for role in ("baseline", "isolated")]
            old, new = [[r["first_text_ms"] for r in col] for col in cols]
            early = [sum(r["before_slow"] for r in col) for col in cols]
            delta = median(b - a for a, b in zip(old, new))
            lines.append(f"| {case} | {visit} | {median(old)} | {median(new)} | {delta:+} | "
                         f"{early[0]}/{len(pairs)} | {early[1]}/{len(pairs)} |")
    lines.extend(["", "每个 Job 含两次访问、复访截图和所有后代退出。", "",
                  "| 场景 | 进程树指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|"])
    for case, pairs in result["runs"].items():
        for name, key, scale in (("CPU ms", "cpu_ms", 1), ("提交峰值 MiB", "peak_commit_bytes", 2**20)):
            candidate, baseline, delta = metric_cells(pairs, key, scale)[-3:]
            lines.append(f"| {case} | {name} | {baseline} | {candidate} | {delta} |")
    return "\n".join(lines) + "\n"


def compare(folder, variants, rounds, cases, baseline_renderer_process, expect_release):
    folder.mkdir(parents=True, exist_ok=False)

    def hashes():
        return {key: digest(path) for key, path in variants.items()}

    result = dict(status="incomplete", sha256=hashes(), baseline_renderer_process=baseline_renderer_process,
                  expect_release=expect_release, delay_seconds=DELAYS, runs={})
    try:
        for name, data in SHEETS.items():
            (folder / name).write_bytes(data)
        for case in cases:
            html = fixture(case)
            (folder / f"{case}.html").write_bytes(html)
            pairs = result["runs"][case] = []
            for n in range(rounds):
                pair = {}
                pairs.append(pair)
                for role in reversed(variants) if n % 2 else variants:
                    mode = "isolated" if baseline_renderer_process else role
                    path = folder / f"{case}-{n+1:02}-{role}"
                    row = pair[role] = {}
                    measure(path, variants[role], mode, case, html, row, role == "isolated" and expect_release)
                    if row["screenshot_sha256"] != pairs[0]["baseline"]["screenshot_sha256"]:
                        raise ValueError(f"{path.name} 复访画面与第一轮基线不一致")
        if hashes() != result["sha256"]:
            raise ValueError("测量期间浏览器已被替换")
        (folder / "report.md").write_text(report(result), encoding="utf8")
        result["status"] = "complete"
    finally:
        (folder / "summary.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    baseline_option(parser)
    parser.add_argument("--scenario", choices=list(EXPECTED))
    parser.add_argument("--expect-release", action="store_true", help="候选版必须提前放行在途失效表阻塞的脚本和首屏文字")
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3)
    parser.add_argument("--label", type=label)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job")
    folder = TARGET / (args.label or datetime.now(timezone.utc).strftime("css-%Y%m%dT%H%M%S-%fZ"))
    print(folder, flush=True)
    compare(folder, {"baseline": args.baseline.resolve(strict=True), "isolated": args.browser.resolve(strict=True)},
            args.rounds, [args.scenario] if args.scenario else EXPECTED, args.baseline_renderer_process,
            args.expect_release)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"CSS 复测失败，{error}") from None
