"""Windows --check 可选 Job 采样。只读完整行的标记前缀，不保留页面或日志内容。

分界取发现标记之前最近一次 Job 采样，所以每段边界约有一个采样间隔的不确定性。
峰值是同轮全部成员合计的最大值，可能漏掉轮次之间的瞬时峰。整程峰值以 Job 为准。
"""

import ctypes as ct
from ctypes import wintypes as wt
import re
from time import perf_counter

from renderer_process import Windows, api as bind, check


INTERVAL_MS = 40
# 仅对分段内存作质量判定。至少两次有效读数，含首尾的盲区均不超过三个采样周期。
MIN_MEMORY_SAMPLES = 2
MAX_MEMORY_INTERVAL_MS = 3 * INTERVAL_MS
WAIT_TIMEOUT = 258


def markers(stream):
    """每次 next() 消费新增字节。半行跨轮保留最多 16 字节，直到读到换行。"""
    prefix = b""
    while True:
        found = []
        while chunk := stream.readline(8192):
            prefix += chunk[:16 - len(prefix)]
            if chunk.endswith(b"\n"):
                if match := re.match(rb"^\[check\] pass=([12])\s", prefix):
                    found.append(int(match[1]))
                prefix = b""
        yield found


def job_pids(api, job):
    # JOBOBJECT_BASIC_PROCESS_ID_LIST 前两项为 DWORD，变长数组为 ULONG_PTR。
    size = 16
    while True:
        buf = ct.create_string_buffer(8 + size * ct.sizeof(ct.c_size_t))
        if api.query(job, 3, buf, ct.sizeof(buf), None):
            total, count = (ct.c_uint32 * 2).from_buffer(buf)
            if count == total and count <= size:
                return tuple((ct.c_size_t * count).from_buffer(buf, 8))
        elif ct.get_last_error() != 234:  # ERROR_MORE_DATA
            raise ct.WinError(ct.get_last_error())
        if size >= 4096:
            raise OSError("测试 Job 的进程清单超出采样容量")
        size *= 2


def memory(win, member, job, pids):
    """退出、PID 复用、查询失败均丢弃整轮内存读数，避免把局部和当总量。"""
    if not pids:
        return None
    private, working = 0, 0
    for pid in pids:
        handle = win.open(0x100400, False, pid)  # SYNCHRONIZE | PROCESS_QUERY_INFORMATION
        if not handle:
            return None
        try:
            inside = wt.BOOL()
            if not member(handle, job, ct.byref(inside)) or not inside.value:
                return None
            usage = win.memory_usage(handle)
            if win.wait(handle, 0) != WAIT_TIMEOUT:
                return None
        except OSError:
            return None
        finally:
            win.close(handle)
        private += usage["private_bytes"]
        ws = usage["private_working_set_bytes"]
        working = None if working is None or ws is None else working + ws
    return private, working


def classified_delta(last, before):
    """同一计数源的两个 100 ns 整数各自做差，最后再换成毫秒。"""
    user, kernel = last[0] - before[0], last[1] - before[1]
    if user < 0 or kernel < 0:
        return None, None, None
    return (user + kernel) / 10000, user / 10000, kernel / 10000


def cpu_delta(rows, start, end):
    last = rows[end - 1][1]
    if isinstance(last, tuple):
        before = rows[start - 1][1] if start else (0, 0)
        return classified_delta(last, before)
    # 旧的纯数值采样只有累计总毫秒数，不能反推两类 CPU。
    total = round(last - (rows[start - 1][1] if start else 0), 4)
    return (total if total >= 0 else None), None, None


