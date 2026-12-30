"""交错采样嵌套函数索引和五种旧策略。时间与内存分别启动独立程序。"""
import argparse
from datetime import datetime, timezone
import json
from pathlib import Path

import compare_ranges as ranges
from compare_ranges import CASES, HERE, run, schedule


WORK = run.LAB / "index"
INDEX_BASE = {"direct-index": "direct-ranges", "direct-index-full": "direct-slices"}
MODES = (*ranges.MODES, *INDEX_BASE)
COUNTERS = ("index_bodies", "index_bytes", "skip_bodies", "skip_bytes")


def fingerprints(memory):
    paths = [
        WORK / "index-time.exe", ranges.pre.REFERENCE, run.LAB / "sources.json",
        run.LAB / "github/document.html.txt", run.LAB / "github/manifest.json",
        run.LAB / "frameworks/manifest.json", WORK / "Cargo.toml", WORK / "Cargo.lock",
        HERE / "adapter/positions.rs", HERE / "run.py", Path(__file__).resolve(),
    ]
    paths.extend(HERE / "diagnostics" / name for name in (
        "compare_direct.py", "compare_preparse.py", "compare_ranges.py", "prepare_bridge.py",
        "prepare_direct.py", "prepare_preparse.py", "patch_oxc.py", "prepare_ranges.py",
        "prepare_index.py",
    ))
    if memory:
        paths.append(WORK / "index-memory.exe")
    for root in (WORK / "src", WORK / "snapshot", WORK / "oxc_parser",
                 HERE / "direct", HERE / "preparse", HERE / "index"):
        paths.extend(sorted(root.rglob("*.rs")))
        paths.extend(sorted(root.rglob("Cargo.toml")))
    return {p.relative_to(HERE.parents[1]).as_posix(): run.digest(p) for p in paths}


def validate(row, count):
    mode = row["mode"]
    where = f"{row['case']} {mode} 第 {row['round'] + 1} 轮"
    if mode not in MODES:
        raise ValueError(f"{where} 未知模式")
    # 用各自对应的区间策略校验原有计数。索引跳过已计入区间，不能再加到预扫描里。
    ranges.validate(dict(row, mode=INDEX_BASE[mode]) if mode in INDEX_BASE else row, count)
    for key in COUNTERS:
        if type(row.get(key)) is not int or row[key] < 0:
            raise ValueError(f"{where} 字段 {key} 缺失或无效")
    if mode not in INDEX_BASE and any(row[key] for key in COUNTERS):
        raise ValueError(f"{where} 对照组意外使用嵌套函数索引")
    if row["index_bodies"] and not row["index_bytes"]:
        raise ValueError(f"{where} 已建索引却缺少占用字节")
    if not row["skip_bodies"] and row["skip_bytes"]:
        raise ValueError(f"{where} 没有跳过函数却记录了跳过字节")
    # 同一条目可以多次命中。跳过的源码长度只与重解析源码范围比较。
    if row["skip_bodies"] and not row["index_bodies"]:
        raise ValueError(f"{where} 未建索引却跳过了函数")
    if row["skip_bytes"] > row["reparse_bytes"]:
        raise ValueError(f"{where} 跳过字节超出重解析源码范围")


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

    reference, files = ranges.pre.frozen_inputs()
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
            exe = WORK / ("index-memory.exe" if memory else "index-time.exe")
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
