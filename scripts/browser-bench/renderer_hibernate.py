"""复测 Windows GPUI 多窗后台回收与未保存编辑状态的就地恢复。"""

import argparse
import ctypes as ct
from ctypes import wintypes as wt
import os
from pathlib import Path
import re
import subprocess
import sys

from github_home import label
from renderer_process import Windows, api, check
from renderer_windows import run
from renderer_workload import metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = dict(empty=5, written=5, cold=5, awake=5, cold_again=5, awake_again=5, closed=1)
MIB = 2**20


def read_cycles(pids):
    """短阶段可能低于进程 CPU 时间的分辨率，额外保留原始周期计数。"""
    win = Windows()
    query = api(ct.WinDLL("kernel32", use_last_error=True), "QueryProcessCycleTime",
                wt.BOOL, wt.HANDLE, ct.POINTER(ct.c_uint64))
    result = {}
    for pid in pids:
        handle = check(win.open(0x100400, False, pid))
        try:
            cycles = ct.c_uint64()
            created = win.process_times(handle).created
            check(query(handle, ct.byref(cycles)))
            if win.wait(handle, 0) != 258:
                raise ValueError(f"读取周期时渲染器 {pid} 已退出")
            result[str(pid)] = dict(created=created, cycles=cycles.value)
        finally:
            win.close(handle)
    return result


def cycle_delta(before, after):
    if len(after) != 4 or before.keys() != after.keys():
        raise ValueError("节流窗口的进程集合发生变化")
    total = 0
    for pid, end in after.items():
        start = before[pid]
        if end["created"] != start["created"] or end["cycles"] < start["cycles"]:
            raise ValueError(f"渲染器 {pid} 被替换或累计周期回退")
        total += end["cycles"] - start["cycles"]
    return total


def observe(phase, rows, output):
    row = rows[phase]
    i = list(STAGES).index(phase)
    if "job" in row:
        before = rows[list(STAGES)[i-1]]["job"]["cpu_ms"] if i else 0
        row["cpu_ms"] = row["job"]["cpu_ms"] - before
    if row["working"] is None or row["renderer_working"] is None:
        raise ValueError(f"{phase} 缺少完整的私有工作集")
    # 渲染进程专用提交也按窗口顺序记录，便于复核各窗口是否归还提交。
    row["window_private"] = {
        str(i): row["members"][pid][0] for i, pid in enumerate(row["pids"][1:], 1)
    }
    if phase != "closed":
        for field in ("working", "private"):
            windows = row["window_" + field]
            row["default_" + field] = sum(windows[str(i)] for i in range(1, 5))
    if phase == "written":
        for win, size in row["window_working"].items():
            if size - rows["empty"]["window_working"][win] < 12 * MIB:
                raise ValueError(f"第 {win} 窗未观测到 16 MiB 负载的实际驻留")
    if phase in ("cold", "cold_again"):
        previous = rows["written" if phase == "cold" else "awake"]
        for key in ("working", "private", "default_working", "default_private"):
            row["released_" + key] = previous[key] - row[key]
    if phase == "closed":
        checks = re.findall(rb"(?m)^VERVE_RESTORED (\d+) (\d+) (\d+)\r?$", output)
        if [(int(index), int(count)) for index, count, _ in checks] != [(1, 5), (2, 5)]:
            raise ValueError("未完成两轮五窗原始草稿和数组检查")
        for name, check in zip(("awake", "awake_again"), checks, strict=True):
            rows[name]["checked_windows"] = int(check[1])
            rows[name]["resume_ms"] = int(check[2])


