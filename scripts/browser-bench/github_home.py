"""在同一台机器上复测 GitHub 公开首页与本地固定的 DOM、CSS 样本。"""

from __future__ import annotations

import argparse
import ctypes as ct
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
from contextlib import ExitStack
from ctypes import wintypes as wt
from datetime import datetime, timezone
from http.client import HTTPException
from pathlib import Path
from time import perf_counter, sleep

from github_fixture import capture, inventory
from github_metrics import (
    RESIZE, SETTLE_MS, complete_window, parse_bench, parse_live, parse_positions, parse_sweep,
)
from github_report import baseline_for, make_report

ROOT = Path(__file__).resolve().parents[2]
HOME = "https://github.com/"
TARGET = ROOT / "target"
DATA = TARGET / "browser-bench" / "github-home"
SEQUENCES = {
    "resize": (RESIZE, 7),
    "mutate": (("class", "paint", "geometry"), 6),
}
WINDOW_FLAGS = getattr(subprocess, "CREATE_NO_WINDOW", 0)
SUFFIX = ".exe" if os.name == "nt" else ""
CARGO = [
    "cargo", "build", "--locked", "--release", "--features", "verve-browser/jit",
    "-p", "verve-browser", "-p", "verve-layout", "--bin", "verve-browser",
    "--bin", "verve-console", "--example", "viewport_bench",
    "--config", "profile.release.package.verve-dom.opt-level=3",
    "--config", "profile.release.package.verve-layout.opt-level=3",
    "--config", "profile.release.package.verve-webview.opt-level=3",
]


def label(value: str) -> str:
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}", value):
        raise argparse.ArgumentTypeError("名称需以字母或数字开头，仅使用字母、数字、-、_，至多 64 字符")
    return value


def options() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--label", type=label, help="结果名称，默认使用本轮 UTC 时间")
    parser.add_argument("--baseline", type=label, help="指定基线名称，默认读取最近一次同模式的成功测量")
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3,
                        help="联网进程数，每个进程访问两次，默认 3")
    parser.add_argument("--offline", action="store_true", help="只测已有本地样本，构建也不联网")
    parser.add_argument("--reduce-motion", action="store_true", help="额外场景，使用减少动效偏好")
    parser.add_argument("--data-dir", type=Path, default=DATA, help="本地样本和测量目录")
    parser.add_argument("--fixture", type=Path, help="改用已有的可信内联 HTML 片段")
    parser.add_argument("--target-dir", type=Path, default=TARGET, help="Cargo 产物目录")
    parser.add_argument("--no-build", action="store_true", help="复用已有的 release 二进制文件")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--renderer-process", dest="renderer_process", action="store_true",
                      help="使用默认的独立渲染进程，--no-build 时声明已有程序为该模式")
    mode.add_argument("--single-process", dest="renderer_process", action="store_false",
                      help="显式对照旧单进程版，--no-build 时声明已有程序为单进程")
    parser.set_defaults(renderer_process=True)
    parser.add_argument("--process-stats", action="store_true",
                        help="Windows 10+ 统计每轮两次访问合计的进程树 CPU 和峰值提交量")
    parser.add_argument("--process-samples", action="store_true",
                        help="包含 --process-stats，额外每 40 ms 采样以估计首访与复访分段资源")
    parser.add_argument("--extended", action="store_true",
                        help="额外校验和测量多断点往返以及 X / Y 局部移动")
    args = parser.parse_args()
    args.process_stats |= args.process_samples
    if args.offline and args.reduce_motion:
        parser.error("减少动效仅适用于联网测量")
    if args.process_stats and args.offline:
        parser.error("--process-stats 仅适用于联网 --check 测量")
    if args.process_stats and (sys.platform != "win32" or sys.getwindowsversion().major < 10):
        parser.error("--process-stats 需要 Windows 10 或更高版本")
    args.label = args.label or datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S-%fZ")
    args.data_dir = args.data_dir.resolve()
    args.target_dir = args.target_dir.resolve()
    return args


def digest(path: Path) -> str:
    state = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(1 << 20), b""):
            state.update(chunk)
    return state.hexdigest()


class StartupInfoEx(ct.Structure):
    """STARTUPINFOEXW，只使用标准流和进程属性列表。"""
    _fields_ = [
        ("cb", wt.DWORD), ("strings", wt.LPWSTR * 3), ("window", wt.DWORD * 7),
        ("flags", wt.DWORD), ("show", wt.WORD), ("reserved", wt.WORD),
        ("data", ct.c_void_p), ("streams", wt.HANDLE * 3), ("attributes", ct.c_void_p),
    ]


