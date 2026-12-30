"""Windows GPUI 固定四窗，复测普通数组、图片和未保存草稿的后台回收。"""

import argparse
import os
from pathlib import Path
import re
import subprocess

from github_home import label
from renderer_windows import run
from renderer_workload import metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = dict(loaded=4, written=4, hidden=4, awake=4, closed=1)
MIB = 2**20


def observe(phase, rows, output):
    row = rows[phase]
    if row["working"] is None or row["renderer_working"] is None:
        raise ValueError(f"{phase} 缺少完整的私有工作集")
    row["window_private"] = {
        str(index): row["members"][pid][0] for index, pid in enumerate(row["pids"][1:], 1)
    }
    i = list(STAGES).index(phase)
    previous = rows[list(STAGES)[i - 1]] if i else {}
    row["cpu_ms"] = row["job"]["cpu_ms"] - previous.get("job", {}).get("cpu_ms", 0)
    if phase != "closed":
        for key in ("working", "private"):
            row["default_" + key] = sum(row["window_" + key][str(n)] for n in range(1, 4))
    if phase == "written":
        for win, size in row["window_working"].items():
            if size - rows["loaded"]["window_working"][win] < 6 * MIB:
                raise ValueError(f"第 {win} 窗普通数组没有形成预期的驻留增量")
    if phase == "hidden":
        for key in ("working", "private", "default_working", "default_private"):
            row["released_" + key] = rows["written"][key] - row[key]
    if phase == "awake":
        elapsed = re.findall(rb"(?m)^VERVE_HEAP_AWAKE (\d+)\r?$", output)
        if len(elapsed) != 1:
            raise ValueError("缺少恢复应答记录")
        row["resume_ms"] = int(elapsed[0])
    if phase == "closed" and output.splitlines().count(b"VERVE_HEAP_OK 4") != 1:
        raise ValueError("四窗内容核验未完成")


def report(pairs, graphical=True):
    lines = [
        "# GPUI 四窗普通数组和编辑状态复测", "",
        "四个 520 × 360 窗口各显示 64 条笔记、文本编辑框、1024 × 768 索引色 PNG。"
        "每页另保留 1,048,576 项的普通数值数组、少量对象引用与 1 KiB 字节数组。"
        "前三窗允许后台节流，第四窗关闭节流。全部隐藏 3 秒后采样再显示。",
        "核对原进程、草稿、选区、事件闭包、数组及对象引用、图片尺寸和上下两色像素。"
        "恢复应答含四窗依次执行的检查与 IPC。恢复采样后再核对全部数组元素和字节。",
        "内存单位为 MiB，私有工作集排除共享页。阶段 CPU 从前一个标记起算，含 450 ms 等待。"
        "回收是同一轮写入后减隐藏。两列取各版中位数，配对差按每轮候选减基线再取中位数。", "",
        "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|",
    ]

    def add(title, name, key, scale=MIB):
        _, _, new, old, delta = metric_cells(pairs, key, scale)
        lines.append(f"| {title} | {name} | {old} | {new} | {delta} |")

    for phase, title in zip(STAGES, ("页面就绪", "写入", "隐藏", "恢复", "关回一窗"), strict=True):
        for key, name in (("working", "私有工作集"), ("private", "专用提交")):
            add(title, "整树" + name, f"{phase}.{key}")
            host = "host_working" if key == "working" else "host"
            add(title, "宿主" + name, f"{phase}.{host}")
            if phase != "closed":
                add(title, "前三窗合计" + name, f"{phase}.default_{key}")
            for i in range(1, STAGES[phase] + 1):
                add(title, f"第 {i} 窗渲染器{name}", f"{phase}.window_{key}.{i}")
            if phase == "hidden":
                add(title, "整树回收" + name, f"hidden.released_{key}")
                add(title, "前三窗回收" + name, f"hidden.released_default_{key}")
        add(title, "阶段 CPU ms", f"{phase}.cpu_ms", 1)
        if phase == "awake":
            add(title, "四窗应答 ms", "awake.resume_ms", 1)
    add("全程", "Job 提交峰值", "job.peak_commit_bytes")
    add("全程", "Job CPU ms", "job.cpu_ms", 1)
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=4)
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
        raise SystemExit(f"普通数组窗口复测失败，{error}") from None
