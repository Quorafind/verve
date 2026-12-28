"""Windows Rune 双标签进程隔离复测。主场景只结束本次窗口中经核实的第二页渲染进程。

python -B scripts/browser-bench/renderer_process.py --browser path/to/isolated.exe \
    --baseline path/to/local.exe --label comparison

可省略 --baseline。两版用相同回环页面和脚本，对照版用关闭标签快捷键。
--parent-exit 会另启一个临时窗口，仅结束其浏览器父进程，验证两页能自行退出。
Rune 虚拟时间不作为性能时钟。启动计时到首帧可交互且点击送达回环服务，
CPU 采样时页面正等待同一份 HTTP 应答，包含自动化开销，不代表桌面静置占用。
"""

from __future__ import annotations

import argparse
from contextlib import ExitStack
import ctypes as ct
from ctypes import wintypes as wt
from dataclasses import dataclass
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
from queue import Empty, Queue
import re
import secrets
import struct
import subprocess
import sys
import threading
from time import perf_counter, sleep
import zlib

from viewport_resources import MemoryCounters, digest

TARGET = Path(__file__).resolve().parents[2] / "target" / "renderer-process"
STAGES = {"one": "Armed", "two": "Close", "after": "Survived"}
SIZE = (1200, 800)
WAIT = 20


class ProcessEntry(ct.Structure):
    """PROCESSENTRY32W，仅使用系统快照中的父子关系和映像名。"""
    _fields_ = [
        ("size", wt.DWORD), ("usage", wt.DWORD), ("pid", wt.DWORD),
        ("heap", ct.c_size_t), ("module", wt.DWORD), ("threads", wt.DWORD),
        ("parent", wt.DWORD), ("priority", wt.LONG), ("flags", wt.DWORD),
        ("name", wt.WCHAR * 260),
    ]


class UnicodeString(ct.Structure):
    _fields_ = [("length", wt.USHORT), ("capacity", wt.USHORT), ("buffer", ct.c_void_p)]


class ExtendedMemory(ct.Structure):
    """PROCESS_MEMORY_COUNTERS_EX2，保留旧版结构作为前缀。"""
    _fields_ = MemoryCounters._fields_ + [
        ("PrivateWorkingSetSize", ct.c_size_t), ("SharedCommitUsage", ct.c_uint64),
    ]


def api(dll, name, result, *args):
    fn = getattr(dll, name)
    fn.argtypes = args
    fn.restype = result
    return fn


def check(value):
    if not value:
        raise ct.WinError(ct.get_last_error())
    return value


@dataclass(frozen=True)
class ProcessTimes:
    created: int
    kernel_ms: float
    user_ms: float

    @property
    def cpu_ms(self):
        return self.kernel_ms + self.user_ms

    def since(self, start):
        if self.created != start.created or self.kernel_ms < start.kernel_ms or self.user_ms < start.user_ms:
            raise ValueError("进程身份或累计 CPU 时间异常")
        return {
            "kernel_ms": round(self.kernel_ms - start.kernel_ms, 3),
            "user_ms": round(self.user_ms - start.user_ms, 3),
            "cpu_ms": round(self.cpu_ms - start.cpu_ms, 3),
            "cumulative_kernel_ms": round(self.kernel_ms, 3),
            "cumulative_user_ms": round(self.user_ms, 3),
            "cumulative_cpu_ms": round(self.cpu_ms, 3),
        }


def phase_cpu(before, after):
    """按同一组有效句柄的原始时间做差，避免逐进程舍入后相加。"""
    if before.keys() != after.keys():
        raise ValueError("阶段内进程集合变化")
    return {
        key: round(sum(getattr(end, key) - getattr(before[pid], key)
                       for pid, end in after.items()), 4)
        for key in ("user_ms", "kernel_ms")
    }


