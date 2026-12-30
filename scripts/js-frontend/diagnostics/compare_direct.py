"""同一份执行程序交错比较原有 Boa 和 Oxc 直接生成字节码的首次执行。"""
import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))
import run


WORK = run.LAB / "direct"
REFERENCE = run.LAB / "runs/paired-01/inputs.json"
MODES = ("lazy-lazy", "direct-lazy", "direct-eager", "full-eager")
CASES = ("react", "vue", "github")


def frozen_inputs():
    reference = json.loads(REFERENCE.read_bytes())
    files = run.sources()  # 按清单逐个校验脚本长度和 SHA-256。
    for name in ("github", "frameworks"):
        manifest = run.LAB / name / "manifest.json"
        if run.digest(manifest) != reference["manifests"][name]:
            raise ValueError(f"{name} 清单与 paired-01 不一致")
    for path in (run.LAB / "sources.json", run.LAB / "github/document.html.txt"):
        if run.digest(path) != reference["sha256"][path.name]:
            raise ValueError(f"{path.name} 与 paired-01 不一致")
    cases = {case: {"count": len(paths), "bytes": sum(p.stat().st_size for p in paths)}
             for case, paths in files.items()}
    if cases != reference["cases"]:
        raise ValueError("脚本集合与 paired-01 不一致")
    return reference, files


def fingerprints(binaries):
    paths = [
        *binaries, REFERENCE, run.LAB / "sources.json", run.LAB / "github/document.html.txt",
        run.LAB / "github/manifest.json", run.LAB / "frameworks/manifest.json",
        WORK / "Cargo.toml", WORK / "Cargo.lock", *sorted((WORK / "src").rglob("*.rs")),
        HERE / "adapter/positions.rs", *sorted((HERE / "direct").rglob("*.rs")),
        HERE / "run.py", HERE / "diagnostics/prepare_direct.py", Path(__file__).resolve(),
    ]
    return {p.relative_to(HERE.parents[1]).as_posix(): run.digest(p) for p in paths}


def validate(row, count):
    mode = row["mode"]
    where = f"{row['case']} {mode} 第 {row['round'] + 1} 轮"
    if row["ok"] is not True:
        raise ValueError(f"{where} 首次执行校验失败")
    for field in ("direct_count", "old_parser", "deferred", "materialized",
                  "lazy_bodies", "lazy_compiles", "us", "eval_us"):
        if type(row.get(field)) is not int or row[field] < 0:
            raise ValueError(f"{where} 字段 {field} 缺失或无效")
    direct = mode.startswith("direct-")
    expected = count if direct else 0
    if row["direct_count"] != expected:
        raise ValueError(f"{where} 直编数 {row['direct_count']}，应为 {expected}")
    if direct and row["old_parser"]:
        raise ValueError(f"{where} 直编路径调用旧解析器 {row['old_parser']} 次")
    if mode != "direct-lazy" and (row["deferred"] or row["materialized"]):
        raise ValueError(f"{where} 意外使用直编延迟函数")


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("label")
    cli.add_argument("--rounds", type=int, default=8)
    cli.add_argument("--memory", type=int, default=3)
    cli.add_argument("--modes", nargs="+", choices=MODES, default=MODES)
    cli.add_argument("--cases", nargs="+", choices=CASES, default=CASES)
    args = cli.parse_args()
    if not args.label.replace("-", "").isalnum() or args.rounds < 1 or args.memory < 0:
        cli.error("标签须为字母、数字或短横线，计时至少一次，内存次数不能为负")
    if len(set(args.modes)) != len(args.modes) or len(set(args.cases)) != len(args.cases):
        cli.error("模式和样本名称不可重复")

    reference, files = frozen_inputs()
    batches = [(WORK / "direct-time.exe", args.rounds, False)]
    if args.memory:
        batches.append((WORK / "direct-memory.exe", args.memory, True))
    hashes = fingerprints([exe for exe, _, _ in batches])
    meta = dict(args=vars(args), started=datetime.now(timezone.utc).isoformat(),
                original=reference, sha256=hashes)
    folder = run.LAB / "runs" / args.label
    folder.mkdir(parents=True)
    (folder / "inputs.json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    rows = []
    with (folder / "raw.jsonl").open("x", encoding="utf-8") as raw:
        for exe, rounds, memory in batches:
            for i in range(rounds):
                for case in run.order(args.cases, i):
                    for mode in run.order(args.modes, i):
                        # run.execute 只为原有执行模式把文件列表替换为目录。
                        paths = files[case]
                        inputs = paths if mode in run.EXEC else [paths[0].parent]
                        row = run.execute(exe, case, mode, inputs, memory)
                        row.update(case=case, mode=mode, round=i)
                        print(json.dumps(row), file=raw, flush=True)
                        validate(row, len(paths))
                        rows.append(row)
                print(f"{exe.name} round={i + 1} valid={len(rows)}", flush=True)
    summary = run.summarize(rows)
    (folder / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
