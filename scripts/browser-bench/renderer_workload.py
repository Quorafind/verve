"""Windows Rune 本地多页资源对照。每个标签数都冷启一个临时窗口，逐轮交换先后顺序。

python -X utf8 -B scripts/browser-bench/renderer_workload.py --browser isolated.exe \
    --baseline local.exe --tabs 1 2 4 --rounds 2 --label workload
"""

import argparse
from contextlib import ExitStack
import ctypes as ct
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
from queue import Empty, Queue
import re
import secrets
from statistics import median
import subprocess
import sys
import threading
from time import perf_counter, sleep

import renderer_gallery as gallery
from renderer_background import background_windows
from github_home import JobAccounting, JobLimits, WindowsJob
from renderer_process import (
    TARGET, Handler, ThreadingHTTPServer, Windows, check, digest, handshake, phase_cpu, pixel, png_rows, sample_pixels,
)

IDLE = 2.25
SETTLE = 3.5  # 等待隐藏页的 3 秒画面回收窗口结束。
# 等待后台页自动冻结及回收，长短两组各自使用相同的脚本负载。
LONG_SETTLE = 35
LONG_IDLE = 12
LONG_EXTRA = LONG_SETTLE + LONG_IDLE - SETTLE - IDLE
MEMORY = ("private_bytes", "private_working_set_bytes")
SAMPLE_WAIT = 0.020
IMAGE_NOTE = (
    "映像诊断仅统计驻留且可共享的 PE 页。按文件身份和相对页号在目标进程间去重，"
    "多 PID 驻留是去重数的子集。此代理指标无法识别物理页号、树外共享或全部映射，"
    "不与私有工作集、系统池或显存相加。不可用时显示 –。含采样开销，单独诊断。"
)


def image_metrics(key="idle", label="静置"):
    return [
        (label + name, f"{key}.images.{field}", scale)
        for name, field, scale in (
            ("主映像去重驻留", "exe.union_bytes", 2**20),
            ("其他映像去重驻留", "dll.union_bytes", 2**20),
            ("映像去重驻留合计", "total.union_bytes", 2**20),
            ("其中多 PID 驻留", "total.shared_bytes", 2**20),
            ("映像采样 ms", "elapsed_ms", 1),
        )
    ]


class BrowserJob:
    """创建时加入匿名 Job，保留进程句柄供 Rune 握手和各阶段测量使用。"""

    def __init__(self, stack, folder, cmd, out, err, *, detached=False):
        self.api = WindowsJob()
        self.job = check(self.api.create_job(None, None))
        stack.callback(self.api.close, self.job)
        self.args = cmd
        self.started = perf_counter()
        main = self.api.spawn(self.job, folder, cmd, out, err, detached=detached)
        self.spawn_ms = round((perf_counter() - self.started) * 1000, 3)
        self.pid, self.handle = main.pid, main.process
        stack.callback(self.api.close, self.handle)
        if not detached and "--headless" not in cmd and "--check" not in cmd:
            stack.enter_context(background_windows(self.pid))
        self.returncode = None

    def poll(self):
        status = self.api.wait(self.handle, 0)
        if status == 258:
            return None
        if status != 0:
            raise ct.WinError(ct.get_last_error())
        code = ct.c_uint32()
        check(self.api.exit_code(self.handle, ct.byref(code)))
        self.returncode = code.value
        return self.returncode

    def wait(self, timeout):
        status = self.api.wait(self.handle, max(0, int(timeout * 1000)))
        if status == 258:
            raise subprocess.TimeoutExpired(self.args, timeout)
        if status != 0:
            raise ct.WinError(ct.get_last_error())
        return self.poll()

    def stats(self):
        usage, memory = JobAccounting(), JobLimits()
        for kind, info in ((1, usage), (9, memory)):
            check(self.api.query(self.job, kind, ct.byref(info), ct.sizeof(info), None))
        return {
            "process_count": usage.total, "active": usage.active,
            "cpu_ms": (usage.user + usage.kernel) / 10000,
            "user_ms": usage.user / 10000, "kernel_ms": usage.kernel / 10000,
            "peak_commit_bytes": memory.peak_job,
            "elapsed_ms": round((perf_counter() - self.started) * 1000, 3),
        }


