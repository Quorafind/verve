"""Windows GPUI 临时窗口复测，需要同目录、启用 devtools 的 verve-console.exe。

python -B scripts/browser-bench/renderer_desktop.py --browser isolated.exe \
    --baseline local.exe --tabs 1 2 4 --rounds 2 --label desktop

每组独立冷启。仅用仓库控制台操作窗口，静置期间不发送命令。分段墙钟包括
控制台往返，Job CPU 和峰值只含浏览器及其后代。多页默认测试隔离版强制结束渲染进程，
对照版通过 CLI 关页。加 --normal-close 后两版均通过 CLI 正常关页。
"""

import argparse
from contextlib import ExitStack
import ctypes as ct
from ctypes import wintypes as wt
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
from queue import Queue
import re
import secrets
import subprocess
import tempfile
import threading
from time import perf_counter, sleep

from renderer_desktop_fixture import fixture
from renderer_process import TARGET, ThreadingHTTPServer, Windows, api, check, digest
from renderer_workload import (
    BrowserJob, IDLE, IMAGE_NOTE, LONG_IDLE, LONG_SETTLE, SETTLE, Workload, animation,
    image_metrics, metric_cells,
)


RECLAIM = 6  # 长驻组在关页后额外留出正常回收的时间。


def page(index):
    return f"""<!doctype html><meta charset="utf-8"><title>Desktop {index}</title>
<style>body{{padding:24px;background:#eaf2ff}}button{{width:196px;height:64px}}</style>
<button aria-label="Page{index}-0">Count</button>
<script>
const button = document.querySelector("button");
let clicks = 0;
button.addEventListener("click", () => {{
  const label = "Page{index}-" + ++clicks;
  button.setAttribute("aria-label", label);
  button.textContent = label;
}});
</script>""".encode()


def input_data(scenario, tabs):
    return (page("TAB").decode("utf-8"), {}) if scenario == "button" else fixture(scenario, tabs)


def fixture_hash(template, images, tabs):
    digest = hashlib.sha256()
    for i in range(1, tabs + 1):
        digest.update(template.replace("TAB", str(i)).encode())
    for name, data in sorted(images.items()):
        digest.update(name.encode())
        digest.update(hashlib.sha256(data).digest())
    return digest.hexdigest()


class ValidationError(ValueError):
    """只允许脚本内预定义的固定诊断信息。"""


def require(ok, message):
    if not ok:
        raise ValidationError(message)


TAB_STATES = {"live", "loading", "audible", "frozen", "discarded"}


def parse_tabs(report):
    """只取数值身份和白名单内的状态，避免记录标题、地址和控制台原文。"""
    lines = report.splitlines()
    header = lines and re.match(r"tabs=(\d+) active=(\d+) ", lines[0])
    require(header and int(header[1]) == len(lines) - 1, "标签列表格式异常")
    active = int(header[2])
    ids, states = [], {}
    for index, line in enumerate(lines[1:]):
        row = re.match(r"([ *])\[(\d+)\] id=(\d+) state=(\w+) ", line)
        require(row and int(row[2]) == index and (row[1] == "*") == (index == active),
                "标签索引或前台标记不一致")
        ids.append(int(row[3]))
        require(row[4] in TAB_STATES, "标签生命周期状态无效")
        states[ids[-1]] = row[4]
    require(active < len(ids) and len(set(ids)) == len(ids), "标签 ID 或焦点异常")
    return ids, ids[active], states


def discarded_tabs(states):
    return {tab for tab, status in states.items() if status == "discarded"}


def button(frame, label):
    for item in frame["elements"]:
        if item["tag"] != "button" or item["label"] != label or item.get("disabled"):
            continue
        point = item.get("window_click")
        if point is None:
            continue
        require(isinstance(point, list) and len(point) == 2 and
                all(type(v) in (float, int) and math.isfinite(v) for v in point), "点击坐标无效")
        ids = (frame["tab_id"], frame["generation"], item["node"])
        require(all(type(v) is int and v >= 0 for v in ids), "点击身份无效")
        return (*ids, *point)


def geometry(frame):
    viewport, scale = frame.get("viewport"), frame.get("scale")
    require(isinstance(viewport, list) and len(viewport) == 2 and
            all(type(v) in (int, float) and math.isfinite(v) and v > 0 for v in (*viewport, scale)),
            "页面缺少有效的视口或缩放值")
    return dict(viewport=viewport, scale=scale)


