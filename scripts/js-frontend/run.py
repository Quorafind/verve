"""校验输入，按轮轮换解析器与懒解析、懒编译组合。每个样本只启动一个新进程。"""
import argparse
import ctypes as ct
from datetime import datetime, timezone
from hashlib import sha256
import json
import os
from pathlib import Path
import platform
from statistics import median
import subprocess
import sys


HERE = Path(__file__).resolve().parent
LAB = HERE.parents[1] / "target/js-front-v1"
MIB = 1024 * 1024
FRONT = ("oxc", "lazy", "full")
EXEC = ("lazy-lazy", "full-lazy", "full-eager", "lazy-eager")


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def sources():
    github = LAB / "github"
    frameworks = LAB / "frameworks"
    page = json.loads((github / "manifest.json").read_bytes())
    libs = json.loads((frameworks / "manifest.json").read_bytes())
    if not page["complete"] or page["missing"] or page["failures"]:
        raise ValueError("缺少静态依赖")
    if any(row["kind"] != "module" for row in page["scripts"]):
        raise ValueError("检测到混合脚本类型，请拆开运行")
    for root, manifest in ((github, page), (frameworks, libs)):
        for row in manifest["scripts"]:
            path = root / row["path"]
            if path.parent != root or path.stat().st_size != row["bytes"] or digest(path) != row["sha256"]:
                raise ValueError(f"脚本与清单不匹配 {path}")
    cases = {item["name"]: [frameworks / item["path"]] for item in libs["scripts"]}
    cases["github"] = [github / row["path"] for row in page["scripts"] if row["reachable"]]
    cases["github-entries"] = [github / row["path"] for row in page["scripts"] if row["role"] == "entry"]
    cases["github-preload-only"] = [github / row["path"] for row in page["scripts"] if not row["reachable"]]
    return {k: v for k, v in cases.items() if v}


def process_peak(process):
    if os.name != "nt":
        return None
    # 复用同仓库的结构定义。退出后按原进程句柄读系统记录的生命周期峰值。
    sys.path.insert(0, str(HERE.parent / "browser-bench"))
    try:
        from viewport_resources import MemoryCounters
    finally:
        sys.path.pop(0)
    memory = ct.WinDLL("kernel32", use_last_error=True).K32GetProcessMemoryInfo
    memory.argtypes = [ct.c_void_p, ct.POINTER(MemoryCounters), ct.c_uint32]
    memory.restype = ct.c_int
    counters = MemoryCounters()
    counters.cb = ct.sizeof(counters)
    if not memory(int(process._handle), ct.byref(counters), counters.cb):
        raise ct.WinError(ct.get_last_error())
    return counters.PeakWorkingSetSize or None


def execute(exe, case, mode, files, memory):
    if mode in EXEC:
        files = [files[0].parent]
    with subprocess.Popen([exe, mode, case, *files], stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, encoding="utf-8", errors="replace") as proc:
        try:
            stdout, stderr = proc.communicate(timeout=59)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise
        if proc.returncode:
            raise RuntimeError(f"{mode} {case} exit={proc.returncode} {stderr[:1500]}")
        row = json.loads(stdout)
        if memory != (row["memory"] is not None):
            raise ValueError("内存与计时二进制混用")
        if memory:
            row["memory"]["peak_ws"] = process_peak(proc)
    if mode.startswith("full") and row["lazy_bodies"]:
        raise ValueError("禁用预解析失败")
    if mode.endswith("-eager") and row["lazy_compiles"]:
        raise ValueError("禁用懒编译失败")
    return row


def group(rows):
    result = {}
    for row in rows:
        values = result.setdefault(row["case"], {}).setdefault(row["mode"], [])
        values.append(row)
    return result