CARDS = "".join(
    f'<article style="left:{22 + i % 6 * 148}px;top:{116 + i // 6 * 76}px">'
    f'<i style="background:{("#4864cf", "#c67836", "#157264")[i % 3]}"></i>'
    f'<b>Project {i + 1:03}</b><span>{(i * 37) % 100} tasks</span></article>'
    for i in range(108)
)
TEMPLATE = """<!doctype html><meta charset=utf-8><title>Page TAB</title>
<style>
body{margin:0;background:#ecf1f8;font:15px Arial;color:#1c3243}
h1{position:absolute;left:24px;top:14px;font-size:26px;margin:0}
#track{position:absolute;left:24px;top:64px;background:#c9d6e3;width:870px;height:32px}
#bar{background:#197859;width:64px;height:32px}
article{position:absolute;width:136px;height:64px;border-radius:6px;background:#fff}
i{display:block;height:10px;width:100%}
b,span{display:block;line-height:22px;padding-left:8px}
span{color:#556c83;font-size:13px}
</style><h1>Projects</h1><div id=track><div id=bar></div></div>CARDS
<script>
let clicks = 0, frame = 0;
const bar = document.getElementById('bar');
function advance() {
  bar.style.width = (64 + ++frame * 4) + 'px';
  if (frame < 120) requestAnimationFrame(advance);
  else document.title = 'Finished ' + frame;
}
document.addEventListener('click', () => {
  if (++clicks === 1) {
    fetch('ready-TAB').then(r => r.text()).then(command => {
      document.title = 'Armed TAB';
      if (command === 'run') {
        setTimeout(() => fetch('go').then(() => requestAnimationFrame(advance)), 6500);
      }
    });
  } else {
    fetch('done-' + frame + '-' + bar.style.width).then(() => document.title = 'Verified');
  }
});
</script>"""
HTML = TEMPLATE.replace("CARDS", CARDS)


def timed_fixture(scenario, long_idle):
    # 短测保持原始输入字节。长测仅顺延动画，静置期间无在途 HTTP 请求。
    template = TEMPLATE
    if long_idle:
        trigger = "requestAnimationFrame(advance)), 6500"
        if template.count(trigger) != 1:
            raise ValueError("未定位到唯一的动画定时器")
        template = template.replace(trigger, trigger.replace("6500", str(6500 + int(LONG_EXTRA * 1000))))
    if scenario == "gallery":
        return gallery.fixture(template)
    return template.replace("CARDS", CARDS), {}


class Workload(Handler):
    def do_GET(self):
        site = self.server
        if not self.path.startswith(site.prefix):
            return self.send_error(404)
        name = self.path.removeprefix(site.prefix)
        if name in site.pages:
            body = site.fixture.replace("TAB", name).encode()
            kind = "text/html"
        elif name in site.images:
            body, kind = site.images[name], "image/png"
        elif name in {"go", "done-120-544px"} or name in site.signals:
            release = threading.Event()
            site.events.put((name, perf_counter(), release))
            if not release.wait(20):
                return
            body = b"run" if name == f"ready-{site.pages[-1]}" else b"ok"
            kind = "text/plain"
        else:
            return self.send_error(404)
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def script(base, tabs, *, long_idle=False):
    steps = []
    t = 0.0

    def step(event, delay=0.10, **kwargs):
        nonlocal t
        t = round(t + delay, 3)
        steps.append({"t": t, "type": event, **kwargs})

    def wait(key):
        extra = LONG_EXTRA if long_idle and key == "page-title:Finished 120" else 0
        step("move", key=key, wait_s=43 + extra)

    for i in range(1, tabs + 1):
        if i > 1:
            step("click", key="new-tab", hold=0.025)
            wait("command-palette")
            step("key", name="Enter")
            wait("page-title:New Tab")
            step("click", key="address", hold=0.025)
            step("type", text=base + str(i), every=0.006)
            step("key", delay=0.42, name="Enter")
        wait(f"page-title:Page {i}")
        wait("page-ready")
        step("click", key="page-input", hold=0.025)
        wait(f"page-title:Armed {i}")
    wait("page-title:Finished 120")
    wait("page-ready")
    step("click", key="page-input", hold=0.025)
    wait("page-title:Verified")
    wait("page-ready")
    return steps, t + 0.2