class ProcessInfo(ct.Structure):
    _fields_ = [("process", wt.HANDLE), ("thread", wt.HANDLE),
                ("pid", wt.DWORD), ("tid", wt.DWORD)]


class JobAccounting(ct.Structure):
    _fields_ = [
        ("user", ct.c_int64), ("kernel", ct.c_int64), ("period", ct.c_int64 * 2),
        ("faults", wt.DWORD), ("total", wt.DWORD), ("active", wt.DWORD), ("killed", wt.DWORD),
    ]


class JobLimits(ct.Structure):
    """JOBOBJECT_EXTENDED_LIMIT_INFORMATION，只读内核维护的两个峰值。"""
    _fields_ = [
        ("times", ct.c_int64 * 2), ("flags", wt.DWORD), ("working_set", ct.c_size_t * 2),
        ("process_limit", wt.DWORD), ("affinity", ct.c_size_t), ("priority", wt.DWORD * 2),
        ("io", ct.c_uint64 * 6), ("memory_limits", ct.c_size_t * 2),
        ("peak_process", ct.c_size_t), ("peak_job", ct.c_size_t),
    ]


def checked(value):
    if not value:
        raise ct.WinError(ct.get_last_error())
    return value


def estimated_children(count: int, delta: float) -> float | None:
    if count == 1:
        return 0.0
    return delta if delta >= 0 else None


def cpu_accounting(usage: JobAccounting, host: int) -> dict:
    # Job 与 GetProcessTimes 独立记账，退出时可相差一个时钟节拍。
    # 保留原始整树值和带符号差值，不能把差值直接当作后代实测值。
    total = usage.user + usage.kernel
    delta = (total - host) / 10000
    return dict(user_ms=usage.user / 10000, kernel_ms=usage.kernel / 10000,
                cpu_ms=total / 10000, host_cpu_ms=host / 10000,
                job_minus_host_ms=delta, children_cpu_ms=estimated_children(usage.total, delta))