class Control:
    def __init__(self, process, console, path):
        self.process, self.console, self.path = process, console, path
        self.deadline = process.started + 50
        self.observations = {}
        self.timings = []

    def remaining(self):
        left = self.deadline - perf_counter()
        if left <= 0:
            raise ValidationError("窗口场景超时")
        return left

    def command(self, *args, observe=False):
        require(self.process.poll() is None, "窗口提前退出")
        # 仅记操作种类、相对时间与是否成功，不记录参数、端点、令牌或响应。
        start = perf_counter()
        event = dict(action=args[0], start_ms=round((start - self.process.started) * 1000, 3))
        self.timings.append(event)
        # 授权文件仅交给同目录控制台，既不读取文件也不回显命令结果。
        try:
            result = subprocess.run(
                [self.console, "--ctl", self.path, *map(str, args)], cwd=self.path.parent,
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                timeout=min(8, self.remaining()), creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
            )
            event["status"] = "error" if result.returncode else "ok"
        except subprocess.TimeoutExpired:
            event["status"] = "timeout"
            # 冷启动时首个只读查询可能赶在窗口就绪前。仅重试观察，绝不重放输入。
            if observe and args[0] == "elements":
                return None
            raise
        finally:
            event["elapsed_ms"] = round((perf_counter() - start) * 1000, 3)
        if result.returncode and observe:
            return None
        require(result.returncode == 0, "控制命令失败")
        response = result.stdout.decode("utf-8")
        require(observe or response.startswith("OK "), "控制操作未确认")
        return response

    def wait_for(self, probe, message):
        end = perf_counter() + min(18, self.remaining())
        while perf_counter() < end:
            value = probe()
            if value is not None:
                return value
            sleep(0.08)
        raise ValidationError(message)

    def observe(self, index, count, identity=None):
        def probe():
            if self.path.exists() and (raw := self.command("elements", observe=True)):
                frame = json.loads(raw)
                hit = button(frame, f"Page{index}-{count}")
                if hit and identity is not None:
                    require(hit[:2] == identity, "页面已重载或切换")
                # 首次命中前可能仍是上一页。确认身份后，等待标签改变期间也核查同一文档。
                if hit or identity == (frame["tab_id"], frame["generation"]):
                    observations = self.observations.setdefault(index, [])
                    observations.append(geometry(frame))
                    require(observations[0] == observations[-1], "同一页面的视口或缩放发生变化")
                return hit
        return self.wait_for(probe, "未观测到预期按钮")

    def click(self, index, count, identity):
        hit = self.observe(index, count, identity)
        # 超时不重放有副作用的输入。成功也必须重新观察 DOM。
        self.command("click-at", *hit)
        self.observe(index, count + 1, identity)

    def tabs(self):
        response = self.command("tabs", observe=True)
        require(response, "无法读取标签列表")
        return parse_tabs(response)

    def focus(self, tab):
        ids, active, _ = self.tabs()
        if active != tab:
            self.command("select", ids.index(tab))
            require(self.tabs()[1] == tab, "切换后标签身份不符")


def verify_target(win, process, exe, handles, identity, pid, in_job):
    """对同一句柄核验进程归属与文档代次。仅 PID 相同不足以证明身份。"""
    tab, generation = identity
    handle = handles[pid]
    require(process.poll() is None and pid != process.pid and
            win.children(process.pid, exe) == set(handles) - {process.pid}, "进程树发生变化")
    require(in_job(handle) and win.process_times(handle).created >= win.process_times(process.handle).created,
            "进程不属于本次窗口")
    require(win.identity(handle, exe, tab) == generation, "渲染进程与页面代次不符")
    return handle


def gpu_reading(reader, parent, handles):
    """静置、交互或关页计时结束后采样。多进程可能引用同一资源，只按 PID 展示。"""
    start = perf_counter()
    per_process = reader(set(handles))
    require(set(per_process) == set(handles), "GPU 计数进程集合异常")
    return dict(host=per_process[parent], processes=per_process,
                elapsed_ms=round((perf_counter() - start) * 1000, 3))