def viewport_rect(rect):
    if (not isinstance(rect, list) or len(rect) != 4 or
            not all(type(n) in (int, float) and math.isfinite(n) for n in rect) or
            min(rect[:2]) < 0 or min(rect[2:]) <= 0):
        raise ValueError("Rune 视口坐标或大小无效")
    return rect


def compare_viewport(baseline, isolated, rect):
    """比较成对截图的整块网页 RGB。地址栏包含本轮临时端口，不能直接比较整窗。"""
    left, top, width, height = map(round, viewport_rect(rect))
    if not width or not height:
        raise ValueError("Rune 视口没有完整像素")

    def rows(png):
        for y, (row, channels) in enumerate(png_rows(png, left + width, top + height)):
            if y < top:
                continue
            cropped = row[left * channels:]
            if channels == 4:
                del cropped[3::4]
            yield cropped

    changed = maximum = outside = 0
    for old, new in zip(rows(baseline), rows(isolated), strict=True):
        if old == new:
            continue
        for i in range(0, len(old), 3):
            if old[i:i+3] == new[i:i+3]:
                continue
            delta = max(abs(old[j] - new[j]) for j in range(i, i+3))
            changed += 1
            maximum = max(maximum, delta)
            outside += delta > 3
    return dict(pixels=width * height, changed=changed, max_channel_delta=maximum, above_three=outside)


def confirm(folder, tabs, gallery_record=None):
    tree = json.loads((folder / "tree.json").read_bytes())
    nodes = {e.get("key"): e for e in tree["elements"]}
    expected = {f"tab-{i}" for i in range(1, tabs + 1)}
    actual = {k for k in nodes if k and re.fullmatch(r"tab-\d+", k)}
    if expected != actual or not {"page-title:Verified", "page-ready", f"viewport-{tabs}"} <= nodes.keys():
        raise ValueError(f"最终控件树或标签数异常，见 {folder}")
    rect = viewport_rect(nodes["viewport"]["rect"])
    left, top, width, height = map(round, rect)
    png = (folder / "window.png").read_bytes()
    # 最后一步条宽 544px。这两个点区分第 119 帧和第 120 帧。
    points = [(566, 80, [25, 120, 89]), (570, 80, [201, 214, 227])]
    if gallery_record is None:
        points.append((65, 121, [72, 100, 207]))
    else:
        gallery_record["image_coverage"], probes = gallery.probes(width, height)
        points.extend(probes)
    values = sample_pixels(png, [(left + x, top + y) for x, y, _ in points])
    for (x, y, expected), rgb in zip(points, values, strict=True):
        if any(abs(a - b) > 3 for a, b in zip(rgb, expected)):
            raise ValueError(f"网页内 ({x}, {y}) 为 {rgb}，预期 {expected}，见 {folder}")
    return rect, values


def cpu_totals(idle, before, after):
    """已回收页面的 CPU 只加一次。静置和动画之间的空档也纳入完整累计值。"""
    at_start = sum(before.values()) + idle["retired_cpu_ms"]
    at_end = sum(after.values()) + idle["retired_cpu_ms"]
    return {
        "gap_cpu_ms": round(at_start - idle["cumulative_cpu_ms"], 3),
        "cpu_ms": round(at_end - at_start, 3),
        "cumulative_cpu_ms": round(at_end, 3),
    }


