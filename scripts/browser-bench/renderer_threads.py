"""只读核对已验证的测试 PID 中仍在运行的 Verve 页面线程。"""

import ctypes as ct
from ctypes import wintypes as wt
import re
import sys

from renderer_process import api, check


class ThreadEntry(ct.Structure):
    """THREADENTRY32 的字段均为 32 位，包括 64 位 Windows。"""
    _fields_ = [
        ("size", wt.DWORD), ("usage", wt.DWORD), ("tid", wt.DWORD), ("pid", wt.DWORD),
        ("base_priority", wt.LONG), ("delta_priority", wt.LONG), ("flags", wt.DWORD),
    ]


class Threads:
    def __init__(self):
        if sys.platform != "win32":
            raise OSError("页面线程核验需要 Windows")
        dll = ct.WinDLL("kernel32", use_last_error=True)
        h, d, b = wt.HANDLE, wt.DWORD, wt.BOOL
        self.snapshot = api(dll, "CreateToolhelp32Snapshot", h, d, d)
        self.first = api(dll, "Thread32First", b, h, ct.POINTER(ThreadEntry))
        self.next = api(dll, "Thread32Next", b, h, ct.POINTER(ThreadEntry))
        self.open = api(dll, "OpenThread", h, d, b, d)
        self.owner = api(dll, "GetProcessIdOfThread", d, h)
        try:
            self.description = api(dll, "GetThreadDescription", wt.LONG, h, ct.POINTER(ct.c_void_p))
        except AttributeError:
            raise OSError("此系统不支持 GetThreadDescription，无法核验页面线程") from None
        self.free = api(dll, "LocalFree", h, h)
        self.times = api(dll, "GetThreadTimes", b, h, *([ct.POINTER(ct.c_uint64)] * 4))
        self.exit_code = api(dll, "GetExitCodeThread", b, h, ct.POINTER(d))
        self.close = api(dll, "CloseHandle", b, h)

    def candidates(self, pids):
        # 系统快照只用来筛选所属 PID 与 TID。其他进程的线程不打开句柄。
        snap = self.snapshot(4, 0)  # TH32CS_SNAPTHREAD
        if snap == ct.c_void_p(-1).value:
            raise ct.WinError(ct.get_last_error())
        row = ThreadEntry()
        try:
            advance = self.first
            while True:
                row.size = ct.sizeof(row)
                if not advance(snap, ct.byref(row)):
                    if ct.get_last_error() == 18:  # ERROR_NO_MORE_FILES
                        break
                    raise ct.WinError(ct.get_last_error())
                if row.size >= ThreadEntry.pid.offset + ct.sizeof(wt.DWORD) and row.pid in pids:
                    yield row.pid, row.tid
                advance = self.next
        finally:
            self.close(snap)

    def document(self, pid, tid):
        handle = self.open(0x0800, False, tid)  # THREAD_QUERY_LIMITED_INFORMATION
        if not handle:
            if ct.get_last_error() == 87:  # ERROR_INVALID_PARAMETER，快照后的线程已退出
                return None
            raise ct.WinError(ct.get_last_error())
        try:
            # 快照到打开句柄之间 TID 可能被复用，读取名称前先核验同一句柄。
            if check(self.owner(handle)) != pid:
                return None
            ptr = ct.c_void_p()
            try:
                hr = self.description(handle, ct.byref(ptr))
                if hr >= 0:
                    name = ct.wstring_at(ptr) if ptr.value else ""
                    match = re.fullmatch(r"browser-tab-(0|[1-9][0-9]{0,19})-g([1-9][0-9]{0,19})", name)
                    if not match:
                        return None
            finally:
                if ptr.value:
                    self.free(ptr)

            # 活线程的退出时间未定义，另查退出状态。时间从 100 ns 转为 ms。
            times = [ct.c_uint64() for _ in range(4)]
            check(self.times(handle, *(ct.byref(value) for value in times)))
            code = wt.DWORD()
            check(self.exit_code(handle, ct.byref(code)))
            if code.value != 259:  # STILL_ACTIVE
                return None
            if hr < 0:
                raise OSError(f"无法核验线程名称，HRESULT 0x{hr & 0xffffffff:08X}")
            return dict(pid=pid, tid=tid, tab=int(match[1]), generation=int(match[2]),
                        user_ms=times[3].value / 10000, kernel_ms=times[2].value / 10000)
        finally:
            self.close(handle)


def documents(pids: set[int]) -> list[dict]:
    """调用方持有已核验的进程句柄。空集合、无命名页面线程均返回空列表。"""
    if not pids:
        return []
    if any(type(pid) is not int or not 0 < pid <= 0xffffffff for pid in pids):
        raise ValueError("需要有效的测试进程 PID")
    win = Threads()
    rows = []
    for pid, tid in win.candidates(pids):
        if row := win.document(pid, tid):
            rows.append(row)
    return sorted(rows, key=lambda row: (row["tab"], row["generation"], row["pid"], row["tid"]))
