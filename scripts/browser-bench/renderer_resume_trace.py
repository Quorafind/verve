"""对齐独立渲染器可见性输入、布局和首个可见脚本。只读 VERVE_TRACE_RECLAIM 日志。"""

import argparse
from collections import defaultdict
from pathlib import Path
import json

REQUIRED = {
    "visibility_received": ("visible", "serial"),
    "visibility": ("hidden", "changed", "cold", "elapsed_us"),
    "script_received": ("call",),
    "script": ("call", "elapsed_us", "hidden"),
    "resume_layout": ("beat_us", "observers_us"),
    "resume_publish": ("layout_list_us", "sync_and_frames_us", "cold"),
    "geometry": ("elapsed_us",),
}


def parse(line):
    fields = line.split()
    if not fields or fields[0] not in ("verve_resume", "verve_geometry"):
        return None
    row = dict(item.split("=", 1) for item in fields[1:])
    if len(row) != len(fields) - 1:
        raise ValueError("字段重复")
    geometry = fields[0] == "verve_geometry"
    stage = "geometry" if geometry else row["stage"]
    keys = ("time_us", "pid", *REQUIRED[stage])
    if not geometry:
        keys += ("contents",)
    result = dict(stage=stage)
    for key in keys:
        value = row[key]
        if key in ("cold", "hidden", "visible", "changed"):
            result[key] = {"true": True, "false": False}[value]
        else:
            result[key] = int(value)
            if result[key] < 0:
                raise ValueError("负计数")
    return result


def window(events, start, contents):
    # 只纳入一次显示输入到下一次可见性输入之间的事件。空缺留给调用方检查。
    grouped = defaultdict(list)
    for row in events:
        grouped[row["stage"]].append(row)
    shown = [r for r in grouped["visibility"] if r["changed"] and not r["hidden"]]
    if not shown:
        return None
    if len(shown) != 1:
        raise ValueError("显示区间内有多次可见性变化")
    show = shown[0]
    out = dict(pid=show["pid"], contents=contents, serial=start["serial"], cold=show["cold"],
               shown_us=show["time_us"] - start["time_us"], visibility_us=show["elapsed_us"])
    for stage in ("resume_layout", "resume_publish", "geometry"):
        if rows := grouped[stage]:
            out[stage] = [dict(end_us=r["time_us"] - start["time_us"],
                               **{k: v for k, v in r.items() if k in REQUIRED[stage]}) for r in rows]
    calls = {r["call"]: r["time_us"] for r in grouped["script_received"]}
    if len(calls) != len(grouped["script_received"]):
        raise ValueError("脚本调用编号重复")
    for result in grouped["script"]:
        call = result["call"]
        if result["hidden"] or call not in calls or result["time_us"] < show["time_us"]:
            continue
        received = calls[call]
        wait = result["time_us"] - received - result["elapsed_us"]
        if wait < 0:
            raise ValueError("脚本计时跨越墙钟回拨或记录次序错误")
        out["script"] = dict(call=call, received_us=received - start["time_us"],
                             wait_us=wait, run_us=result["elapsed_us"],
                             end_us=result["time_us"] - start["time_us"])
        break
    return out


def analyze(lines):
    by_pid = defaultdict(list)
    for number, line in enumerate(lines, 1):
        try:
            row = parse(line)
        except (KeyError, ValueError) as exc:
            raise ValueError(f"第 {number} 行不完整或交错") from exc
        if row:
            by_pid[row["pid"]].append(row)
    windows = []
    for events in by_pid.values():
        events.sort(key=lambda r: r["time_us"])
        inputs = [i for i, r in enumerate(events) if r["stage"] == "visibility_received"]
        if not inputs:
            continue
        contents = {r["contents"] for r in events if "contents" in r}
        if len(contents) != 1:
            raise ValueError("同一进程包含多个页面，无法归属布局事件")
        for i, end in zip(inputs, inputs[1:] + [len(events)]):
            if events[i]["visible"]:
                sample = window(events[i+1:end], events[i], events[i]["contents"])
                if sample:
                    windows.append(sample)
    if not windows:
        raise ValueError("无独立渲染器重显记录")
    return windows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path, help="单次启动的 err.txt")
    args = parser.parse_args()
    try:
        with args.log.open(encoding="utf8", errors="replace") as stream:
            print(json.dumps(analyze(stream), indent=2))
    except (ValueError, OSError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
