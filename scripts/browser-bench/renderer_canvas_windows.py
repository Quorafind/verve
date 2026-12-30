"""Electron GPUI 三窗 Canvas2D 深睡、恢复和同帧色块检查。"""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess

from github_home import label
from renderer_windows import comparison_note, graphical_baseline_option, run, sampled_pids
from renderer_workload import metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = dict(ready=3, hidden=3, awake=3)
MIB = 2**20
COLORS = [[20, 104, 188, 255], [41, 146, 90, 255], [123, 67, 166, 255]]


def verify(phase, output):
    records = re.findall(rb"(?m)^VERVE_CANVAS " + phase.encode() +
                         rb" (\d+) (\d+) (\d+) (\d+) (\{.*\})\r?$", output)
    if [int(row[0]) for row in records] != [0, 1, 2]:
        raise ValueError(f"{phase} 三窗画布记录缺失、重复或乱序")
    checks = []
    for index, script, pixels, captures, raw in records:
        page = json.loads(raw)
        i = int(index)
        if (page["draft"] is not True or page["original"] is not True
                or page["size"] != [1920, 1080] or page["top"] != COLORS[i]
                or page["bottom"] != [230, 147, 35, 255]
                or page["changes"] != ([True, False] if phase == "awake" else [])
                or int(script) > int(pixels) or not int(captures)):
            raise ValueError(f"{phase} 第 {i+1} 窗画布、选区或显隐异常 {raw!r}")
        checks.append(dict(index=i, page=page, script_ms=int(script), pixel_ms=int(pixels),
                           captures=int(captures)))
    return checks


def observe(phase, rows, output):
    row = rows[phase]
    sampled_pids(phase, row)
    index = list(STAGES).index(phase)
    before = rows[list(STAGES)[index - 1]]["job"]["cpu_ms"] if index else 0
    row["cpu_ms"] = row["job"]["cpu_ms"] - before
    if phase == "hidden":
        for key in ("working", "private"):
            row["released_" + key] = rows["ready"][key] - row[key]
    else:
        row["checks"] = verify(phase, output)
        row["all_pixels_ms"] = max(r["pixel_ms"] for r in row["checks"])


def report(pairs, graphical=True):
    single = len(set(pairs[0]["baseline"]["ready"]["pids"])) == 1
    lines = [
        "# Electron 三窗 Canvas2D 复测", "", *comparison_note(single),
        "三窗各含一张 1920 × 1080 的双色画布，缩放显示为 768 × 432。全隐藏 3.5 秒取样，"
        "之后同时显示。核对原文档、画布上下两点、草稿和选区，用 capturePage 同时读取"
        "画布和当前显隐代的 DOM 色块。恢复计时从请求显示到三窗依次通过截图，包含"
        "脚本、IPC 和约 16 ms 轮询，不代表显示器首帧。阶段 CPU 含前一标记后 300 ms 等候。"
        "私有工作集不含共享页或独立显存。各列为中位数，配对差按同一对先相减再汇总。", "",
        "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|",
    ]

    def add(title, name, key, scale=1, *, host_only=False):
        _, _, new, old, delta = metric_cells(pairs, key, scale)
        if single and host_only:
            old = delta = "–"
        lines.append(f"| {title} | {name} | {old} | {new} | {delta} |")

    for phase, title in zip(STAGES, ("显示", "隐藏", "恢复"), strict=True):
        for key, name in (("working", "整树驻留"), ("host_working", "宿主驻留"),
                          ("renderer_working", "渲染器合计驻留"), ("private", "整树专用提交")):
            add(title, name + " MiB", f"{phase}.{key}", MIB, host_only=key == "host_working")
        add(title, "整树 CPU ms", f"{phase}.cpu_ms")
    add("隐藏", "回收驻留 MiB", "hidden.released_working", MIB)
    add("隐藏", "回收提交 MiB", "hidden.released_private", MIB)
    add("恢复", "三窗新色块 ms", "awake.all_pixels_ms")
    add("全程", "整树 CPU ms", "job.cpu_ms")
    add("全程", "提交峰值 MiB", "job.peak_commit_bytes", MIB)
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3)
    parser.add_argument("--label", required=True, type=label)
    graphical_baseline_option(parser)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job 和 GPUI 图形窗口")
    run(args, app=APP, stages=STAGES, observe=observe, summarize=report)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"三窗画布测试失败，{error}") from None
