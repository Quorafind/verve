"""本地 Electron WebGL2 纹理、索引绘制与逐批像素核验。

两侧均需启用 verve-dom/gpu。默认两版均用独立渲染，单进程基线加 --baseline-single-process。
"""

import argparse
import json
from math import isclose
import os
from pathlib import Path
import subprocess

from github_home import label
from renderer_windows import comparison_note, graphical_baseline_option, run, sampled_pids
from renderer_workload import metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = dict.fromkeys(("ready", "image", "subimage", "draw"), 1)
TIMES = ("cpu_ms", "user_ms", "kernel_ms")


def expected():
    """按视口顺序独立重建每次绘制左右两半的 RGBA，防止只读到最后一次更新。"""
    def color(i):
        r = 1 + i % 128
        return int.from_bytes(bytes((r, 20 + i // 128, 255 - r, 255)), "little")

    def stats(image, subimage, reads, quads):
        value = pixels = 0
        for left, right in quads:
            for rgba in (left, left, right, right):
                value = (value * 65599 + rgba) % 2**32
                pixels += 1
        return dict(image=image, subimage=subimage, reads=reads, draws=pixels // 4, pixels=pixels, hash=value)

    # 前四次分别为直通红、绿和预乘红、蓝。另一张纹理保留到最后一个阶段再用。
    warm = [int.from_bytes(bytes(rgba), "little") for rgba in (
        (255, 0, 0, 128), (0, 255, 0, 128), (128, 0, 0, 128), (0, 0, 128, 128))]
    warm.append(color(2048))
    updates = [(color(i - i % 2), color(i - 1 + i % 2)) for i in range(512, 1024)]
    return dict(
        ready=stats(3, 2, 1, ((c, c) for c in warm)),
        image=stats(512, 0, 8, ((color(i), color(i)) for i in range(512))),
        subimage=stats(0, 512, 8, updates),
        draw=stats(0, 0, 32, ([updates[-1]] * 8 + [(color(2048), color(2048))] * 8) * 128))


EXPECTED = expected()


def verify(phase, output):
    records = [line.split(maxsplit=3) for line in output.splitlines() if line.startswith(b"VERVE_WEBGL ")]
    names = list(STAGES)[:list(STAGES).index(phase) + 1]
    if (len(records) != len(names) or any(len(parts) != 4 or parts[1] != name.encode()
                                         for parts, name in zip(records, names))):
        raise ValueError(f"{phase} WebGL 记录缺失、重复或乱序")
    _, _, elapsed, raw = records[-1]
    stats = json.loads(raw)
    if (not elapsed.isdigit() or stats != EXPECTED[phase]
            or any(type(value) is not int for value in stats.values())):
        raise ValueError(f"{phase} 上传、绘制、读回或像素摘要不符 {raw!r}")
    return dict(script_ms=int(elapsed), checks=stats)


def observe(phase, rows, output):
    row = rows[phase]
    sampled_pids(phase, row)
    row.update(verify(phase, output))
    index = list(STAGES).index(phase)
    before = rows[list(STAGES)[index - 1]]["job"] if index else {}
    for key in TIMES:
        row[key] = row["job"][key] - before.get(key, 0)
    if (min(row[k] for k in TIMES) < 0 or
            not isclose(row["cpu_ms"], row["user_ms"] + row["kernel_ms"], abs_tol=1e-6)):
        raise ValueError(f"{phase} Job CPU 累计值回退或分项不符")
    if phase == "draw":
        rows["timed"] = {k: row["job"][k] - rows["ready"]["job"][k] for k in TIMES}


def report(pairs, graphical=True):
    single = len(set(pairs[0]["baseline"]["ready"]["pids"])) == 1
    lines = [
        "# Electron WebGL2 纹理更新与索引绘制", "", *comparison_note(single),
        f"交错 {len(pairs)} 对。每次单窗一个 WebGL2 上下文、两张纹理。预热核对 Canvas2D "
        "半透明直通与预乘改色。随后非零偏移 Uint8Array 全量上传 128×128 和左右半幅"
        "交替更新各 512 次，每次立即清空源数组并绘制。最后每 8 次切换保留纹理，"
        "共 2048 次 drawElements。正式三段每批 64 次绘制后读回一行，检查 12288 个 RGBA 像素。", "",
        "CPU 为相邻标记的整树 Job 差值，含上一标记后约 300 ms 等待。脚本时间含 IPC、"
        "读回及逐像素校验。工作集为各标记整树私有驻留，不含独立显存。"
        "这些读回不能代表屏幕呈现延迟。配对差按同轮候选减基线后取中位数。", "",
        "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|",
    ]

    def add(title, name, key, scale=1):
        _, _, new, old, delta = metric_cells(pairs, key, scale)
        lines.append(f"| {title} | {name} | {old} | {new} | {delta} |")

    for phase, title in (("ready", "启动与预热"), ("image", "texImage2D"), ("subimage", "texSubImage2D"),
                         ("draw", "drawElements"), ("timed", "预热后三段"), ("job", "全程")):
        for key, name in zip(TIMES, ("整树 CPU ms", "用户态 ms", "内核态 ms")):
            add(title, name, f"{phase}.{key}")
        if phase in STAGES:
            add(title, "脚本应答 ms", f"{phase}.script_ms")
            add(title, "整树驻留 MiB", f"{phase}.working", 2**20)
    add("全程", "同时提交峰值 MiB", "job.peak_commit_bytes", 2**20)
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--rounds", type=int, choices=range(2, 11), default=3)
    parser.add_argument("--label", type=label, required=True)
    graphical_baseline_option(parser)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job 和 GPUI 图形窗口")
    run(args, app=APP, stages=STAGES, observe=observe, summarize=report)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"WebGL 复测失败，{error}") from None
