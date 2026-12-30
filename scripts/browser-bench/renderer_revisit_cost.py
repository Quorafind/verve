"""GitHub 复访专项。默认固定回环，--github-live 双访未登录公开首页。"""

import argparse
from contextlib import ExitStack
import ctypes as ct
from ctypes import wintypes as wt
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess
import threading
from time import perf_counter, sleep
import zlib

import github_home as home
from github_fixture import read_inline
from renderer_process import TARGET, ThreadingHTTPServer, Windows, api, check
from renderer_samples import classified_delta, job_pids, markers, report as sample_report
from renderer_table import GithubSite, SETTLE_MS, verify_github
from renderer_workload import BrowserJob, metric_cells

POLL_MS = 5
ROLES = ("host", "first", "repeat")
IO_FIELDS = ("read_ops", "write_ops", "read_bytes", "write_bytes")


class IoCounters(ct.Structure):
    _fields_ = [(key, ct.c_uint64) for key in (
        "read_ops", "write_ops", "other_ops", "read_bytes", "write_bytes", "other_bytes")]


def read_io(query, handle, pid, previous, errors):
    # 逐进程记录首个失败或回退。一旦计数失去连续性，不把后续读数当作从零开始。
    if pid in errors:
        return None
    sample = IoCounters()
    if not query(handle, ct.byref(sample)):
        errors[pid] = f"GetProcessIoCounters 错误 {ct.get_last_error()}"
        return None
    values = {key: getattr(sample, key) for key in IO_FIELDS}
    if pid in previous and any(values[k] < previous[pid][k] for k in IO_FIELDS):
        errors[pid] = "I/O 计数回退"
        return None
    previous[pid] = values
    return values


def difference(end, start=None):
    """同一 PID 持有的句柄给出累计值，生命周期从创建时的零开始。"""
    before = (start["user"], start["kernel"]) if start else (0, 0)
    cpu, user, kernel = classified_delta((end["user"], end["kernel"]), before)
    cycles = end["cycles"] - (start["cycles"] if start else 0)
    if cpu is None or cycles < 0 or (start and start["created"] != end["created"]):
        raise ValueError("PID 身份变化或 CPU 累计计数回退")
    result = dict(cpu_ms=cpu, user_ms=user, kernel_ms=kernel, cycles=cycles)
    for key in IO_FIELDS:
        a = 0 if start is None else (start.get("io") or {}).get(key)
        b = (end.get("io") or {}).get(key)
        result[key] = b - a if a is not None and b is not None and b >= a else None
    return result


def split_processes(pids, boundaries, final):
    """区间终点用发现标记前的读数。另用发现后的读数给出旧页收尾下界。"""
    if list(boundaries) != [1, 2] or len(pids) != 3 or len(set(pids)) != 3 or set(pids) != set(final):
        raise ValueError("两访分界、宿主或渲染器缺失")
    first, repeat = (boundaries[i]["before"] for i in (1, 2))
    if set(first) != set(pids[:2]) or set(repeat) != set(pids):
        raise ValueError("进程生命周期与访问顺序不符")
    result = {}
    previous = 0
    for i, pid in enumerate(pids):
        end = final[pid]
        if not previous <= end["created"] <= end["exited"]:
            raise ValueError("进程创建顺序或退出时间异常")
        previous = end["created"]
        item = result[ROLES[i]] = dict(
            pid=pid, created=end["created"], exited=end["exited"],
            lifetime_ms=(end["exited"] - end["created"]) / 10000,
            total=difference(end),
            revisit=difference(repeat[pid], first.get(pid)),
            tail=difference(end, repeat[pid]),
        )
        if pid in first:
            item["initial"] = difference(first[pid])
        if i:
            cut = boundaries[i]
            item["after_min"] = difference(end, cut["after"][pid])
            item["after_max"] = difference(end, cut["before"][pid])
            difference(cut["after"][pid], cut["before"][pid])
    return result


def note_window(windows, pid, now, sample):
    """复用已有采样，记录首次发现及其后 100 ms、1 s、3 s 的累计值。"""
    if pid not in windows:
        windows[pid] = {"start": now, "seen": sample}
    window = windows[pid]
    elapsed = now - window["start"]
    for limit in (0.1, 1, 3):
        if limit not in window and elapsed >= limit:
            window[limit] = (elapsed, sample)