def measure(stack, win, process, control, exe, urls, isolated, record, *, normal_close=False,
            site=None, gpu=None, image_reader=None, long_idle=False):
    membership = api(ct.WinDLL("kernel32", use_last_error=True), "IsProcessInJob",
                     wt.BOOL, wt.HANDLE, wt.HANDLE, ct.POINTER(wt.BOOL))

    def in_job(handle):
        answer = wt.BOOL()
        check(membership(handle, process.job, ct.byref(answer)))
        return answer.value

    handles = {process.pid: process.handle}
    documents = []
    force_close = isolated and not normal_close and len(urls) > 1
    close_method = "terminate_renderer" if force_close else "cli_close" if len(urls) > 1 else "quit_only"
    record.update(parent_pid=process.pid, spawn_ms=process.spawn_ms, documents=documents,
                  close_method=close_method)
    previous = dict(cpu_ms=0, user_ms=0, kernel_ms=0, elapsed_ms=0)
    retired_cpu = 0

    def reconcile(discarded):
        # 后台回收保留标签。只接受控制台明确标记为 discarded 的已退出子进程。
        nonlocal retired_cpu
        for doc in documents:
            if doc["tab_id"] in discarded and doc.get("pid") in handles:
                handle = handles.pop(doc["pid"])
                require(win.wait(handle, 1500) == 0, "回收后进程未退出")
                doc["retired_cpu_ms"] = win.process_times(handle).cpu_ms
                retired_cpu += doc["retired_cpu_ms"]

    def check_pages(name, expected, current):
        # 两个进程的标签号可以不同。按本轮打开顺序比较相同工作量。
        ids, active, states = control.tabs()
        require(set(ids) == expected and active == current, "采样时标签或活动页面不符")
        record.setdefault("page_states", {})[name] = [
            states[doc["tab_id"]] for doc in documents if doc["tab_id"] in states
        ]
        discarded = discarded_tabs(states)
        record.setdefault("retired_pages", {})[name] = [
            i for i, doc in enumerate(documents, 1) if doc["tab_id"] in discarded
        ]
        return discarded

    def stage(name, *, boundary=False):
        nonlocal previous
        stats = process.stats()
        if not boundary:
            require(stats["active"] == len(handles) and
                    win.children(process.pid, exe) == set(handles) - {process.pid}, "采样遗漏进程")
        record[name] = {k: round(stats[k] - previous[k], 4)
                        for k in ("cpu_ms", "user_ms", "kernel_ms", "elapsed_ms")}
        record[name]["job"] = previous = stats

    for index, url in enumerate(urls, 1):
        if index > 1:
            control.command("open", url)
        record["phase"] = f"observe_{index}"
        tab, generation = identity = control.observe(index, 0)[:2]
        ids, active, states = control.tabs()
        reconcile(discarded_tabs(states))
        require(active == tab and len(ids) == index and
                set(ids) == {d["tab_id"] for d in documents} | {tab}, "新页面身份不匹配")
        doc = dict(tab_id=tab, generation=generation, observations=control.observations[index])
        documents.append(doc)
        if isolated:
            new = win.children(process.pid, exe) - set(handles)
            require(len(new) == 1, "未找到唯一新增的渲染进程")
            pid = doc["pid"] = new.pop()
            # 正常关闭与其他子页只申请查询与等待。
            access = 0x100400 | int(force_close and index == len(urls))
            handles[pid] = check(win.open(access, False, pid))
            stack.callback(win.close, handles[pid])
            verify_target(win, process, exe, handles, identity, pid, in_job)
        record["phase"] = f"click_{index}"
        control.click(index, 0, identity)
        stage(f"page_{index}")
        if index == 1:
            record["page_1"]["probe_timeouts"] = sum(
                e.get("status") == "timeout" for e in control.timings
            )

    settle, idle = (LONG_SETTLE, LONG_IDLE) if long_idle else (SETTLE, IDLE)
    require(control.remaining() > settle + idle, "静置时间不足")
    record["phase"] = "idle"
    sleep(settle)
    all_tabs = {d["tab_id"] for d in documents}
    discarded = check_pages("idle_start", all_tabs, tab)
    reconcile(discarded)
    record["retired_tabs"] = sorted(discarded)
    require(not discarded.intersection(d["tab_id"] for d in documents[-2:]), "最近页面已被回收")
    stage("settle")
    record["idle"] = win.sample(handles, idle, retired_cpu)
    idle_end = perf_counter()
    stage("idle_job")
    if image_reader:
        record["idle"]["images"] = image_reader(set(handles))
        stage("idle_images")
    if gpu:
        record["idle"]["gpu"] = gpu_reading(gpu, process.pid, handles)
        stage("idle_gpu")
    require(check_pages("idle_end", all_tabs, tab) == discarded, "静置期间页面回收状态变化")
    record["phase"] = "interaction"
    control.click(index, 1, identity)
    if site is not None:
        record["phase"] = "animation"
        record["animation"] = animation(win, handles, site, process, control.deadline,
                                        record["idle"], idle_end)
        control.observe(index, 3, identity)
        require(site.events.empty(), "页面重复发出了动画信号")
    stage("interaction")
    record["after_interaction"] = win.sample(handles, 0, retired_cpu)
    if gpu:
        record["after_interaction"]["gpu"] = gpu_reading(gpu, process.pid, handles)
        stage("interaction_gpu")
    if len(urls) > 1:
        record["phase"] = "close_validation"
        ids, active, states = control.tabs()
        require(active == tab and set(ids) == all_tabs and discarded_tabs(states) == discarded,
                "关页前标签或回收状态变化")
        if site is None:
            control.observe(index, 2, identity)
        if isolated:
            target = verify_target(win, process, exe, handles, identity, pid, in_job)
        # 只读取 Job 边界，不追加控制台命令或进程枚举。
        stage("close_validation", boundary=True)
        record["phase"] = "close_page"
        if force_close:
            check(win.terminate(target, 1))
        else:
            control.command("close", ids.index(tab))
        if isolated:
            # 正常关页也要等原始进程句柄退出，不能仅凭标签已消失判定成功。
            require(win.wait(target, 3000) == 0, "目标渲染进程未退出")
            doc["closed_cpu_ms"] = win.process_times(target).cpu_ms
            retired_cpu += doc["closed_cpu_ms"]
            del handles[pid]
        expected = set(ids) - {tab}
        control.wait_for(lambda: True if set(control.tabs()[0]) == expected else None,
                         "关闭后剩余标签不匹配")
        stage("close_page")
        record["phase"] = "survivor"
        survivor = documents[-2]
        control.focus(survivor["tab_id"])
        control.click(index - 1, 1, (survivor["tab_id"], survivor["generation"]))
        reconcile(check_pages("survivor", expected, survivor["tab_id"]))
        record.update(closed_tab=tab, surviving_tabs=sorted(expected),
                      survivor_tab=survivor["tab_id"], survivor_clicks=2)
        stage("survivor")
        record["phase"] = "exit_validation"
        record["after_close"] = win.sample(handles, 0, retired_cpu)
        if image_reader:
            record["after_close"]["images"] = image_reader(set(handles))
        if gpu:
            record["after_close"]["gpu"] = gpu_reading(gpu, process.pid, handles)
        check_pages("after_close", expected, survivor["tab_id"])
        states = record["retired_pages"]
        require(states["survivor"] == states["after_close"], "关页后采样期间页面回收状态变化")
        if long_idle:
            # 用同一批存活进程的两个时点区分正常延迟释放和继续留存。
            stage("reclaim_validation")
            record["phase"] = "reclaim"
            record["reclaimed"] = win.sample(handles, RECLAIM, retired_cpu)
            stage("reclaim_job")
            check_pages("reclaimed", expected, survivor["tab_id"])
            require(states["reclaimed"] == states["after_close"], "关页后等待期间页面回收状态变化")
            record["phase"] = "exit_validation"

    stage("exit_validation", boundary=True)
    record["phase"] = "quit"
    control.command("quit")
    require(process.wait(min(control.remaining(), 5)) == 0, "窗口异常退出")
    control.wait_for(lambda: True if process.stats()["active"] == 0 else None, "存在残留进程")
    require(all(win.wait(h, 0) == 0 for h in handles.values()), "退出后仍有活动句柄")
    handles.clear()
    stage("exit")
    record["job"] = previous
    require(previous["process_count"] == 1 + len(urls) * isolated, "存在未核验进程")
    record["phase"] = "complete"


