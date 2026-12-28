"""Windows 可选 PE 映像驻留诊断。仅传入持有已核验句柄的本轮 Job 成员。

只查询加载器模块与工作集属性，不读取页面内容。按文件身份和相对虚拟页去重，
不依赖加载基址。各进程顺序采样，结果不是物理页帧计数，也不是系统级 PSS。
"""

import ctypes as ct
from ctypes import wintypes as wt
from contextlib import ExitStack
from mmap import PAGESIZE
import os
import sys
from time import perf_counter

from renderer_process import api, check


class Unavailable(OSError):
    """仅用于本模块定义的固定原因，不含系统错误文本。"""


class Module(ct.Structure):
    _fields_ = [
        ("size", wt.DWORD), ("module", wt.DWORD), ("pid", wt.DWORD),
        ("usage", wt.DWORD * 2), ("base", ct.c_void_p), ("length", wt.DWORD),
        ("handle", wt.HANDLE), ("name", wt.WCHAR * 256), ("path", wt.WCHAR * 260),
    ]


def group(per_pid, reason=None):
    """每进程先去重。shared 只计入至少两个目标 PID 都驻留的同文件相对页。"""
    if reason:
        return dict(union_bytes=None, shared_bytes=None, single_bytes=None, mapped_bytes=None,
                    reason=reason)
    union, shared = set(), set()
    mapped = 0
    for pages in per_pid:
        shared.update(union.intersection(pages))
        union.update(pages)
        mapped += len(pages)
    return dict(union_bytes=len(union) * PAGESIZE, shared_bytes=len(shared) * PAGESIZE,
                single_bytes=(len(union) - len(shared)) * PAGESIZE,
                mapped_bytes=mapped * PAGESIZE, reason=None)


def aggregate(records, executables, dll_error=None):
    main, libraries = [], []
    for pages in records:
        exe = {page for page in pages if page[0] in executables}
        main.append(exe)
        libraries.append(pages - exe)
    return dict(exe=group(main), dll=group(libraries, dll_error), total=group(records, dll_error))


def shareable(flags):
    # PSAPI_WORKING_SET_EX_BLOCK.Valid 和 Shared。排除私有写时复制页，
    # 不用仅有 3 位、且可能包含树外共享者的 ShareCount 推算整树驻留。
    return flags & 0x8001 == 0x8001 and not flags & 0x80000000