def animation(win, active, site, process, deadline, idle, idle_end):
    _, go = handshake(site, process, "go", deadline)
    peaks = {}
    totals = {}
    maxima = {}
    stamps = []

    def observe():
        snapshot = {pid: win.memory_usage(h) for pid, h in active.items()}
        stamps.append(perf_counter())
        for pid, row in snapshot.items():
            high = peaks.setdefault(pid, {})
            for key, value in row.items():
                if value is not None:
                    high[key] = max(value, high.get(key, 0))
        for key in MEMORY:
            values = [row[key] for row in snapshot.values()]
            if None not in values and sum(values) > totals.get(key, -1):
                totals[key] = sum(values)
                # 保留同一轮逐进程明细，各个进程各自的峰值不能相加。
                maxima[key] = {"sample": len(stamps) - 1, "processes": snapshot}

    job_start = process.stats()
    observe()
    before = {pid: win.process_times(h) for pid, h in active.items()}
    started = perf_counter()
    go.set()
    while perf_counter() < deadline:
        try:
            signal, at, release = site.events.get(timeout=SAMPLE_WAIT)
            break
        except Empty:
            if process.poll() is not None:
                raise ValueError("动画完成前浏览器已退出")
            observe()
    else:
        raise TimeoutError("未收到 120 次 RAF 完成信号")
    try:
        if signal != "done-120-544px":
            raise ValueError(f"动画完成信号异常 {signal}")
        after = {pid: win.process_times(h) for pid, h in active.items()}
        observe()
        job_end = process.stats()
        if win.children(process.pid, Path(process.args[0])) != active.keys() - {process.pid}:
            raise ValueError("动画期间渲染进程集合发生变化")
        intervals = [1000 * (b - a) for a, b in zip(stamps, stamps[1:])]
        for point in maxima.values():
            point["relative_ms"] = round((stamps[point["sample"]] - started) * 1000, 3)
        return {
            "signal": signal, "elapsed_ms": round((at - started) * 1000, 3),
            **phase_cpu(before, after),
            **cpu_totals(idle, {pid: t.cpu_ms for pid, t in before.items()},
                         {pid: t.cpu_ms for pid, t in after.items()}),
            "gap_elapsed_ms": round((started - idle_end) * 1000, 3),
            "job_start": job_start, "job_end": job_end,
            "samples": len(stamps), "peak": totals, "peak_samples": maxima,
            "mean_sample_interval_ms": round(sum(intervals) / len(intervals), 3),
            "max_sample_interval_ms": round(max(intervals), 3),
            "processes": {
                pid: {**after[pid].since(before[pid]), "peak": peaks[pid]}
                for pid in active
            },
        }
    finally:
        release.set()


def live_documents(threads, tabs, parent, renderers, active):
    """只比较真实存活的文档。冻结页保留线程，已回收页即使有标签也不计入。"""
    live = {row["tab"]: row for row in threads}
    if (len(live) != len(threads) or tabs not in live or
            not set(live).issubset(range(1, tabs + 1))):
        raise ValueError("页面线程缺失、重复或标签编号越界")
    if renderers:
        expected = {ident["tab"]: (pid, ident["generation"]) for pid, ident in renderers.items()
                    if pid in active}
        if {k: (r["pid"], r["generation"]) for k, r in live.items()} != expected:
            raise ValueError("页面线程与已核对的渲染进程不一致")
    elif set(active) != {parent} or any(row["pid"] != parent for row in threads):
        raise ValueError("单进程页面线程不属于宿主")
    return sorted((k, r["generation"], r["tid"]) for k, r in live.items())


