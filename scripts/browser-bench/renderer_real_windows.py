"""用公开页面复测 GPUI Electron 三窗口，按进程核对恢复、内存和 CPU。"""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from github_home import label
from renderer_process import Windows
from renderer_windows import comparison_note, graphical_baseline_option, run, sampled_pids
from renderer_workload import metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = dict(visible=3, hidden=3, idle=3, awake=3, closed=1)
SITES = (
    ("GitHub", "https://github.com/"),
    ("Python", "https://www.python.org/"),
    ("Wikipedia", "https://en.wikipedia.org/wiki/Main_Page"),
)
MIB = 2**20


def page_checks(output, phase, keep_github=False):
    records = re.findall(rb"(?m)^VERVE_PAGE " + phase.encode() + rb" (\d+) (.+)$", output)
    if [int(i) for i, _ in records] != [0, 1, 2]:
        raise ValueError(f"{phase} 页面核验不完整")
    pages = {}
    for (name, url), (index, raw) in zip(SITES, records, strict=True):
        page = json.loads(raw)
        if (page["url"] != url or name not in page["title"] or page["state"] != "complete"
                or page["elements"] < 200 or page["links"] < 50 or page["scripts"] < 1
                or page["loaded"] < 1 or page["loaded"] > page["images"] or page["pixels"] < 1024):
            raise ValueError(f"{phase} {name} 网页未通过内容校验 {page}")
        unchanged = phase == "visible" or (keep_github and index == b"0")
        if page["draft"] is not True or page["changes"] != ([] if unchanged else [True, False]):
            raise ValueError(f"{phase} {name} 草稿、选区或可见性变化不符 {page}")
        pages[str(int(index) + 1)] = page
    return pages


def cpu_sample(pids, previous):
    # measure 同步核对 Job 成员。再用创建时间检查未发生 PID 复用。
    win = Windows()
    samples = {}
    for i, pid in enumerate(pids):
        key = str(i)
        handle = win.open(0x100400, False, pid)
        if not handle:
            raise ValueError(f"无法读取 PID {pid} 的 CPU")
        try:
            t = win.process_times(handle)
            if win.wait(handle, 0) != 258:
                raise ValueError(f"PID {pid} 已退出")
        finally:
            win.close(handle)
        start = previous.get(key)
        if start and (start["created"] != t.created or start["total_ms"] > t.cpu_ms):
            raise ValueError(f"PID {pid} 计数回退或对应进程发生变化")
        samples[key] = dict(created=t.created, total_ms=t.cpu_ms,
                            cpu_ms=t.cpu_ms - (start["total_ms"] if start else 0))
    return samples


def observe(phase, rows, output, keep_github=False):
    row = rows[phase]
    row["keep_github"] = keep_github
    pids = sampled_pids(phase, row)
    i = list(STAGES).index(phase)
    previous = rows[list(STAGES)[i - 1]] if i else {}
    row["cpu"] = cpu_sample(pids, previous.get("cpu", {}))
    row["cpu_ms"] = row["job"]["cpu_ms"] - previous.get("job", {}).get("cpu_ms", 0)
    row["window_private"] = {
        str(index): row["members"][pid][0] for index, pid in enumerate(pids[1:], 1)
    }
    if phase == "idle":
        for key in ("working", "private"):
            row["released_" + key] = rows["visible"][key] - row[key]
    if phase in ("visible", "awake"):
        row["pages"] = page_checks(output, phase, keep_github)
    if phase == "visible":
        loaded = re.findall(rb"(?m)^VERVE_LOADED (\d+) (\d+)\r?$", output)
        if sorted(int(k) for k, _ in loaded) != [0, 1, 2]:
            raise ValueError("缺少网页加载完成记录")
        for k, elapsed in loaded:
            row["pages"][str(int(k) + 1)]["load_ms"] = int(elapsed)
    if phase == "awake":
        elapsed = re.findall(rb"(?m)^VERVE_AWAKE_MS (\d+)\r?$", output)
        if len(elapsed) != 1:
            raise ValueError("缺少恢复应答时间")
        row["resume_ms"] = int(elapsed[0])
        for key, page in row["pages"].items():
            old = rows["visible"]["pages"][key]
            if page["title"] != old["title"] or page["loaded"] < old["loaded"] or page["pixels"] < old["pixels"]:
                raise ValueError(f"第 {key} 窗恢复后标题变化或已加载图片减少")