def report(pairs, graphical=True):
    kind = "难压缩" if pairs[0]["baseline"]["written"].get("pattern") == "noise" else "易压缩"
    lines = [
        "# Electron 多窗冷内存与草稿恢复", "",
        f"每个 380 × 220 的编辑窗口保留 16 MiB 非零、{kind}的数组，前四窗默认节流，第五窗允许后台运行。"
        "全部显示写入，隐藏 4 秒后取样，再显示并复核草稿，重复两轮。",
        "每次恢复都核对 PID、通过 insertText 输入的未保存内容、选区、事件回调和应用内撤销记录，"
        "同时检查 DataView 别名，采样后再按块检查全部数组字节。未进行持久化或页面重载。",
        "恢复用时从显示请求开始，到五个窗口依次应答草稿及别名检查为止，包含 IPC，不是首帧时间。"
        "回收量在每次启动中用写入后或上次恢复后的读数减去该次隐藏读数，负数表示增加。",
        "内存单位 MiB。整树含宿主，私有工作集不计共享页。各列按轮取中位数，配对差为候选减基线。",
        "前四窗 CPU 周期统计整个阶段内四个节流渲染器的所有线程。它包含缓存清理和事件处理，"
        "再次隐藏还含上一轮全量字节核验。周期不折算为耗时。", "",
        "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|",
    ]

    def add(title, metric, key, scale=MIB):
        _, _, new, old, delta = metric_cells(pairs, key, scale)
        lines.append(f"| {title} | {metric} | {old} | {new} | {delta} |")

    titles = ("空页", "写入后", "首次隐藏", "首次恢复", "再次隐藏", "再次恢复", "关回一窗")
    for phase, title in zip(STAGES, titles, strict=True):
        for field, name in (("working", "私有工作集"), ("private", "专用提交")):
            add(title, "整树" + name, f"{phase}.{field}")
            host = "host_working" if field == "working" else "host"
            add(title, "宿主" + name, f"{phase}.{host}")
            if phase != "closed":
                add(title, "前四窗合计" + name, f"{phase}.default_{field}")
            for i in range(1, STAGES[phase] + 1):
                add(title, f"第 {i} 窗渲染器{name}", f"{phase}.window_{field}.{i}")
            if phase in ("cold", "cold_again"):
                add(title, "整树回收" + name, f"{phase}.released_{field}")
                add(title, "前四窗回收" + name, f"{phase}.released_default_{field}")
        if "cpu_ms" in pairs[0]["baseline"][phase]:
            add(title, "阶段 CPU ms", f"{phase}.cpu_ms", 1)
        if "default_cycles" in pairs[0]["baseline"][phase]:
            add(title, "前四窗 CPU 百万周期", f"{phase}.default_cycles", 1000000)
        if phase in ("awake", "awake_again"):
            add(title, "五窗应答 ms", f"{phase}.resume_ms", 1)
    add("全程", "Job 同时提交峰值", "job.peak_commit_bytes")
    add("全程", "Job CPU ms", "job.cpu_ms", 1)
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3)
    parser.add_argument("--label", required=True, type=label)
    parser.add_argument("--pattern", choices=("noise", "repeat"), default="repeat")
    parser.set_defaults(graphical=True, baseline_renderer_process=True)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job 和 GPUI 图形窗口")
    if os.environ.get("VERVE_BENCH_DATA_PATTERN") != args.pattern:
        raise SystemExit(subprocess.run([sys.executable, "-B", "-X", "utf8", *sys.argv],
                         env={**os.environ, "VERVE_BENCH_DATA_PATTERN": args.pattern},
                         timeout=90 * args.rounds + 10).returncode)

    def capture(phase, rows, output):
        if b"VERVE_PATTERN " + args.pattern.encode() not in output.splitlines():
            raise ValueError("实测数组内容模式与请求不一致")
        rows[phase]["pattern"] = args.pattern
        if phase != "closed":
            current = read_cycles(rows[phase]["pids"][1:5])
            rows[phase]["cycles"] = current
            if phase != "empty":
                prior = rows[list(STAGES)[list(STAGES).index(phase) - 1]]["cycles"]
                rows[phase]["default_cycles"] = cycle_delta(prior, current)
        observe(phase, rows, output)

    run(args, app=APP, stages=STAGES, observe=capture, summarize=report)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"多窗冷内存复测失败，{error}") from None
