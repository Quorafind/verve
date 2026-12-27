"""在 Windows 上用同一份本地 HTML 交替测量新旧 viewport_bench 的整进程资源。"""

import argparse
import ctypes as ct
import hashlib
import json
import math
import os
from pathlib import Path
from statistics import median
import subprocess
import sys
import time

from github_metrics import RESIZE, SWEEP_STEPS, _SWEEP_TIME, parse_bench


METRICS = {
    "cpu_ms": "CPU 合计 (ms)", "user_ms": "用户态 (ms)", "kernel_ms": "内核态 (ms)",
    "peak_ws_mib": "峰值工作集 (MiB)", "sampled_private_mib": "私有字节采样最大值 (MiB)",
    "wall_ms": "进程历时 (ms)",
}
POLL_MS = 10


class MemoryCounters(ct.Structure):
    """Windows PROCESS_MEMORY_COUNTERS_EX，SIZE_T 随 Python 位宽变化。"""
    _fields_ = [("cb", ct.c_uint32), ("PageFaultCount", ct.c_uint32)] + [
        (name, ct.c_size_t) for name in (
            "PeakWorkingSetSize", "WorkingSetSize", "QuotaPeakPagedPoolUsage",
            "QuotaPagedPoolUsage", "QuotaPeakNonPagedPoolUsage", "QuotaNonPagedPoolUsage",
            "PagefileUsage", "PeakPagefileUsage", "PrivateUsage",
        )
    ]


def monitor(process: subprocess.Popen, deadline: float) -> dict:
    # 保持同一进程句柄直至退出后读完累计时间，避免 PID 复用。
    handle = ct.c_void_p(int(process._handle))
    kernel = ct.WinDLL("kernel32", use_last_error=True)
    memory = kernel.K32GetProcessMemoryInfo
    memory.argtypes = [ct.c_void_p, ct.POINTER(MemoryCounters), ct.c_uint32]
    memory.restype = ct.c_int
    times = kernel.GetProcessTimes
    times.argtypes = [ct.c_void_p] + [ct.POINTER(ct.c_uint64)] * 4
    times.restype = ct.c_int
    counters = MemoryCounters()
    counters.cb = ct.sizeof(counters)
    peak_ws = private = samples = 0
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("测量超时")
        try:
            process.wait(timeout=min(POLL_MS / 1000, remaining))
        except subprocess.TimeoutExpired:
            pass
        completed = process.returncode is not None
        if not memory(handle, ct.byref(counters), counters.cb):
            raise ct.WinError(ct.get_last_error())
        peak_ws = max(peak_ws, counters.PeakWorkingSetSize)
        if counters.PrivateUsage:
            private = max(private, counters.PrivateUsage)
            samples += 1
        if completed:
            break
    if process.returncode:
        raise ValueError(f"基准程序退出码 {process.returncode}")
    if not peak_ws or not private:
        raise ValueError("没有有效的工作集或私有字节测量")
    created, exited, system, user = (ct.c_uint64() for _ in range(4))
    if not times(handle, ct.byref(created), ct.byref(exited), ct.byref(system), ct.byref(user)):
        raise ct.WinError(ct.get_last_error())
    if exited.value <= created.value or user.value + system.value == 0:
        raise ValueError("没有有效的进程时间")
    return {
        "wall_ms": (exited.value - created.value) / 10_000,
        "cpu_ms": (user.value + system.value) / 10_000,
        "user_ms": user.value / 10_000, "kernel_ms": system.value / 10_000,
        "peak_ws_mib": peak_ws / (1 << 20), "sampled_private_mib": private / (1 << 20),
        "private_samples": samples, "final_peak_read": counters.PeakWorkingSetSize == peak_ws,
    }


def validate_output(mode: str, text: str) -> None:
    """只验证计时路径完整性，不把进程测量当作 --verify 正确性检查。"""
    if mode == "default":
        parse_bench(text, RESIZE)
        return
    if mode != "sweep":
        raise ValueError("未知测量场景")
    lines = [line.strip() for line in text.splitlines() if line.strip()]
    for (leg, start, end), line in zip(SWEEP_STEPS, lines, strict=True):
        prefix = f"{leg} {start}->{end} CSS px "
        match = line.startswith(prefix) and _SWEEP_TIME.fullmatch(line[len(prefix):].lstrip())
        if not match or not all(math.isfinite(float(t)) for t in match.groups()[:5]):
            raise ValueError(f"无效测量步骤 {prefix}")


def measure(exe: Path, fixture: Path, folder: Path, mode: str, name: str, timeout: int) -> dict:
    command = [str(exe), str(fixture)]
    if mode == "sweep":
        command.append("--sweep")
    output = folder / f"{name}.out"
    with output.open("xb") as out, (folder / f"{name}.err").open("xb") as err:
        deadline = time.monotonic() + timeout
        with subprocess.Popen(
            command, cwd=folder, stdin=subprocess.DEVNULL, stdout=out, stderr=err,
            creationflags=subprocess.CREATE_NO_WINDOW,
        ) as process:
            try:
                resources = monitor(process, deadline)
            finally:
                if process.poll() is None:
                    process.kill()
    validate_output(mode, output.read_text(encoding="utf-8"))
    return resources