class WindowsJob:
    """本次 --check 的匿名作业。无资源限制、无退出联动，不按 PID 枚举或结束进程。"""

    def __init__(self):
        kernel = ct.WinDLL("kernel32", use_last_error=True)

        def api(name, result, *args):
            fn = getattr(kernel, name)
            fn.restype, fn.argtypes = result, args
            return fn

        h, d, b, p, n, s = wt.HANDLE, wt.DWORD, wt.BOOL, ct.c_void_p, ct.c_size_t, wt.LPCWSTR
        self.create_job = api("CreateJobObjectW", h, p, s)
        self.query = api("QueryInformationJobObject", b, h, d, p, d, p)
        self.init_list = api("InitializeProcThreadAttributeList", b, p, d, d, p)
        self.set_attr = api("UpdateProcThreadAttribute", b, p, d, n, p, n, p, p)
        self.free_list = api("DeleteProcThreadAttributeList", None, p)
        self.create = api("CreateProcessW", b, s, wt.LPWSTR, p, p, b, d, p, s, p, p)
        self.close = api("CloseHandle", b, h)
        self.wait = api("WaitForSingleObject", d, h, d)
        self.exit_code = api("GetExitCodeProcess", b, h, p)
        self.times = api("GetProcessTimes", b, h, p, p, p, p)

    def spawn(self, job, folder, cmd, stdout, stderr, *, detached=False):
        import msvcrt

        with ExitStack() as stack:
            info = StartupInfoEx(cb=ct.sizeof(StartupInfoEx), flags=subprocess.STARTF_USESTDHANDLES)
            stdin = stack.enter_context(open(os.devnull, "rb"))
            for i, stream in enumerate((stdin, stdout, stderr)):
                fd = os.dup(stream.fileno())
                stack.callback(os.close, fd)
                info.streams[i] = msvcrt.get_osfhandle(fd)
                os.set_handle_inheritable(info.streams[i], True)

            size = ct.c_size_t()
            self.init_list(None, 2, 0, ct.byref(size))
            attrs = ct.create_string_buffer(checked(size.value))
            checked(self.init_list(attrs, 2, 0, ct.byref(size)))
            stack.callback(self.free_list, attrs)
            info.attributes = ct.addressof(attrs)
            # HANDLE_LIST 仅继承上述三个副本。JOB_LIST 在创建时绑定，避免漏记短命子进程。
            jobs = (wt.HANDLE * 1)(job)
            for key, values in ((0x20002, info.streams), (0x2000D, jobs)):
                checked(self.set_attr(attrs, 0, key, values, ct.sizeof(values), None, None))
            process = ProcessInfo()
            line = ct.create_unicode_buffer(subprocess.list2cmdline(cmd))
            extended_startupinfo_present = 0x80000
            flags = subprocess.DETACHED_PROCESS if detached else WINDOW_FLAGS
            checked(self.create(cmd[0], line, None, None, True, flags | extended_startupinfo_present,
                                None, str(folder), ct.byref(info), ct.byref(process)))
            self.close(process.thread)
            return process

    def run(self, folder, cmd, stdout, stderr, stats, timeout=59, *, samples=False) -> int:
        if samples:
            from renderer_samples import finish, observe
        with ExitStack() as stack:
            job = checked(self.create_job(None, None))
            stack.callback(self.close, job)
            started = perf_counter()
            main = self.spawn(job, folder, cmd, stdout, stderr)
            # 保留进程创建在首访盲区中的份额，仍从启动请求开始计算覆盖率。
            spawn_ms = (perf_counter() - started) * 1000
            stack.callback(self.close, main.process)
            if samples:
                status, stats["samples"] = observe(self, job, main, stderr, started + timeout, started=started)
            else:
                remaining = max(0, int((started + timeout - perf_counter()) * 1000))
                status = self.wait(main.process, remaining)
            if status == 258:  # WAIT_TIMEOUT
                raise subprocess.TimeoutExpired(cmd, timeout)
            if status != 0:
                raise ct.WinError(ct.get_last_error())
            code = wt.DWORD()
            checked(self.exit_code(main.process, ct.byref(code)))
            times = [ct.c_uint64() for _ in range(4)]
            checked(self.times(main.process, *(ct.byref(t) for t in times)))
            # 默认不轮询。两种模式都在最后一个后代退出后读取原始 Job 累计值。
            usage, memory = JobAccounting(), JobLimits()
            while True:
                checked(self.query(job, 1, ct.byref(usage), ct.sizeof(usage), None))
                if not usage.active:
                    break
                if perf_counter() - started >= timeout:
                    raise subprocess.TimeoutExpired(cmd, timeout)
                sleep(0.01)
            elapsed = perf_counter() - started
            checked(self.query(job, 9, ct.byref(memory), ct.sizeof(memory), None))
            host = times[2].value + times[3].value
            stats.update(
                host_pid=main.pid, process_count=usage.total, wall_ms=round(elapsed * 1000, 3),
                spawn_ms=round(spawn_ms, 3), job_faults=usage.faults,
                **cpu_accounting(usage, host),
                peak_commit_bytes=memory.peak_job, peak_process_commit_bytes=memory.peak_process,
            )
            if samples:
                finish(stats["samples"], stats)
            return code.value


def execute(folder: Path, name: str, cmd: list[str], build: bool = False,
            process_stats: dict | None = None, *, samples=False) -> tuple[str, str]:
    """日志先落盘，子进程超时或输出格式变动时仍保留证据。"""
    out, err = folder / f"{name}.out", folder / f"{name}.err"
    print(f"  {name}", flush=True)
    with out.open("xb") as stdout, err.open("xb") as stderr:
        if process_stats is not None:
            code = WindowsJob().run(folder, cmd, stdout, stderr, process_stats, samples=samples)
            with (folder / f"{name}.process.json").open("x", encoding="utf-8") as file:
                json.dump(process_stats, file, indent=2)
        else:
            code = subprocess.run(
                cmd, cwd=ROOT if build else folder, stdin=subprocess.DEVNULL,
                stdout=stdout, stderr=stderr, timeout=None if build else 59,
                creationflags=WINDOW_FLAGS, check=False,
            ).returncode
    if code:
        raise ValueError(f"{name} 退出码 {code}，详见 {err.name}")
    if build:
        return "", ""
    return (out.read_text(encoding="utf-8", errors="replace"),
            err.read_text(encoding="utf-8", errors="replace"))