def split_window(window, end):
    """过长的采样盲区不能用于比较固定时长的动画开销。"""
    if 1 not in window or 3 not in window:
        return {}
    (t1, first), (t3, third) = window[1], window[3]
    if t1 > 1.120 or t3 > 3.120:
        return {}
    # 先对每次启动的累计计数求差，不能把各段的配对中位数相加。
    result = dict(first_second=difference(first), middle=difference(third, first),
                  first_three=difference(third), after_first=difference(end, first),
                  remaining=difference(end, third), sample_ms=[round(t1 * 1000, 3), round(t3 * 1000, 3)])
    # 对短启动区间单独约束采样误差，缺失时仍可报告原有的 1 秒、3 秒窗口。
    if 0.1 in window and window[0.1][0] <= 0.120:
        elapsed, startup = window[0.1]
        seen = window["seen"]
        difference(startup, seen)
        result.update(on_discovery=difference(seen), startup=difference(startup),
                      after_startup=difference(first, startup), startup_sample_ms=round(elapsed * 1000, 3))
    return result


def counters(win, query, handle):
    times = [ct.c_uint64() for _ in range(4)]
    cycles = ct.c_uint64()
    check(win.times(handle, *(ct.byref(t) for t in times)))
    check(query(handle, ct.byref(cycles)))
    return dict(created=times[0].value, exited=times[1].value, kernel=times[2].value,
                user=times[3].value, cycles=cycles.value)


def observe(job, exe, reader, stack, result):
    win = Windows()
    kernel = ct.WinDLL("kernel32", use_last_error=True)
    member = api(kernel, "IsProcessInJob", wt.BOOL, wt.HANDLE, wt.HANDLE, ct.POINTER(wt.BOOL))
    query = api(kernel, "QueryProcessCycleTime", wt.BOOL, wt.HANDLE, ct.POINTER(ct.c_uint64))
    query_io = api(kernel, "GetProcessIoCounters", wt.BOOL, wt.HANDLE, ct.POINTER(IoCounters))
    handles = {job.pid: job.handle}
    io_previous, io_errors = {}, {}

    def snapshot():
        return {pid: dict(counters(win, query, h), io=read_io(query_io, h, pid, io_previous, io_errors))
                for pid, h in handles.items()}

    generations = {}
    passes = markers(reader)
    usage = home.JobAccounting()
    cuts, rows, previous = {}, [], {}
    windows = {}
    last = job.started
    deadline = last + 59
    while True:
        if perf_counter() >= deadline:
            raise subprocess.TimeoutExpired(job.args, 59)
        # 只接收本次 Job 中新出现的进程。检查命令行时等待进程完成启动。
        for pid in job_pids(job.api, job.job):
            if pid not in handles:
                if len(handles) >= 3:
                    raise ValueError("本次 Job 新增了意外的进程")
                handle = check(win.open(0x100400, False, pid))
                stack.callback(win.close, handle)
                inside = wt.BOOL()
                check(member(handle, job.job, ct.byref(inside)))
                if not inside.value:
                    raise ValueError("进程不在本次 Job 内")
                handles[pid] = handle
            elif pid != job.pid and pid not in generations:
                generations[pid] = win.identity(handles[pid], exe, list(handles).index(pid))
        check(job.api.query(job.job, 1, ct.byref(usage), ct.sizeof(usage), None))
        current = snapshot()
        # 上一轮采样之后仍未读到标记，本轮读到后再取一次，保证区间夹住标记。
        found = next(passes)
        if found:
            current = snapshot()
        now = perf_counter()
        interval = round((now - last) * 1000, 3)
        # 一轮仅记录它自己的渲染器，发现结束标记后不再把退出计入前台时间。
        if not found and len(handles) == len(cuts) + 2:
            active = next(reversed(handles))
            note_window(windows, active, now, current[active])
        if found:
            number = len(cuts) + 1
            if found != [number] or number > 2:
                raise ValueError("两访完成标记乱序、重复或落入同一采样间隔")
            cuts[number] = dict(before=previous, after=current, gap_ms=interval, index=len(rows))
        rows.append((interval, (usage.user, usage.kernel), None))
        previous, last = current, now
        if not usage.active and job.poll() is not None:
            break
        sleep(POLL_MS / 1000)

    if job.returncode != 0 or usage.total != 3 or len(generations) != 2:
        raise ValueError("宿主异常退出或没有识别出两次访问的独立渲染进程")
    # Job 已排空。句柄一直由 ExitStack 持有，退出后不根据 PID 再次打开。
    for handle in handles.values():
        if win.wait(handle, 0) != 0:
            raise ValueError("Job 排空后进程仍未退出")
    final = snapshot()
    processes = split_processes(list(handles), cuts, final)
    for number, role in enumerate(ROLES[1:], 1):
        pid = processes[role]["pid"]
        processes[role]["generation"] = generations[pid]
        processes[role].update(split_window(windows.get(pid, {}), cuts[number]["before"][pid]))
    samples = sample_report(rows, [(k, v["index"]) for k, v in cuts.items()], 0, 0)
    samples["interval_ms"] = POLL_MS
    result.update(job.stats(), processes=processes, samples=samples, io_errors=io_errors,
                  marker_gaps_ms=[v["gap_ms"] for v in cuts.values()])
    result["job_minus_processes_ms"] = round(
        result["cpu_ms"] - sum(p["total"]["cpu_ms"] for p in processes.values()), 4)