class Windows:
    def __init__(self):
        kernel = ct.WinDLL("kernel32", use_last_error=True)
        ntdll = ct.WinDLL("ntdll", use_last_error=True)
        h, d, b, p = wt.HANDLE, wt.DWORD, wt.BOOL, ct.c_void_p
        self.snapshot = api(kernel, "CreateToolhelp32Snapshot", h, d, d)
        self.first = api(kernel, "Process32FirstW", b, h, ct.POINTER(ProcessEntry))
        self.next = api(kernel, "Process32NextW", b, h, ct.POINTER(ProcessEntry))
        self.close = api(kernel, "CloseHandle", b, h)
        self.open = api(kernel, "OpenProcess", h, d, b, d)
        self.image = api(kernel, "QueryFullProcessImageNameW", b, h, d, wt.LPWSTR, ct.POINTER(d))
        self.query = api(ntdll, "NtQueryInformationProcess", wt.LONG, h, d, p, d, p)
        self.wait = api(kernel, "WaitForSingleObject", d, h, d)
        self.terminate = api(kernel, "TerminateProcess", b, h, d)
        self.times = api(kernel, "GetProcessTimes", b, h, *([ct.POINTER(ct.c_uint64)] * 4))
        self.memory = api(kernel, "K32GetProcessMemoryInfo", b, h, p, d)

    def children(self, parent: int, exe: Path) -> set[int]:
        snap = self.snapshot(2, 0)  # TH32CS_SNAPPROCESS
        if snap == ct.c_void_p(-1).value:
            raise ct.WinError(ct.get_last_error())
        result = set()
        row = ProcessEntry()
        row.size = ct.sizeof(row)
        try:
            check(self.first(snap, ct.byref(row)))
            while True:
                if row.parent == parent and row.name.casefold() == exe.name.casefold():
                    result.add(row.pid)
                if not self.next(snap, ct.byref(row)):
                    if ct.get_last_error() != 18:  # ERROR_NO_MORE_FILES
                        raise ct.WinError(ct.get_last_error())
                    return result
        finally:
            self.close(snap)

    def identity(self, handle, exe: Path, tab_id: int) -> int:
        path = ct.create_unicode_buffer(32768)
        count = wt.DWORD(len(path))
        check(self.image(handle, 0, path, ct.byref(count)))
        if not os.path.samefile(path.value, exe):
            raise ValueError("渲染进程映像与本次浏览器不符")
        # ProcessCommandLineInformation 直接读取同一句柄，禁止凭裸 PID 或程序名结束任务。
        buf = ct.create_string_buffer(131072)
        status = self.query(handle, 60, buf, ct.sizeof(buf), None)
        if status != 0:
            raise OSError(f"无法核对渲染进程命令行，NTSTATUS {status:#x}")
        record = UnicodeString.from_buffer(buf)
        start = record.buffer or 0
        if not ct.addressof(buf) <= start <= ct.addressof(buf) + len(buf) - record.length:
            raise ValueError("进程命令行超出缓冲区")
        cmd = ct.wstring_at(start, record.length // ct.sizeof(wt.WCHAR))
        match = re.fullmatch(
            rf'(?:"[^"]+"|\S+)\s+--verve-renderer --tab-id={tab_id} --generation=([1-9]\d*)', cmd,
        )
        if not match or self.wait(handle, 0) != 258:  # WAIT_TIMEOUT 表示仍在运行
            raise ValueError(f"未找到标签 {tab_id} 的运行中渲染进程")
        return int(match[1])

    def process_times(self, handle) -> ProcessTimes:
        times = [ct.c_uint64() for _ in range(4)]
        check(self.times(handle, *(ct.byref(t) for t in times)))
        return ProcessTimes(times[0].value, times[2].value / 10_000, times[3].value / 10_000)

    def memory_usage(self, handle) -> dict:
        info = ExtendedMemory()
        info.cb = ct.sizeof(info)
        # 旧版系统可能只填写 EX 前缀，不将未知私有工作集误报为零。
        missing = ct.c_size_t(-1).value
        info.PrivateWorkingSetSize = missing
        info.SharedCommitUsage = ct.c_uint64(-1).value
        if not self.memory(handle, ct.byref(info), info.cb):
            if ct.get_last_error() not in (24, 87, 122):
                raise ct.WinError(ct.get_last_error())
            info.cb = ct.sizeof(MemoryCounters)
            check(self.memory(handle, ct.byref(info), info.cb))
        private_ws = info.PrivateWorkingSetSize
        return {
            "private_bytes": info.PrivateUsage, "working_set_bytes": info.WorkingSetSize,
            "private_working_set_bytes": private_ws if private_ws != missing else None,
            # 进程之间可能引用同一映射，像总工作集一样只在各 PID 明细中列出。
            "shared_commit_bytes": (None if info.SharedCommitUsage == ct.c_uint64(-1).value
                                    else info.SharedCommitUsage),
            "paged_pool_bytes": info.QuotaPagedPoolUsage,
            "nonpaged_pool_bytes": info.QuotaNonPagedPoolUsage,
        }

    def sample(self, handles: dict, seconds: float, retired_cpu_ms: float = 0) -> dict:
        before = {pid: self.process_times(h) for pid, h in handles.items()}
        start = perf_counter()
        sleep(seconds)
        elapsed = perf_counter() - start
        after = {pid: self.process_times(h) for pid, h in handles.items()}
        rows = {}
        for pid, handle in handles.items():
            row = rows[pid] = self.memory_usage(handle)
            if self.wait(handle, 0) != 258:
                raise ValueError(f"采样期间进程 {pid} 已退出")
            row.update(after[pid].since(before[pid]))
        private_ws = [row["private_working_set_bytes"] for row in rows.values()]
        return {
            "elapsed_ms": round(elapsed * 1000, 3), "processes": rows,
            "private_bytes": sum(row["private_bytes"] for row in rows.values()),
            "paged_pool_bytes": sum(row["paged_pool_bytes"] for row in rows.values()),
            "nonpaged_pool_bytes": sum(row["nonpaged_pool_bytes"] for row in rows.values()),
            "private_working_set_bytes": sum(private_ws) if None not in private_ws else None,
            **phase_cpu(before, after),
            "cpu_ms": round(sum(t.cpu_ms - before[pid].cpu_ms for pid, t in after.items()), 4),
            "retired_cpu_ms": retired_cpu_ms,
            "cumulative_cpu_ms": round(sum(t.cpu_ms for t in after.values()) + retired_cpu_ms, 3),
        }


def page(name: str) -> bytes:
    # 每个页面内的计数器在重载时清零，恢复后的第二次点击必须走 after。
    color = "#197859" if name == "One" else "#bc3721"
    return f"""<!doctype html><meta charset="utf-8"><title>{name}</title>
<style>html,body,button{{margin:0;width:100%;height:100%;border:0;background:{color};
color:white;font:32px sans-serif}}</style>
<button id="action">{name}</button>
<script>
let clicks = 0;
document.getElementById('action').addEventListener('click', () => {{
  const phase = ++clicks === 1 ? '{name.lower()}' : 'after';
  fetch('sync/' + phase).then(r => r.text()).then(title => {{
    document.title = title;
    document.getElementById('action').textContent = title;
  }});
}});
</script>""".encode()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def handle(self):
        # 外部结束渲染页或窗口时，对端可能在读请求、写响应头或正文时关闭连接。
        try:
            super().handle()
        except (BrokenPipeError, ConnectionAbortedError, ConnectionResetError):
            self.close_connection = True

    def do_GET(self):
        site = self.server
        if not self.path.startswith(site.prefix):
            self.send_error(404)
            return
        path = self.path.removeprefix(site.prefix)
        if path in ("One", "Two"):
            body = page(path)
            kind = "text/html"
        elif path.startswith("sync/") and path[5:] in STAGES:
            phase = path[5:]
            release = threading.Event()
            site.events.put((phase, perf_counter(), release))
            if not release.wait(WAIT):
                return
            body = STAGES[phase].encode()
            kind = "text/plain"
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", kind + "; charset=utf-8")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def actions(base: str, isolated: bool) -> list:
    def wait(t, key):
        return {"t": t, "type": "move", "key": key, "wait_s": WAIT}

    def click(t, key):
        return {"t": t, "type": "click", "key": key, "hold": 0.025}

    return [
        wait(0.05, "page-title:One"), wait(0.10, "page-ready"),
        click(0.15, "page-input"), wait(0.23, "page-title:Armed"),
        click(0.30, "new-tab"), wait(0.37, "command-palette"),
        {"t": 0.42, "type": "key", "name": "Enter"},
        wait(0.50, "page-title:New Tab"), click(0.55, "address"),
        {"t": 0.64, "type": "type", "text": base + "Two", "every": 0.006},
        {"t": 1.10, "type": "key", "name": "Enter"},
        wait(1.18, "page-title:Two"), wait(1.25, "page-ready"), click(1.33, "page-input"),
        *([] if isolated else [
            wait(1.43, "page-title:Close"),
            {"t": 1.55, "type": "key", "name": "w", "cmd": True},
        ]),
        wait(1.70, "page-title:Armed"), wait(1.80, "page-ready"),
        click(1.90, "page-input"), wait(2.02, "page-title:Survived"), wait(2.15, "page-ready"),
    ]

def pixel(png: bytes, x: int, y: int) -> list[int]:
    return sample_pixels(png, [(x, y)])[0]


def sample_pixels(png: bytes, points: list[tuple[int, int]]) -> list[list[int]]:
    """只解码一次 Rune PNG，按输入次序返回 RGB，保留重复点。"""
    by_row = {}
    for index, (x, y) in enumerate(points):
        if not (0 <= x < SIZE[0] and 0 <= y < SIZE[1]):
            raise ValueError(f"采样点 ({x}, {y}) 超出截图范围")
        by_row.setdefault(y, []).append((index, x))
    if not by_row:
        raise ValueError("至少需要一个截图采样点")
    values = [[] for _ in points]
    width = max(x for x, _ in points) + 1
    for y, (row, channels) in enumerate(png_rows(png, width, max(by_row) + 1)):
        for index, x in by_row.get(y, ()):
            start = x * channels
            values[index] = list(row[start:start + 3])
    return values


def png_rows(png, width, height):
    """从原点按行解滤镜。左侧和上方的像素也参与预测，不能先行裁剪。"""
    if not (0 < width <= SIZE[0] and 0 < height <= SIZE[1]):
        raise ValueError("读取范围超出截图")
    if png[:8] != b"\x89PNG\x0d\x0a\x1a\n":
        raise ValueError("截图不是 PNG")
    offset, blocks, channels, tag = 8, [], 0, None
    while offset < len(png):
        length, tag = struct.unpack_from(">I4s", png, offset)
        data = png[offset + 8:offset + 8 + length]
        crc, = struct.unpack_from(">I", png, offset + 8 + length)
        if zlib.crc32(tag + data) != crc:
            raise ValueError(f"PNG 块 {tag!r} 校验失败")
        if tag == b"IHDR":
            w, h, bits, kind, _, _, interlace = struct.unpack(">IIBBBBB", data)
            if (w, h) != SIZE or bits != 8 or kind not in (2, 6) or interlace:
                raise ValueError("截图尺寸或像素格式不符")
            channels = 3 if kind == 2 else 4
        if tag == b"IDAT":
            blocks.append(data)
        offset += 12 + length
        if tag == b"IEND":
            break
    if tag != b"IEND" or not channels or offset != len(png):
        raise ValueError("截图不完整")
    raw = zlib.decompress(b"".join(blocks))
    stride = 1 + SIZE[0] * channels
    if len(raw) != stride * SIZE[1]:
        raise ValueError("截图行数不符")
    end = width * channels
    prev = bytearray(end)
    for r in range(height):
        i = r * stride
        filters = raw[i]
        row = bytearray(raw[i + 1:i + 1 + end])
        if filters not in range(5):
            raise ValueError("未知 PNG 滤镜")
        for j in range(end if filters else 0):
            a = row[j - channels] if j >= channels else 0
            b = prev[j]
            if filters == 4:  # Paeth
                c = prev[j - channels] if j >= channels else 0
                da, db, dc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                predict = a if da <= db and da <= dc else b if db <= dc else c
            else:
                predict = (0, a, b, (a + b) // 2)[filters]
            row[j] = (row[j] + predict) & 255
        yield row, channels
        prev = row


def verify(folder: Path) -> dict:
    tree = json.loads((folder / "tree.json").read_bytes())
    keys = {e.get("key") for e in tree["elements"]}
    required = {"page-title:Survived", "page-ready", "tab-1", "viewport-1"}
    tabs = {key for key in keys if key and re.fullmatch(r"tab-\d+", key)}
    if required - keys or tabs != {"tab-1"} or "viewport-2" in keys:
        raise ValueError(f"最终树缺少 {required - keys} 或标签集合错误 {tabs}，请检查 tree.json")
    png = folder / "window.png"
    rgb = pixel(png.read_bytes(), 700, 150)
    if any(abs(value - wanted) > 4 for value, wanted in zip(rgb, (25, 120, 89))):
        raise ValueError(f"实际网页像素 {rgb} 不符合存活页背景")
    return {"title": tree["title"], "rgb_700_150": rgb, "png_sha256": digest(png)}


def handshake(site, process, expected, deadline):
    while perf_counter() < deadline:
        try:
            phase, at, release = site.events.get(timeout=0.1)
        except Empty:
            if process.poll() is not None:
                raise ValueError(f"等待 {expected} 时浏览器退出，状态 {process.returncode}")
            continue
        if phase != expected:
            release.set()
            raise ValueError(f"预期握手 {expected}，实际收到 {phase}，页面可能已重载")
        return at, release
    raise TimeoutError(f"等待 {expected} 超时")


def check_parent_exit(win, exe, process, handles, result):
    # 两个子句柄均无终止权限。复查两份运行中文档，再仅通过 Popen 自有句柄结束窗口。
    workers = {}
    for name in ("one", "two"):
        doc = result["stages"][name]
        handle = handles[doc["pid"]]
        if win.identity(handle, exe, doc["tab_id"]) != doc["generation"]:
            raise ValueError("结束父进程前渲染文档已更换")
        workers[doc["pid"]] = handle
    if process.poll() is not None or win.children(process.pid, exe) != workers.keys():
        raise ValueError("结束前父子进程集合已变化")
    start = perf_counter()
    process.kill()
    result["parent_exit_code"] = process.wait(timeout=3)
    # 共用三秒截止时间。超时只报告未退出的 PID，不补杀子进程掩盖回收缺陷。
    deadline = perf_counter() + 3
    for handle in workers.values():
        timeout = max(0, int(1000 * (deadline - perf_counter())))
        if win.wait(handle, timeout) not in (0, 258):
            raise ct.WinError(ct.get_last_error())
    result["remaining_pids"] = [pid for pid, h in workers.items() if win.wait(h, 0) != 0]
    result["family_exit_ms"] = round(1000 * (perf_counter() - start), 3)
    if result["remaining_pids"]:
        raise TimeoutError(f"结束父进程后仍有渲染子进程存活 {result['remaining_pids']}")
    print(f"parent-exit 两个渲染子进程均已退出，耗时 {result['family_exit_ms']} ms", flush=True)


def measure(win, exe, isolated, folder, seconds, result, *, parent_exit=False):
    folder.mkdir()
    result.update(browser=str(exe), sha256=digest(exe), stages={})
    with ExitStack() as stack:
        site = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), Handler))
        site.events = Queue()
        site.prefix = "/" + secrets.token_hex(6) + "/"
        base = f"http://127.0.0.1:{site.server_port}{site.prefix}"
        threading.Thread(target=site.serve_forever, args=(0.05,), daemon=True).start()
        stack.callback(site.shutdown)
        script = folder / "script.json"
        script.write_text(json.dumps(actions(base, isolated), indent=2), encoding="utf-8")
        cmd = [
            str(exe), "--cpu", "--in-memory", base + "One", "--scale", "1", "--size", "1200x800",
            "--script", str(script), "--at", "2.5",
            "--tree", str(folder / "tree.json"), "--snap", str(folder / "window.png"),
        ]
        out = stack.enter_context((folder / "stdout.log").open("xb"))
        err = stack.enter_context((folder / "stderr.log").open("xb"))
        start = perf_counter()
        deadline = start + 52
        process = subprocess.Popen(
            cmd, cwd=folder, stdin=subprocess.DEVNULL, stdout=out, stderr=err,
            creationflags=subprocess.CREATE_NO_WINDOW,
        )
        stack.callback(process._handle.Close)
        result["parent_pid"] = process.pid
        handles = {process.pid: int(process._handle)}
        retired_cpu_ms = 0

        def check_family():
            if process.poll() is not None or win.children(process.pid, exe) != handles.keys() - {process.pid}:
                raise ValueError("浏览器提前退出或渲染进程集合与预期不符")

        try:
            for phase in STAGES:
                at, release = handshake(site, process, phase, deadline)
                try:
                    stage = result["stages"][phase] = {}
                    if phase == "one":
                        result["first_click_ms"] = round((at - start) * 1000, 3)
                    if phase == "after":
                        result["return_click_ms"] = round((at - closed_at) * 1000, 3)
                    if isolated and phase != "after":
                        children = win.children(process.pid, exe)
                        new = children - handles.keys()
                        if len(new) != 1:
                            raise ValueError(f"预期新增一个独立渲染进程，实际子 PID {children}")
                        pid = new.pop()
                        tab_id = 1 if phase == "one" else 2
                        # SYNCHRONIZE | PROCESS_QUERY_INFORMATION，父进程场景不申请子进程终止权限。
                        access = 0x100400 | (0x0001 if tab_id == 2 and not parent_exit else 0)
                        handle = check(win.open(access, False, pid))
                        stack.callback(win.close, handle)
                        if win.process_times(handle).created < win.process_times(handles[process.pid]).created:
                            raise ValueError("候选进程早于本次窗口启动，拒绝操作")
                        generation = win.identity(handle, exe, tab_id)
                        handles[pid] = handle
                        stage.update(pid=pid, tab_id=tab_id, generation=generation)
                    check_family()
                    if parent_exit:
                        if phase == "two":
                            check_parent_exit(win, exe, process, handles, result)
                            break
                        continue
                    sleep(0.5)
                    stage.update(win.sample(handles, seconds, retired_cpu_ms))
                    check_family()
                    print(f"{folder.name} {phase} 专用提交 {stage['private_bytes'] / 2**20:.1f} MiB "
                          f"CPU {stage['cpu_ms']:.1f} ms / {stage['elapsed_ms']:.0f} ms "
                          f"累计 {stage['cumulative_cpu_ms']:.1f} ms", flush=True)
                    if phase == "two":
                        if isolated:
                            # 再核对父 PID、可执行映像和标签代际，全程只用已持有的子进程句柄。
                            check_family()
                            if win.identity(handle, exe, 2) != generation:
                                raise ValueError("目标渲染进程代际已变更")
                            closed_at = perf_counter()
                            check(win.terminate(handle, 1))
                            if win.wait(handle, 3000) != 0:
                                raise TimeoutError("渲染进程未如期退出")
                            # 累计开销要包含从上次采样到该页退出之间的内核和用户时间。
                            retired_cpu_ms = round(win.process_times(handle).cpu_ms, 3)
                            del handles[pid]
                        else:
                            closed_at = perf_counter()
                finally:
                    release.set()
            if not parent_exit and process.wait(timeout=max(0.1, deadline - perf_counter())):
                raise ValueError(f"Rune 异常退出 {process.returncode}，请查阅 stderr.log")
            if isolated and win.wait(handles[result["stages"]["one"]["pid"]], 3000) != 0:
                raise TimeoutError("正常关闭窗口后第一页渲染进程仍存活")
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=3)
    if result["sha256"] != digest(exe):
        raise ValueError("复测期间浏览器二进制发生变化")
    if parent_exit:
        return
    result["window"] = verify(folder)
    # Rune 自报的第一帧和首次页面点击分开，窗口框架先出现时网页仍可能加载中。
    log = (folder / "stderr.log").read_text(encoding="utf-8", errors="replace")
    if first := re.search(r"rune: .*?first frame ([\d.]+) ms", log):
        result["rune_first_frame_ms"] = float(first[1])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--browser", type=Path, required=True, help="启用 renderer-process 的 Rune")
    parser.add_argument("--baseline", type=Path, help="同源码关闭 renderer-process 的 Rune")
    parser.add_argument("--parent-exit", action="store_true",
                        help="另启双标签窗口，只结束这个测试父进程并检查子进程自动回收")
    parser.add_argument("--label", default=datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%S-%fZ"))
    parser.add_argument("--sample-ms", type=int, default=1000, help="各阶段稳定 500 ms 后采样 250 至 5000 ms")
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("此脚本使用 Windows 进程句柄")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}", args.label):
        parser.error("--label 仅接受 1 至 64 位字母、数字、下划线或连字符")
    if not 250 <= args.sample_ms <= 5000:
        parser.error("--sample-ms 范围为 250 至 5000")
    variants = {"isolated": args.browser.resolve(strict=True)}
    if args.baseline:
        variants["baseline"] = args.baseline.resolve(strict=True)
    folder = TARGET / args.label
    folder.mkdir(parents=True, exist_ok=False)
    print(folder, flush=True)
    result = {
        "status": "incomplete",
        "measurement": (
            "Rune CPU，点击等待回环应答时采样，含脚本开销。cpu_ms 为采样区间增量，"
            "cumulative_cpu_ms 为采样末尾累计内核加用户时间，阶段合计包含已退出页 retired_cpu_ms。"
            "private_bytes 为专用提交，private_working_set_bytes 为私有工作集，不可用时为 null。"
            "working_set_bytes 包含共享页，不跨进程累加。"
        ),
        "runs": {},
    }
    try:
        win = Windows()
        for name, exe in variants.items():
            run = result["runs"][name] = {}
            measure(win, exe, name == "isolated", folder / name, args.sample_ms / 1000, run)
        if args.parent_exit:
            probe = result["parent_exit"] = {}
            measure(win, variants["isolated"], True, folder / "parent-exit",
                    args.sample_ms / 1000, probe, parent_exit=True)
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
