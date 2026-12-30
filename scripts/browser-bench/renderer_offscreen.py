"""验证离屏透明度变化不触发整屏重画，滚动后必须能读到最新合成像素。"""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from github_home import label
from renderer_frame_trace import read_records, worker_frames
from renderer_windows import run

APP = Path(__file__).with_suffix(".js").resolve()
STAGES = dict.fromkeys(("ready", "offscreen", "scrolled", "visible", "hidden", "returned"), 1)


def offscreen_work(folder, pid):
    # 独立图形窗口由同一个绘制线程逐帧记录。两边计数或序号不完整则短路。
    with (folder / "err.txt").open(encoding="utf8", errors="replace") as stream:
        frames, workers, _ = read_records(stream)
    ordered = worker_frames(frames, workers)
    if not ordered or set(frames) != {pid}:
        raise ValueError("绘制帧与发送序号不匹配")
    text = (folder / "out.txt").read_text(encoding="utf8", errors="replace")
    stamps = re.findall(r"(?m)^TIME (\w+) (\d+)$", text)
    if [name for name, _ in stamps] != list(STAGES):
        raise ValueError("缺少滚动或像素检查")
    start, end = [int(t) * 1000 for _, t in stamps[:2]]
    # 写日志前后都有静置间隔，避免边界处的在途帧混入。
    changed = [row for key, row in ordered.items()
               if start <= workers[key]["send_us"] < end]
    if not changed:
        raise ValueError("没有观察到离屏动画帧")
    return dict(frames=len(changed), tiles=sum(row["tiles"] for row in changed),
                full=sum(row["damage_w"] == row["grid_w"] and row["damage_h"] == row["grid_h"]
                         for row in changed))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--label", required=True, type=label)
    parser.set_defaults(rounds=1, baseline_renderer_process=True, graphical=True)
    args = parser.parse_args()
    if os.environ.get("VERVE_FRAME_TRACE") != "1":
        return subprocess.run([sys.executable, "-B", *sys.argv], timeout=105,
                              env={**os.environ, "VERVE_FRAME_TRACE": "1"}).returncode

    from renderer_process import TARGET

    def report(pairs, graphical):
        lines = ["# 离屏透明度与滚动像素核验", "",
                 "| 程序 | 离屏帧 | 整屏绘制 | 变化图块 |", "|---|---:|---:|---:|"]
        for role, row in pairs[0].items():
            work = offscreen_work(TARGET / args.label / ("01-" + role), row["ready"]["pids"][1])
            row["offscreen_work"] = work
            lines.append(f"| {role} | {work['frames']} | {work['full']} | {work['tiles']} |")
            if work["tiles"] or (role == "isolated" and work["full"]):
                raise ValueError(f"{role} 离屏绘制异常 {work}")
        return "\n".join(lines) + "\n"

    run(args, app=APP, stages=STAGES, summarize=report)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"离屏像素复测失败，{error}") from None
