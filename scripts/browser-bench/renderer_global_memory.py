"""验证 Windows 无图形 Electron 共享提交上限及关窗后的额度复用。"""

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

from github_home import digest, label
from renderer_memory import LIMIT, MIB
from renderer_process import TARGET
from renderer_windows import measure

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = dict(empty=2, live=2, denied=2, released=1, retry=1)
GLOBAL = 192
ENV = {LIMIT: "256", "VERVE_GLOBAL_MEMORY_MIB": str(GLOBAL)}


def verify(rows, output):
    if output.splitlines().count(b"VERVE_GLOBAL RangeError draft-ok retry-ok") != 1:
        raise ValueError("未确认可捕获的 RangeError、草稿或重试")
    # measure 已校验宿主和渲染器 PID 连续、Job 成员及退出状态。
    # 内层共享 Job 仅包括渲染器，排除宿主提交。
    totals = {}
    for phase in STAGES:
        row = rows[phase]
        totals[phase] = sum(row["members"][pid][0] for pid in row["pids"][1:])
        if totals[phase] > GLOBAL * MIB:
            raise ValueError(f"{phase} 渲染器合计提交越界")
    if totals["live"] + 96 * MIB <= GLOBAL * MIB:
        raise ValueError("第二次申请未形成共享额度压力")
    if totals["denied"] - totals["released"] < 88 * MIB:
        raise ValueError("关闭 A 后提交下降不足")
    for phase, index in (("live", 2), ("denied", 2), ("retry", 1)):
        pid = rows[phase]["pids"][index]
        commit, working = rows[phase]["members"][pid]
        base, idle = rows["empty"]["members"][pid]
        if working is None or idle is None or commit - base < 88 * MIB or working - idle < 80 * MIB:
            raise ValueError(f"{phase} 未确认 96 MiB 活缓冲的提交和驻留")
    return totals


def run(exe, folder):
    folder.mkdir(parents=True)
    data = dict(status="incomplete", limits=ENV, sha256=digest(exe), app_sha256=digest(APP))

    def capture(_phase, rows, _output):
        data["rows"] = rows

    try:
        rows = measure(folder / "run", exe, True, False, app=APP, stages=STAGES, observe=capture)
        totals = verify(rows, (folder / "run" / "out.txt").read_bytes())
        if digest(exe) != data["sha256"] or digest(APP) != data["app_sha256"]:
            raise ValueError("测试程序或脚本已变化")
        data.update(status="complete", renderer_commit_bytes=totals, outcome="RangeError")
        print(folder, "RangeError，草稿保留，关闭 A 后 B 重试成功，渲染器合计提交 MiB",
              {k: round(v / MIB, 2) for k, v in totals.items()})
    finally:
        (folder / "summary.json").write_text(json.dumps(data, indent=2) + "\n", encoding="utf8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--label", required=True, type=label)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job")
    if any(os.environ.get(key) != value for key, value in ENV.items()):
        return subprocess.run([sys.executable, "-B", "-X", "utf8", *sys.argv],
                              env={**os.environ, **ENV}, timeout=55).returncode
    run(args.browser.resolve(strict=True), TARGET / args.label)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"共享内存额度复测失败，{error}") from None
