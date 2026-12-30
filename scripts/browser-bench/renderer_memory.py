"""Windows 上用两个独立页面检查活引用、空闲回收与单页超限。仅运行本机测试页。"""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from github_home import digest, label
from renderer_process import TARGET
from renderer_windows import measure

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = {"empty": 2, "live": 2, "released": 2, "survivor": 1}
LIMIT = "VERVE_RENDERER_MEMORY_MIB"
MIB = 1024 * 1024


def verify(rows, output):
    statuses = re.findall(rb"(?m)^VERVE_(MEMORY|CUMULATIVE) ([^\r\n]*)\r?$", output)
    expected = [b"MEMORY", b"CUMULATIVE"] if statuses[:1] == [(b"MEMORY", b"denied")] else [b"MEMORY"]
    if [name for name, _ in statuses] != expected or any(
        not re.fullmatch(rb"denied|gone-(?:crashed|oom|abnormal-exit|killed)", status) for _, status in statuses
    ):
        raise ValueError("未确认超限申请被拒绝或受测页单独退出")

    def member(phase, index):
        row = rows[phase]
        commit, working = row["members"][row["pids"][index]]
        if working is None:
            raise ValueError(f"{phase} 私有工作集采样缺失")
        return commit, working

    for i in (1, 2):
        live = member("live", i)
        empty = member("empty", i)
        if live[0] - empty[0] < 56 * MIB or live[1] - empty[1] < 48 * MIB:
            raise ValueError(f"窗口 {i} 未测到 64 MiB 缓冲的有效提交和驻留样本")
    # 只约束受测页，另一窗的 JS 校验确保 GC 未破坏仍在用的缓冲。
    for phase in STAGES:
        for i in range(1, STAGES[phase] + 1):
            if member(phase, i)[0] > 128 * MIB:
                raise ValueError(f"{phase} 窗口 {i} 采样超过 128 MiB")
    before, after = member("live", 2), member("released", 2)
    if before[0] - after[0] < 48 * MIB:
        raise ValueError("空闲清理未归还预期的专用提交")
    return dict(outcome=statuses[0][1].decode(), cumulative=statuses[1][1].decode() if len(statuses) > 1 else None,
                freed_commit=before[0] - after[0],
                freed_working=before[1] - after[1])


def run(exe, folder):
    folder.mkdir(parents=True)
    data = dict(status="incomplete", limit_mib=128, sha256=digest(exe), app_sha256=digest(APP))

    def save_samples(_phase, rows, _output):
        # 旧版接受超限申请会提前退出，仍保留此前的空页、活引用和回收样本。
        data["rows"] = rows

    try:
        rows = measure(folder / "run", exe, True, False, app=APP, stages=STAGES, observe=save_samples)
        result = verify(rows, (folder / "run" / "out.txt").read_bytes())
        if digest(exe) != data["sha256"] or digest(APP) != data["app_sha256"]:
            raise ValueError("测试程序或脚本已变化")
        data.update(result, status="complete")
        print(folder, result["outcome"],
              f"归还专用提交 {result['freed_commit'] / MIB:.2f} MiB，"
              f"私有工作集下降 {result['freed_working'] / MIB:.2f} MiB")
    finally:
        (folder / "summary.json").write_text(json.dumps(data, indent=2) + "\n", encoding="utf8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", required=True, type=Path, help="独立渲染版 electron.exe")
    parser.add_argument("--label", required=True, type=label)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job")
    # BrowserJob 在创建时继承环境。用独立驱动进程传入测试值，不修改调用者环境。
    if os.environ.get(LIMIT) != "128":
        child = subprocess.run([sys.executable, "-B", "-X", "utf8", *sys.argv],
                               env={**os.environ, LIMIT: "128"}, timeout=55)
        return child.returncode
    run(args.browser.resolve(strict=True), TARGET / args.label)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"单页内存复测失败，{error}") from None
