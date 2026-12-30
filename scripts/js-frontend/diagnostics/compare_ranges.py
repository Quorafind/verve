"""交错采样 Boa、Oxc 常驻树、预扫描、混合区间与纯区间。每个样本单独启动进程。"""
import argparse
from datetime import datetime, timezone
import json
from pathlib import Path

import compare_preparse as pre
from compare_preparse import CASES, HERE, run, schedule


WORK = run.LAB / "ranges"
MODES = (*pre.MODES, "direct-ranges", "direct-slices")
REPARSED = (pre.CANDIDATE, "direct-ranges", "direct-slices")
RANGE_COUNTERS = ("range_deferred", "range_compiles")


def fingerprints(memory):
    paths = [
        WORK / "ranges-time.exe", pre.REFERENCE, run.LAB / "sources.json",
        run.LAB / "github/document.html.txt", run.LAB / "github/manifest.json",
        run.LAB / "frameworks/manifest.json", WORK / "Cargo.toml", WORK / "Cargo.lock",
        HERE / "adapter/positions.rs", HERE / "run.py", Path(__file__).resolve(),
    ]
    paths.extend(HERE / "diagnostics" / name for name in (
        "compare_direct.py", "compare_preparse.py", "prepare_direct.py", "prepare_bridge.py",
        "prepare_preparse.py", "patch_oxc.py", "prepare_ranges.py",
    ))
    if memory:
        paths.append(WORK / "ranges-memory.exe")
    for root in (WORK / "src", WORK / "snapshot", WORK / "oxc_parser",
                 HERE / "direct", HERE / "preparse"):
        paths.extend(sorted(root.rglob("*.rs")))
        paths.extend(sorted(root.rglob("Cargo.toml")))
    return {p.relative_to(HERE.parents[1]).as_posix(): run.digest(p) for p in paths}


def validate(row, count):
    mode = row["mode"]
    where = f"{row['case']} {mode} 第 {row['round'] + 1} 轮"
    for key in RANGE_COUNTERS:
        if type(row.get(key)) is not int or row[key] < 0:
            raise ValueError(f"{where} 字段 {key} 缺失或无效")
    ranges, compiled = row["range_deferred"], row["range_compiles"]
    if mode not in ("direct-ranges", "direct-slices") and (ranges or compiled):
        raise ValueError(f"{where} 对照组意外使用源码区间")
    if mode not in ("direct-ranges", "direct-slices"):
        pre.validate(row, count)
        return

    # 旧版预扫描校验要求每个样本都命中。这里复用直编通用校验，另核对两类延迟条目。
    pre.check_direct(dict(row, mode="direct-lazy"), count)
    for key in (*pre.COUNTERS, "live_units"):
        if type(row.get(key)) is not int or row[key] < 0:
            raise ValueError(f"{where} 字段 {key} 缺失或无效")
    if row["lazy_bodies"] or row["live_units"]:
        raise ValueError(f"{where} 旧预解析器命中或仍持有语法树")
    if row["materialized"] != row["lazy_compiles"] or row["materialized"] != row["reparse_count"]:
        raise ValueError(f"{where} 延迟编译与重解析次数不符")
    # 只有生成延迟条目的预扫描函数才会发生重解析，已扫描的嵌套函数未必产生条目。
    scanned = row["deferred"] - ranges
    rescanned = row["reparse_count"] - compiled
    if not 0 < compiled <= ranges or not 0 <= rescanned <= scanned <= row["preparse_bodies"]:
        raise ValueError(f"{where} 区间或预扫描计数不符")
    if mode == "direct-slices" and (row["preparse_bodies"] or row["preparse_bytes"]):
        raise ValueError(f"{where} 纯区间路径意外使用预扫描")
    memory = row["memory"]
    if memory is not None:
        if any(type(memory.get(k)) is not int for k in ("peak_ws", "peak", "live")):
            raise ValueError(f"{where} 缺少内存指标")
        if memory["peak_ws"] <= 0 or memory["peak"] < max(0, memory["live"]):
            raise ValueError(f"{where} 内存峰值无效")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("label")
    cli.add_argument("--rounds", type=int, default=10)
    cli.add_argument("--memory", type=int, default=5)
    cli.add_argument("--modes", nargs="+", choices=MODES, default=MODES)
    cli.add_argument("--cases", nargs="+", choices=CASES, default=CASES)
    cli.add_argument("--reverse", action="store_true", help="倒置模式初始顺序，再按轮轮换")
    args = cli.parse_args()
    if not args.label.replace("-", "").isalnum() or args.rounds < 1 or args.memory < 0:
        cli.error("标签须为字母、数字或短横线，计时至少一次，内存次数不能为负")
    if len(set(args.modes)) != len(args.modes) or len(set(args.cases)) != len(args.cases):
        cli.error("模式和样本名称不可重复")
    if args.reverse:
        args.modes = args.modes[::-1]

    reference, files = pre.frozen_inputs()
    folder = run.LAB / "runs" / args.label
    folder.mkdir(parents=True)
    hashes = fingerprints(args.memory)
    meta = dict(args=vars(args), started=datetime.now(timezone.utc).isoformat(),
                original=reference, sha256=hashes)
    (folder / "inputs.json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    rows = []
    per_round = len(args.cases) * len(args.modes)
    with (folder / "raw.jsonl").open("x", encoding="utf-8") as raw:
        for memory, i, case, mode in schedule(args):
            exe = WORK / ("ranges-memory.exe" if memory else "ranges-time.exe")
            paths = files[case]
            inputs = paths if mode in run.EXEC else [paths[0].parent]
            row = run.execute(exe, case, mode, inputs, memory)
            row.update(case=case, mode=mode, round=i)
            print(json.dumps(row), file=raw, flush=True)
            validate(row, len(paths))
            rows.append(row)
            if len(rows) % per_round == 0:
                print(f"{exe.name} round={i + 1} valid={len(rows)}", flush=True)
    if fingerprints(args.memory) != hashes:
        raise ValueError("采样期间源码、输入或程序发生变化")
    (folder / "summary.json").write_text(json.dumps(run.summarize(rows), indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