class Images:
    def __init__(self):
        dll = ct.WinDLL("kernel32", use_last_error=True)
        h, d, b = wt.HANDLE, wt.DWORD, wt.BOOL
        self.open = api(dll, "OpenProcess", h, d, b, d)
        self.wait = api(dll, "WaitForSingleObject", d, h, d)
        self.close = api(dll, "CloseHandle", b, h)
        self.image = api(dll, "QueryFullProcessImageNameW", b, h, d, wt.LPWSTR, ct.POINTER(d))
        self.snapshot = api(dll, "CreateToolhelp32Snapshot", h, d, d)
        self.first = api(dll, "Module32FirstW", b, h, ct.POINTER(Module))
        self.next = api(dll, "Module32NextW", b, h, ct.POINTER(Module))
        self.query = api(dll, "K32QueryWorkingSetEx", b, h, ct.c_void_p, d)
        self.drive = api(dll, "GetDriveTypeW", wt.UINT, wt.LPCWSTR)
        self.identities = {}

    def identity(self, path):
        if path not in self.identities:
            # 不跟随网络路径。只取本机卷和文件 ID，不向报告写路径或文件名。
            if len(path) < 4 or path[1:3] != ":\\" or self.drive(path[:3]) not in (2, 3, 6):
                raise Unavailable("非本机映像")
            info = os.stat(path)
            if not info.st_ino:
                raise Unavailable("文件身份不可用")
            self.identities[path] = (info.st_dev, info.st_ino)
        return self.identities[path]

    def modules(self, pid):
        # 只枚举指定 PID 的模块。加载器表更新时允许短暂的 ERROR_BAD_LENGTH。
        for _ in range(3):
            snap = self.snapshot(0x08 | 0x10, pid)  # SNAPMODULE | SNAPMODULE32
            if snap != ct.c_void_p(-1).value:
                break
            if ct.get_last_error() != 24:
                raise ct.WinError(ct.get_last_error())
        else:
            raise Unavailable("模块快照不稳定")
        try:
            row = Module(size=ct.sizeof(Module))
            check(self.first(snap, ct.byref(row)))
            result = set()
            while True:
                if row.pid != pid or not row.length or not row.base:
                    raise Unavailable("模块信息异常")
                result.add((row.base, row.length, row.path))
                if not self.next(snap, ct.byref(row)):
                    if ct.get_last_error() != 18:  # ERROR_NO_MORE_FILES
                        raise ct.WinError(ct.get_last_error())
                    return result
        finally:
            self.close(snap)

    def resident(self, handle, base, length, identity):
        # PSAPI_WORKING_SET_EX_INFORMATION 是一对指针宽度的地址和属性。
        pages = set()
        for offset in range(0, length, PAGESIZE * 4096):
            addresses = range(base + offset, min(base + length, base + offset + PAGESIZE * 4096), PAGESIZE)
            buf = (ct.c_size_t * (2 * len(addresses)))()
            buf[::2] = addresses
            check(self.query(handle, buf, ct.sizeof(buf)))
            pages.update((identity, offset + i * PAGESIZE) for i, flags in enumerate(buf[1::2])
                         if shareable(flags))
        return pages

    def collect(self, pids):
        records, executables = [], set()
        dll_error = None
        with ExitStack() as stack:
            handles = []
            for pid in sorted(pids):
                # SYNCHRONIZE | PROCESS_QUERY_INFORMATION，无 VM_READ 或写权限。
                handle = check(self.open(0x100400, False, pid))
                stack.callback(self.close, handle)
                handles.append(handle)
                path = ct.create_unicode_buffer(32768)
                size = wt.DWORD(len(path))
                check(self.image(handle, 0, path, ct.byref(size)))
                exe = self.identity(path.value)
                executables.add(exe)
                modules = self.modules(pid)
                pages, found = set(), False
                for base, length, name in modules:
                    try:
                        if len(name) >= 259:
                            raise OSError("模块路径可能截断")
                        key = self.identity(name)
                        pages.update(self.resident(handle, base, length, key))
                    except OSError:
                        dll_error = "部分模块身份或工作集不可用"
                        continue
                    found |= key == exe
                if not found:
                    raise Unavailable("无法核验主映像")
                if modules != self.modules(pid):
                    raise Unavailable("采样期间模块发生变化")
                records.append(pages)
            if any(self.wait(handle, 0) != 258 for handle in handles):
                raise Unavailable("采样期间进程退出")
        return aggregate(records, executables, dll_error)


def memory(pids: set[int]) -> dict:
    """每一组报告可共享的驻留映像页。缺失时所有相关读数为 None。"""
    start = perf_counter()
    if not pids or any(type(pid) is not int or not 0 < pid <= 0xffffffff for pid in pids):
        raise ValueError("需要非空的已核验 PID 集合")
    try:
        if sys.platform != "win32":
            raise AttributeError
        result = Images().collect(pids)
    except AttributeError:
        result = {name: group([], "Windows 映像诊断接口不可用") for name in ("exe", "dll", "total")}
    except Unavailable as error:
        result = {name: group([], str(error)) for name in ("exe", "dll", "total")}
    except OSError as error:
        # 系统异常可能含文件名，诊断仅保留错误码。
        code = getattr(error, "winerror", None)
        reason = f"映像查询失败，Win32 {code}" if code else "无法读取映像属性"
        result = {name: group([], reason) for name in ("exe", "dll", "total")}
    return dict(result, page_size=PAGESIZE, elapsed_ms=round((perf_counter() - start) * 1000, 3))
