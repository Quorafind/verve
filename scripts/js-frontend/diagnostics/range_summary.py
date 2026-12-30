"""合并区间实验。vs[候选][基线] 的差值均为同批同轮的候选减基线。"""
import argparse
from itertools import permutations
import json
from pathlib import Path

from compare_ranges import CASES, MODES, REPARSED, run, schedule, validate
from preparse_summary import measures, paired


def read(label):
    if not label.replace("-", "").isalnum():
        raise ValueError("无效标签")
    folder = run.LAB / "runs" / label
    meta = json.loads((folder / "inputs.json").read_bytes())
    args = argparse.Namespace(**meta["args"])
    if args.label != label or not set(args.modes) <= set(MODES) or not set(args.cases) <= set(CASES):
        raise ValueError(f"{label} 批次、模式或样本不符")
    hashes = meta["sha256"]
    memory = hashes.pop("target/js-front-v1/ranges/ranges-memory.exe", None)
    if "target/js-front-v1/ranges/ranges-time.exe" not in hashes or bool(memory) != bool(args.memory):
        raise ValueError(f"{label} 区间实验程序指纹不符")
    rows = [json.loads(line) for line in (folder / "raw.jsonl").read_bytes().splitlines()]
    # args.modes 已记录倒序后的实际起始顺序，不能再次倒序。
    for expected, row in zip(schedule(args), rows, strict=True):
        actual = row["memory"] is not None, row["round"], row["case"], row["mode"]
        if actual != expected:
            raise ValueError(f"{label} 采样顺序不符，预计 {expected}，实际 {actual}")
        validate(row, meta["original"]["cases"][row["case"]]["count"])
    if run.summarize(rows) != json.loads((folder / "summary.json").read_bytes()):
        raise ValueError(f"{label} 原始记录与汇总不符")
    return hashes, memory, rows


def medians(case, mode, samples):
    # 先逐次求差，不能用重解析总数中位数减区间补编译中位数。
    enriched = []
    for row in samples:
        sample = dict(row, preparse_compiles=row["reparse_count"] - row["range_compiles"])
        if row["mode"] in REPARSED:
            sample["preparse_deferred"] = row["deferred"] - row["range_deferred"]
        if row["memory"] is None:
            sample.update(measures(row))
        enriched.append(sample)
    stats = run.summarize(enriched)[case][mode]
    return {k: v for k, v in stats.items() if not k.startswith(("paired_", "lower_"))}


def summarize(labels):
    if len({s.casefold() for s in labels}) != len(labels):
        raise ValueError("同一批次不能重复计入")
    reference = memory_hash = None
    groups = {}
    rows = []
    for label in labels:
        hashes, memory, batch = read(label)
        if memory and memory_hash and memory != memory_hash:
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

    result = {}
    for case, modes in run.group(rows).items():
        stats = {mode: medians(case, mode, samples) for mode, samples in modes.items()}
        result[case] = dict(medians=stats, vs={})
    for (_, _, case, _), group in groups.items():
        # 允许部分批次只复核一对子集，按该对实际共同出现的轮次报告样本数。
        for candidate, baseline in permutations(group, 2):
            metrics = result[case]["vs"].setdefault(candidate, {}).setdefault(baseline, {})
            for name, value in group[candidate].items():
                metrics.setdefault(name, []).append((group[baseline][name], value))
    for item in result.values():
        for baselines in item["vs"].values():
            for metrics in baselines.values():
                for name, values in metrics.items():
                    stats = paired(values)
                    stats["candidate"] = stats.pop("preparse")
                    metrics[name] = stats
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
