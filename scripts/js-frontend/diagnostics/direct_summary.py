"""逐轮配对直编和原版的懒编译样本，禁止跨轮配对或混用不同计时版程序。"""
import argparse
import json
from statistics import median, quantiles

from compare_direct import run, validate


def totals(row):
    prep = (row["module_load_us"] + row["link_us"] if row["case"] == "github"
            else row["parse_us"] + row["compile_us"])
    return {"prepare": prep, "evaluate": row["eval_us"], "total": row["us"]}


def read(label):
    if not label.replace("-", "").isalnum():
        raise ValueError("无效标签")
    root = run.LAB / "runs" / label
    meta = json.loads((root / "inputs.json").read_bytes())
    hashes = {k: v for k, v in meta["sha256"].items() if not k.endswith("direct-memory.exe")}
    rows = [json.loads(line) for line in (root / "raw.jsonl").read_bytes().splitlines()]
    if run.summarize(rows) != json.loads((root / "summary.json").read_bytes()):
        raise ValueError(f"{label} 原始记录和汇总不一致")
    pairs = {}
    for row in rows:
        case = row["case"]
        validate(row, meta["original"]["cases"][case]["count"])
        if row["memory"] is not None or row["mode"] not in ("direct-lazy", "lazy-lazy"):
            continue
        pair = pairs.setdefault((case, row["round"]), {})
        if row["mode"] in pair:
            raise ValueError("重复样本")
        pair[row["mode"]] = totals(row)
    return hashes, pairs


def summarize(labels):
    if len(set(labels)) != len(labels):
        raise ValueError("同一批次不能重复计入")
    reference = None
    samples = {}
    for label in labels:
        hashes, pairs = read(label)
        if reference is not None and reference != hashes:
            raise ValueError("输入、脚本或计时版不同")
        reference = hashes
        for (case, _), pair in pairs.items():
            original, direct = pair["lazy-lazy"], pair["direct-lazy"]
            for stage in original:
                values = samples.setdefault(case, {}).setdefault(stage, [])
                values.append((original[stage], direct[stage]))
    result = {}
    for case, stages in samples.items():
        result[case] = {}
        for stage, pairs in stages.items():
            diffs = [(b - a) / 1000 for a, b in pairs]
            percent = [100 * (b / a - 1) for a, b in pairs]
            result[case][stage] = dict(
                pairs=len(pairs), faster=sum(d < 0 for d in diffs),
                original_ms=median(a for a, _ in pairs) / 1000,
                direct_ms=median(b for _, b in pairs) / 1000,
                paired_ms=median(diffs), paired_pct=median(percent),
                quartiles_pct=quantiles(percent, n=4, method="inclusive") if len(pairs) > 1 else [],
            )
    return result


if __name__ == "__main__":
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("labels", nargs="+")
    print(json.dumps(summarize(cli.parse_args().labels), indent=2))