def segment(rows, start, end, *, exit_tick=False):
    # 分界缺失或落入同一采样区间时，不把两次访问合并算成一次。
    valid = start is not None and end is not None and end > start
    ticks = rows[start:end] if valid else []
    readings = [reading for _, _, reading in ticks if reading is not None]
    ws = [value for _, value in readings]
    # 从上一段最后一次 CPU 采样起算。标记在下一轮才被发现，故终点再多算
    # 一个轮询间隔，但不能借用下一段的内存读数或把它算成本段丢样。
    interval = first = last = longest = None
    skipped = 0
    if valid:
        marker_delay = rows[end][0] if end < len(rows) else 0
        interval = max(row[0] for row in rows[start:end + 1])
        # 成功读取整组私有提交才分隔两个盲区。没有一次成功时整段均为盲区。
        gaps = [0]
        for elapsed, _, reading in ticks:
            gaps[-1] += elapsed
            if reading is not None:
                gaps.append(0)
        gaps[-1] += marker_delay
        first, last, longest = (round(gap, 3) for gap in (gaps[0], gaps[-1], max(gaps)))
        # 退出时只读 Job 计数。间隔计入末尾盲区，未尝试读进程内存，不算失败。
        skipped = len(ticks) - len(readings) - int(exit_tick)
    cpu, user, kernel = cpu_delta(rows, start, end) if valid else (None, None, None)
    return dict(
        available=cpu is not None, cpu_ms=cpu, user_ms=user, kernel_ms=kernel,
        cpu_samples=len(ticks), samples=len(readings), skipped_samples=skipped,
        first_blind_ms=first, last_blind_ms=last, max_memory_interval_ms=longest,
        memory_comparable=(valid and len(readings) >= MIN_MEMORY_SAMPLES
                           and longest <= MAX_MEMORY_INTERVAL_MS),
        peak_private_bytes=max((value for value, _ in readings), default=None),
        peak_private_working_set_bytes=max(ws) if ws and None not in ws else None,
        max_interval_ms=interval,
    )


def fault_count(row, counts):
    # DWORD 可能回绕。即使终点重新超过起点，也不能掩盖中间一次回退。
    row["job_faults"] = None
    if len(counts) < 2 or None in counts:
        return
    if any(b < a for a, b in zip(counts, counts[1:])):
        row["job_faults_regressed"] = True
    else:
        row["job_faults"] = counts[-1] - counts[0]


def report(rows, boundaries, status, active, *, job_peaks=None, job_faults=None, host_cpu=None):
    # 每行是 (距上轮间隔 ms, Job 累计 (user, kernel) 计数, 同轮内存二元组或 None)。
    order = [number for number, _ in boundaries]
    # 首标记早于首样本时没有首访终点，不能以 Job 创建时的零值替代复访起点。
    first = boundaries[0][1] if order in ([1], [1, 2]) and boundaries[0][1] > 0 else None
    second = boundaries[1][1] if order == [1, 2] and first and boundaries[1][1] > first else None
    visits = [{"pass": 1, **segment(rows, 0, first)}, {"pass": 2, **segment(rows, first, second)}]
    # 和 CPU 共用标记前最后一轮。系统的累计峰值包含 PID 尚不可读的启动阶段。
    for visit, end in zip(visits, (first, second), strict=True):
        visit["job_peak_commit_bytes"] = job_peaks[end - 1] if job_peaks is not None and end else None
    tail = segment(rows, second, len(rows) if status == 0 else None, exit_tick=status == 0)
    tail["active_at_exit"] = active if status == 0 else None
    counts = [0, *job_faults] if job_faults is not None and len(job_faults) == len(rows) else []
    for row, start, end in ((visits[0], 0, first), (visits[1], first, second),
                            (tail, second, len(rows) if status == 0 else None)):
        fault_count(row, counts[start:end + 1] if end and end < len(counts) else [])
        # 使用同一轮询边界。宿主与 Job 独立记账，不能把两者之差当成子进程实测。
        cpu = user = kernel = None
        if row["available"] and host_cpu is not None and len(host_cpu) == len(rows):
            before = host_cpu[start - 1] if start else (0, 0)
            cpu, user, kernel = classified_delta(host_cpu[end - 1], before)
        row.update(host_cpu_ms=cpu, host_user_ms=user, host_kernel_ms=kernel)
    if counts and status == 0:
        tail["job_faults_at_exit"] = counts[-1]
        if second:
            tail["job_faults_at_start"] = counts[second]
    return dict(
        interval_ms=INTERVAL_MS, max_interval_ms=max((row[0] for row in rows), default=None),
        skipped_samples=sum(row[2] is None for row in (rows[:-1] if status == 0 else rows)),
        visits=visits, tail=tail,
    )


