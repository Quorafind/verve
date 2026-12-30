"""在仓库根目录启动已编译的 Verve Console。公开首页、两次导航、默认动效。"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import warnings

from triage import render

HOME = "https://github.com/"


def digest(file: Path) -> str:
    sha = hashlib.sha256()
    with file.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            sha.update(block)
    return sha.hexdigest()


def metrics():
    bench = Path.cwd() / "scripts/browser-bench"
    if not (bench / "github_metrics.py").is_file():
        raise ValueError("请从 Verve 仓库根目录运行")
    if str(bench) not in sys.path:
        sys.path.insert(0, str(bench))
    import github_metrics
    return github_metrics


def parse_visits(text, logs):
    bench = metrics()

    # 不预筛 URL，否则额外的非首页访问会被忽略。仓库解析器校验完整地址、标题、绘制及沙箱。
    checks = "\n".join(s.strip() for s in text.splitlines() if s.strip().startswith("url="))
    visits = bench.parse_live(checks, logs)
    if len(visits) != 2 or not all(bench.complete_window(v) for v in visits) or "load_failed" in text:
        raise ValueError("访问未完成或观察时长不足，保留原始记录供核查")
    # 门控在本轮 check 之前，计数器在之后。parse_live 已验证两轮顺序和计数器行。
    blocks = re.split(r"(?m)^[ \t]*\[check\] pass=", logs)
    for i, row in enumerate(visits):
        gates = [line.strip() for line in blocks[i].splitlines()
                 if line.strip().startswith("[trace] paint_gate:")]
        pattern = r"\[trace\] paint_gate: reason=(\S+) held_ms=(\d+)(?: .*)?"
        gate = re.fullmatch(pattern, gates[0]) if len(gates) == 1 else None
        if gate:
            row.update(gate=gate[1], gate_ms=int(gate[2]))
        else:
            warnings.warn(f"第 {i+1} 轮 paint_gate 缺失或不唯一，已留空")
        frames = re.findall(r"(?m)^[ \t]*\[trace\] counters: .*?\bframes_fired=(\d+)(?=\s|$)", blocks[i+1])
        if len(frames) == 1:
            row["frames_fired"] = int(frames[0])
        else:
            warnings.warn(f"第 {i+1} 轮 frames_fired 缺失或不唯一，已留空")
    return visits


def collect(release: Path, folder: Path, *, timed: bool) -> dict:
    settle = metrics().SETTLE_MS

    ext = ".exe" if os.name == "nt" else ""
    console = release / ("verve-console" + ext)
    browser = release / ("verve-browser" + ext)
    hashes = {file.name: digest(file) for file in (console, browser)}
    flags = ("VERVE_JS_PROFILE", "VERVE_GPU_TRACE", "VERVE_CASCADE_PROBE", "BOA_OPT_TRACE")
    if any(os.environ.get(k) for k in flags):
        raise ValueError("外部采样开关会干扰计时，请在未配置这些诊断变量的进程中运行")
    folder.mkdir(exist_ok=False, parents=True)
    cmd = [
        console, "--launch", "--check", HOME, "--timings", "--web-fonts",
        "--viewport", "1280x800", "--repeat-once", "--timeout", "26",
        "--settle-ms", str(settle), "--screenshot", folder / "repeat.png",
    ]
    env = os.environ.copy()
    if not timed:
        # 只传给子进程，避免影响下一轮无采样计时。
        env.update(VERVE_JS_PROFILE=str(folder), VERVE_JS_PROFILE_HZ="1000")
        cmd.extend(["--layout-trace", folder / "timeline.json"])
    with (folder / "console.txt").open("xb") as out, (folder / "timing.log").open("xb") as err:
        subprocess.run(cmd, env=env, cwd=folder, stdout=out, stderr=err, check=True, timeout=59)

    text = (folder / "console.txt").read_text("utf8", errors="replace")
    logs = (folder / "timing.log").read_text("utf8", errors="replace")
    visits = parse_visits(text, logs)
    if hashes != {file.name: digest(file) for file in (console, browser)}:
        raise ValueError("测量中途二进制被替换")
    meta = dict(mode="timing" if timed else "profile", binaries=hashes, visits=visits,
                console_errors=text.count("(console_error)"), stalls=text.count("(stall)"))
    if not timed:
        stacks = sorted(folder.glob("page*-*.folded"))
        # 不把多个渲染进程、子页面或不完整的采样默认为两次顶层访问。
        roles = [re.fullmatch(r"page([12])-(\d+)\.folded", s.name) for s in stacks]
        if (len(roles) != 2 or not all(roles) or [m[1] for m in roles] != ["1", "2"]
                or roles[0][2] != roles[1][2] or not all(s.stat().st_size for s in stacks)):
            raise ValueError("需要同进程的 page1、page2 两份非空栈，请核对 devtools、进程和页面归属后手动转换")
        meta["stacks"] = [p.name for p in stacks]
        scripts = Path(__file__).resolve().parent
        subprocess.run([
            sys.executable, "-B", "-X", "utf8", scripts / "timeline.py",
            folder / "timeline.json", "--out", folder / "phases.json",
        ], check=True, timeout=15, cwd=folder)
        phases = json.loads((folder / "phases.json").read_bytes())["visits"]
        report = render(meta, phases)
        with (folder / "triage.md").open("x", encoding="utf8") as file:
            file.write(report)
        converter = scripts / "stacks.py"
        subprocess.run([
            sys.executable, "-B", "-X", "utf8", converter,
            "--out", folder / "github.speedscope.json",
            "--profile", f"首访={stacks[0]}", "--profile", f"复访={stacks[1]}",
        ], check=True, timeout=15, cwd=folder)
    with (folder / "summary.json").open("x", encoding="utf8") as file:
        json.dump(meta, file, indent=2, ensure_ascii=False, allow_nan=False)
    return meta


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--release", type=Path, default=Path("target/release"), help="同目录包含两个二进制")
    cli.add_argument("--out", required=True, type=Path, help="新建结果目录，不能复用")
    cli.add_argument("--timing", action="store_true", help="只计时，不开采样和跟踪")
    args = cli.parse_args()
    try:
        data = collect(args.release.resolve(), args.out.resolve(), timed=args.timing)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as exc:
        cli.exit(1, f"采集失败，检查 {args.out} 下的日志。{exc}\n")
    print(args.out, data["mode"], "console_errors", data["console_errors"], "stalls", data["stalls"])
    for label, v in zip(("首访", "复访"), data["visits"]):
        print(label, {k: v.get(k) for k in ("commit_ms", "gate", "gate_ms", "first_text_list_ms",
                                           "load_ms", "first_large_text_list_ms", "frames_fired")})


if __name__ == "__main__":
    main()
