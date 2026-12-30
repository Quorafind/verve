"""用 Browser 真实渲染进程测量四个编辑器或三个联网首页。测试宿主开销单列。"""

import argparse
import json
import os
from pathlib import Path
import re
from statistics import median
import subprocess
import sys

from github_home import digest, label
from renderer_process import TARGET
from renderer_windows import measure

STAGES = dict(empty=4, written=4, frozen=4, awake=4)
REAL_STAGES = dict(visible=3, hidden=3, awake=3)
SWITCHES = ("python_first", "wiki_first", "github_first", "python_again", "wiki_again", "github_again")
SWITCH_STAGES = dict.fromkeys(("visible", "single", *SWITCHES, "hidden", "awake"), 3)
MIB = 2**20


def observe_public(phase, rows, output):
    row = rows[phase]
    row["window_private"] = {str(i): row["members"][pid][0]
                             for i, pid in enumerate(row["pids"][1:], 1)}
    if phase == "single":
        row["front"] = 1
        return
    if phase == "hidden":
        flags = re.findall(rb"(?m)^VERVE_FROZEN (.+)$", output)
        if len(flags) != 1:
            raise ValueError("缺少隐藏标签的冻结确认信息")
        values = json.loads(flags[0])
        if not isinstance(values, list) or len(values) != 3 or not all(type(v) is bool for v in values):
            raise ValueError("冻结确认信息不完整")
        row["frozen"] = values
        row["frozen_count"] = sum(values)
        return
    expected = [0, 1, 2]
    if phase in SWITCHES:
        step = SWITCHES.index(phase)
        front = (step + 1) % 3
        marks = re.findall(rb"(?m)^VERVE_SWITCH " + phase.encode() + rb" (\d+) (\d+)\r?$", output)
        if len(marks) != 1 or int(marks[0][0]) != front:
            raise ValueError(f"{phase} 前台标签或切换应答记录异常")
        row["front"] = front + 1
        row["script_ms"] = int(marks[0][1]) / 1000
        previous = rows[SWITCHES[step - 1] if step else "single"]
        row["step_cpu_ms"] = row["job"]["cpu_ms"] - previous["job"]["cpu_ms"]
        expected = [front]
    records = re.findall(rb"(?m)^VERVE_TAB " + phase.encode() + rb" (\d+) (.+)$", output)
    if [int(i) for i, _ in records] != expected:
        raise ValueError(f"{phase} 网页校验记录缺失或重复")
    row["pages"] = {str(int(i) + 1): json.loads(raw) for i, raw in records}
    for key, page in row["pages"].items():
        if page["draft"] is not True or page["loaded"] < 1 or page["state"] != "complete":
            raise ValueError(f"{phase} 标签 {key} 草稿或加载校验失败")
        if "single" in rows:
            cycles = 3 if phase == "awake" else SWITCHES.index(phase) // 3 + 1
            if page["hidden"] is not False or page["changes"] != [True, False] * cycles:
                raise ValueError(f"{phase} 标签 {key} 显隐次序不符")
        if phase != "visible":
            old = rows["visible"]["pages"][key]
            if (page["title"] != old["title"] or page["url"] != old["url"]
                    or page["loaded"] < old["loaded"] or page["pixels"] < old["pixels"]):
                raise ValueError(f"标签 {key} 恢复后标题、URL 变化或图片减少")


def run(args):
    folder = TARGET / args.label
    folder.mkdir(parents=True)
    public = args.real or args.switch
    if args.switch:
        test, stages = "public_tabs_switching", SWITCH_STAGES
    elif args.real:
        test, stages = "public_tabs_working_set", REAL_STAGES
    else:
        test, stages = "frozen_editor_working_set", STAGES
    command = [str(args.harness.resolve(strict=True)), "--exact", test,
               "--ignored", "--nocapture", "--test-threads=1"]
    runs = []
    data = dict(status="incomplete", runs=runs, browser_sha256=digest(args.browser),
                harness_sha256=digest(args.harness))
    try:
        for i in range(args.rounds):
            rows = measure(folder / str(i + 1), args.harness, True, False,
                           stages=stages, command=command, observe=observe_public if public else None)
            runs.append(rows)
            for key in stages:
                if rows[key]["renderer_working"] is None:
                    raise ValueError(f"{key} 缺少私有工作集")
            if args.switch:
                # 六个采样点的最大值只描述切换时点，不能当作整个过程的峰值。
                reads = [rows[phase]["script_ms"] for phase in SWITCHES]
                rows["switch"] = dict(
                    median_script_ms=median(reads), max_script_ms=max(reads),
                    cpu_ms=sum(rows[p]["step_cpu_ms"] for p in SWITCHES),
                    max_sampled_renderer_working=max(rows[p]["renderer_working"] for p in SWITCHES),
                    before_idle_renderer_working=rows[SWITCHES[-1]]["renderer_working"],
                )
                print("第", i + 1, "轮切换至前台脚本应答 ms", reads,
                      "六步整树 CPU ms", rows["switch"]["cpu_ms"], flush=True)
            if public:
                print("第", i + 1, "轮隐藏 3 个标签，确认冻结", rows["hidden"]["frozen_count"],
                      "个（GitHub、Python、Wikipedia）", rows["hidden"]["frozen"], flush=True)
                continue
            for win, size in rows["written"]["window_working"].items():
                if size - rows["empty"]["window_working"][win] < 12 * MIB:
                    raise ValueError(f"标签 {win} 未观测到足够的驻留增量")
        if digest(args.browser) != data["browser_sha256"] or digest(args.harness) != data["harness_sha256"]:
            raise ValueError("测试过程中产物发生变化")
        data["status"] = "complete"
        for phase in stages:
            print(phase, "三个渲染进程私有工作集合计 MiB" if public else "四个渲染进程私有工作集合计 MiB",
                  round(median(r[phase]["renderer_working"] for r in runs) / MIB, 2))
            if public:
                print("各标签私有工作集 MiB", [round(median(r[phase]["window_working"][str(n)]
                                                       for r in runs) / MIB, 2) for n in range(1, 4)])
        before, after = ("visible", "hidden") if public else ("written", "frozen")
        if args.switch:
            before = SWITCHES[-1]
            print("每轮六次切换前台脚本应答中位数再取中位数 ms",
                  round(median(r["switch"]["median_script_ms"] for r in runs), 3))
            print("每轮切换采样最大驻留中位数（三渲染器）MiB",
                  round(median(r["switch"]["max_sampled_renderer_working"] for r in runs) / MIB, 2))
        released = [r[before]["renderer_working"] - r[after]["renderer_working"]
                    for r in runs]
        print("配对回收 MiB", round(median(released) / MIB, 2))
    finally:
        (folder / "summary.json").write_text(json.dumps(data, indent=2) + "\n", encoding="utf8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--harness", required=True, type=Path)
    parser.add_argument("--label", required=True, type=label)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3)
    parser.add_argument("--real", action="store_true",
                        help="联网访问 GitHub、Python.org 和 Wikipedia 英文首页，隐藏后按实际回执统计冻结")
    parser.add_argument("--switch", action="store_true",
                        help="联网实测三页六次前台切换，末尾全部隐藏 5 秒，不请求提前冻结")
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job")
    exe = str(args.browser.resolve(strict=True))
    if os.environ.get("VERVE_TEST_BROWSER_EXE") != exe:
        return subprocess.run([sys.executable, "-B", "-X", "utf8", *sys.argv],
                              env={**os.environ, "VERVE_TEST_BROWSER_EXE": exe},
                              timeout=45 * args.rounds + 5).returncode
    run(args)
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"冻结标签复测失败，{error}") from None
