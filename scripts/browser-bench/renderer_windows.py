"""在 Windows Job 中核对 Verve Electron 多窗口的宿主、渲染进程和退出。"""

import argparse
from contextlib import ExitStack
import ctypes as ct
from ctypes import wintypes as wt
import json
import os
from pathlib import Path
import re
import subprocess
from time import perf_counter, sleep, time_ns

from github_home import digest, label
from renderer_process import TARGET, Windows, api
from renderer_samples import job_pids, memory
from renderer_gpu import memory as gpu_memory
from renderer_workload import BrowserJob, baseline_option, metric_cells

APP = Path(__file__).resolve().with_suffix(".js")
STAGES = {"first": 1, "two": 2, "six": 6, "six_idle": 6, "closed": 1, "closed_idle": 1}
MARK = re.compile(rb"(?m)^VERVE_WINDOWS ([a-z_]+) (\d+(?: \d+)+)\r?\n")


def graphical_baseline_option(parser):
    parser.add_argument("--baseline-single-process", action="store_false", dest="baseline_renderer_process",
                        help="基线使用单进程程序，候选仍为独立渲染。默认两版均为独立渲染")
    parser.add_argument("--gpu-memory", action="store_true",
                        help="单独诊断各进程的 GPU 计数，在每个阶段采样，勿用于计时对照")
    parser.set_defaults(graphical=True)


def sampled_pids(phase, row):
    """check_stage 已核对模式，单进程只有一份工作集和 CPU 计数。"""
    pids = list(dict.fromkeys(row["pids"]))
    if row["working"] is None or (len(pids) > 1 and row["renderer_working"] is None):
        raise ValueError(f"{phase} 缺少实际驻留数据")
    return pids


def comparison_note(single):
    if not single:
        return []
    return ["基线为单进程，候选为独立渲染。单进程的文档与宿主共用计数，"
            "只比较整树资源。宿主和逐窗分项无法拆分，基线与配对差以 – 标示。", ""]


def check_stage(phase, pids, host, previous, isolated, stages=STAGES):
    """不接受跨阶段替换存活页面、共享 PID 或隐式回退。"""
    count = stages[phase]
    if len(pids) != count + 1 or pids[0] != host or min(pids) <= 0:
        raise ValueError(f"{phase} 窗口或宿主 PID 不符")
    if len(set(pids)) != (len(pids) if isolated else 1):
        raise ValueError(f"{phase} 渲染模式与实际进程不符")
    overlap = min(len(previous), len(pids))
    if pids[:overlap] != previous[:overlap]:
        raise ValueError(f"{phase} 存活窗口更换了进程")


def working_sets(row):
    """按窗口顺序拆分私有工作集。JSON 中的成员 PID 键是字符串。"""
    pids = row["pids"]
    ws = {int(pid): values[1] for pid, values in row["members"].items()}
    if len(pids) < 2 or set(ws) != set(pids) or len(ws) not in (1, len(pids)):
        raise ValueError("窗口 PID 与采样成员不一致")
    working = sum(ws.values()) if None not in ws.values() else None
    if "working" in row and row["working"] != working:
        raise ValueError("整树私有工作集与成员之和不一致")
    # 线程版的文档都在宿主内，无法分摊工作集。缺失一项时只保留其余单项。
    windows = {str(i): ws[pid] for i, pid in enumerate(pids[1:], 1) if pid != pids[0]}
    renderers = sum(windows.values()) if windows and None not in windows.values() else None
    return dict(working=working, host_working=ws[pids[0]], renderer_working=renderers, window_working=windows)


def per_added(run):
    """同一进程树的一窗和六窗相减，再按新增的五窗平均，允许宿主空闲回收造成负值。"""
    delta = {}
    added = STAGES["six"] - STAGES["first"]
    for key in ("working", "host_working", "renderer_working"):
        first, six = run["first"].get(key), run["six"].get(key)
        delta[key] = None if first is None or six is None else (six - first) / added
    return delta


