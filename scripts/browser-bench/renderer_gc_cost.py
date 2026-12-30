"""在 Windows x64 上直接链接两份独立的 Electron 发布库，交替测量 Boa 空闲清理。"""

import argparse
import csv
import io
import json
import os
from pathlib import Path
from statistics import median
import subprocess

from github_home import label

SOURCE = Path(__file__).resolve().with_suffix(".rs")
PHASES = ("first", "quiet1", "quiet2", "quiet3", "used", "dead")
FEEDBACK_PHASES = ("warm", *PHASES[:4], "rewarm", *PHASES[4:])
METRICS = ("full", "cycles", "elapsed_us", "gc_us", "live_bytes")
FEEDBACK_METRICS = ("jit_entries", "live_code_bytes", "feedback_vectors", "call_sites")


def build_args(release, cargo_home):
    # 对应 Cargo 的独立 build 目录，拒绝把同名库的多个配置混在一起。
    root = release.resolve() / "build"
    args = ["--edition", "2024", "--crate-name", "verve_gc_cost", "-Copt-level=3",
            "-Cpanic=abort", "-Clto=thin", "-Ccodegen-units=8"]
    args.extend(f"-Ldependency={p}" for p in sorted(root.glob("*/*/out")) if p.is_dir())
    for lib in ("boa_core", "boa_jit", "boa_builtins"):
        libs = list(root.glob(f"{lib}/*/out/lib{lib}-*.rlib"))
        if len(libs) != 1:
            raise ValueError(f"{root} 需要唯一的 {lib}，请为每版单独指定 Cargo 构建目录")
        args.extend(("--extern", f"{lib}={libs[0]}"))
    native = sorted(cargo_home.glob("registry/src/*/windows_x86_64_msvc-*/lib/windows.0.52.0.lib"))
    if not native:
        raise ValueError("找不到 windows.0.52.0.lib，请先编译 Windows x64 MSVC 发布版")
    args.append(f"-Lnative={native[0].parent}")
    return args


def measure(exe, feedback=False):
    output = subprocess.run([exe, "--feedback"] if feedback else [exe], capture_output=True, timeout=59)
    if output.returncode:
        raise ValueError(f"{exe} 运行失败，{output.stderr.decode('utf8', errors='replace')[-600:]}")
    reader = csv.DictReader(io.StringIO(output.stdout.decode("utf8")))
    metrics = METRICS + FEEDBACK_METRICS if feedback else METRICS
    if reader.fieldnames != ["phase", *metrics]:
        raise ValueError(f"{exe} 探针输出列不匹配")
    rows = list(reader)
    if tuple(row["phase"] for row in rows) != (FEEDBACK_PHASES if feedback else PHASES):
        raise ValueError(f"{exe} 阶段不完整")
    if any(None in row or any(not row[k] or not row[k].isdecimal() for k in metrics) for row in rows):
        raise ValueError(f"{exe} 计数缺失或格式异常")
    data = {row["phase"]: {k: int(v) for k, v in row.items() if k != "phase"} for row in rows}
    live = data["quiet3"]["live_bytes"]
    if any(data[p]["full"] == 0 for p in PHASES):
        raise ValueError(f"{exe} 缺少完整 GC")
    if any(data[p]["live_bytes"] < 8 * 2**20 for p in PHASES[:-1]) or data["dead"]["live_bytes"] >= live // 2:
        raise ValueError(f"{exe} 对象图未驻留或未在断开引用后回收")
    if feedback:
        for name in ("warm", "rewarm"):
            row = data[name]
            if (not row["jit_entries"] or not row["live_code_bytes"]
                    or row["feedback_vectors"] < 2 or not row["call_sites"]):
                raise ValueError(f"{exe} {name} 未形成 JIT 和调用反馈")
        if any(data[p]["feedback_vectors"] or data[p]["call_sites"] for p in PHASES):
            raise ValueError(f"{exe} 回收后仍有探针函数挂接反馈向量")
    return data


def report(runs):
    print("阶段 指标 基线 候选 配对差")
    feedback = "warm" in runs[0]["base"]
    groups = ("first", "quiet", "used", "dead")
    if feedback:
        print("warm 和 rewarm 计入热点脚本执行及编译，其他阶段只测空闲清理。")
        groups = ("warm", "first", "quiet", "rewarm", "used", "dead")
    for group in groups:
        phases = PHASES[1:4] if group == "quiet" else [group]
        for key in (METRICS + FEEDBACK_METRICS if feedback else METRICS):
            old, new = ([median(pair[role][phase][key] for phase in phases) for pair in runs]
                        for role in ("base", "candidate"))
            print(group, key, median(old), median(new), median(b - a for a, b in zip(old, new)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True, help="旧版 release 目录")
    parser.add_argument("--candidate", type=Path, required=True, help="新版 release 目录")
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=6)
    parser.add_argument("--label", type=label, required=True)
    parser.add_argument("--feedback", action="store_true", help="加入持续可达的热点闭包和调用反馈，单列恢复后重新预热")
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows 的 QueryThreadCycleTime")
    folder = Path("target/renderer-process") / args.label
    folder.mkdir(parents=True, exist_ok=False)
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    for role, release in (("base", args.baseline), ("candidate", args.candidate)):
        response = folder / (role + ".args")
        response.write_text("\n".join(build_args(release, cargo_home)) + "\n", encoding="utf8")
        subprocess.run(["rustc", f"@{response}", SOURCE, "-o", folder / (role + ".exe")],
                       check=True)
    runs = []
    for i in range(args.rounds):
        order = ("base", "candidate") if i % 2 == 0 else ("candidate", "base")
        runs.append({role: measure(folder / (role + ".exe"), args.feedback) for role in order})
    (folder / "runs.json").write_text(json.dumps(runs, indent=2), encoding="utf8")
    report(runs)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        raise SystemExit(f"Boa 空闲清理测试失败，{error}") from None
