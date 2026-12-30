"""独立的三窗交接诊断。高频采样会扰动负载，不与正式切换结果合并。"""

import argparse
from bisect import bisect_left, bisect_right
from contextlib import ExitStack
import ctypes as ct
from ctypes import wintypes as wt
import json
import os
from pathlib import Path
import re
from time import perf_counter, sleep, time_ns

from github_home import digest, label
from renderer_process import TARGET, Windows, api
import renderer_switch_cohorts as cohorts
from renderer_switch_series import reason, save
import renderer_switch_windows as switch
from renderer_windows import MARK, check_stage, sampled_pids, snapshot
from renderer_workload import BrowserJob


def diagnostic_app():
    script = switch.live_without_capture(switch.APP.read_text(encoding="utf8"), 3000)
    # 只追加时间戳，等最后一次标记后统一输出，避免在 hide 和 show 之间做 I/O。
    for anchor, replacement in (
        ("const wins = [];", "const wins = [];\nconst handoff = [];"),
        ("  console.log('VERVE_WINDOWS'", "  handoff.push([name, Date.now()]);\n  console.log('VERVE_WINDOWS'"),
        ("  await sleep(delay);", "  if (name === 'awake') console.log('VERVE_HANDOFF', JSON.stringify(handoff));\n"
         "  await sleep(delay);"),
        ("      wins[from].hide();", "      handoff.push(['hide', start]);\n      wins[from].hide();"),
        ("      wins[i].showInactive();", "      handoff.push(['show', Date.now()]);\n      wins[i].showInactive();"),
        ("  const script = Date.now() - start;", "  const script = Date.now() - start;\n"
         "  if (phase !== 'ready') handoff.push(['checked', start + script]);"),
        ("  wins[0].hide();", "  handoff.push(['hide', Date.now()]);\n  wins[0].hide();"),
        ("  const shown = Date.now();", "  const shown = Date.now();\n  handoff.push(['show', shown]);"),
    ):
        if script.count(anchor) != 1:
            raise ValueError("交接诊断插桩位置发生变化")
        script = script.replace(anchor, replacement)
    return script


def timeline(output):
    records = re.findall(rb"(?m)^VERVE_HANDOFF (.+)$", output)
    if len(records) != 1:
        raise ValueError("缺少唯一交接时间线")
    events = json.loads(records[0])
    names = ["ready", "single"]
    for step in switch.STEPS:
        names.extend(("hide", "show", "checked", step))
    names.extend(("hide", "cold", "show", "checked", "checked", "checked", "awake"))
    if [key for key, _ in events] != names:
        raise ValueError("交接事件顺序错误")
    times = [t for _, t in events]
    if any(type(t) is not int for t in times) or times != sorted(times):
        raise ValueError("交接时钟异常")
    return events


def collect(folder, exe, app, isolated):
    folder.mkdir()
    path = folder / "out.txt"
    win = Windows()
    member = api(ct.WinDLL("kernel32", use_last_error=True), "IsProcessInJob", wt.BOOL,
                 wt.HANDLE, wt.HANDLE, ct.POINTER(wt.BOOL))
    trace = []
    with ExitStack() as stack:
        out = stack.enter_context(path.open("xb"))
        err = stack.enter_context((folder / "err.txt").open("xb"))
        cmd = [str(exe), str(app), "--user-data-dir=" + str(folder / "profile")]
        job = BrowserJob(stack, folder, cmd, out, err)
        deadline = perf_counter() + 45
        pids = []
        last_size = -1
        while job.poll() is None and perf_counter() < deadline:
            size = path.stat().st_size
            if size != last_size:
                last_size = size
                marks = MARK.findall(path.read_bytes())
                if marks and not pids:
                    pids = list(map(int, marks[0][1].split()))
                    check_stage("ready", pids, job.pid, [], isolated, switch.STAGES)
            if pids:
                before = time_ns()
                row = snapshot(win, member, job, pids)
                if row is None:
                    raise ValueError("采样时 Job 成员或内存读数不完整")
                row["cpu"] = switch.cpu_sample(sampled_pids("handoff", row), trace[-1]["cpu"] if trace else {})
                after = time_ns()
                row.update(ms=(before + after) / 2e6, span_ms=(after - before) / 1e6)
                trace.append(row)
                if marks[-1][0] == b"awake":
                    break
            sleep(0.005)
        if job.wait(max(0, deadline - perf_counter())) != 0:
            raise ValueError("窗口程序异常退出")
        while job.stats()["active"] and perf_counter() < deadline:
            sleep(0.02)
        final = job.stats()
    return analyze(path.read_bytes(), trace, final, isolated)


def interval(left, right):
    a, b = left["row"], right["row"]
    cpu = {k: b["job"][k] - a["job"][k] for k in ("cpu_ms", "user_ms", "kernel_ms")}
    processes = {key: value["total_ms"] - a["cpu"][key]["total_ms"] for key, value in b["cpu"].items()}
    if min(*cpu.values(), *processes.values()) < 0:
        raise ValueError("区间 CPU 计数回退")
    return dict(**cpu, process_ms=processes, duration_ms=right["at"] - left["at"],
                working=b["working"], working_delta=b["working"] - a["working"],
                same_sample=left["index"] == right["index"])