def run(win, exe, console, tabs, isolated, record, data, *, normal_close=False,
        animate=False, gpu=None, image_reader=None, long_idle=False):
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="verve-desktop-")))
        path = root / "control"
        server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Workload))
        server.prefix = "/" + secrets.token_hex(16) + "/"
        server.fixture, server.images = data
        server.signals, server.events = set(), Queue()
        server.pages = [str(i) for i in range(1, tabs + 1)]
        urls = [f"http://127.0.0.1:{server.server_port}{server.prefix}{k}" for k in server.pages]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        sink = stack.enter_context(open(os.devnull, "wb"))
        cmd = [str(exe), "--in-memory", "--control-file", str(path), urls[0]]
        process = BrowserJob(stack, root, cmd, sink, sink)
        try:
            control = Control(process, console, path)
            if long_idle:
                control.deadline += LONG_SETTLE + LONG_IDLE + RECLAIM - SETTLE - IDLE
            record["controller"] = control.timings
            measure(stack, win, process, control, exe, urls, isolated, record,
                    normal_close=normal_close, site=server if animate else None, gpu=gpu,
                    image_reader=image_reader, long_idle=long_idle)
        finally:
            # 失败时仅清理本次创建的匿名 Job，绝不按进程名或 PID 清理。
            if process.stats()["active"]:
                terminate = api(ct.WinDLL("kernel32", use_last_error=True), "TerminateJobObject",
                                wt.BOOL, wt.HANDLE, wt.UINT)
                check(terminate(process.job, 1))
                process.wait(3)