def finish(trace, stats):
    """Job 清空后补齐后代 CPU 和缺页。内存和采样间隔仍只覆盖主进程存续期。"""
    tail, visits = trace["tail"], trace["visits"]
    total = stats.get("job_faults")
    last = tail.get("job_faults_at_exit")
    if not tail.get("job_faults_regressed"):
        fault_count(tail, [tail.get("job_faults_at_start"), last, total])
    if (any(row.get("job_faults_regressed") for row in [*visits, tail])
            or (last is not None and total is not None and total < last)):
        stats.update(job_faults=None, job_faults_regressed=True, job_faults_raw=total)
    if not tail["available"] or not all(row["available"] for row in visits):
        tail.update(available=False, cpu_ms=None, user_ms=None, kernel_ms=None)
        return
    # 用最终 Job 的三项累计值各自扣除两访，保留主进程退出后的后代时间。
    # 在原始计数单位下检查守恒，避免浮点误差和分类回退互相抵消。
    keys = ("cpu_ms",) if tail["user_ms"] is None else ("cpu_ms", "user_ms", "kernel_ms")
    remaining = {k: round(stats[k] * 10000) - sum(round(row[k] * 10000) for row in visits)
                 for k in keys}
    valid = all(remaining[k] >= round(tail[k] * 10000) for k in keys)
    if "user_ms" in remaining:
        valid &= remaining["cpu_ms"] == remaining["user_ms"] + remaining["kernel_ms"]
    tail.update({k: remaining[k] / 10000 if valid else None for k in keys}, available=valid)


def observe(api, job, main, stderr, deadline, *, started=None):
    """替代单次等待，保留 Windows 原始等待状态。退出后整组排空仍由调用方处理。"""
    from github_home import JobAccounting, JobLimits

    previous = started if started is not None else perf_counter()
    win = Windows()
    member = bind(ct.WinDLL("kernel32", use_last_error=True), "IsProcessInJob",
                  wt.BOOL, wt.HANDLE, wt.HANDLE, ct.POINTER(wt.BOOL))
    rows, boundaries, job_peaks, job_faults, host_cpu = [], [], [], [], []
    times = [ct.c_uint64() for _ in range(4)]
    pointers = [ct.byref(t) for t in times]
    usage, limits = JobAccounting(), JobLimits()
    status = WAIT_TIMEOUT
    with open(stderr.name, "rb") as reader:
        passes = markers(reader)
        while True:
            for number in next(passes):
                boundaries.append((number, len(rows)))
            check(api.query(job, 1, ct.byref(usage), ct.sizeof(usage), None))
            check(api.times(main.process, *pointers))
            host_cpu.append((times[3].value, times[2].value))
            check(api.query(job, 9, ct.byref(limits), ct.sizeof(limits), None))
            job_peaks.append(limits.peak_job)
            job_faults.append(usage.faults)
            now = perf_counter()
            interval = round((now - previous) * 1000, 3)
            cpu = (usage.user, usage.kernel)
            if status == 0:
                # 退出终点只计 Job 累计值，不把已退出的低值当作收尾内存样本。
                rows.append((interval, cpu, None))
                break
            pids = job_pids(api, job)
            reading = memory(win, member, job, pids) if len(pids) == usage.active else None
            if reading and set(job_pids(api, job)) != set(pids):
                reading = None
            rows.append((interval, cpu, reading))
            previous = now
            left = max(0, int((deadline - perf_counter()) * 1000))
            status = api.wait(main.process, min(INTERVAL_MS, left))
            if status != 0 and (status != WAIT_TIMEOUT or left <= INTERVAL_MS):
                break
    return status, report(rows, boundaries, status, usage.active, job_peaks=job_peaks,
                          job_faults=job_faults, host_cpu=host_cpu)