def verify_live(stdout, stderr, png):
    visits = home.parse_live(stdout, stderr)
    if not all(home.complete_window(v) for v in visits):
        raise ValueError("未获得完整的加载后观察时间")
    if not png.startswith(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x05\0\0\0\x03\x20"):
        raise ValueError("截图不是预期的 1280 × 800 PNG")
    offset, pixels = 8, False
    while offset + 12 <= len(png):
        end = offset + 8 + int.from_bytes(png[offset:offset+4], "big")
        tag = png[offset+4:offset+8]
        if end + 4 > len(png) or zlib.crc32(png[offset+4:end]) != int.from_bytes(png[end:end+4], "big"):
            raise ValueError("截图块校验失败")
        if tag == b"IEND":
            if pixels and end == offset + 8 and end + 4 == len(png):
                return visits
            break
        pixels |= tag == b"IDAT" and end > offset + 8
        offset = end + 4
    raise ValueError("截图不完整")


def measure(folder, exe, html, record):
    folder.mkdir()
    with ExitStack() as stack:
        if html is None:
            url, timeout, settle = home.HOME, "26", home.SETTLE_MS
        else:
            site = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), GithubSite))
            site.prefix = "/" + secrets.token_hex(8) + "/"
            site.fixture, site.lock = html, threading.Lock()
            site.requests = site.served = 0
            url = f"http://127.0.0.1:{site.server_port}{site.prefix}1"
            timeout, settle = "12", SETTLE_MS
            threading.Thread(target=site.serve_forever, args=(0.05,), daemon=True).start()
            stack.callback(site.shutdown)
        cmd = [str(exe), "--check", url, "--timings", "--web-fonts", "--repeat-once",
               "--viewport", "1280x800", "--timeout", timeout, "--settle-ms", str(settle),
               "--screenshot", "final.png"]
        out, err = folder / "out.txt", folder / "err.txt"
        stdout = stack.enter_context(out.open("xb"))
        stderr = stack.enter_context(err.open("xb"))
        reader = stack.enter_context(err.open("rb"))
        job = BrowserJob(stack, folder, cmd, stdout, stderr)
        observe(job, exe, reader, stack, record)
    png = folder / "final.png"
    if html is None:
        record["visits"] = verify_live(out.read_text("utf8"), err.read_text("utf8"), png.read_bytes())
    else:
        record.update(requests=site.requests, served=site.served)
        record["paint_items"] = verify_github(out.read_text("utf8"), err.read_text("utf8"),
                                             url, record, "isolated")
    record["screenshot_sha256"] = home.digest(png)