def check_geometry(tabs, pairs):
    # 使用打开顺序，避免依赖各次冷启的标签号及控制台重试次数。
    reference = None
    for pair in pairs:
        for row in pair.values():
            documents = row.get("documents", [])
            require(len(documents) == int(tabs), "缺少待比较的页面记录")
            current = []
            for doc in documents:
                frames = doc.get("observations")
                require(frames, "缺少实际视口和缩放记录，无法比较")
                first = geometry(frames[0])
                require(all(geometry(frame) == first for frame in frames[1:]),
                        "同一页面的视口或缩放发生变化")
                current.append(first)
            require(reference is None or current == reference, "同一标签数组的视口或缩放不一致，不能比较")
            reference = current
    return reference


def report(result):
    method = ("两版均通过控制台正常关闭目标页。" if result["normal_close"] else
              "故障测试会强制结束隔离版最后一页的渲染进程。全程 CPU 不能用于判断正常关页的代价。")
    settle, idle = (LONG_SETTLE, LONG_IDLE) if result.get("long_idle") else (SETTLE, IDLE)
    lines = ["# GPUI 多标签窗口资源对照", "", method, "",
             f"每轮启动单独窗口，逐轮对调先后顺序。等待 {settle:g} 秒后静置采样 {idle:g} 秒。"
             "关页后的内存在幸存页第二次点击确认后立即读取。CPU 以毫秒计，内存以 MiB 计。"
             "关页和退出前的采样与校验单列。关页 CPU 包含确认目标页消失，退出 CPU 包含等待整组退出。"
             "整组 Job 包含已退出进程的 CPU，峰值取整组同时提交量。"
             "系统池用量单列，未累加各 PID 的共享提交和总工作集。外部控制台与回环服务不计入。", "",
             "首击确认耗时包含外部控制台命令、只读查询重试和视觉状态确认，不能视为网页首绘时间。"
             "首轮与后续按隔离 / 对照排列，后续和全样本取中位数。差值为每对隔离减对照后的中位数。", ""]
    if result.get("long_idle"):
        lines += [f"长驻组额外等待后台冻结与回收。多标签关页后再计时 {RECLAIM:g} 秒。"
                  "只比较本组相同页面和存活状态，不能与短静置组直接相减。", ""]
    if result.get("gpu_stats"):
        lines += ["GPU 表项为宿主 PDH 读数。各子进程及采集耗时保存在 summary.json，"
                  "缺少实例时显示 –。多进程及不同类型计数可能重叠，不并入工作集或提交量。"
                  "此轮含额外采样，仅用于显存诊断。", ""]
    if result.get("image_stats"):
        lines += [IMAGE_NOTE, ""]
    if result.get("scenario", "button") != "button":
        lines += [f"使用 {result['scenario']} 页面，末页第二次点击后执行 120 次进度条更新。"
                  "动画 CPU 是交互 CPU 的子集，含回环应答，不含其他标签的恢复测试。"
                  "回调数不能当作实际展示的帧数。", ""]
    for tabs, pairs in result["runs"].items():
        sizes = check_geometry(tabs, pairs)
        display = "、".join(f"{g['viewport'][0]:g}×{g['viewport'][1]:g} @ {g['scale']:g}" for g in sizes)
        lines += [f"## {tabs} 个标签（{len(pairs)} 轮）", "", f"按页面顺序列出视口与缩放（CSS 像素）为 {display}。", ""]
        for mode, name in (("isolated", "隔离"), ("baseline", "对照")):
            states = [pair[mode]["retired_pages"] for pair in pairs if mode in pair]
            if states:
                idle = [s["idle_end"] for s in states]
                closed = [s["after_close"] for s in states if "after_close" in s]
                note = f"，关页后为 {closed}" if closed else ""
                lines.append(f"- {name}版各轮静置时已回收的页面序号为 {idle}{note}。")
        mismatched = [n for n, pair in enumerate(pairs, 1) if "baseline" in pair and
                      any(pair["isolated"].get(key) != pair["baseline"].get(key)
                          for key in ("retired_pages", "page_states"))]
        if mismatched:
            lines += ["", f"第 {mismatched} 轮存活页面不同。本组仅列原始统计，不能按同等工作量比较。"]
        lines += ["", "| 指标 | 首轮 | 后续 | 全样本隔离 | 全样本对照 | 配对差值 |",
                  "|---|---:|---:|---:|---:|---:|"]
        metrics = [
            ("首个页面点击后累计耗时", "page_1.elapsed_ms", 1),
            ("首击确认前控制台只读超时次数", "page_1.probe_timeouts", 1),
            ("首个页面点击后累计 CPU", "page_1.job.cpu_ms", 1),
            ("静置末累计提交峰值", "idle_job.job.peak_commit_bytes", 2**20),
            ("静置末累计用户态 CPU", "idle_job.job.user_ms", 1),
            ("静置末累计内核态 CPU", "idle_job.job.kernel_ms", 1),
            ("静置末累计 CPU", "idle_job.job.cpu_ms", 1),
            ("静置 CPU", "idle.cpu_ms", 1),
            ("静置专用提交", "idle.private_bytes", 2**20),
            ("静置私有工作集", "idle.private_working_set_bytes", 2**20),
            ("静置分页池", "idle.paged_pool_bytes", 2**20),
            ("静置非分页池", "idle.nonpaged_pool_bytes", 2**20),
            ("交互 CPU", "interaction.cpu_ms", 1),
            ("交互后专用提交", "after_interaction.private_bytes", 2**20),
            ("交互后私有工作集", "after_interaction.private_working_set_bytes", 2**20),
        ]
        if "animation" in pairs[0]["isolated"]:
            metrics += [
                ("动画 CPU", "animation.cpu_ms", 1),
                ("动画耗时", "animation.elapsed_ms", 1),
                ("动画采样峰值专用提交", "animation.peak.private_bytes", 2**20),
                ("动画采样峰值私有工作集", "animation.peak.private_working_set_bytes", 2**20),
            ]
        if result.get("image_stats"):
            metrics += image_metrics()
            if int(tabs) > 1:
                metrics += image_metrics("after_close", "关页后")
        if result.get("gpu_stats"):
            phases = [("静置", "idle"), ("交互后", "after_interaction")]
            if int(tabs) > 1:
                phases.append(("关页后", "after_close"))
            for phase, key in phases:
                for name, metric in (("专用", "dedicated"), ("共享", "shared"),
                                     ("总提交", "total_committed")):
                    metrics.append((phase + "宿主 GPU " + name, f"{key}.gpu.host.{metric}_bytes", 2**20))
        if int(tabs) > 1:
            metrics += [
                ("关页前校验 CPU", "close_validation.cpu_ms", 1),
                ("关页 CPU", "close_page.cpu_ms", 1),
                ("切回幸存页及交互 CPU", "survivor.cpu_ms", 1),
                ("关页后专用提交", "after_close.private_bytes", 2**20),
                ("关页后私有工作集", "after_close.private_working_set_bytes", 2**20),
            ]
            if result.get("long_idle"):
                metrics += [
                    (f"关页后 {RECLAIM} 秒内 CPU", "reclaimed.cpu_ms", 1),
                    (f"关页 {RECLAIM} 秒后专用提交", "reclaimed.private_bytes", 2**20),
                    (f"关页 {RECLAIM} 秒后私有工作集", "reclaimed.private_working_set_bytes", 2**20),
                ]
        metrics += [("退出前校验 CPU", "exit_validation.cpu_ms", 1),
                    ("退出 CPU", "exit.cpu_ms", 1),
                    ("全程 Job 峰值提交", "job.peak_commit_bytes", 2**20),
                    ("全程 Job 用户态 CPU", "job.user_ms", 1),
                    ("全程 Job 内核态 CPU", "job.kernel_ms", 1),
                    ("全程 Job CPU", "job.cpu_ms", 1)]
        for label, key, scale in metrics:
            cells = metric_cells(pairs, key, scale)
            if mismatched:
                cells[-1] = "–"
            lines.append(f"| {label} | " + " | ".join(cells) + " |")
        lines.append("")
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", type=Path, required=True)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--scenario", choices=("button", "cards", "gallery"), default="button")
    parser.add_argument("--long-idle", action="store_true",
                        help="等待后台冻结后再测静置 CPU 和内存，正常交互并追加关页后延迟采样")
    parser.add_argument("--image-stats", action="store_true", help="静置末和关页后额外采集 PE 映像驻留诊断")
    parser.add_argument("--gpu-stats", action="store_true",
                        help="额外读取每个测试进程的 GPU 显存计数，单独做诊断")
    parser.add_argument("--normal-close", action="store_true",
                        help="多标签时两版都通过 CLI 正常关页，便于对比关闭和全程开销")
    parser.add_argument("--tabs", type=int, nargs="+", choices=(1, 2, 4), default=[1, 2, 4])
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=1)
    parser.add_argument("--label", default=datetime.now(timezone.utc).strftime("desktop-%Y%m%dT%H%M%S-%fZ"))
    args = parser.parse_args()
    if os.name != "nt" or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}", args.label):
        parser.error("需要 Windows 与合法的结果目录名")
    variants = {}
    for mode, path in (("isolated", args.browser), ("baseline", args.baseline)):
        if path:
            exe = path.resolve(strict=True)
            console = exe.with_name("verve-console.exe").resolve(strict=True)
            require(console.parent == exe.parent and exe != console, "控制台目录异常")
            variants[mode] = (exe, console)

    def fingerprints():
        return {mode: dict(browser=digest(exe), console=digest(cli))
                for mode, (exe, cli) in variants.items()}

    folder = TARGET / args.label
    folder.mkdir(parents=True, exist_ok=False)
    result = dict(status="incomplete", sha256=fingerprints(), runs={}, normal_close=args.normal_close,
                  scenario=args.scenario, fixture_sha256={}, gpu_stats=args.gpu_stats,
                  image_stats=args.image_stats, long_idle=args.long_idle)
    image_reader = None
    if args.image_stats:
        from renderer_images import memory as image_reader
    gpu = None
    if args.gpu_stats:
        from renderer_gpu import memory as gpu
        # 首次建立 PDH 查询较慢，提前在浏览器 Job 外完成。
        gpu({os.getpid()})
    win = Windows()
    try:
        for tabs in dict.fromkeys(args.tabs):
            data = input_data(args.scenario, tabs)
            result["fixture_sha256"][tabs] = fixture_hash(*data, tabs)
            rounds = result["runs"][tabs] = []
            for i in range(args.rounds):
                pair = {}
                rounds.append(pair)
                for mode in reversed(variants) if i % 2 else variants:
                    row = pair[mode] = {}
                    print(f"{mode} tabs={tabs} round={i + 1}", flush=True)
                    run(win, *variants[mode], tabs, mode == "isolated", row, data,
                        normal_close=args.normal_close, animate=args.scenario != "button", gpu=gpu,
                        image_reader=image_reader, long_idle=args.long_idle)
                    print(f"close_method={row['close_method']} active={row['job']['active']}", flush=True)
                check_geometry(tabs, rounds)
        require(fingerprints() == result["sha256"], "测量期间程序发生变化")
        (folder / "report.md").write_text(report(result), encoding="utf-8")
        result["status"] = "complete"
    except ValidationError as error:
        result["error"] = str(error)
        raise
    finally:
        (folder / "summary.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    print(folder / "summary.json")


if __name__ == "__main__":
    try:
        main()
    except ValidationError as error:
        raise SystemExit(f"窗口复测未完成 ({error})") from None
    except Exception as error:
        # 不输出异常内容。命令超时、解码失败等异常可能包含临时路径或页面内容。
        raise SystemExit(f"窗口复测未完成 ({type(error).__name__})") from None
