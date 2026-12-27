"""在同一台机器上复测 GitHub 公开首页与本地固定的 DOM、CSS 样本。"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import subprocess
import sys
from datetime import datetime, timezone
from http.client import HTTPException
from pathlib import Path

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
    parser.add_argument("--baseline", type=label, help="指定基线名称，默认读取最近成功的一轮")
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3,
                        help="联网进程数，每个进程访问两次，默认 3")
    parser.add_argument("--offline", action="store_true", help="只测已有本地样本，构建也不联网")
    parser.add_argument("--reduce-motion", action="store_true", help="额外场景，使用减少动效偏好")
    parser.add_argument("--data-dir", type=Path, default=DATA, help="本地样本和测量目录")
    parser.add_argument("--fixture", type=Path, help="改用已有的可信内联 HTML 片段")
    parser.add_argument("--target-dir", type=Path, default=TARGET, help="Cargo 产物目录")
    parser.add_argument("--no-build", action="store_true", help="复用已有的 release 二进制文件")
    parser.add_argument("--extended", action="store_true",
                        help="额外校验和测量多断点往返以及 X / Y 局部移动")
    args = parser.parse_args()
    if args.offline and args.reduce_motion:
        parser.error("减少动效仅适用于联网测量")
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


def execute(folder: Path, name: str, cmd: list[str], build: bool = False) -> tuple[str, str]:
    """日志先落盘，子进程超时或输出格式变动时仍保留证据。"""
    out, err = folder / f"{name}.out", folder / f"{name}.err"
    print(f"  {name}", flush=True)
    with out.open("xb") as stdout, err.open("xb") as stderr:
        process = subprocess.run(
            cmd, cwd=ROOT if build else folder, stdin=subprocess.DEVNULL,
            stdout=stdout, stderr=stderr, timeout=None if build else 59,
            creationflags=WINDOW_FLAGS, check=False,
        )
    if process.returncode:
        raise ValueError(f"{name} 退出码 {process.returncode}，详见 {err.name}")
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


def measure_web(folder: Path, browser: Path, reduced: bool, index: int) -> list[dict]:
    name = f"live-{index:02}"
    command = [
        str(browser), "--check", HOME, "--timings", "--web-fonts", "--repeat-once",
        "--viewport", "1280x800", "--timeout", "26", "--settle-ms", str(SETTLE_MS),
        "--screenshot", name + ".png",
    ]
    if reduced:
        command.append("--reduce-motion")
    out, err = execute(folder, name, command)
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


def run(args: argparse.Namespace) -> int:
    folder = args.data_dir / "runs" / args.label
    baseline = baseline_for(folder, args.baseline, offline=args.offline, reduced=args.reduce_motion)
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
        "engine": {}, "verified": {}, "live": [], "errors": [], "extended": args.extended,
    }
    errors = result["errors"]
    exceptions = (OSError, ValueError, HTTPException, subprocess.SubprocessError)
    try:
        if not args.no_build:
            command = CARGO + ["--target-dir", str(args.target_dir)]
            if args.extended:
                command += ["--example", "position_bench"]
            execute(folder, "build", command + (["--offline"] if args.offline else []), build=True)
        result["binaries"] = fingerprint(programs)
        # 先测联网，避免首次制作样本把站点相关的系统缓存预热。
        for i in range(1, result["rounds"] + 1):
            try:
                visits = measure_web(folder, programs["browser"], args.reduce_motion, i)
                result["live"].append({"round": i, "visits": visits})
            except exceptions as exc:
                errors.append(f"联网第 {i} 轮未完成，{exc}")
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
