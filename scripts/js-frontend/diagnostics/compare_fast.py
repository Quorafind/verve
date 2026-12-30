"""交错采样 Boa、Oxc 常驻语法树、区间、索引及直接借用源码的片段解析。"""
import argparse
from datetime import datetime, timezone
import json
from pathlib import Path

import compare_index as index
from compare_preparse import CASES, HERE, REFERENCE, frozen_inputs, run, schedule


WORK = run.LAB / "fast"
FAST = "direct-fast"
MODES = ("lazy-lazy", "direct-lazy", "direct-slices", "direct-index-full", FAST)
FRAGMENT_TIMES = ("fragment_parse_us", "fragment_semantic_us", "fragment_setup_us")


def fingerprints(memory):
    paths = [
        WORK / "fast-time.exe", REFERENCE, run.LAB / "sources.json",
        run.LAB / "github/document.html.txt", run.LAB / "github/manifest.json",
        run.LAB / "frameworks/manifest.json", WORK / "Cargo.toml", WORK / "Cargo.lock",
        HERE / "adapter/positions.rs", HERE / "run.py", Path(__file__).resolve(),
        HERE.parents[1] / "crates/boa/vendor/oxc_parser/src/fragment.rs",
    ]
    paths.extend(HERE / "diagnostics" / name for name in (
        "compare_direct.py", "compare_preparse.py", "compare_ranges.py", "prepare_bridge.py",
        "prepare_direct.py", "prepare_preparse.py", "patch_oxc.py", "prepare_ranges.py",
        "compare_index.py", "prepare_index.py", "prepare_fast.py",
    ))
    if memory:
        paths.append(WORK / "fast-memory.exe")
    for root in (WORK / "src", WORK / "snapshot", WORK / "oxc_parser",
                 HERE / "direct", HERE / "preparse"):
        paths.extend(sorted(root.rglob("*.rs")))
        paths.extend(sorted(root.rglob("Cargo.toml")))
    return {p.relative_to(HERE.parents[1]).as_posix(): run.digest(p) for p in paths}


def validate(row, count):
    mode = row["mode"]
    where = f"{row['case']} {mode} 第 {row['round'] + 1} 轮"
    if mode not in MODES:
        raise ValueError(f"{where} 未知模式")
    # 两种索引路径只改变重解析方式，旧解析器、索引与区间计数仍遵循相同约束。
    index.validate(dict(row, mode="direct-index-full") if mode == FAST else row, count)
    for key in ("borrowed_bytes", *FRAGMENT_TIMES):
        if type(row.get(key)) is not int or row[key] < 0:
            raise ValueError(f"{where} 字段 {key} 缺失或无效")
    if mode == FAST:
        if not row["borrowed_bytes"] or row["borrowed_bytes"] != row["reparse_bytes"]:
            raise ValueError(f"{where} 片段借用字节数与完整重解析范围不一致")
    elif row["borrowed_bytes"]:
        raise ValueError(f"{where} 对照组意外借用片段源码")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("label")
    cli.add_argument("--rounds", type=int, default=2 * len(MODES))
    cli.add_argument("--memory", type=int, default=len(MODES))
    cli.add_argument("--modes", nargs="+", choices=MODES, default=MODES)
    cli.add_argument("--cases", nargs="+", choices=CASES, default=CASES)
    cli.add_argument("--reverse", action="store_true", help="先倒置模式顺序，再按轮轮换")
    args = cli.parse_args()
    if not args.label.replace("-", "").isalnum() or args.rounds < 1 or args.memory < 0:
        cli.error("标签须为字母、数字或短横线，计时至少一次，内存次数不能为负")
    if len(set(args.modes)) != len(args.modes) or len(set(args.cases)) != len(args.cases):
        cli.error("模式和样本名称不可重复")
    if args.reverse:
        args.modes = args.modes[::-1]

    reference, files = frozen_inputs()
    folder = run.LAB / "runs" / args.label
    hashes = fingerprints(args.memory)
    folder.mkdir(parents=True)
    meta = dict(args=vars(args), started=datetime.now(timezone.utc).isoformat(),
                original=reference, sha256=hashes)
    (folder / "inputs.json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    rows = []
    per_round = len(args.cases) * len(args.modes)
    with (folder / "raw.jsonl").open("x", encoding="utf-8") as raw:
        for memory, i, case, mode in schedule(args):
            exe = WORK / ("fast-memory.exe" if memory else "fast-time.exe")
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
