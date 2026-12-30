"""合并直接借用源码的片段解析实验。vs[候选][基线] 为同批同轮的候选减基线。"""
import argparse
from collections import defaultdict
from itertools import permutations
import json
from pathlib import Path

from compare_fast import CASES, FAST, FRAGMENT_TIMES, MODES, run, schedule, validate
from range_summary import measures, medians, paired


def read(label):
    if not label.replace("-", "").isalnum():
        raise ValueError("无效标签")
    folder = run.LAB / "runs" / label
    meta = json.loads((folder / "inputs.json").read_bytes())
    args = argparse.Namespace(**meta["args"])
    if args.label != label or not set(args.modes) <= set(MODES) or not set(args.cases) <= set(CASES):
        raise ValueError(f"{label} 批次、模式或样本不符")
    hashes = meta["sha256"]
    memory = hashes.pop("target/js-front-v1/fast/fast-memory.exe", None)
    if not hashes.get("target/js-front-v1/fast/fast-time.exe") or bool(memory) != bool(args.memory):
        raise ValueError(f"{label} 片段解析实验程序指纹不符")
    rows = [json.loads(line) for line in (folder / "raw.jsonl").read_bytes().splitlines()]
    for expected, row in zip(schedule(args), rows, strict=True):
        actual = row["memory"] is not None, row["round"], row["case"], row["mode"]
        if actual != expected:
            raise ValueError(f"{label} 采样顺序不符，预计 {expected}，实际 {actual}")
        validate(row, meta["original"]["cases"][row["case"]]["count"])
    if run.summarize(rows) != json.loads((folder / "summary.json").read_bytes()):
        raise ValueError(f"{label} 原始记录与汇总不符")
    return hashes, memory, rows


def summarize(labels):
    if len({s.casefold() for s in labels}) != len(labels):
        raise ValueError("同一批次不能重复计入")
    reference = memory_hash = None
    comparisons = defaultdict(list)
    rows = []
    for label in labels:
        hashes, memory, batch = read(label)
        if memory and memory_hash and memory != memory_hash:
            raise ValueError("批次间内存程序不同")
        memory_hash = memory or memory_hash
        if reference is not None and hashes != reference:
            raise ValueError("批次间输入、源码或计时程序不同")
        reference = hashes
        # 每批独立分组。轮号从零开始的另一批或内存版不得混入同一对。
        groups = defaultdict(dict)
        for row in batch:
            key = row["round"], row["case"], row["memory"] is not None
            mode = row["mode"]
            if mode in groups[key]:
                raise ValueError(f"{label} {key} 存在重复样本")
            groups[key][mode] = measures(row)
            # 分项耗时已包含在求值或准备时间中，绝不另加到总时间。
            if row["memory"] is None and row["reparse_count"]:
                for field in ("reparse_us", *FRAGMENT_TIMES):
                    groups[key][mode][field.removesuffix("_us") + "_ms"] = row[field] / 1000
            if mode in ("direct-index-full", FAST):
                row["preparse_deferred"] = row["deferred"] - row["range_deferred"]
            rows.append(row)
        for (_, case, _), group in groups.items():
            for candidate, baseline in permutations(group, 2):
                for name, value in group[candidate].items():
                    if name in group[baseline]:
                        pair = group[baseline][name], value
                        comparisons[case, candidate, baseline, name].append(pair)

    result = {}
    for case, modes in run.group(rows).items():
        stats = {mode: medians(case, mode, samples) for mode, samples in modes.items()}
        result[case] = dict(medians=stats, vs={})
    for (case, candidate, baseline, name), values in comparisons.items():
        stats = paired(values)
        stats["candidate"] = stats.pop("preparse")
        metrics = result[case]["vs"].setdefault(candidate, {}).setdefault(baseline, {})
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