def run(win, exe, tabs, isolated, folder, record, *, fixture=HTML, images=None,
        image_stats=False, long_idle=False):
    from renderer_threads import documents

    folder.mkdir()
    with ExitStack() as stack:
        site = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Workload))
        site.prefix = "/" + secrets.token_hex(5) + "/"
        site.pages = [str(i) for i in range(1, tabs + 1)]
        site.signals = {f"ready-{i}" for i in site.pages}
        site.fixture, site.images = fixture, images or {}
        if images:
            site.signals.update(f"gallery-error-{i}" for i in site.pages)
        site.events = Queue()
        base = f"http://127.0.0.1:{site.server_port}{site.prefix}"
        threading.Thread(target=site.serve_forever, args=(0.05,), daemon=True).start()
        stack.callback(site.shutdown)
        events, at = script(base, tabs, long_idle=long_idle)
        path = folder / "script.json"
        path.write_text(json.dumps(events, indent=2), encoding="utf-8")
        cmd = [str(exe), "--cpu", "--in-memory", base + "1", "--scale", "1", "--size", "1200x800",
               "--script", str(path), "--at", f"{at:.2f}",
               "--tree", str(folder / "tree.json"), "--snap", str(folder / "window.png")]
        out = stack.enter_context((folder / "stdout.log").open("xb"))
        err = stack.enter_context((folder / "stderr.log").open("xb"))
        process = BrowserJob(stack, folder, cmd, out, err)
        deadline = process.started + 52 + (LONG_EXTRA if long_idle else 0)
        parent = process.pid
        handles = {parent: process.handle}
        record.update(parent_pid=parent, spawn_ms=process.spawn_ms, renderers={})
        try:
            for tab in range(1, tabs + 1):
                at, gate = handshake(site, process, f"ready-{tab}", deadline)
                try:
                    if tab == 1:
                        record["first_click_ms"] = round((at - process.started) * 1000, 3)
                    new = win.children(parent, exe) - handles.keys()
                    if len(new) != int(isolated):
                        raise ValueError(f"第 {tab} 页渲染进程数量不符 {new}")
                    if isolated:
                        pid = new.pop()
                        handle = check(win.open(0x100400, False, pid))  # 只读查询和等待，无终止权。
                        stack.callback(win.close, handle)
                        generation = win.identity(handle, exe, tab)
                        handles[pid] = handle
                        record["renderers"][pid] = {"tab": tab, "generation": generation}
                finally:
                    gate.set()

            # 空闲段仅前台有一个尚未到期的计时器，没有在途测试 HTTP。
            sleep(LONG_SETTLE if long_idle else SETTLE)
            active = {pid: h for pid, h in handles.items() if win.wait(h, 0) == 258}
            if parent not in active or win.children(parent, exe) != active.keys() - {parent}:
                raise ValueError("静置前进程集合异常")
            dropped = handles.keys() - active.keys()
            record["threads_start"] = documents(set(active))
            start = live_documents(record["threads_start"], tabs, parent, record["renderers"], active)
            record["live_documents"] = [[tab, gen] for tab, gen, _ in start]
            record["retired_tabs"] = sorted(set(range(1, tabs + 1)) - {row[0] for row in start})
            retired = 0
            for pid in dropped:
                cpu = win.process_times(handles[pid]).cpu_ms
                record["renderers"][pid]["retired_cpu_ms"] = cpu
                retired += cpu
            record["idle"] = win.sample(active, LONG_IDLE if long_idle else IDLE, retired)
            idle_end = perf_counter()
            record["idle"]["job_end"] = process.stats()
            record["threads_end"] = documents(set(active))
            end = live_documents(record["threads_end"], tabs, parent, record["renderers"], active)
            if start != end:
                raise ValueError("静置期间页面线程集合或文档代次变化")
            if image_stats:
                from renderer_images import memory
                record["idle"]["images"] = memory(set(active))
            if not site.events.empty():
                raise ValueError("计时器已触发，静置样本无效")
            record["animation"] = animation(win, active, site, process, deadline, record["idle"], idle_end)
            if process.wait(timeout=max(0.1, deadline - perf_counter())):
                raise ValueError(f"Rune 异常退出，见 {folder / 'stderr.log'}")
            until = perf_counter() + 3
            while (stats := process.stats())["active"]:
                if perf_counter() >= until:
                    raise TimeoutError("窗口关闭后仍有渲染进程存活")
                sleep(0.01)
            record["job"] = stats
            if stats["process_count"] != len(handles):
                raise ValueError("Job 进程总数与已核验的父子句柄数不一致，分段统计可能漏算")
        finally:
            if process.poll() is None:
                # 仅限本脚本直接创建并持有的临时窗口，无 PID 查找或子进程强制终止。
                check(win.terminate(process.handle, 1))
                process.wait(timeout=3)
    log = (folder / "stderr.log").read_text(encoding="utf-8", errors="replace")
    if first := re.search(r"rune: .*?first frame ([\d.]+) ms", log):
        record["rune_first_frame_ms"] = float(first[1])
    record["viewport_rect"], record["pixels"] = confirm(folder, tabs, record if images else None)
    print(f"{folder.name} 静置 {record['idle']['private_bytes'] / 2**20:.1f} MiB，"
          f"动画 CPU {record['animation']['cpu_ms']:.1f} ms", flush=True)


