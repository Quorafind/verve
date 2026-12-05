"""Compares a WPT run against baselines: subtests per group, and the files that got worse.

usage: compare.py NEW BASE [BASE...] [--depth N]
"""
import json
import sys
from collections import defaultdict


def load(directory):
    out = {}
    with open(f"{directory}/results.jsonl", encoding="utf-8") as f:
        for line in f:
            row = json.loads(line)
            report = row.get("report") or {}
            tests = report.get("tests") or []
            passed = sum(1 for t in tests if t.get("status") == 0)
            names = {t["name"]: t.get("status") for t in tests}
            out[row["url"]] = (passed, len(tests), names)
    return out


def group(url, depth):
    parts = url.strip("/").split("/")
    return "/".join(parts[:depth])


def main():
    args = sys.argv[1:]
    depth = 2
    if "--depth" in args:
        at = args.index("--depth")
        depth = int(args[at + 1])
        del args[at : at + 2]
    new = load(args[0])
    base = {}
    for directory in args[1:]:
        base.update(load(directory))
    groups = defaultdict(lambda: [0, 0, 0, 0])
    worse = []
    for url, (passed, total, names) in new.items():
        if url not in base:
            continue
        old_passed, old_total, old_names = base[url]
        g = groups[group(url, depth)]
        g[0] += passed
        g[1] += total
        g[2] += old_passed
        g[3] += old_total
        lost = [n for n, s in old_names.items() if s == 0 and names.get(n) != 0]
        if lost:
            worse.append((len(lost), url, passed, total, old_passed, old_total, lost[:4]))
    print(f"{'group':40} {'new':>15} {'base':>15} {'delta':>7}")
    for name, (p, t, op, ot) in sorted(groups.items()):
        print(f"{name:40} {p:>7}/{t:<7} {op:>7}/{ot:<7} {p - op:>+7}")
    all_new = sum(g[0] for g in groups.values())
    all_old = sum(g[2] for g in groups.values())
    print(f"{'TOTAL':40} {all_new:>15} {all_old:>15} {all_new - all_old:>+7}")
    print()
    print("files that lost subtests:")
    for lost, url, p, t, op, ot, names in sorted(worse, reverse=True):
        print(f"  -{lost:<4} {url}  {op}/{ot} -> {p}/{t}")
        for n in names:
            print(f"        {n[:140]}")


main()
