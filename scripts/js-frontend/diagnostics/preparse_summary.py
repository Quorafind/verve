"""合并 Oxc 预解析样本。仅同批、同轮、同输入和同类程序的样本参与配对。"""
import argparse
import json
from pathlib import Path
from statistics import median, quantiles

from compare_preparse import CANDIDATE, MODES, run, schedule, validate
from direct_summary import totals


def read(label):
    if not label.replace("-", "").isalnum():
        raise ValueError("无效标签")
    folder = run.LAB / "runs" / label
    meta = json.loads((folder / "inputs.json").read_bytes())
    args = argparse.Namespace(**meta["args"])
    if args.label != label or CANDIDATE not in args.modes or not set(args.modes) <= set(MODES):
        raise ValueError(f"{label} 不是指定的预解析批次")
    rows = [json.loads(line) for line in (folder / "raw.jsonl").read_bytes().splitlines()]
    for expected, row in zip(schedule(args), rows, strict=True):
        actual = row["memory"] is not None, row["round"], row["case"], row["mode"]
        if actual != expected:
            raise ValueError(f"{label} 采样顺序不符，预计 {expected}，实际 {actual}")
        validate(row, meta["original"]["cases"][row["case"]]["count"])
    if run.summarize(rows) != json.loads((folder / "summary.json").read_bytes()):
        raise ValueError(f"{label} 原始记录与汇总不符")
    return meta["sha256"], rows


def measures(row):
    if row["memory"] is None:
        # 框架取解析加编译，GitHub 取模块加载加链接。求值已经包含重解析。
        return {k + "_ms": v / 1000 for k, v in totals(row).items()}
    return {k + "_mib": row["memory"][k] / run.MIB for k in ("peak_ws", "peak", "live")}


def paired(values):
    deltas = [b - a for a, b in values]
    # 净存活增量可能为零或负数，此时仍报告绝对差，不删掉样本算比例。
    pct = [100 * (b / a - 1) for a, b in values] if all(a > 0 for a, _ in values) else []
    return dict(
        pairs=len(values), lower=sum(d < 0 for d in deltas),
        baseline=median(a for a, _ in values), preparse=median(b for _, b in values),
        paired_delta=median(deltas), paired_pct=median(pct) if pct else None,
        quartiles_pct=quantiles(pct, n=4, method="inclusive") if len(pct) > 1 else [],
    )


def summarize(labels):
    if len({s.casefold() for s in labels}) != len(labels):
        raise ValueError("同一批次不能重复计入")
    reference = memory_hash = None
    groups = {}
    rows = []
    for label in labels:
        hashes, batch = read(label)
        # 允许额外的纯计时批次，含内存数据的各批须使用同一内存程序。
        memory = {k: hashes.pop(k) for k in list(hashes) if k.endswith("/preparse-memory.exe")}
        if bool(memory) != any(r["memory"] is not None for r in batch):
            raise ValueError(f"{label} 内存程序指纹与样本不符")
        if memory and memory_hash is not None and memory_hash != memory:
            raise ValueError("批次间内存程序不同")
        memory_hash = memory or memory_hash
        if reference is not None and hashes != reference:
            raise ValueError("批次间输入、源码或计时程序不同")
        reference = hashes
        for row in batch:
            key = label, row["round"], row["case"], row["memory"] is not None
            group = groups.setdefault(key, {})
            if row["mode"] in group:
                raise ValueError(f"{key} 存在重复样本")
            group[row["mode"]] = measures(row)
            rows.append(row)

    # 分模式汇总所有数值计数，避免 run.summarize 用重复的轮号跨批配对。
    result = {}
    for case, modes in run.group(rows).items():
        medians = {}
        for mode, samples in modes.items():
            stats = run.summarize(samples)[case][mode]
            medians[mode] = {k: v for k, v in stats.items() if not k.startswith(("paired_", "lower_"))}
        result[case] = dict(medians=medians, vs={})
    for (_, _, case, _), group in groups.items():
        candidate = group[CANDIDATE]
        for mode, base in group.items():
            if mode == CANDIDATE:
                continue
            metrics = result[case]["vs"].setdefault(mode, {})
            for name, value in candidate.items():
                metrics.setdefault(name, []).append((base[name], value))
    for item in result.values():
        for metrics in item["vs"].values():
            for name, values in metrics.items():
                metrics[name] = paired(values)
    return result


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("labels", nargs="+")
    cli.add_argument("--out", type=Path, help="以独占方式写入指定的新文件，默认输出到终端")
    args = cli.parse_args()
    report = json.dumps(summarize(args.labels), indent=2, allow_nan=False)
    if args.out:
        with args.out.open("x", encoding="utf-8") as out:
            print(report, file=out)
    else:
        print(report)
