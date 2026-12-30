"""把 Verve 的折叠调用栈或两份累积快照的增量转换为 Speedscope 样本。"""

import argparse
from collections import Counter
import json
from pathlib import Path


def read_stacks(path):
    counts = Counter()
    with Path(path).open(encoding="utf-8-sig") as source:
        for n, line in enumerate(source, 1):
            if not line.strip():
                continue
            parts = line.rsplit(maxsplit=1)
            stack = tuple(frame.strip() for frame in parts[0].split(";"))
            if (len(parts) != 2 or not all(stack) or not parts[1].isascii()
                    or not parts[1].isdecimal() or int(parts[1]) <= 0):
                raise ValueError(f"{path} 第 {n} 行损坏，应为「外层;内层 正整数」")
            counts[stack] += int(parts[1])
    return counts


def load(spec, interval=False):
    name, _, paths = spec.partition("=")
    if not name.strip() or not paths:
        raise ValueError("请用 名称=文件 或 名称=起始文件,结束文件")
    if not interval:
        return name, read_stacks(paths)
    old, sep, new = paths.partition(",")
    if not sep or not new:
        raise ValueError(f"{name} 缺少区间边界，应为 名称=起始文件,结束文件")
    before = read_stacks(old) if old else Counter()
    after = read_stacks(new)
    # Counter 减法会丢弃负数，必须先验证每条栈，包括结束时消失的栈。
    for stack, count in before.items():
        if after[stack] < count:
            raise ValueError(f"{name} 累积栈非单调，{';'.join(stack)} 从 {count} 降至 {after[stack]}")
    return name, after - before


def convert(inputs):
    frames, profiles = {}, []
    for name, counts in inputs:
        if not counts:
            print(f"{name} 无新增样本，已跳过")
            continue
        samples, weights = [], []
        own, inclusive = Counter(), Counter()
        for stack, count in counts.items():
            samples.append([frames.setdefault(f, len(frames)) for f in stack])
            weights.append(count)
            own[stack[-1]] += count
            # 递归栈中，同一帧每个样本只计入一次。
            for f in dict.fromkeys(stack):
                inclusive[f] += count
        total = sum(weights)
        profiles.append(dict(type="sampled", name=name, unit="none", startValue=0,
                             endValue=total, samples=samples, weights=weights))
        print(f"{name} 共 {total} 个样本（非耗时）")
        for title, ranking in (("自身 self", own), ("包含子调用 inclusive", inclusive)):
            print(title)
            for frame, n in ranking.most_common(5):
                print(f"  {n:>8}  {n / total:6.1%}  {frame}")
    if not profiles:
        raise ValueError("全部样本为空，请检查折叠栈或区间起止快照")
    return {
        "$schema": "https://www.speedscope.app/file-format-schema.json",
        "shared": {"frames": [{"name": f} for f in frames]},
        "profiles": profiles,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, required=True, help="新建的 .speedscope.json 文件")
    parser.add_argument("--profile", action="append", default=[], metavar="名称=文件.folded",
                        help="完整栈，可重复指定")
    parser.add_argument("--interval", action="append", default=[], metavar="名称=起始.folded,结束.folded",
                        help="同一运行的累积快照差，可重复指定。起始留空表示从零开始")
    args = parser.parse_args(argv)
    if not args.profile and not args.interval:
        parser.error("至少指定一次 --profile 或 --interval")
    try:
        inputs = [load(s) for s in args.profile] + [load(s, True) for s in args.interval]
        result = convert(inputs)
        with args.out.open("x", encoding="utf-8") as out:
            json.dump(result, out, ensure_ascii=False, separators=(",", ":"))
    except FileExistsError:
        parser.error(f"拒绝覆盖已有文件 {args.out}")
    except (OSError, ValueError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