def snapshot(win, member, job, pids, *, gpu=False):
    expected = set(pids)
    if set(job_pids(job.api, job.job)) != expected:
        return None
    # 线程版的多个窗口会报告相同 PID，只读取一次。
    values = {pid: memory(win, member, job.job, [pid]) for pid in sorted(expected)}
    if any(v is None for v in values.values()) or set(job_pids(job.api, job.job)) != expected:
        return None
    stats = job.stats()
    if stats["active"] != len(expected):
        return None
    row = dict(pids=pids, members=values, host=values[job.pid][0],
               private=sum(v[0] for v in values.values()), job=stats)
    if os.environ.get("VERVE_FRAME_TRACE") == "1":
        # 与工作线程 send_us 同为 Unix 微秒。记录采样点，不推断页面已呈现。
        row["trace_time_us"] = time_ns() // 1000
    if gpu:
        # 额外的 PDH 查询会影响计时。驱动计数与工作集分开保留，缺失项不当成零。
        row["gpu"] = gpu_memory(expected)
        if set(job_pids(job.api, job.job)) != expected:
            return None
    row.update(working_sets(row))
    return row


def measure(folder, exe, isolated, graphical, *, app=None, stages=STAGES, observe=None, command=None, gpu=False):
    folder.mkdir()
    win = Windows()
    member = api(ct.WinDLL("kernel32", use_last_error=True), "IsProcessInJob", wt.BOOL,
                 wt.HANDLE, wt.HANDLE, ct.POINTER(wt.BOOL))
    cmd = command
    if cmd is None:
        cmd = [str(exe)]
        if not graphical:
            cmd.append("--headless")
        cmd.extend([str(app or APP), "--user-data-dir=" + str(folder.resolve() / "profile")])
    result = {}
    path = folder / "out.txt"
    with ExitStack() as stack:
        out = stack.enter_context(path.open("xb"))
        err = stack.enter_context((folder / "err.txt").open("xb"))
        # Rust 控制台测试宿主不需要控制台。避免为它启动 conhost，仍严格核对全部成员。
        job = BrowserJob(stack, folder, cmd, out, err, detached=command is not None)
        deadline = perf_counter() + 45
        previous = []
        for index, phase in enumerate(stages):
            while job.poll() is None and perf_counter() < deadline:
                marks = MARK.findall(path.read_bytes())
                if len(marks) > index:
                    if len(marks) != index + 1 or marks[index][0].decode() != phase:
                        raise ValueError(f"{folder.name} 无法确认阶段 {phase}")
                    pids = list(map(int, marks[index][1].split()))
                    check_stage(phase, pids, job.pid, previous, isolated, stages)
                    data = snapshot(win, member, job, pids, gpu=gpu)
                    if data is not None:
                        output = path.read_bytes()
                        if MARK.findall(output) != marks:
                            raise ValueError(f"{folder.name} 采样期间已离开 {phase} 阶段")
                        result[phase] = data
                        if observe:
                            observe(phase, result, output)
                        previous = pids
                        break
                sleep(0.015)
            else:
                raise ValueError(f"{folder.name} 无法读到完整的 {phase} 样本")
        if job.wait(timeout=max(0, deadline - perf_counter())) != 0:
            raise ValueError(f"{folder.name} 程序退出异常")
        while job.stats()["active"] and perf_counter() < deadline:
            sleep(0.02)
        stats = result["job"] = job.stats()
        if stats["active"] or stats["process_count"] != (max(stages.values()) + 1 if isolated else 1):
            raise ValueError(f"{folder.name} 进程总数或退出状态不符")
    if stages == STAGES:
        result["per_added"] = per_added(result)
    return result


