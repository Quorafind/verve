"""用法：python -B accounts.py 轮次1/segments.json 轮次2/segments.json ..."""
import argparse
import json
import math
from pathlib import Path
from statistics import median

ACTIVE = "script compile timers micro events frames turn style_forced style_frame layout_forced layout_frame ipc file".split()
FOCUS = ("micro", "compile", "style_frame", "layout_frame")
FIELDS = ACTIVE + ["idle", "elapsed", "gc_count"]


def number(value, label):
    if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
        raise ValueError(f"{label} 必须为有限非负数")
    return value


def visit(row):
    nav, text, load = [number(row[k], k) for k in ("navigation", "text", "load")]
    if not nav <= text <= load or nav == load:
        raise ValueError("需满足 navigation ≤ text ≤ load 且总时长为正")
    parts = []
    for name in ("accounts navigation..text", "accounts text..load"):
        segment = row[name]
        a, b = [number(t, name) for t in segment["bounds"]]
        if a > b or b < nav or a > load:
            raise ValueError(f"{name} 快照边界倒置或完全落在窗口外")
        if parts and parts[-1][1] != a:
            raise ValueError("两个快照区间重叠或不连续")
        c = {k: number(segment["counters"][k], f"{name}.{k}") for k in FIELDS}
        if int(c["gc_count"]) != c["gc_count"]:
            raise ValueError("gc_count 应为整数")
        parts.append((a, b, c))
    # 快照并非浏览器打点本身。保留边界偏移和有符号残差，避免误算成等待时间。
    first, middle, _ = parts[0]
    last = parts[1][1]
    if last <= first:
        raise ValueError("快照没有覆盖时长")
    sums = {k: math.fsum(c[k] for _, _, c in parts) for k in FIELDS}
    active = math.fsum(sums[k] for k in ACTIVE)
    focus = math.fsum(sums[k] for k in FOCUS)
    return dict(nonidle_ms=active, idle_ms=sums["idle"], elapsed_ms=sums["elapsed"],
                residual_ms=sums["elapsed"] - active - sums["idle"],
                gc_count=int(sums["gc_count"]), focus_ms=focus,
                focus_pct=100 * focus / active if active else None,
                nav_load_ms=load-nav, start_offset_ms=first-nav,
                text_offset_ms=middle-text, end_offset_ms=last-load,
                snapshot_span_ms=last-first,
                **{k+"_ms": sums[k] for k in ACTIVE})


def summarize(samples):
    groups = [[], []]
    for source, visits in samples:
        if not isinstance(visits, list) or len(visits) != 2:
            raise ValueError(f"{source} 需要首访与复访两条记录")
        for i, row in enumerate(visits):
            try:
                groups[i].append(dict(source=str(source), **visit(row)))
            except (KeyError, TypeError, ValueError, OverflowError) as exc:
                raise ValueError(f"{source} 第 {i+1} 访缺失或异常：{exc}") from exc
    if not groups[0]:
        raise ValueError("没有输入轮次")
    result = []
    for rows in groups:
        med = {}
        for key in rows[0].keys() - {"source"}:
            values = [r[key] for r in rows if r[key] is not None]
            med[key] = median(values) if values else None
        result.append(dict(n=len(rows), focus_n=sum(r["focus_pct"] is not None for r in rows),
                           rounds=rows, median=med))
    return result


def render(groups):
    def rounded(value):
        if isinstance(value, float):
            return round(value, 4)
        if isinstance(value, dict):
            return {k: rounded(v) for k, v in value.items()}
        if isinstance(value, list):
            return [rounded(v) for v in value]
        return value

    data = {"口径": "导航至 load 附近的排他墙钟毫秒，非 CPU。不能与 page 并集相加。先逐轮合并再取中位数。",
            "残差": "elapsed_ms − nonidle_ms − idle_ms，带符号。offset 为快照时间减浏览器标记。",
            "比重": "focus_pct = 100 × (micro + compile + style_frame + layout_frame) / nonidle_ms。分母为零时留空，focus_n 为有效轮数。",
            "首访": groups[0], "复访": groups[1]}
    return json.dumps(rounded(data), ensure_ascii=False, indent=2, sort_keys=True, allow_nan=False)


