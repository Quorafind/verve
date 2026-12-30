"""同一版程序交错对照 Boa 预解析、Oxc 常驻语法树与 Oxc 按需重解析。"""
import argparse
from datetime import datetime, timezone
import json
from pathlib import Path

from compare_direct import CASES, HERE, REFERENCE, frozen_inputs, run, validate as check_direct


WORK = run.LAB / "preparse"
CANDIDATE = "direct-preparse"
MODES = ("lazy-lazy", "direct-lazy", CANDIDATE)
COUNTERS = ("preparse_bodies", "preparse_bytes", "reparse_count", "reparse_bytes", "reparse_us")


def fingerprints(memory):
    paths = [
        WORK / "preparse-time.exe", REFERENCE, run.LAB / "sources.json",
        run.LAB / "github/document.html.txt", run.LAB / "github/manifest.json",
        run.LAB / "frameworks/manifest.json", WORK / "Cargo.toml", WORK / "Cargo.lock",
        HERE / "adapter/positions.rs", HERE / "run.py", HERE / "diagnostics/compare_direct.py",
        HERE / "diagnostics/prepare_direct.py", HERE / "diagnostics/prepare_preparse.py",
        HERE / "diagnostics/patch_oxc.py", HERE / "diagnostics/prepare_bridge.py",
        WORK / "oxc_parser/Cargo.toml", Path(__file__).resolve(),
    ]
    if memory:
        paths.append(WORK / "preparse-memory.exe")
    # 同时记录实际组装进隔离工作区的副本，避免把补丁不同的两批数据合并。
    for root in (WORK / "src", WORK / "snapshot", WORK / "oxc_parser/src",
                 HERE / "direct", HERE / "preparse"):
        paths.extend(sorted(root.rglob("*.rs")))
        paths.extend(sorted(root.rglob("Cargo.toml")))
    return {p.relative_to(HERE.parents[1]).as_posix(): run.digest(p) for p in paths}


def schedule(args):
    for memory, count in ((False, args.rounds), (True, args.memory)):
        for i in range(count):
            for case in run.order(args.cases, i):
                for mode in run.order(args.modes, i):
                    yield memory, i, case, mode


def validate(row, count):
    mode = row["mode"]
    # 已有校验器只识别 direct-lazy 的延迟条目。新路径沿用这套约束，原始记录保持独立。
    check_direct(dict(row, mode="direct-lazy") if mode == CANDIDATE else row, count)
    where = f"{row['case']} {mode} 第 {row['round'] + 1} 轮"
    if mode.startswith("direct-"):
        if row["lazy_bodies"] or row["materialized"] != row["lazy_compiles"]:
            raise ValueError(f"{where} 走了旧解析入口或延迟编译次数不符")
        if not 0 < row["materialized"] <= row["deferred"]:
            raise ValueError(f"{where} 未按需编译函数")
    for key in (*COUNTERS, "live_units"):
        if type(row.get(key)) is not int or row[key] < 0:
            raise ValueError(f"{where} 字段 {key} 缺失或无效")
    if mode == CANDIDATE:
        if not row["preparse_bodies"] or not row["reparse_count"]:
            raise ValueError(f"{where} 没有命中预解析或重解析")
        if row["live_units"]:
            raise ValueError(f"{where} 计时结束仍有 {row['live_units']} 个语法树单元")
        if row["reparse_count"] != row["materialized"] or row["deferred"] > row["preparse_bodies"]:
            raise ValueError(f"{where} 预解析条目或补解析次数不符")
    elif mode == "direct-lazy" and not row["live_units"]:
        raise ValueError(f"{where} 常驻语法树的对照计数为零")
    elif any(row[key] for key in COUNTERS):
        raise ValueError(f"{where} 对照组意外启用 Oxc 预解析或重解析")
    memory = row["memory"]
    if memory is not None:
        if any(type(memory.get(k)) is not int for k in ("peak_ws", "peak", "live")):
            raise ValueError(f"{where} 缺少内存指标")
        if memory["peak_ws"] <= 0 or memory["peak"] < max(0, memory["live"]):
            raise ValueError(f"{where} 内存峰值无效")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("label")
    cli.add_argument("--rounds", type=int, default=12)
    cli.add_argument("--memory", type=int, default=3)
    cli.add_argument("--modes", nargs="+", choices=MODES, default=MODES)
    cli.add_argument("--cases", nargs="+", choices=CASES, default=CASES)
    args = cli.parse_args()
    if not args.label.replace("-", "").isalnum() or args.rounds < 1 or args.memory < 0:
        cli.error("标签须为字母、数字或短横线，计时至少一次，内存次数不能为负")
    if len(set(args.modes)) != len(args.modes) or len(set(args.cases)) != len(args.cases):
        cli.error("模式和样本名称不可重复")
    if CANDIDATE not in args.modes:
        cli.error(f"必须包含 {CANDIDATE}")

    reference, files = frozen_inputs()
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
            exe = WORK / ("preparse-memory.exe" if memory else "preparse-time.exe")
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
    summary = run.summarize(rows)
    (folder / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