def order(round_id: int) -> tuple[str, str]:
    return ("old", "new") if round_id % 2 else ("new", "old")


def summarize(pairs: list[dict]) -> dict:
    """先在每组内作差，再取中位数，保留单组退化。"""
    if not pairs or any(set(pair) != {"old", "new"} for pair in pairs):
        raise ValueError("缺少完整的对照组")
    summary = {}
    for key in METRICS:
        old = [pair["old"][key] for pair in pairs]
        new = [pair["new"][key] for pair in pairs]
        if not all(math.isfinite(v) and v >= 0 for v in old + new):
            raise ValueError(f"无效指标 {key}")
        summary[key] = {
            "old": median(old), "new": median(new),
            "paired_delta": median(b - a for a, b in zip(old, new)),
        }
    return summary


def markdown(data: dict) -> str:
    lines = [
        "# 视口缩放进程资源对照", "",
        f"每场景 {data['rounds']} 组，新旧程序逐组交换先后。每次新建进程，从启动到退出，"
        "含读取样本、首次建页、预热与退出清理。两列均为中位数，差值取各组新版减旧版的中位数。",
        "", "CPU 为所有线程的用户态与内核态时间之和。工作集取系统累计峰值，包含共享页。"
        f"私有字节取 PrivateUsage 的采样最大值，每次请求等待 {POLL_MS} ms，"
        "系统调度可能延长间隔并漏掉瞬时峰值。私有字节"
        "不等于常驻物理内存。两项内存指标不可相加。",
        "", f"样本 SHA-256 `{data['sha256']['fixture']}`。各次原始值见 summary.json。",
    ]
    if data["status"] != "complete":
        return "\n".join(lines + ["", "**测量未完成，未生成差值。**", ""])
    for mode, pairs in data["runs"].items():
        title = ("四种常规缩放，各采样 32 步" if mode == "default" else
                 "多断点往返 28 步，含独立文档重放统计级联元素数")
        lines += ["", f"## {title}", ""]
        if any(not row["final_peak_read"] for pair in pairs for row in pair.values()):
            lines += ["退出时系统峰值不可用的进程使用最后读到的累计峰值，结果可能偏低。", ""]
        lines += ["| 指标 | 旧版 | 新版 | 组内差值 |", "| --- | ---: | ---: | ---: |"]
        for key, label in METRICS.items():
            item = data["summary"][mode][key]
            lines.append(f"| {label} | {item['old']:.2f} | {item['new']:.2f} | "
                         f"{item['paired_delta']:+.2f} |")
    return "\n".join(lines) + "\n"


def digest(path: Path) -> str:
    hasher = hashlib.sha256()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1 << 20), b""):
            hasher.update(block)
    return hasher.hexdigest()


def run(args: argparse.Namespace) -> None:
    paths = {name: getattr(args, name).resolve(strict=True) for name in ("old", "new", "fixture")}
    folder = args.output.resolve()
    folder.mkdir(parents=True, exist_ok=False)
    modes = ("default",) if args.default_only else ("default", "sweep")
    data = {
        "status": "incomplete", "rounds": args.rounds, "requested_interval_ms": POLL_MS,
        "sha256": {name: digest(path) for name, path in paths.items()}, "runs": {},
    }
    try:
        for mode in modes:
            pairs = data["runs"][mode] = []
            for i in range(1, args.rounds + 1):
                pair = {}
                pairs.append(pair)
                for version in order(i):
                    name = f"{mode}-{i:02}-{version}"
                    print(name, flush=True)
                    pair[version] = measure(paths[version], paths["fixture"], folder,
                                            mode, name, args.timeout)
        if any(digest(path) != data["sha256"][key] for key, path in paths.items()):
            raise ValueError("测量期间二进制文件或样本发生变化")
        data["summary"] = {mode: summarize(pairs) for mode, pairs in data["runs"].items()}
        data["status"] = "complete"
    finally:
        with (folder / "summary.json").open("x", encoding="utf-8") as file:
            json.dump(data, file, ensure_ascii=False, indent=2, allow_nan=False)
        with (folder / "report.md").open("x", encoding="utf-8") as file:
            file.write(markdown(data))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path, help="旧版 viewport_bench.exe")
    parser.add_argument("new", type=Path, help="新版 viewport_bench.exe")
    parser.add_argument("--fixture", required=True, type=Path, help="本地内联 HTML 片段")
    parser.add_argument("--output", required=True, type=Path, help="尚不存在的输出目录")
    parser.add_argument("--rounds", type=int, default=4, help="每个场景的对照组数，默认 4")
    parser.add_argument("--timeout", type=int, default=59, help="单进程超时秒数，最大 59")
    parser.add_argument("--default-only", action="store_true", help="只测常规缩放")
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("进程计数器需要 Windows")
    if args.rounds < 1 or not 1 <= args.timeout <= 59:
        parser.error("组数必须为正数，超时范围为 1 至 59 秒")
    run(args)
    print(args.output / "report.md")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as exc:
        sys.exit(f"资源测量未完成，{exc}")