def fixture_for(args: argparse.Namespace) -> Path:
    if args.fixture:
        path = args.fixture.resolve(strict=True)
    else:
        path = args.data_dir / "fixtures" / "github-home-v1.html.txt"
        if not path.exists():
            if args.offline:
                raise ValueError("缺少固定样本，需先联网运行一次或指定 --fixture")
            print("  首次保存匿名公开首页的 HTML 结构与内联样式", flush=True)
            path.parent.mkdir(parents=True, exist_ok=True)
            capture(path)
    if not path.is_file() or not 0 < path.stat().st_size <= 64 * 1024 * 1024:
        raise ValueError("离线 HTML 样本不存在、为空或超过 64 MiB")
    return path


def check_full(text: str, count: int) -> None:
    matched = re.findall(r"^.*\bboxes=\d+ ok\s*$", text, re.MULTILINE)
    if len(matched) != count:
        raise ValueError(f"完整校验应有 {count} 组，实际得到 {len(matched)} 组")


def mutation_target(stderr: str) -> str:
    matches = re.findall(r"^mutation target ([a-z, =\[\]]+ #\d+)$", stderr, re.MULTILINE)
    if len(matches) != 1:
        raise ValueError("缺失或重复的 DOM 变更目标")
    return matches[0]


def measure_engine(folder: Path, args: argparse.Namespace, engine: Path, result: dict) -> None:
    fixture = fixture_for(args)
    result["fixture_sha256"] = digest(fixture)
    result["fixture_bytes"] = fixture.stat().st_size
    result["source_counts"] = inventory(fixture)
    for name, (groups, checks) in SEQUENCES.items():
        command = [str(engine), str(fixture)]
        if name == "mutate":
            command.append("--mutate")
        verified, verify_log = execute(folder, name + "-verify", command + ["--verify"])
        check_full(verified, checks)
        result["verified"][name] = checks
        timed, timing_log = execute(folder, name, command)
        if name == "mutate":
            result["target"] = mutation_target(timing_log)
            if mutation_target(verify_log) != result["target"]:
                raise ValueError("DOM 变更的计时与校验未使用同一个元素")
        result["engine"].update(parse_bench(timed, groups))
    if args.extended:
        command = [str(engine), str(fixture), "--sweep"]
        verified, _ = execute(folder, "sweep-verify", command + ["--verify"])
        check_full(verified, 28)
        timed, _ = execute(folder, "sweep", command)
        result["sweep"] = parse_sweep(verified, timed)
    if digest(fixture) != result["fixture_sha256"]:
        raise ValueError("测量期间离线样本发生变化")


def measure_web(folder: Path, browser: Path, reduced: bool, index: int,
                process_stats: dict | None = None, *, samples=False) -> list[dict]:
    name = f"live-{index:02}"
    command = [
        str(browser), "--check", HOME, "--timings", "--web-fonts", "--repeat-once",
        "--viewport", "1280x800", "--timeout", "26", "--settle-ms", str(SETTLE_MS),
        "--screenshot", name + ".png",
    ]
    if reduced:
        command.append("--reduce-motion")
    out, err = execute(folder, name, command, process_stats=process_stats, samples=samples)
    visits = parse_live(out, err)
    if not all(complete_window(row) for row in visits):
        raise ValueError("未获得完整的加载后观察时间")
    with (folder / (name + ".png")).open("rb") as png:
        # 只接受签名及 IHDR 尺寸与固定视口一致的 PNG。
        header = png.read(24)
        png.seek(-12, os.SEEK_END)
        if (header[:16] != b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"
                or int.from_bytes(header[16:20], "big") != 1280
                or int.from_bytes(header[20:24], "big") != 800
                or png.read() != b"\0\0\0\0IEND\xaeB\x60\x82"):
            raise ValueError("缺少预期的 1280 × 800 PNG")
    return visits


def fingerprint(programs: dict[str, Path]) -> dict[str, str]:
    return {name: digest(path) for name, path in programs.items()}