def metric_cells(rounds, key, scale):
    """单列各场景第一轮，保留全样本交错中位数和成对差。"""
    def values(mode):
        samples = []
        for pair in rounds:
            value = pair.get(mode, {})
            for field in key.split("."):
                value = value.get(field)
                if value is None:
                    return []
            samples.append(value / scale)
        return samples

    def center(samples):
        return f"{median(samples):.2f}" if samples else "–"

    new, old = values("isolated"), values("baseline")
    delta = [a - b for a, b in zip(new, old)]
    first = f"{center(new[:1])} / {center(old[:1])}"
    later = f"{center(new[1:])} / {center(old[1:])}"
    return [first, later, center(new), center(old), center(delta)]


def comparison_note(result):
    if result.get("baseline_renderer_process"):
        return "两版均启用独立渲染进程。隔离列为本次候选，对照列为基线。"
    return "隔离列为独立渲染进程，对照列为单进程。"


def report(result):
    settle, idle = (LONG_SETTLE, LONG_IDLE) if result.get("long_idle") else (SETTLE, IDLE)
    lines = [
        "# Rune 多标签资源对照", "",
        f"每轮按标签数独立启动内存窗口，交替交换先后。各页点击确认后等待 {settle:g} 秒，"
        f"静置 {idle:g} 秒，再在末页连续修改同一个进度条 120 次。"
        "动画耗时包含启动应答、RAF 调度、结束后的 Rune 点击与本机 HTTP 握手。"
        "计入浏览器和渲染进程的 CPU 时间，含 Rune 自动化，不含 Python 和回环服务。"
        "静置末和动画末累计 CPU 均含已回收进程。回调数不代表展示帧数。", "",
        "创建耗时覆盖启动 API 调用。Rune 首帧为其首个 UI 帧的自报耗时，不能代替整组 CPU。"
        "首击从开始创建进程算到第一份网页的 JS 点击请求抵达，早于后续标签打开。"
        "动画末累计 CPU 为静置末累计、等待动画的空档和动画三段之和。"
        "全程 Job 含截图与关闭，提交峰值由 Windows 跟踪，未将各进程峰值相加。", "",
        "下列内存单位为 MiB。私有工作集为独占驻留页，专用提交含非驻留页，二者不能相加。"
        "系统池用量单列。各 PID 的共享提交和总工作集不累加，以免重复计算共享页。"
        f"动画采样峰取各进程同轮样本之和的最大值。每次等候信号请求超时 {SAMPLE_WAIT * 1000:g} ms，"
        "实际间隔按采样完成时刻计算，受调度影响，可能遗漏短峰。峰值时间相对动画放行时刻，"
        "负数表示放行前的样本，最后一次采样在收到完成信号后，重复峰取第一次。", "",
        comparison_note(result) if "baseline" in result.get("sha256", {}) else "本次仅测独立渲染进程，未指定对照。",
        "首轮与后续列按隔离 / 对照排列。首轮指该标签数第一次运行，每次均新启进程，未清系统缓存。"
        "后续列只取剩余轮次的中位数。全样本列包括首轮，差值为每轮隔离版减对照版后取中位数。", "",
    ]
    if result.get("image_stats"):
        lines += [IMAGE_NOTE, ""]
    for tabs, rounds in result["runs"].items():
        lines += [f"## {tabs} 个标签（{len(rounds)} 轮）", "",
                  "| 指标 | 首轮 | 后续 | 全样本隔离 | 全样本对照 | 配对差值 |",
                  "|---|---:|---:|---:|---:|---:|"]
        for label, key, scale in [
            ("进程创建 ms", "spawn_ms", 1),
            ("Rune 首个 UI 帧自报耗时 ms", "rune_first_frame_ms", 1),
            ("第一页 JS 首击 ms", "first_click_ms", 1),
            ("静置末累计 CPU ms", "idle.cumulative_cpu_ms", 1),
            ("静置末 Job 累计峰值提交", "idle.job_end.peak_commit_bytes", 2**20),
            ("静置末 Job 用户态 CPU ms", "idle.job_end.user_ms", 1),
            ("静置末 Job 内核态 CPU ms", "idle.job_end.kernel_ms", 1),
            ("静置 CPU ms", "idle.cpu_ms", 1),
            ("静置专用提交", "idle.private_bytes", 2**20),
            ("静置私有工作集", "idle.private_working_set_bytes", 2**20),
            ("静置分页池", "idle.paged_pool_bytes", 2**20),
            ("静置非分页池", "idle.nonpaged_pool_bytes", 2**20),
            *(image_metrics() if result.get("image_stats") else []),
            ("空档 CPU ms", "animation.gap_cpu_ms", 1),
            ("空档耗时 ms", "animation.gap_elapsed_ms", 1),
            ("动画 CPU ms", "animation.cpu_ms", 1),
            ("动画耗时 ms", "animation.elapsed_ms", 1),
            ("动画末整树累计 CPU ms", "animation.cumulative_cpu_ms", 1),
            ("动画采样峰值专用提交", "animation.peak.private_bytes", 2**20),
            ("动画采样峰值私有工作集", "animation.peak.private_working_set_bytes", 2**20),
            ("提交采样峰出现时间 ms", "animation.peak_samples.private_bytes.relative_ms", 1),
            ("平均采样间隔 ms", "animation.mean_sample_interval_ms", 1),
            ("最长采样间隔 ms", "animation.max_sample_interval_ms", 1),
            ("动画放行前 Job 累计峰值提交", "animation.job_start.peak_commit_bytes", 2**20),
            ("动画末 Job 累计峰值提交", "animation.job_end.peak_commit_bytes", 2**20),
            ("全程 Job 峰值提交", "job.peak_commit_bytes", 2**20),
            ("全程 Job 用户态 CPU ms", "job.user_ms", 1),
            ("全程 Job 内核态 CPU ms", "job.kernel_ms", 1),
            ("全程 Job CPU ms", "job.cpu_ms", 1),
        ]:
            cells = metric_cells(rounds, key, scale)
            lines.append(f"| {label} | " + " | ".join(cells) + " |")
        counts = [len(p["isolated"]["idle"]["processes"]) - 1 for p in rounds]
        live = [len(p["isolated"]["live_documents"]) for p in rounds]
        lines += ["", f"各轮静置保留文档数（含冻结）为 {live}。隔离版存活渲染进程数为 {counts}。"
                  "按文档线程的标签和代次核对静置首尾及对应版本，详见 summary.json。", ""]
        comparisons = [p["isolated"]["viewport_diff"] for p in rounds if "viewport_diff" in p["isolated"]]
        if comparisons:
            delta = max(d["max_channel_delta"] for d in comparisons)
            changed = sum(d["changed"] for d in comparisons)
            total = sum(d["pixels"] for d in comparisons)
            lines += [f"整块网页视口共比较 {total} 像素，{changed} 像素有差异，RGB 最大通道差为 {delta}。", ""]
    if "gallery" in result:
        lines[2:2] = ["每页使用九张 292×200 的本地 PNG。检查全部图片的加载状态和原始尺寸后开始点击，"
                      "末页截图检查每张图片两处像素，要求图片完整可见并覆盖至少 70% 网页视口。", ""]
    return "\n".join(lines)