def sampled_peaks(trace, times, points):
    # 仅使用真实落在区间内的同时采样。逐进程峰值可能不同时出现，不能相加。
    steps = list(switch.STEPS)
    ends = [points[5+4*n]["at"] for n in range(len(steps))]
    result = {}
    for name, start, stop in (("switch", points[1]["at"], ends[-1]),
                              ("repeat", ends[2], ends[-1]),
                              ("awake", points[-5]["at"], points[-1]["at"])):
        begin, end = bisect_right(times, start), bisect_right(times, stop)
        if begin == end:
            raise ValueError(f"{name} 没有区间内样本")
        i = max(range(begin, end), key=lambda j: trace[j]["working"])
        step = "awake" if name == "awake" else steps[bisect_left(ends, times[i])]
        result[name] = dict(index=i, offset_ms=times[i]-start, count=end-begin, step=step, row=trace[i])
    return result


def analyze(output, trace, final, isolated):
    events = timeline(output)
    marks = MARK.findall(output)
    if [k.decode() for k, _ in marks] != list(switch.STAGES):
        raise ValueError("窗口标记不完整")
    times = [r["ms"] for r in trace]
    if not times or any(a >= b for a, b in zip(times, times[1:])):
        raise ValueError("采样时钟异常")
    pids = trace[0]["pids"]
    if any(row["pids"] != pids or row["working"] <= 0 for row in trace):
        raise ValueError("采样期间 PID 改变或驻留计数无效")
    for phase, ids in marks:
        check_stage(phase.decode(), list(map(int, ids.split())), pids[0], pids, isolated, switch.STAGES)
    points = []
    for event, at in events:
        pos = bisect_left(times, at)
        i = min(range(max(0, pos - 1), min(len(times), pos + 1)), key=lambda i: abs(times[i] - at))
        row = trace[i]
        error = abs(times[i] - at) + row["span_ms"] / 2
        if error > 25 or row["pids"] != pids:
            raise ValueError(f"{event} 采样边界相差超过 25 ms 或 PID 改变")
        if row["job"]["active"] != len(set(pids)) or row["job"]["process_count"] != len(set(pids)):
            raise ValueError(f"{event} Job 成员数异常")
        points.append(dict(event=event, at=at, index=i, error_ms=error, row=row))

    # 复用正式核验和整树累计差校验，诊断结果单独存放。
    run = {"job": final}
    previous = 0
    for point in points:
        phase = point["event"]
        if phase not in switch.STAGES:
            continue
        row = run[phase] = point["row"].copy()
        row["cpu_ms"] = row["job"]["cpu_ms"] - previous
        previous = row["job"]["cpu_ms"]
        if phase == "ready":
            row["pages"] = switch.page_checks(output, "visible")
        if phase not in ("single", "cold"):
            row["checks"] = switch.check_output(output, phase, run["ready"]["pages"], no_capture=True)
    run.update(switch.summarize(run, no_capture=True))
    verified = cohorts.sample(run, len(set(pids)))
    segments = {}
    for n, step in enumerate(switch.STEPS):
        prev, hide, show, checked, end = points[1+4*n:6+4*n]
        if checked["at"] - hide["at"] != run[step]["checks"][0]["script_ms"]:
            raise ValueError(f"{step} 脚本时间和事件不符")
        segments[step] = dict(tail=interval(prev, hide), hide=interval(hide, show),
                              script=interval(show, checked), settle=interval(checked, end))
    last, hide, cold, show, *checks, awake = points[-8:]
    if [p["at"] - show["at"] for p in checks] != [c["script_ms"] for c in run["awake"]["checks"]]:
        raise ValueError("同时重显脚本时间和事件不符")
    segments["cold"] = dict(tail=interval(last, hide), hidden=interval(hide, cold))
    segments["awake"] = dict(hidden=interval(cold, show), script=interval(show, checks[-1]),
                             settle=interval(checks[-1], awake))
    return dict(signature=verified.signature, points=points, segments=segments, job=final,
                peaks=sampled_peaks(trace, times, points))


