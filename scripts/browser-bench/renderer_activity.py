"""按三窗无截图取样边界分离 GitHub 动画、懒加载和 WebGL。耗时均为墙钟微秒。"""

import argparse
from collections import Counter
import json
from pathlib import Path

from renderer_switch_cohorts import sample

FRAME = "activity_frame"
TICK = "activity_tick"
PUBLISH = "activity_publish"
WEBGL = "verve_webgl"
NUMBERS = {
    FRAME: ("animation_us", "raf_us", "lazy_us", "observers_us", "ran"),
    TICK: ("beat_us", "lazy_us", "sampling_us", "microtasks_us"),
    PUBLISH: ("layout_us", "sync_us"),
    WEBGL: ("bytes", "elapsed_us", "canvas"),
}
FLAGS = ("changed", "new_list", "moved", "images", "wants", "wanted")


def records(lines, pid, contents, shared_pid):
    """单进程按 contents 区分页面。WebGL 行没有 contents，共享 PID 时无法归属。"""
    for index, line in enumerate(lines, 1):
        parts = line.split()
        if not parts or parts[0] not in ("verve_resume", WEBGL):
            continue
        gl = parts[0] == WEBGL
        if (gl and shared_pid) or (not gl and "stage=activity_" not in line):
            continue
        try:
            fields = dict(part.split("=", 1) for part in parts[1:])
            if len(fields) != len(parts) - 1:
                raise ValueError("字段重复")
            if int(fields["pid"]) != pid or (not gl and int(fields["contents"]) != contents):
                continue
            stage = WEBGL if gl else fields["stage"]
            values = {key: int(fields[key]) for key in (*NUMBERS[stage], "time_us")}
            if min(values.values()) < 0:
                raise ValueError("时间或计数不能为负")
            if gl:
                if not fields["op"] or not fields["source"]:
                    raise ValueError("缺少 WebGL 操作或来源")
                values["op"] = fields["op"]
            if stage == PUBLISH:
                for key in FLAGS:
                    if fields[key] not in ("true", "false"):
                        raise ValueError("发布标记必须为布尔值")
                    values[key] = int(fields[key] == "true")
            yield stage, values
        except (KeyError, ValueError) as error:
            raise ValueError(f"活动日志第 {index} 行无效，{error}") from error


def summarize(rows, intervals):
    end = 0
    if not intervals:
        raise ValueError("至少需要一个取样区间")
    for left, right in intervals:
        if left < end or right <= left:
            raise ValueError("区间须按时间递增且不重叠")
        end = right

    totals = Counter(frames=0, callbacks=0, frame_lazy_us=0, tick_lazy_us=0,
                     ticks=0, publishes=0, slow_frames=0)
    earliest = None
    ops = None
    for stage, row in rows:
        if stage == WEBGL and ops is None:
            # 区分整个日志缺少 WebGL 追踪和只在这段时间没有操作。
            ops = {}
        at = row["time_us"]
        if not any(left < at <= right for left, right in intervals):
            continue
        if stage == WEBGL:
            entry = ops.setdefault(row["op"], dict(calls=0, bytes=0, elapsed_us=0))
            entry["calls"] += 1
            entry["bytes"] += row["bytes"]
            entry["elapsed_us"] += row["elapsed_us"]
            continue
        if stage == FRAME:
            totals["frames"] += 1
            totals["callbacks"] += row["ran"]
            if row["lazy_us"] > 5000:
                totals["slow_frames"] += 1
                earliest = at if earliest is None else min(earliest, at)
        elif stage == TICK:
            totals["ticks"] += 1
        else:
            totals["publishes"] += 1
            totals.update({key: row[key] for key in FLAGS})
        for key in NUMBERS[stage]:
            if key.endswith("_us"):
                name = stage.removeprefix("activity_") + "_lazy_us" if key == "lazy_us" else key
                totals[name] += row[key]
    first = None if earliest is None else earliest - intervals[0][0]
    return dict(totals, first_slow_frame_us=first, webgl=ops)


def analyze(lines, *, pid, contents, intervals, shared_pid=False):
    return summarize(records(lines, pid, contents, shared_pid), intervals)


def report(folder, isolated_only):
    data = json.loads((folder / "summary.json").read_bytes())
    if data["status"] != "complete" or not data["runs"] or not data["graphical"] or data["gpu_memory"]:
        raise ValueError("需要完整的图形三窗无截图结果")
    result = []
    for index, pair in enumerate(data["runs"], 1):
        base = sample(pair["baseline"], 4 if data["baseline_renderer_process"] else 1)
        candidate = sample(pair["isolated"], 4)
        for role in ("isolated",) if isolated_only else ("baseline", "isolated"):
            run = pair[role]
            pids = run["ready"]["pids"]
            pid = pids[1]
            path = folder / f"{index:02}-{role}" / "err.txt"
            with path.open(encoding="utf8", errors="replace") as stream:
                rows = list(records(stream, pid, contents=1, shared_pid=len(set(pids)) == 1))
            if not any(stage == PUBLISH for stage, _ in rows):
                raise ValueError(f"{path} 缺少 GitHub 可见活动记录")
            def t(phase):
                return run[phase]["trace_time_us"]

            # 150 ms 是采样脚本的目标等待时间。精确 hide 边界需另跑 handoff。
            spans = dict(
                first=[(t("wiki_first"), t("github_first"))],
                last_six=[(t("github_first"), t("github_third"))],
                before_hide=[(t(q), t(q) + 150_000) for q in ("github_first", "github_second")],
                return_to_github=[(t("wiki_" + q), t("github_" + q)) for q in ("second", "third")],
                wake=[(t("cold"), t("awake"))],
                through_awake=[(0, t("awake"))],
            )
            result.append(dict(round=index, role=role, matched=base.signature == candidate.signature,
                               pid=pid, phases={k: summarize(rows, v) for k, v in spans.items()}))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path, help="renderer_switch_windows.py 的无截图诊断目录")
    parser.add_argument("--isolated-only", action="store_true", help="旧基线不支持活动追踪时只分析候选")
    args = parser.parse_args()
    try:
        print(json.dumps(report(args.folder, args.isolated_only), indent=2))
    except (ValueError, OSError, KeyError, TypeError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
