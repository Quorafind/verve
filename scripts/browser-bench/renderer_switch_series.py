"""固定轮数交错运行公开三站图形窗口，保留每一侧的结果，不重试或跨轮配对。"""

import argparse
from functools import partial
import json
import os
from pathlib import Path
import re
from subprocess import TimeoutExpired
from time import perf_counter, sleep

from github_home import digest, label
from renderer_process import TARGET
import renderer_switch_cohorts as cohorts
import renderer_switch_windows as switch
from renderer_windows import measure


def save(path, data):
    path.write_text(json.dumps(data, indent=2, ensure_ascii=False) + "\n", encoding="utf8")


def reason(exc, folder):
    # 只摘取固定标识。页面内容、命令行和原始日志不进入汇总。
    try:
        with (folder / "err.txt").open("rb") as log:
            log.seek(max(0, log.seek(0, 2) - 16384))
            crash = re.search(rb"webContents ([123]) is gone: Crashed", log.read())
            if crash:
                return ("GitHub", "Python.org", "Wikipedia")[int(crash[1]) - 1] + " 渲染器异常退出"
    except OSError:
        pass
    if isinstance(exc, TimeoutExpired):
        return "等待进程退出超时"
    if isinstance(exc, OSError):
        return f"系统错误 {getattr(exc, 'winerror', None) or exc.errno}"
    message = str(exc)
    words = message.split()
    phase = next((s for s in switch.STAGES if s in words), "")
    for site, _ in cohorts.SITES:
        if message.startswith(f"{phase} {site} "):
            phase += " " + site
            break
    for marker in ("网页未通过内容校验", "草稿、选区或可见性变化不符", "页面核验不完整",
                   "切换核验不完整或窗口顺序错误", "草稿、图片或可见性异常",
                   "无法读到完整", "无法确认阶段", "采样期间已离开",
                   "程序退出异常", "进程总数或退出状态不符", "渲染模式与实际进程不符",
                   "存活窗口更换了进程", "三站页面或草稿不符", "站点或草稿不符"):
        if marker in message:
            return f"{phase} {marker}".strip()
    for marker in ("PID", "Job", "CPU", "脚本", "工作集"):
        if marker in message:
            return f"{phase} {marker}校验失败".strip()
    return f"{phase} 数据或阶段校验失败（{type(exc).__name__}）".strip()


def run(args):
    exes = dict(baseline=args.baseline.resolve(strict=True), isolated=args.browser.resolve(strict=True))
    root = TARGET / args.label
    root.mkdir(parents=True)
    app = root / "no-capture.js"
    app.write_text(switch.live_without_capture(switch.APP.read_text(encoding="utf8"), 3000), encoding="utf8")
    files = dict(exes, app=app)
    hashes = {k: digest(p) for k, p in files.items()}
    plan = [dict(folder=f"{i+1:02}", order=list(reversed(exes) if i % 2 else exes), errors={})
            for i in range(args.rounds)]
    meta = dict(sha256=hashes, baseline_renderer_process=args.baseline_renderer_process,
                graphical=True, gpu_memory=False)
    series = dict(meta, status="running", rounds=plan, completed=0)
    manifest = root / "series.json"
    save(manifest, series)

    def verify(side):
        try:
            if all(digest(files[k]) == hashes[k] for k in (side.name, "app")):
                return
        except OSError:
            pass
        series.update(status="invalid", error=f"{side.parent.name}/{side.name} 程序或应用摘要核对失败")
        save(manifest, series)
        raise ValueError(series["error"])

    complete = []
    for entry in plan:
        folder = root / entry["folder"]
        folder.mkdir()
        pair = {}
        summary = dict(meta, **entry, status="incomplete", runs=[pair])
        for role in entry["order"]:
            side = folder / role
            verify(side)
            print(side, flush=True)
            isolated = role == "isolated" or args.baseline_renderer_process
            start = perf_counter()
            try:
                row = measure(side, exes[role], isolated, True, app=app, stages=switch.STAGES,
                              observe=partial(switch.observe, no_capture=True))
                cohorts.sample(row, 4 if isolated else 1)
                pair[role] = row
            except Exception as exc:
                entry["errors"][role] = reason(exc, side)
                # 阶段校验可能提前返回，留出原测量器的退出时限，避免下一侧重叠。
                sleep(max(0, 45 - (perf_counter() - start)))
            save(folder / "summary.json", summary)
            save(manifest, series)
            verify(side)
        if not entry["errors"]:
            complete.append(folder)
            series["completed"] += 1
            summary["status"] = "complete"
            save(folder / "summary.json", summary)
            save(manifest, series)
    lines = [f"# 三窗无截图交错测试，纳入 {len(complete)}/{len(plan)} 对",
             "", "每轮独立配对，失败不补测。全量和计数相同的分组均保留全部合格配对。", ""]
    for entry in plan:
        errors = "，".join(f"{k} {v}" for k, v in entry["errors"].items())
        lines.append(f"- {entry['folder']} {' → '.join(entry['order'])}　{errors or '完整'}")
    if complete:
        lines.extend(["", cohorts.report(cohorts.read_pairs(complete))])
    (root / "report.md").write_text("\n".join(lines) + "\n", encoding="utf8")
    series["status"] = "complete" if len(complete) == len(plan) else "partial" if complete else "failed"
    save(manifest, series)
    return series["status"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--label", required=True, type=label)
    parser.add_argument("--rounds", required=True, type=int)
    parser.add_argument("--baseline-single-process", action="store_false", dest="baseline_renderer_process")
    args = parser.parse_args()
    if args.rounds < 1 or os.name != "nt":
        parser.error("需要 Windows 和正整数轮数")
    if run(args) != "complete":
        raise SystemExit("存在未完成配对，详见 series.json 和 report.md")


if __name__ == "__main__":
    main()
