"""核验 Windows 共享总 Job 接近限额时的主动回收。"""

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

APP = Path(__file__).with_suffix(".js").resolve()
STAGES = dict(trim=2, held=2, collected=2, critical=2)
ENV = dict(VERVE_GLOBAL_MEMORY_MIB="256", VERVE_RENDERER_MEMORY_MIB="256", VERVE_TRACE_RECLAIM="1")
MIB = 2 ** 20


def verify(rows, stdout, stderr):
    if b"VERVE_PRESSURE draft-ok arrays-ok" not in stdout:
        raise ValueError("缺少草稿和存活数据检查")
    editor = str(rows["trim"]["pids"][1]).encode()
    events = re.findall(rb"\[reclaim\] pid=" + editor + rb" level=(\w+) hidden=false gc=(\w+)", stderr)
    need = [(b"Trim", b"false"), (b"Collect", b"true"), (b"Critical", b"true")]
    for event in events:
        if need and event == need[0]:
            need.pop(0)
    if need:
        raise ValueError(f"压力回收未按顺序触发 {events!r}")
    commit = {key: rows[key]["private"] - rows[key]["host"] for key in STAGES}
    # 从 held 到 collected 增加了 12 MiB 活数据，其余约 24 MiB 为变成垃圾的临时数组。
    returned = commit["held"] + 12 * MIB - commit["collected"]
    if returned < 20 * MIB or max(commit.values()) > 256 * MIB:
        raise ValueError(f"临时数组未回收或提交超限 {commit}")
    return commit, returned


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--label", required=True, type=label)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需 Windows 共享总 Job")
    if any(os.environ.get(k) != v for k, v in ENV.items()):
        return subprocess.run([sys.executable, "-B", "-X", "utf8", *sys.argv],
                              env={**os.environ, **ENV}, timeout=55).returncode
    exe = args.browser.resolve(strict=True)
    folder = TARGET / args.label
    folder.mkdir(parents=True)
    run = folder / "run"
    data = dict(status="incomplete", settings=ENV, sha256=digest(exe), app_sha256=digest(APP))
    try:
        rows = measure(run, exe, True, False, app=APP, stages=STAGES)
        data["rows"] = rows
        usage, freed = verify(rows, (run / "out.txt").read_bytes(), (run / "err.txt").read_bytes())
        if digest(exe) != data["sha256"] or digest(APP) != data["app_sha256"]:
            raise ValueError("测试程序或脚本已变化")
        data.update(status="complete", returned=freed, commit=usage)
        print(folder, {k: round(v/MIB, 2) for k, v in usage.items()}, "回收 MiB", round(freed/MIB, 2))
    finally:
        (folder / "summary.json").write_text(json.dumps(data, indent=2) + "\n", encoding="utf8")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"分级压力复测失败，{error}") from None