def baseline_option(parser):
    parser.add_argument("--baseline-renderer-process", action="store_true",
                        help="对照程序也启用了独立渲染进程，默认要求对照为单进程")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", type=Path, required=True, help="启用 renderer-process 的 Rune")
    parser.add_argument("--baseline", type=Path, help="Rune 对照程序")
    baseline_option(parser)
    parser.add_argument("--tabs", nargs="+", type=int, choices=range(1, 9), default=[1, 2, 4])
    parser.add_argument("--scenario", choices=("cards", "gallery"), default="cards")
    parser.add_argument("--image-stats", action="store_true", help="静置末额外采集 PE 映像驻留诊断")
    parser.add_argument("--long-idle", action="store_true", help="等待 35 秒后静置采样 12 秒")
    parser.add_argument("--rounds", type=int, choices=range(1, 11))
    parser.add_argument("--label", default=datetime.now(timezone.utc).strftime("workload-%Y%m%dT%H%M%S-%fZ"))
    args = parser.parse_args()
    if args.baseline_renderer_process and not args.baseline:
        parser.error("--baseline-renderer-process 需要 --baseline")
    if os.name != "nt" or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}", args.label):
        parser.error("请在 Windows 上使用 1 至 64 位字母数字、下划线或连字符名称")
    variants = {"isolated": args.browser.resolve(strict=True)}
    if args.baseline:
        variants["baseline"] = args.baseline.resolve(strict=True)
    folder = TARGET / args.label
    folder.mkdir(parents=True, exist_ok=False)
    print(folder, flush=True)
    fixture, images = timed_fixture(args.scenario, args.long_idle)
    (folder / "fixture.html").write_text(fixture, encoding="utf-8")
    hashes = {name: digest(path) for name, path in variants.items()}
    result = {"status": "incomplete", "sha256": hashes, "long_idle": args.long_idle,
              "baseline_renderer_process": args.baseline_renderer_process,
              "fixture_sha256": digest(folder / "fixture.html"),
              "sample_wait_ms": SAMPLE_WAIT * 1000, "image_stats": args.image_stats, "runs": {}}
    if images:
        for name, data in images.items():
            (folder / name).write_bytes(data)
        result["scenario"] = args.scenario
        result["gallery"] = {"sha256": {name: digest(folder / name) for name in images},
                             "bytes": sum(map(len, images.values()))}
    win = Windows()
    try:
        for tabs in dict.fromkeys(args.tabs):
            rounds = result["runs"][tabs] = []
            reference = None
            live = None
            for index in range(args.rounds or len(variants)):
                pair = {}
                rounds.append(pair)
                for mode in reversed(variants) if index % 2 else variants:
                    run_dir = folder / f"tabs-{tabs}-{index + 1:02}-{mode}"
                    row = pair[mode] = {}
                    isolated = mode == "isolated" or args.baseline_renderer_process
                    run(win, variants[mode], tabs, isolated, run_dir, row,
                        fixture=fixture, images=images, image_stats=args.image_stats, long_idle=args.long_idle)
                    observed = row["viewport_rect"], row["pixels"]
                    if reference is not None and observed != reference:
                        raise ValueError(f"同场景视口或截图采样不一致，见 {run_dir}")
                    reference = observed
                    if live is not None and row["live_documents"] != live:
                        raise ValueError(f"同场景存活文档或代次不一致，见 {run_dir}")
                    live = row["live_documents"]
                if "baseline" in pair:
                    # 两个 Job 都结束后才解码整张图，核对开销不进入浏览器计数。
                    images_by_mode = [(folder / f"tabs-{tabs}-{index + 1:02}-{mode}" / "window.png").read_bytes()
                                      for mode in ("baseline", "isolated")]
                    diff = compare_viewport(*images_by_mode, pair["isolated"]["viewport_rect"])
                    pair["isolated"]["viewport_diff"] = diff
                    if diff["above_three"]:
                        raise ValueError(f"第 {index + 1} 轮 {tabs} 页网页视口像素差超出容差，见 {folder}")
        if any(digest(path) != hashes[name] for name, path in variants.items()):
            raise ValueError("测量期间二进制发生变化")
        (folder / "report.md").write_text(report(result), encoding="utf-8")
        result["status"] = "complete"
    except Exception as error:
        result["error"] = str(error)
        raise
    finally:
        (folder / "summary.json").write_text(
            json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8",
        )


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        sys.exit(str(error))
