"""同一二进制比较原前端、Oxc 接入版，各自保留或禁用预解析。"""
import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import sys

HERE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(HERE))
import run


WORK = run.LAB / "integration"
FRONT = ("lazy", "via-lazy", "via-full", "full")
EXEC = tuple(m + "-lazy" for m in FRONT)


def sample(exe, case, mode, files, memory):
    # 原版采集器会把其识别的执行模式自动换成目录，接入版由此处传递。
    inputs = [files[0].parent] if mode in EXEC and mode not in run.EXEC else files
    row = run.execute(exe, case, mode, inputs, memory)
    expected = len(files) if mode.startswith("via-") else 0
    if row["adapted"] != expected:
        raise ValueError(f"{case} {mode} 转换数 {row['adapted']}，应为 {expected}")
    if mode.removeprefix("via-").startswith("full") and row["lazy_bodies"]:
        raise ValueError("完整解析仍有预解析函数")
    return row


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("label")
    cli.add_argument("--rounds", type=int, default=8)
    cli.add_argument("--memory", type=int, default=3)
    args = cli.parse_args()
    if not args.label.replace("-", "").isalnum() or args.rounds < 1 or args.memory < 0:
        cli.error("轮次名或次数无效")
    cases = {k: v for k, v in run.sources().items() if k in ("github", "react", "vue")}
    ref = json.loads((run.LAB / "runs/paired-01/inputs.json").read_bytes())
    for name, expected in ref["manifests"].items():
        if run.digest(run.LAB / name / "manifest.json") != expected:
            raise ValueError(f"{name} 样本与原始基准不一致")
    for file in (run.LAB / "github/document.html.txt", run.LAB / "sources.json"):
        if run.digest(file) != ref["sha256"][file.name]:
            raise ValueError(f"{file.name} 与原始基准不一致")
    suffix = ".exe" if os.name == "nt" else ""
    binaries = [WORK / f"bridge-{part}{suffix}" for part in ("time", "memory")]
    inputs = [*binaries[:2 if args.memory else 1], WORK / "Cargo.toml", WORK / "Cargo.lock",
              *sorted((HERE / "adapter").glob("*.rs")), *sorted((WORK / "src").glob("*.rs")),
              HERE / "run.py", HERE / "diagnostics/prepare_bridge.py", Path(__file__).resolve(),
              WORK / "snapshot/boa/core/parser/src/parser/mod.rs",
              WORK / "snapshot/boa/core/parser/src/lib.rs"]
    meta = dict(args=vars(args), started=datetime.now(timezone.utc).isoformat(),
                original=ref, sha256={file.relative_to(HERE.parents[1]).as_posix(): run.digest(file)
                                     for file in inputs})
    folder = run.LAB / "runs" / args.label
    folder.mkdir(parents=True)
    (folder / "inputs.json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    rows = []
    with (folder / "raw.jsonl").open("x", encoding="utf-8") as raw:
        for memory, exe in enumerate(binaries):
            for i in range(args.memory if memory else args.rounds):
                for case in run.order(tuple(cases), i):
                    for modes in (FRONT, EXEC):
                        for mode in run.order(modes, i):
                            row = sample(exe, case, mode, cases[case], bool(memory))
                            row.update(case=case, mode=mode, round=i)
                            print(json.dumps(row), file=raw, flush=True)
                            if not row["ok"]:
                                raise ValueError(f"{case} {mode} 运行失败，见 {raw.name}")
                            rows.append(row)
                print(f"{exe.name} round={i+1} valid={len(rows)}", flush=True)
    # 各自对照改进版 Boa 的默认懒解析。复用按同一轮配对的统计逻辑。
    original = run.FRONT
    try:
        run.FRONT = FRONT
        summary = run.summarize(rows)
    finally:
        run.FRONT = original
    (folder / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
