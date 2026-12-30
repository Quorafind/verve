"""Windows GPUI 单窗普通 JS 活对象图的驻留、切回和回收复测。"""

import argparse
import os
from pathlib import Path
import re
import subprocess

from github_home import label
from renderer_hibernate import MIB, read_cycles
from renderer_windows import run
from renderer_workload import metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
TITLES = dict(empty="空页", live="活对象", first="首次隐藏 3 s", first_back="首次恢复",
              short="短隐藏 1.4 s", short_back="短隐藏恢复", long="长隐藏 5 s",
              long_back="长隐藏恢复", dropped="断开引用", dead="断开后隐藏 5 s",
              dead_back="最终恢复")
STAGES = dict.fromkeys(TITLES, 1)
RESUMES = [p for p in TITLES if p.endswith("_back")]


def observe(phase, rows, output):
    row = rows[phase]
    pid = row["pids"][1]
    if row["working"] is None:
        raise ValueError(f"{phase} 私有工作集缺失")
    row["renderer_private"] = row["members"][pid][0]
    sample = row["counter"] = read_cycles([pid])[str(pid)]
    if phase == "empty":
        return
    prev = rows[list(TITLES)[list(TITLES).index(phase) - 1]]
    row["cpu_ms"] = row["job"]["cpu_ms"] - prev["job"]["cpu_ms"]
    row["cycles"] = sample["cycles"] - prev["counter"]["cycles"]
    if (row["pids"] != prev["pids"] or sample["created"] != prev["counter"]["created"]
            or row["cycles"] < 0 or row["cpu_ms"] < 0):
        raise ValueError(f"{phase} 进程变化或计数回退")
    if phase == "live" and row["renderer_working"] - prev["renderer_working"] < 48 * MIB:
        raise ValueError("未观察到大对象图的实际驻留")
    if phase in RESUMES:
        checks = re.findall(rb"(?m)^VERVE_HEAP ([a-z_]+) (\d+)\r?$", output)
        if [name.decode() for name, _ in checks] != RESUMES[:RESUMES.index(phase) + 1]:
            raise ValueError(f"{phase} 页面校验结果缺失或乱序")
        row["resume_ms"] = int(checks[-1][1])
    if phase in ("first", "short", "long", "dead", "dead_back"):
        before = rows["long_back"] if phase.startswith("dead") else prev
        for key in ("renderer_working", "renderer_private"):
            row["released_" + key] = before[key] - row[key]


def report(pairs, graphical=True):
    lines = [
        "# Electron 单窗普通 JS 对象图复测", "",
        "同一渲染器保留 60 万个带字符串、环和跨节点引用的对象。切回时每隔 997 个节点检查"
        "引用与版本并写入下一版本，同时核对未保存的输入和选区。最后断开对象图根引用，再隐藏和恢复。",
        "内存单位 MiB。隐藏回收量为上次显示读数减当前值，断开后均与长隐藏恢复时比较。"
        "工作集下降可能来自换出，专用提交下降反映进程归还的提交量。",
        "按相邻采样点统计整树 CPU 和单渲染器所有线程周期，包含上一次取样预留的约 250 ms。"
        "恢复应答从请求显示到页面校验成功，含 IPC 和可见性等待。各列取中位数，配对差为候选减基线。",
        "", "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|",
    ]

    def add(title, metric, key, scale=MIB):
        _, _, new, old, delta = metric_cells(pairs, key, scale)
        lines.append(f"| {title} | {metric} | {old} | {new} | {delta} |")

    for phase, title in TITLES.items():
        for key, name in (("working", "私有工作集"), ("private", "专用提交")):
            add(title, "整树" + name, f"{phase}.{key}")
            add(title, "渲染器" + name, f"{phase}.renderer_{key}")
            if "released_renderer_" + key in pairs[0]["baseline"][phase]:
                add(title, "渲染器回收" + name, f"{phase}.released_renderer_{key}")
        if phase != "empty":
            add(title, "整树 CPU ms", f"{phase}.cpu_ms", 1)
            add(title, "渲染器百万周期", f"{phase}.cycles", 1000000)
        if phase in RESUMES:
            add(title, "恢复应答 ms", f"{phase}.resume_ms", 1)
    add("全程", "Job CPU ms", "job.cpu_ms", 1)
    add("全程", "Job 同时提交峰值", "job.peak_commit_bytes")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3)
    parser.add_argument("--label", required=True, type=label)
    parser.set_defaults(graphical=True, baseline_renderer_process=True)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job 和 GPUI 图形窗口")
    run(args, app=APP, stages=STAGES, observe=observe, summarize=report)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"普通 JS 堆复测失败，{error}") from None