def report(pairs, graphical=True):
    keep = pairs[0]["baseline"]["visible"]["keep_github"]
    single = len(set(pairs[0]["baseline"]["visible"]["pids"])) == 1
    if any(run["visible"]["keep_github"] != keep for pair in pairs for run in pair.values()):
        raise ValueError("不能混用全部隐藏与保留前台的样本")
    action = "保持 GitHub 可见，隐藏另两窗" if keep else "全部隐藏"
    lines = [
        "# Electron GPUI 三窗公开网页复测", "",
        *comparison_note(single),
        "新建独立配置，同时打开 GitHub、Python.org、Wikipedia 英文首页，窗口均为 900 × 600。",
        "保留站点脚本和动画。加载完成后静置 3 秒，再写入本地草稿并检查内容。"
        f"{action}后在 2.5 秒、5.45 秒取样，显示并核对后再等 1.5 秒，最后关回 GitHub 单窗。",
        "每个页面记录最终 URL、标题、DOM、脚本标签数、有自然尺寸且 complete 的 img 数及像素和，"
        "它们不能证明脚本均执行成功或推算解码缓存。校验草稿、选区、原文档及可见性事件。",
        "阶段 CPU 为距上次采样的累计差，含采样标记后的 450 ms 等待。整树含宿主和已退出进程。"
        "恢复耗时含三窗页面脚本应答，不能等同于首帧。私有工作集不含共享页。"
        "取各版中位数和配对差中位数，动态页面与网络负载会波动。", "",
        "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|",
    ]

    def add(title, metric, key, scale=1, *, host_only=False):
        _, _, new, old, delta = metric_cells(pairs, key, scale)
        if single and host_only:
            old = delta = "–"
        lines.append(f"| {title} | {metric} | {old} | {new} | {delta} |")

    for phase, title in zip(STAGES, ("显示", "隐藏", "隐藏静置", "恢复", "仅剩首窗"), strict=True):
        for key, label_text in (("working", "私有工作集"), ("private", "专用提交")):
            add(title, f"整树{label_text} MiB", f"{phase}.{key}", MIB)
            host = "host_working" if key == "working" else "host"
            add(title, f"宿主{label_text} MiB", f"{phase}.{host}", MIB, host_only=True)
            for i, (name, _) in enumerate(SITES[:STAGES[phase]], 1):
                add(title, f"{name} {label_text} MiB", f"{phase}.window_{key}.{i}", MIB)
            if phase == "idle":
                add(title, f"整树回收{label_text} MiB", f"idle.released_{key}", MIB)
        add(title, "整树 CPU ms", f"{phase}.cpu_ms")
        add(title, "宿主 CPU ms", f"{phase}.cpu.0.cpu_ms", host_only=True)
        for i, (name, _) in enumerate(SITES[:STAGES[phase]], 1):
            add(title, f"{name} CPU ms", f"{phase}.cpu.{i}.cpu_ms")
            if phase == "visible":
                for key, what in (("load_ms", "加载 ms"), ("elements", "元素"),
                                  ("scripts", "脚本标签"), ("loaded", "已加载图片"), ("pixels", "图片像素")):
                    add(title, f"{name} {what}", f"{phase}.pages.{i}.{key}")
        if phase == "awake":
            add(title, "三窗应答 ms", "awake.resume_ms")
    add("全程", "Job 提交峰值 MiB", "job.peak_commit_bytes", MIB)
    add("全程", "Job CPU ms", "job.cpu_ms")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3)
    parser.add_argument("--label", required=True, type=label)
    parser.add_argument("--keep-github", action="store_true", help="保持 GitHub 窗口可见，只隐藏另两窗")
    graphical_baseline_option(parser)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job 和 GPUI 图形窗口")
    mode = str(int(args.keep_github))
    if os.environ.get("VERVE_BENCH_KEEP_GITHUB") != mode:
        raise SystemExit(subprocess.run([sys.executable, "-B", "-X", "utf8", *sys.argv],
                         env={**os.environ, "VERVE_BENCH_KEEP_GITHUB": mode},
                         timeout=90 * args.rounds + 10).returncode)

    def capture(phase, rows, output):
        if b"VERVE_KEEP_GITHUB " + mode.encode() not in output.splitlines():
            raise ValueError("图形窗口的可见性配置不符")
        observe(phase, rows, output, args.keep_github)

    run(args, app=APP, stages=STAGES, observe=capture, summarize=report)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"真实网页窗口复测失败，{error}") from None