def load_visits(path):
    """同时支持分段文件和已用页面线程累计计数插桩的 Verve 时间线。"""
    data = json.loads(path.read_bytes())
    if not isinstance(data, list) or not data or not all(isinstance(e, dict) for e in data):
        raise ValueError(f"{path} 需要非空的事件或访次列表")
    if "ts" not in data[0]:
        return data
    events = sorted(data, key=lambda e: number(e["ts"], "ts"))
    result, section = [], None
    for event in events:
        marker = event.get("cat") == "browser" and event.get("ph") == "i"
        if marker and event.get("name") == "navigation":
            if section is not None:
                raise ValueError(f"{path} 上轮缺少 observation.end")
            section = []
        if section is not None:
            section.append(event)
            if marker and event.get("name") == "observation.end":
                result.append(trace_visit(section))
                section = None
    if section is not None or len(result) != 2:
        raise ValueError(f"{path} 需要两个完整的导航观察窗口")
    return result


def trace_visit(events):
    keys = ("navigation", "text", "load")
    marks = {}
    for e in events:
        if e.get("cat") == "browser" and e.get("ph") == "i" and e.get("name") in keys:
            if e["name"] in marks:
                raise ValueError("里程碑重复，请先分离导航和页面")
            marks[e["name"]] = e["ts"]
    if set(marks) != set(keys):
        raise ValueError("缺少导航、首段文字或 load")
    if not marks["navigation"] <= marks["text"] <= marks["load"]:
        raise ValueError("里程碑顺序不符，请按实际顺序另行裁剪")
    candidates = [e for e in events if e.get("cat") == "account" and e.get("name") == "totals_us"]
    if not candidates:
        raise ValueError("没有 account/totals_us。普通时间线请用 timeline.py，分账户需独立诊断版本")
    threads = {(e.get("pid"), e["tid"]) for e in candidates}
    if len(threads) > 1:
        documents = {(e.get("pid"), e["tid"]) for e in events
                     if e.get("cat") == "request" and e.get("name") == "document"}
        threads &= documents
        if len(threads) != 1:
            raise ValueError("无法唯一确定主页面线程")
        candidates = [e for e in candidates if (e.get("pid"), e["tid"]) in threads]
    # 相邻快照不能倒退。否则可能跨越了运行时重置，端点相减会掩盖异常。
    previous = None
    for e in candidates:
        counts = {key: number(e["args"][key], key) for key in FIELDS}
        if any(counts[k] != int(counts[k]) for k in FIELDS):
            raise ValueError("原始计数需为整数微秒或整次")
        if previous is not None and any(counts[k] < previous[k] for k in FIELDS):
            raise ValueError("累计账户发生回退，请核对时间线和线程归属")
        previous = counts

    def at(t):
        return (t - marks["navigation"]) / 1000

    edges = [min(candidates, key=lambda e: abs(e["ts"] - marks[key])) for key in keys]
    row = {k: at(t) for k, t in marks.items()}
    for i in range(2):
        a, b = edges[i:i + 2]
        field = f"accounts {keys[i]}..{keys[i + 1]}"
        row[field] = dict(bounds=[at(a["ts"]), at(b["ts"])],
                          counters={key: (b["args"][key] - a["args"][key]) /
                                    (1 if key == "gc_count" else 1000) for key in FIELDS})
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("segments", type=Path, nargs="+", help="每轮一份 segments.json，或含 account/totals_us 的时间线")
    files = parser.parse_args().segments
    try:
        if len({p.resolve() for p in files}) != len(files):
            raise ValueError("重复输入同一路径")
        print(render(summarize((p, load_visits(p)) for p in files)))
    except (OSError, ValueError, TypeError, KeyError, OverflowError) as exc:
        parser.error(str(exc))


if __name__ == "__main__":
    main()
