"""按需读取 Windows GPU Process Memory。由调用方持有已核验的 Job 成员句柄。

单次本机 PDH 查询，无后台轮询或等待采样周期。建议在计时区间之外调用。
驱动记账可能包括共享映射，不能与私有工作集相加，也不能据此推断物理显存占用。
"""

import ctypes as ct
from ctypes import wintypes as wt
import re
import sys

from renderer_process import api


COUNTERS = {
    "dedicated_bytes": "Dedicated Usage",
    "shared_bytes": "Shared Usage",
    "total_committed_bytes": "Total Committed",
}
INSTANCE = re.compile(r"pid_([1-9][0-9]{0,9})_luid_(0x[0-9a-f]{1,8})_(0x[0-9a-f]{1,8})_phys_([0-9]+)",
                      re.ASCII | re.IGNORECASE)
MORE_DATA = 0x800007D2
FORMAT = 0x0400 | 0x1000  # PDH_FMT_LARGE | PDH_FMT_NOSCALE，保持字节整数。


class Value(ct.Structure):
    # PDH_FMT_COUNTERVALUE 的联合体只取 LONGLONG 成员。
    _fields_ = [("status", wt.DWORD), ("large", ct.c_int64)]


class Item(ct.Structure):
    _fields_ = [("name", wt.LPWSTR), ("value", Value)]


def totals(items, pids):
    """先精确匹配 PID，再读数。重复设备只计一次，冲突或部分无效时不报局部和。"""
    devices = {}
    for item in items:
        match = INSTANCE.fullmatch(item.name or "")
        if not match or (pid := int(match[1])) not in pids:
            continue
        key = (int(match[2], 16), int(match[3], 16), int(match[4]))
        value = item.value.large if item.value.status in (0, 1) and item.value.large >= 0 else None
        seen = devices.setdefault(pid, {})
        if seen.setdefault(key, value) != value:
            seen[key] = None
    return {pid: None if None in seen.values() else sum(seen.values())
            for pid, seen in devices.items()}


def read_counter(read, handle, pids):
    # 设备实例数在两次调用间可能改变。重新询问长度一次，不做无界重试。
    for _ in range(2):
        size, count = wt.DWORD(), wt.DWORD()
        status = read(handle, FORMAT, ct.byref(size), ct.byref(count), None)
        if status != MORE_DATA or not 0 < size.value <= 16 * 1024 * 1024:
            return None
        buf = ct.create_string_buffer(size.value)
        status = read(handle, FORMAT, ct.byref(size), ct.byref(count), buf)
        if status == MORE_DATA:
            continue
        if status != 0 or count.value * ct.sizeof(Item) > len(buf):
            return None
        return totals((Item * count.value).from_buffer(buf), pids)
    return None


def snapshot(pids):
    dll = ct.WinDLL("pdh.dll")
    d, h, s, n = wt.DWORD, wt.HANDLE, wt.LPCWSTR, ct.c_size_t
    # 返回码按无符号 32 位比较，避免 PDH_MORE_DATA 被解释为负数。
    start = api(dll, "PdhOpenQueryW", d, s, n, ct.POINTER(h))
    close = api(dll, "PdhCloseQuery", d, h)
    add = api(dll, "PdhAddEnglishCounterW", d, h, s, n, ct.POINTER(h))
    collect = api(dll, "PdhCollectQueryData", d, h)
    read = api(dll, "PdhGetFormattedCounterArrayW", d, h, d, ct.POINTER(d), ct.POINTER(d), ct.c_void_p)
    query = h()
    if start(None, 0, ct.byref(query)) != 0:
        raise OSError("PDH 查询不可用")
    try:
        counters = {}
        for field, name in COUNTERS.items():
            counter = h()
            if add(query, "\\GPU Process Memory(*)\\" + name, 0, ct.byref(counter)) == 0:
                counters[field] = counter
        if not counters or collect(query) != 0:
            return {}
        return {field: read_counter(read, counter, pids) for field, counter in counters.items()}
    finally:
        close(query)


def memory(pids: set[int]) -> dict:
    """返回每个目标 PID 的三项可选字节数和 reason。无实例与确实为零分开。"""
    if not pids:
        return {}
    if any(type(pid) is not int or not 0 < pid <= 0xffffffff for pid in pids):
        raise ValueError("需要有效的测试进程 PID")
    try:
        data = snapshot(pids) if sys.platform == "win32" else None
    except (AttributeError, OSError):
        data = None
    result = {}
    for pid in sorted(pids):
        row = dict.fromkeys(COUNTERS)
        reasons = set()
        for field in COUNTERS:
            values = data.get(field) if data is not None else None
            if data is None:
                reasons.add("PDH 不可用")
            elif values is None:
                reasons.add("GPU 计数器不可用")
            elif pid not in values:
                reasons.add("无目标 GPU 实例")
            elif values[pid] is None:
                reasons.add("GPU 实例读数无效")
            else:
                row[field] = values[pid]
        row["reason"] = "，".join(sorted(reasons)) or None
        result[pid] = row
    return result