def process_report(data: dict) -> str:
    def faults(row):
        if row.get("job_faults_regressed"):
            return "计数回退"
        return "缺失" if row.get("job_faults") is None else str(row["job_faults"])

    mode = "独立渲染进程" if data["renderer_process"] else "进程内渲染"
    if not data["rebuilt"]:
        mode += "（复用产物，模式由命令行声明）"
    lines = [
        "", "## 每轮浏览器进程树", "",
        f"{mode}。每行覆盖新主进程启动至整棵进程树退出，合计首访与复访，包含截图写入。",
        "CPU 为用户态与内核态累计时间，含已退出的子进程。峰值为整树同时占用的提交量，"
        "不等同于工作集或各进程峰值之和。",
        "整树取 Job 原值，宿主取 GetProcessTimes。两者独立记账，后代按差值估算。"
        "单进程无后代，多进程差值为负时无法估算。", "",
        "Job 缺页包含软缺页，不能据此推算磁盘读取次数。", "",
        "| 轮次 | 进程数 | 耗时 ms | 整树 CPU ms | 宿主 CPU ms | 后代 CPU ms | 峰值提交 MiB | Job 缺页次数 |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    notes = []
    for sample in data["live"]:
        row = sample["process_stats"]
        delta = row.get("job_minus_host_ms", row["cpu_ms"] - row["host_cpu_ms"])
        estimate = estimated_children(row["process_count"], delta)
        children = f"{estimate:.2f}" if estimate is not None else "不可估"
        if estimate != delta:
            notes.append(f"第 {sample['round']} 轮整树与宿主 CPU 原始差值为 {delta:+.4f} ms。")
        lines.append(f"| {sample['round']} | {row['process_count']} | {row['wall_ms']:.2f} | "
                     f"{row['cpu_ms']:.2f} | {row['host_cpu_ms']:.2f} | {children} | "
                     f"{row['peak_commit_bytes'] / 2**20:.2f} | {faults(row)} |")
    if notes:
        lines.extend(["", *notes])
    if data.get("process_samples"):
        lines.extend(["", "### 按访问阶段采样", "",
                      "分段以每次检查结果输出前最近一次采样为界。首访包含进程启动，"
                      "复访包含上一页收尾。截图及退出 CPU 用整树最终累计值减去两次访问的 CPU，"
                      "包含主进程退出后仍在运行的后代。缺少可靠分界时不估算。"
                      "内存和采样间隔仅覆盖主进程存续期，峰值取同轮所有成员合计的最大值，"
                      "短峰及后代单独收尾时的峰值可能漏采。"
                      "分段误差受实际采样间隔影响，整轮以表中的最终 Job 记录为准。", "",
                      "标为不可比的阶段内存保留在原始数据中。只读到 CPU 的轮询不会缩短内存采样间隔。"
                      "Job 累计峰值包含启动开销，复访末仍含首访。缺页按阶段计数，收尾含后代退出。", "",
                      "| 轮次 | 阶段 | CPU ms | 用户态 ms | 内核态 ms | 专用提交 MiB | 私有工作集 MiB | 内存样本 | "
                      "最长轮询 ms | 内存最长间隔 ms | 内存覆盖 | Job 累计峰值 MiB | Job 缺页次数 | "
                      "宿主 CPU ms | 宿主内核态 ms |",
                      "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: |"])

        def cell(value, scale=1):
            return "不可估" if value is None else f"{value / scale:.2f}"

        for sample in data["live"]:
            trace = sample["process_stats"]["samples"]
            rows = [*trace["visits"], trace["tail"]]
            for label, row in zip(("首访", "复访", "截图及退出"), rows, strict=True):
                covered = row.get("memory_comparable")
                coverage = {True: "可比", False: "不可比", None: "未核验"}[covered]
                peaks = row if covered is not False else {}
                cumulative = (sample["process_stats"].get("peak_commit_bytes")
                              if row is trace["tail"] else row.get("job_peak_commit_bytes"))
                lines.append(f"| {sample['round']} | {label} | {cell(row['cpu_ms'])} | "
                             f"{cell(row.get('user_ms'))} | {cell(row.get('kernel_ms'))} | "
                             f"{cell(peaks.get('peak_private_bytes'), 2**20)} | "
                             f"{cell(peaks.get('peak_private_working_set_bytes'), 2**20)} | "
                             f"{row['samples']} | {cell(row['max_interval_ms'])} | "
                             f"{cell(row.get('max_memory_interval_ms'))} | {coverage} | "
                             f"{cell(cumulative, 2**20)} | {faults(row)} | "
                             f"{cell(row.get('host_cpu_ms'))} | {cell(row.get('host_kernel_ms'))} |")
    return "\n".join(lines) + "\n"


def run(args: argparse.Namespace) -> int:
    folder = args.data_dir / "runs" / args.label
    baseline = baseline_for(folder, args.baseline, offline=args.offline, reduced=args.reduce_motion,
                            renderer_process=args.renderer_process)
    folder.mkdir(parents=True, exist_ok=False)
    print(f"GitHub 首页复测  {folder}", flush=True)
    release = args.target_dir / "release"
    programs = {"engine": release / "examples" / ("viewport_bench" + SUFFIX)}
    if not args.offline:
        programs["browser"] = release / ("verve-browser" + SUFFIX)
    if args.extended:
        programs["positions"] = release / "examples" / ("position_bench" + SUFFIX)
    result = {
        "schema": 1, "label": args.label, "utc": datetime.now(timezone.utc).isoformat(),
        "platform": [platform.system(), platform.machine()], "reduced_motion": args.reduce_motion,
        "rounds": 0 if args.offline else args.rounds, "rebuilt": not args.no_build,
        "renderer_process": args.renderer_process, "process_stats": args.process_stats,
        "process_samples": args.process_samples,
        "engine": {}, "verified": {}, "live": [], "errors": [], "extended": args.extended,
    }
    errors = result["errors"]
    exceptions = (OSError, ValueError, HTTPException, subprocess.SubprocessError)
    try:
        if not args.no_build:
            command = CARGO + ["--target-dir", str(args.target_dir)]
            if args.renderer_process:
                command += ["--features", "verve-browser/renderer-process"]
            else:
                # --no-default-features 同时作用于两个包，保留原基线的网页能力和布局 SVG。
                command += ["--no-default-features", "--features",
                            "verve-browser/gpui,verve-browser/web,verve-browser/gpu-video,"
                            "verve-browser/devtools,verve-layout/default"]
            if args.extended:
                command += ["--example", "position_bench"]
            execute(folder, "build", command + (["--offline"] if args.offline else []), build=True)
        result["binaries"] = fingerprint(programs)
        # 先测联网，避免首次制作样本把站点相关的系统缓存预热。
        for i in range(1, result["rounds"] + 1):
            try:
                stats = {} if args.process_stats else None
                visits = measure_web(folder, programs["browser"], args.reduce_motion, i, stats,
                                     samples=args.process_samples)
                sample = {"round": i, "visits": visits}
                if stats is not None:
                    expected = 1 + len(visits) if args.renderer_process else 1
                    if stats["process_count"] != expected:
                        mode = "独立渲染进程" if args.renderer_process else "单进程基线"
                        raise ValueError(
                            f"{mode}预期 {expected} 个进程，实际 {stats['process_count']} 个，"
                            "请核对构建模式和渲染进程是否异常重建"
                        )
                    sample["process_stats"] = stats
                result["live"].append(sample)
            except exceptions as exc:
                errors.append(f"联网第 {i} 轮未完成，{exc}")
                if args.process_stats and isinstance(exc, subprocess.TimeoutExpired):
                    # 观测器不结束进程，避免再叠加另一轮联网访问。
                    break
        measure_engine(folder, args, programs["engine"], result)
        if args.extended:
            command = [str(programs["positions"])]
            verified, _ = execute(folder, "positions-verify", command + ["--verify"])
            timed, _ = execute(folder, "positions", command)
            result["positions"] = parse_positions(verified, timed)
        if fingerprint(programs) != result["binaries"]:
            errors.append("测量期间二进制文件发生变化")
    except exceptions as exc:
        errors.append(str(exc))
    result["status"] = "incomplete" if errors else ("offline" if args.offline else "complete")
    result["baseline"] = baseline["label"] if baseline else None
    with (folder / "summary.json").open("x", encoding="utf-8") as file:
        json.dump(result, file, ensure_ascii=False, indent=2, allow_nan=False)
        file.write("\n")
    report = make_report(result, baseline)
    if args.process_stats and result["live"]:
        report += process_report(result)
    with (folder / "report.md").open("x", encoding="utf-8") as file:
        file.write(report)
    print(report)
    return 1 if errors else 0


if __name__ == "__main__":
    # Windows 上被重定向的输出默认可能使用本地代码页，日志和终端统一用 UTF-8。
    for stream in (sys.stdout, sys.stderr):
        if not stream.isatty():
            stream.reconfigure(encoding="utf-8")
    try:
        sys.exit(run(options()))
    except (OSError, ValueError) as error:
        sys.exit(f"复测未完成，{error}")
