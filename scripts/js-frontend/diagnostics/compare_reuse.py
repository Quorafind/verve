"""交错对照 Boa、Oxc 常驻树、按需片段解析和首次语义摘要复用。"""
import argparse
from datetime import datetime, timezone
import json
from pathlib import Path

import compare_fast as fast
from compare_fast import CASES, FAST, FRAGMENT_TIMES, HERE, REFERENCE, frozen_inputs, run, schedule


WORK = run.LAB / "reuse"
REUSE = "direct-reuse"
MODES = ("lazy-lazy", "direct-lazy", FAST, REUSE)
REPARSED = (FAST, REUSE)
ROOT_TIMES = ()
EXECUTABLES = ("target/js-front-v1/reuse/reuse",)


def fingerprints(memory, work=WORK):
    paths = [
        work / f"{work.name}-time.exe", REFERENCE, run.LAB / "sources.json",
        run.LAB / "github/document.html.txt", run.LAB / "github/manifest.json",
        run.LAB / "frameworks/manifest.json", work / "Cargo.toml", work / "Cargo.lock",
        HERE / "adapter/positions.rs", HERE / "run.py", Path(__file__).resolve(),
        HERE.parents[1] / "crates/boa/vendor/oxc_parser/src/fragment.rs",
    ]
    paths.extend(HERE / "diagnostics" / name for name in (
        "compare_direct.py", "compare_preparse.py", "compare_ranges.py", "prepare_bridge.py",
        "prepare_direct.py", "prepare_preparse.py", "patch_oxc.py", "prepare_ranges.py",
        "compare_index.py", "prepare_index.py", "prepare_fast.py", "compare_fast.py", "prepare_reuse.py", "reuse_tests.rs", "reuse_summary.py",
    ))
    if memory:
        paths.append(work / f"{work.name}-memory.exe")
    for root in (work / "src", work / "snapshot", work / "oxc_parser",
                 HERE / "direct", HERE / "preparse"):
        paths.extend(sorted(root.rglob("*.rs")))
        paths.extend(sorted(root.rglob("Cargo.toml")))
    return {p.relative_to(HERE.parents[1]).as_posix(): run.digest(p) for p in paths}


def validate(row, count):
    mode = row["mode"]
    where = f"{row['case']} {mode} 第 {row['round'] + 1} 轮"
    if mode not in MODES:
        raise ValueError(f"{where} 未知模式")
    # 复用失败的片段仍按原有直编路径重建语义，不得回到旧解析器或保留 AST。
    fast.validate(dict(row, mode=FAST) if mode == REUSE else row, count)
    for key in ("reuse_count", "reuse_bytes"):
        if type(row.get(key)) is not int or row[key] < 0:
            raise ValueError(f"{where} 字段 {key} 缺失或无效")
    if mode == REUSE:
        if not 0 < row["reuse_count"] <= row["reparse_count"] or not row["reuse_bytes"]:
            raise ValueError(f"{where} 未复用语义、缺少摘要或复用次数超出片段数")
    elif row["reuse_count"] or row["reuse_bytes"]:
        raise ValueError(f"{where} 对照组意外复用语义")


def program(mode, memory):
    return WORK / ("reuse-memory.exe" if memory else "reuse-time.exe"), mode


def main(*, modes=MODES, select=program, check=validate, digest=fingerprints, description=__doc__):
    cli = argparse.ArgumentParser(description=description)
    cli.add_argument("label")
    cli.add_argument("--rounds", type=int, default=2 * len(modes))
    cli.add_argument("--memory", type=int, default=len(modes))
    cli.add_argument("--modes", nargs="+", choices=modes, default=modes)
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
    hashes = digest(args.memory)
    folder.mkdir(parents=True)
    meta = dict(args=vars(args), started=datetime.now(timezone.utc).isoformat(),
                original=reference, sha256=hashes)
    rows = []
    per_round = len(args.cases) * len(args.modes)
    with (folder / "raw.jsonl").open("x", encoding="utf-8") as raw:
        for memory, i, case, mode in schedule(args):
            exe, command = select(mode, memory)
            paths = files[case]
            inputs = paths if mode in run.EXEC else [paths[0].parent]
            row = run.execute(exe, case, command, inputs, memory)
            row.update(case=case, mode=mode, round=i)
            print(json.dumps(row), file=raw, flush=True)
            check(row, len(paths))
            rows.append(row)
            if len(rows) % per_round == 0:
                print(f"{exe.name} round={i + 1} valid={len(rows)}", flush=True)
    if digest(args.memory) != hashes:
        raise ValueError("采样期间源码、输入或程序发生变化")
    # 中位数无法识别轮间调换，额外冻结整份逐轮记录以验证配对顺序。
    meta["raw_sha256"] = run.digest(folder / "raw.jsonl")
    (folder / "inputs.json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    (folder / "summary.json").write_text(json.dumps(run.summarize(rows), indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