def report(data):
    live = "url" in data
    pairs = [p for p in data["runs"] if p.keys() == {"baseline", "isolated"}]
    source = ("双访未登录 GitHub，动态内容与网络可能变化，不要求跨轮截图相同"
              if live else "请求同一份已清理的 GitHub 片段两次")
    lines = [
        f"# GitHub {'公开首页' if live else '固定回环'}逐进程复访诊断", "",
        f"纳入完整配对 {len(pairs)}/{len(data['runs'])}，不跨轮重配。每次新建宿主，{source}。"
        "核验 Job、映像、标签与创建顺序，"
        "持有原句柄直至所有进程退出。以完成标记出现前最后一次采样分段。"
        "首访渲染器在复访段的开销可能含最后一小段首访，另列发现标记后至退出的下界。"
        "末段包括截图与退出。进程 CPU 与 Job 的计时粒度不同，不用相减推算子进程。"
        "周期不折算成耗时。各列取启动中位数及同轮新版减旧版中位数。仅作诊断。", "",
        "以首次发现渲染器为时间原点。首次发现和前 100 ms 分别从创建起累计，均包含在前 1 秒内。"
        "100 ms 采样越过目标超过 20 ms 时省略短段。区间含启动和页面工作，无法单列系统创建调用。"
        "另按 1 秒和 3 秒切分，后两段仍可能有加载、"
        "动画和定时器。合计按各次启动计算，包含对应分段。"
        "采样越过目标超过 120 ms 或任一样本缺失时，省略该渲染器的分段。", "",
        "进程读写包含文件、网络和管道等，不能单独归因于 IPC。"
        "读数失败或回退后对应统计以 – 标示，原因见 summary.json 的 io_errors。", "",
        "| 进程 | 范围 | 单位 | 旧版 | 新版 | 配对差 |", "|---|---|---|---:|---:|---:|",
    ]
    for role, name in zip(ROLES, ("宿主", "首访渲染器", "复访渲染器")):
        for key, stage in (("initial", "首访段"), ("revisit", "复访段"), ("tail", "末段"),
                           ("on_discovery", "首次发现"), ("startup", "前 100 ms"),
                           ("after_startup", "100 ms 至 1 秒"),
                           ("first_second", "前 1 秒"), ("middle", "1 至 3 秒"),
                           ("remaining", "3 秒至标记前"), ("first_three", "前 3 秒合计"),
                           ("after_first", "1 秒至标记前合计"),
                           ("after_min", "标记后至退出下界"), ("after_max", "标记后至退出上界"),
                           ("total", "全程")):
            if not pairs or not all(key in entry["processes"][role] for pair in pairs for entry in pair.values()):
                continue
            for metric, unit, scale in (("cpu_ms", "CPU ms", 1), ("user_ms", "用户态 ms", 1),
                                        ("kernel_ms", "内核态 ms", 1), ("cycles", "百万周期", 1e6),
                                        ("read_ops", "读次数", 1), ("write_ops", "写次数", 1),
                                        ("read_bytes", "读字节", 1), ("write_bytes", "写字节", 1)):
                values = metric_cells(pairs, f"processes.{role}.{key}.{metric}", scale)
                _, _, new, old, delta = values
                lines.append(f"| {name} | {stage} | {unit} | {old} | {new} | {delta} |")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--browser", type=Path, required=True)
    parser.add_argument("--rounds", type=int, choices=range(1, 11), default=3)
    parser.add_argument("--label", type=home.label, required=True)
    parser.add_argument("--github-live", action="store_true", help="每轮新建宿主双访未登录 GitHub 公开首页")
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job 与进程周期计数")
    variants = {"baseline": args.baseline.resolve(strict=True), "isolated": args.browser.resolve(strict=True)}
    html = None if args.github_live else read_inline(home.DATA / "fixtures" / "github-home-v1.html.txt")
    folder = TARGET / args.label
    folder.mkdir(parents=True, exist_ok=False)
    data = dict(status="incomplete", sha256=home.fingerprint(variants), runs=[])
    if args.github_live:
        data.update(url=home.HOME, errors={})
    else:
        data["fixture_sha256"] = hashlib.sha256(html).hexdigest()
    try:
        for i in range(args.rounds):
            pair = {}
            data["runs"].append(pair)
            for role in reversed(variants) if i % 2 else variants:
                record = {}
                path = folder / f"{i+1:02}-{role}"
                print(path, flush=True)
                try:
                    measure(path, variants[role], html, record)
                except (ValueError, OSError, subprocess.TimeoutExpired) as exc:
                    if not args.github_live:
                        pair[role] = record
                        raise
                    data["errors"][path.name] = str(exc)[:240]
                    continue
                pair[role] = record
                if args.github_live:
                    continue
                for key in ("paint_items", "screenshot_sha256"):
                    if data.setdefault(key, record[key]) != record[key]:
                        raise ValueError(f"{key} 与初始结果不符")
        if data["sha256"] != home.fingerprint(variants):
            raise ValueError("测量期间程序发生变化")
        (folder / "report.md").write_text(report(data), encoding="utf8")
        if data.get("errors"):
            data["status"] = "partial" if any(len(p) == 2 for p in data["runs"]) else "failed"
            raise ValueError("存在未完成的公开双访，详见 summary.json")
        data["status"] = "complete"
    finally:
        (folder / "summary.json").write_text(json.dumps(data, indent=2), encoding="utf8")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"复访进程诊断失败，{error}") from None