def report(data):
    lines = ["# 三窗交接诊断", "",
             "仅作定位，不能与正式计时合并。按 JS 时间戳匹配最近采样点，误差列含半次读取耗时。"
             "首段从 single 标记到 hide 约 250 ms，其余交接前约 150 ms，上一窗仍然可见。"
             "隐藏调用至显示调用可能短于采样间隔，合并在交接至核验行。核验仅表示脚本已应答。"
             "同一采样点间的差为零仅表示无法拆分。进程计数和 Job 读取时刻不同，短段可能有量化误差。"
             "CPU 为 Job 的累计差。进程顺序为宿主、GitHub、Python、Wikipedia，单进程仅列整树。"
             "驻留是区间末的整树私有工作集。全部时间为毫秒。", ""]
    for i, pair in enumerate(data["runs"], 1):
        lines.append(f"## 第 {i} 对")
        if len(pair) == 2:
            same = pair["baseline"]["signature"] == pair["isolated"]["signature"]
            lines.append("三站脚本数、图片像素和元素数" + ("均相同" if same else "存在差异"))
        for role, row in pair.items():
            error = max(p["error_ms"] for p in row["points"])
            unresolved = [step for step, parts in row["segments"].items()
                          if "script" in parts and parts["script"]["same_sample"]]
            lines.extend(["", f"### {role}，最大采样偏差 {error:.2f} ms", ""])
            if unresolved:
                lines.extend(["显示和核验共用采样点的区间为 " + "、".join(unresolved), ""])
            lines.extend([
                          "|区间|时长|CPU|内核|各进程 CPU|末驻留 MiB|",
                          "|---|---:|---:|---:|---|---:|"])

            def add(name, items):
                values = list(items)
                totals = [sum(s[k] for s in values) for k in ("duration_ms", "cpu_ms", "kernel_ms")]
                proc = [sum(s["process_ms"][k] for s in values) for k in values[0]["process_ms"]]
                cells = [name, *(f"{v:.2f}" for v in totals), " / ".join(f"{v:.2f}" for v in proc),
                         f"{values[-1]['working']/2**20:.2f}"]
                lines.append("|" + "|".join(cells) + "|")

            segments = row["segments"]
            for step in switch.STEPS:
                s = segments[step]
                add(step + " 上一窗", [s["tail"]])
                add(step + " 交接至核验", [s["hide"], s["script"]])
                add(step + " 核验后", [s["settle"]])
            for name, keys in (("上一窗", ["tail"]), ("交接至核验", ["hide", "script"]), ("核验后", ["settle"])):
                add("后六次 " + name, [segments[s][k] for s in list(switch.STEPS)[3:] for k in keys])
            add("最后一次隐藏前", [segments["cold"]["tail"]])
            add("隐藏至冷态标记", [segments["cold"]["hidden"]])
            add("冷态标记至同时重显", [segments["awake"]["hidden"]])
            add("同时重显至全部核验", [segments["awake"]["script"]])
            add("同时重显核验后", [segments["awake"]["settle"]])
            lines.append("")
            for name, title in (("switch", "九次切换"), ("repeat", "后六次"), ("awake", "同时重显")):
                peak = row["peaks"][name]
                lines.append(f"- {title}整树驻留最高采样值 {peak['row']['working']/2**20:.2f} MiB，"
                             f"位于 {peak['step']} 区间，距起点 {peak['offset_ms']:.1f} ms，"
                             f"共 {peak['count']} 个样本。")
            lines.append("")
    lines.extend(f"- {side} 失败，{why}" for side, why in data["errors"].items())
    return "\n".join(lines) + "\n"


def run(args):
    exes = dict(baseline=args.baseline.resolve(strict=True), isolated=args.browser.resolve(strict=True))
    folder = TARGET / args.label
    folder.mkdir(parents=True)
    app = folder / "handoff.js"
    app.write_text(diagnostic_app(), encoding="utf8")
    paths = dict(exes, app=app)
    hashes = {k: digest(p) for k, p in paths.items()}
    data = dict(sha256=hashes, rounds=args.rounds, baseline_renderer_process=args.baseline_renderer_process,
                runs=[], errors={}, status="running")
    manifest = folder / "handoff.json"
    save(manifest, data)
    for i in range(args.rounds):
        pair = {}
        data["runs"].append(pair)
        for role in reversed(exes) if i % 2 else exes:
            side = folder / f"{i+1:02}-{role}"
            print(side, flush=True)
            start = perf_counter()
            try:
                pair[role] = collect(side, exes[role], app, role == "isolated" or args.baseline_renderer_process)
            except Exception as exc:
                detail = reason(exc, side)
                if isinstance(exc, ValueError) and re.fullmatch(
                        r"(?:[a-z_]+ )?(?:采样边界相差超过 25 ms 或 PID 改变|采样时钟异常|交接时钟异常|"
                        r"缺少唯一交接时间线|交接事件顺序错误|脚本时间和事件不符|同时重显脚本时间和事件不符|"
                        r"窗口标记不完整|窗口程序异常退出)", str(exc)):
                    detail = str(exc)
                data["errors"][side.name] = detail
                save(manifest, data)
                sleep(max(0, 45 - (perf_counter() - start)))
            if any(digest(paths[k]) != hashes[k] for k in (role, "app")):
                data["status"] = "invalid"
                save(manifest, data)
                raise ValueError("程序或交接负载发生变化")
            save(manifest, data)
    data["status"] = "partial" if data["errors"] else "complete"
    save(manifest, data)
    (folder / "report.md").write_text(report(data), encoding="utf8")
    return not data["errors"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--browser", type=Path, required=True)
    parser.add_argument("--baseline-single-process", action="store_false", dest="baseline_renderer_process")
    parser.add_argument("--rounds", type=int, choices=(2, 3, 4), default=2)
    parser.add_argument("--label", type=label, required=True)
    args = parser.parse_args()
    if os.name != "nt":
        parser.error("需要 Windows Job")
    if not run(args):
        raise SystemExit("部分交接诊断失败，详见 handoff.json")


if __name__ == "__main__":
    main()
