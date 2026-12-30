"""对比两套独立渲染版 Electron 在 Windows GPUI 双窗口显示、隐藏、恢复时的开销和像素。"""

import argparse
import ctypes as ct
from ctypes import wintypes as wt
import os
from pathlib import Path
import re
import subprocess

from github_home import label
from renderer_process import api
from renderer_windows import run
from renderer_workload import metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = dict(initial=2, shown=2, hidden=2, unchanged=2, updated=2, restored=2, closed=1)
VISIBLE = ("shown", "unchanged", "restored")
BEFORE, AFTER = "#2460c0", "#d04e24"
CAPTURES = {"shown": BEFORE, "unchanged": BEFORE, "updated": BEFORE, "background": AFTER, "restored": AFTER}


def client_color(hwnd, host):
    """只读本次宿主的测试窗客户区一点。被遮挡或没有交互桌面时不回退到桌面截图。"""
    user = ct.WinDLL("user32", use_last_error=True)
    owner = api(user, "GetWindowThreadProcessId", wt.DWORD, wt.HWND, ct.POINTER(wt.DWORD))
    visible = api(user, "IsWindowVisible", wt.BOOL, wt.HWND)
    rect = api(user, "GetClientRect", wt.BOOL, wt.HWND, ct.POINTER(wt.RECT))
    screen = api(user, "ClientToScreen", wt.BOOL, wt.HWND, ct.POINTER(wt.POINT))
    at = api(user, "WindowFromPoint", wt.HWND, wt.POINT)
    acquire = api(user, "GetDC", wt.HDC, wt.HWND)
    release = api(user, "ReleaseDC", ct.c_int, wt.HWND, wt.HDC)
    pixel = api(ct.WinDLL("gdi32"), "GetPixel", wt.DWORD, wt.HDC, ct.c_int, ct.c_int)
    pid, bounds = wt.DWORD(), wt.RECT()
    if not hwnd or not owner(hwnd, ct.byref(pid)) or pid.value != host:
        return None
    if not visible(hwnd) or not rect(hwnd, ct.byref(bounds)) or min(bounds.right, bounds.bottom) <= 0:
        return None
    x, y = bounds.right // 2, bounds.bottom // 2
    point = wt.POINT(x, y)
    if not screen(hwnd, ct.byref(point)) or at(point) != hwnd:
        return None
    dc = acquire(hwnd)
    if not dc:
        return None
    try:
        if not owner(hwnd, ct.byref(pid)) or pid.value != host or at(point) != hwnd:
            return None
        color = pixel(dc, x, y)
        if color == 0xFFFFFFFF or at(point) != hwnd:
            return None
        return "#" + color.to_bytes(4, "little")[:3].hex()
    finally:
        release(hwnd, dc)


def matches(actual, expected):
    # 允许桌面色彩转换的微小舍入差。脚本侧的 capturePage 则严格逐像素匹配。
    return all(abs(a - b) <= 4 for a, b in zip(bytes.fromhex(actual[1:]), bytes.fromhex(expected[1:])))


def observe(phase, rows, output):
    if phase == "closed":
        captures = re.findall(rb"(?m)^VERVE_CAPTURE ([a-z_]+) (#[0-9a-f]{6})\r?$", output)
        if [(p.decode(), c.decode()) for p, c in captures] != list(CAPTURES.items()):
            raise ValueError("缺少有效的初显、隐藏或恢复截图")
        rows["captures"] = CAPTURES
    if phase not in VISIBLE:
        return
    match = re.search(rb"(?m)^VERVE_HANDLE " + phase.encode() + rb" window:(\d+):1\r?$", output)
    if not match:
        raise ValueError(f"{phase} 未收到测试窗口句柄")
    row = rows[phase]
    color = row["client_color"] = client_color(int(match[1]), row["pids"][0])
    # 部分合成器只给 GDI 黑色，初显无法建立有效色点时整轮不算原生覆盖。
    if phase == "shown":
        rows["client_readable"] = color not in (None, "#000000")
    if rows["client_readable"] and color is not None and not matches(color, CAPTURES[phase]):
        raise ValueError(f"{phase} 客户区颜色不符，得到 {color}，应为 {CAPTURES[phase]}")


def report(pairs, graphical=True):
    samples = [r for pair in pairs for r in pair.values()]
    covered = sum(r["client_readable"] and all(r[p]["client_color"] for p in VISIBLE) for r in samples)
    lines = ["# Electron 隐藏和恢复窗口", "",
             "首窗隐藏且不节流。第二窗 900 × 600，展示时不激活。隐藏静置 3.5 秒，恢复 650 ms 后取样。",
             "两窗隐藏时先确认 DOM 已改色，再验默认节流窗的最后绘制帧和后台绘制窗的新色。"
             "加上初显、原样恢复和改色恢复，每轮共验五次 capturePage 的 4 × 4 色块。",
             f"在软件截图之前核对可见窗口客户区色点，完整覆盖 {covered}/{len(samples)} 次启动。"
             "被遮挡或无法读取时只验软件截图。此项不测首次呈现耗时。", "",
             "单位为 MiB。基线、候选和逐轮差分别取中位数。整树含宿主，私有工作集与专用提交分列。", "",
             "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|"]
    titles = ("初始隐藏", "显示", "再隐藏", "原样恢复", "隐藏改色", "改色恢复", "关回首窗")
    for stage, title in zip(STAGES, titles, strict=True):
        for key, metric in (("host", "宿主专用提交"), ("private", "整树专用提交"), ("working", "整树私有工作集")):
            _, _, after, before, delta = metric_cells(pairs, stage + "." + key, 2**20)
            lines.append(f"| {title} | {metric} | {before} | {after} | {delta} |")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=2)
    parser.add_argument("--label", required=True, type=label)
    parser.set_defaults(graphical=True, baseline_renderer_process=True)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job 和图形窗口")
    run(args, app=APP, stages=STAGES, observe=observe, summarize=report)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"显隐复测失败，{error}") from None