def summarize(rows):
    summary = {}
    for case, modes in group(rows).items():
        summary[case] = {}
        for mode, values in modes.items():
            normal = [v for v in values if v["memory"] is None]
            memory = [v["memory"] for v in values if v["memory"] is not None]
            fields = {k for row in normal for k, v in row.items() if type(v) in (float, int)}
            stats = {key: median(row[key] for row in normal) for key in sorted(fields) if key != "round"}
            for key in ("live", "peak", "peak_ws"):
                if memory and all(v[key] is not None for v in memory):
                    stats[key + "_mib"] = median(v[key] for v in memory) / MIB
            reference = "lazy" if mode in FRONT else "lazy-lazy"
            if reference in modes and normal:
                base = {v["round"]: v for v in modes[reference] if v["memory"] is None}
                for key in ("us", "eval_us"):
                    if key in stats:
                        deltas = [v[key] - base[v["round"]][key] for v in normal]
                        stats["paired_" + key] = median(deltas)
                        stats["lower_" + key] = sum(d < 0 for d in deltas)
            stats["time_n"] = len(normal)
            stats["memory_n"] = len(memory)
            summary[case][mode] = stats
    return summary


def order(modes, i):
    # 完整周期内各选项占据每个顺序位置相同次数，再反向运行。
    k = i % len(modes)
    rotated = modes[k:] + modes[:k]
    return rotated if i // len(modes) % 2 == 0 else rotated[::-1]


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("label")
    cli.add_argument("--parse", type=int, default=12)
    cli.add_argument("--execution", type=int, default=8)
    cli.add_argument("--memory", type=int, default=3)
    args = cli.parse_args()
    if not args.label.replace("-", "").isalnum() or min(args.parse, args.execution, args.memory) < 0:
        cli.error("标签应为字母、数字或短横线，轮数须非负")
    cases = sources()
    folder = LAB / "runs" / args.label
    folder.mkdir(parents=True)
    suffix = ".exe" if os.name == "nt" else ""
    programs = [LAB / f"front-{mode}{suffix}" for mode in ("time", "memory")]
    fingerprints = [*programs, LAB / "sources.json", LAB / "github/manifest.json",
                    LAB / "github/document.html.txt", LAB / "frameworks/manifest.json",
                    HERE / "Cargo.lock", HERE / "Cargo.toml", *HERE.glob("*.py"), *HERE.glob("src/*.rs")]
    meta = {
        "started": datetime.now(timezone.utc).isoformat(), "host": platform.platform(),
        "rustc": subprocess.check_output(["rustc", "-V"], text=True).strip(),
        "args": vars(args), "sha256": {p.name: digest(p) for p in fingerprints if p.name != "manifest.json"},
        "manifests": {key: digest(LAB / key / "manifest.json") for key in ("github", "frameworks")},
        "cases": {case: {"count":len(files), "bytes":sum(f.stat().st_size for f in files)}
                  for case, files in cases.items()},
    }
    (folder / "inputs.json").write_text(json.dumps(meta, indent=2), encoding="utf-8")
    rows = []
    with (folder / "raw.jsonl").open("x", encoding="utf-8") as raw:
        for memory, exe in enumerate(programs):
            for modes, rounds in ((FRONT, args.parse), (EXEC, args.execution)):
                if not rounds:
                    continue
                for i in range(args.memory if memory else rounds):
                    for case in order(tuple(cases), i):
                        if modes is EXEC and case.startswith("github-"):
                            continue
                        for mode in order(modes, i):
                            row = execute(exe, case, mode, cases[case], bool(memory))
                            row.update(case=case, mode=mode, round=i)
                            print(json.dumps(row), file=raw, flush=True)
                            if not row["ok"]:
                                raise RuntimeError(f"{case} {mode} 样本未通过校验，见 {raw.name}")
                            rows.append(row)
                    print(f"{exe.name} {modes[0]} round={i+1} valid={len(rows)}", flush=True)
    (folder / "summary.json").write_text(json.dumps(summarize(rows), indent=2), encoding="utf-8")


if __name__ == "__main__":
    main()
