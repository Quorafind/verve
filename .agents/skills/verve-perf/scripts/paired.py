"""交错运行两套浏览器，按首访和同进程复访计算成对差。"""
import argparse
import json
from pathlib import Path
from statistics import median
import subprocess

from capture import collect

FIELDS = (
    "commit_ms", "gate_ms", "first_text_list_ms", "load_ms", "first_large_text_list_ms",
    "compile_ms", "micro_ms", "events_ms", "frames_ms", "style_forced_ms", "layout_forced_ms",
    "style_frame_ms", "layout_frame_ms", "frames_fired",
    "style_ms", "layout_ms", "style_full_passes", "style_full_visited", "style_full_refresh_ms",
    "style_incremental_visited", "style_incremental_refresh_ms", "layout_nodes", "layout_full",
)


def summarize(pairs):
    visits = []
    for i in (0, 1):
        stats = {}
        for name in FIELDS:
            rows = [(r["A"]["visits"][i].get(name), r["B"]["visits"][i].get(name)) for r in pairs]
            valid = [(a, b) for a, b in rows if a is not None and b is not None]
            changes = [round(b - a, 4) for a, b in valid]
            stats[name] = dict(n=len(valid), missing=len(rows) - len(valid),
                               missing_a=sum(a is None for a, b in rows),
                               missing_b=sum(b is None for a, b in rows),
                               a=median(a for a, b in valid) if valid else None,
                               b=median(b for a, b in valid) if valid else None,
                               paired_delta=median(changes) if valid else None,
                               lower=sum(x < 0 for x in changes),
                               deltas=changes)
        visits.append(stats)
    return visits


def run(before, after, out, count):
    if count < 1 or before == after:
        raise ValueError("需要两个不同的 release 目录和正数轮次")
    out.mkdir(parents=True, exist_ok=False)
    data, builds = [], {}
    for i in range(count):
        order = "AB" if i % 2 == 0 else "BA"
        pair = dict(order=order)
        for side in order:
            folder = out / f"{i+1:02}-{side}"
            row = collect(before if side == "A" else after, folder, timed=True)
            hashes = row["binaries"]
            if builds.setdefault(side, hashes) != hashes:
                raise ValueError(f"{side} 在复测途中换了构建")
            pair[side] = row
            print(folder, "控制台错误数", row["console_errors"], flush=True)
        data.append(pair)
    visits = summarize(data)
    with (out / "paired.json").open("x", encoding="utf8") as file:
        json.dump(dict(pairs=data, visits=visits), file, ensure_ascii=False, indent=2)
    for name, stats in zip(("首访", "复访"), visits):
        for key in ("first_text_list_ms", "load_ms", "first_large_text_list_ms"):
            print(name, key, stats[key])
    if builds["A"] == builds["B"]:
        print("两套产物哈希完全相同，仅可用于复测噪声")
    if any(pair[tag]["console_errors"] for pair in data for tag in "AB"):
        print("发现控制台错误，先核对内容与脚本执行是否等价")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path, required=True, help="改动前 release 目录")
    parser.add_argument("--after", type=Path, required=True, help="改动后 release 目录")
    parser.add_argument("--out", type=Path, required=True, help="新建结果目录")
    parser.add_argument("--pairs", type=int, default=6, help="A/B 成对次数")
    args = parser.parse_args()
    try:
        run(args.before.resolve(), args.after.resolve(), args.out.resolve(), args.pairs)
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        parser.exit(1, f"配对失败，先前记录仍可检查。{exc}\n")


if __name__ == "__main__":
    main()