def report(pairs, graphical=False):
    def enrich(run):
        # 能直接重放已有样本，不为无法拆分的旧读数推算工作集。
        out = run.copy()
        for phase in STAGES:
            row = run[phase]
            if "members" in row and "pids" in row:
                out[phase] = {**row, **working_sets(row)}
        out["per_added"] = per_added(out)
        return out

    pairs = [{role: enrich(run) for role, run in pair.items()} for pair in pairs]
    mode = "GPUI" if graphical else "headless"
    lines = [f"# Electron 隐藏窗口复测（{mode}）", "",
             "默认窗口配置，900 × 600，50 个段落。六窗后保留第一窗。静置 2.8 秒期间不在页面执行脚本。",
             "各列取中位数，差值按轮计算。整树已包含宿主，提交峰值来自最终 Job，阶段为时点读数。",
             "每新增一窗按同轮六窗减一窗再除以五。私有工作集不含共享页。"
             "窗口按创建顺序列出，线程版无法单列渲染进程，缺失项以 – 标记。", "",
             "| 阶段 | 指标 | 基线 | 候选 | 配对差 |", "|---|---|---:|---:|---:|"]

    def add(stage, name, key, scale):
        _, _, after, before, delta = metric_cells(pairs, key, scale)
        lines.append(f"| {stage} | {name} | {before} | {after} | {delta} |")

    resident = [("working", "整树私有工作集"), ("host_working", "宿主私有工作集"),
                ("renderer_working", "渲染进程合计私有工作集")]
    for phase, title in zip(STAGES, ("一窗", "两窗", "六窗", "六窗静置", "关回一窗", "一窗静置"), strict=True):
        for key, name in [("private", "整树专用提交"), ("host", "宿主专用提交"), *resident]:
            add(title, name + " MiB", phase + "." + key, 2**20)
        for index in range(1, STAGES[phase] + 1):
            add(title, f"第 {index} 窗渲染进程私有工作集 MiB", f"{phase}.window_working.{index}", 2**20)
    for key, name in resident:
        add("每新增一窗", name + " MiB", "per_added." + key, 2**20)
    add("全程", "Job 提交峰值 MiB", "job.peak_commit_bytes", 2**20)
    add("全程", "Job CPU ms", "job.cpu_ms", 1)
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", required=True, type=Path)
    parser.add_argument("--browser", required=True, type=Path)
    parser.add_argument("--label", required=True, type=label)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=4)
    parser.add_argument("--graphical", action="store_true", help="使用 GPUI 图形宿主，窗口仍保持隐藏")
    baseline_option(parser)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job")
    run(args)


def run(args, *, app=APP, stages=STAGES, observe=None, summarize=report):
    """两种窗口场景共用交替顺序、PID 和 Job 核验。每个场景只打开一组窗口，最后关回首窗。"""
    variants = {"baseline": args.baseline.resolve(strict=True), "isolated": args.browser.resolve(strict=True)}
    folder = TARGET / args.label
    folder.mkdir(parents=True)
    runs = []

    def hashes():
        return {k: digest(p) for k, p in {**variants, "app": app}.items()}

    gpu = getattr(args, "gpu_memory", False)
    data = dict(gpu_memory=gpu, status="incomplete", sha256=hashes(), runs=runs, graphical=args.graphical,
                baseline_renderer_process=args.baseline_renderer_process)
    try:
        for i in range(args.rounds):
            pair = {}
            runs.append(pair)
            for key in reversed(variants) if i % 2 else variants:
                name = f"{i+1:02}-{key}"
                print(folder / name, flush=True)
                isolated = key == "isolated" or args.baseline_renderer_process
                pair[key] = measure(folder / name, variants[key], isolated, args.graphical,
                                    app=app, stages=stages, observe=observe, gpu=gpu)
        if data["sha256"] != hashes():
            raise ValueError("测量期间程序或负载发生改变")
        note = "本次含 GPU 诊断采样，按 PID 的驱动计数见 summary.json，勿作计时对照。\n\n" if gpu else ""
        (folder / "report.md").write_text(note + summarize(runs, args.graphical), encoding="utf8")
        data["status"] = "complete"
    finally:
        (folder / "summary.json").write_text(json.dumps(data, indent=2) + "\n", encoding="utf8")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"窗口复测失败，{error}") from None
