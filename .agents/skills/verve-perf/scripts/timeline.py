"""离线分析 Verve --layout-trace。各名称可能彼此嵌套，覆盖时间不能相加。"""
import argparse
import json
from collections import defaultdict
from pathlib import Path

BOUNDARIES = {"navigation", "text", "load", "large_text.half", "observation.end"}
FIELDS = {"renderer.update": ("restyled", "relayout_nodes", "full"),
          "splice_boxes": ("preserved", "total", "solver_only")}


def phase(events, left, right, origin):
    start, end = left["ts"], right["ts"]
    stats = defaultdict(dict)
    tails = {}
    # 输入已排序。按原始起点统计工作量，按阶段交集计算单名并集和单次峰值。
    for e in events:
        t, name = e["ts"], e["name"]
        if t >= end:
            break
        if e["cat"] != "layout" or not (e["ph"] == "X" or name == "splice_boxes"):
            continue
        if t >= start:
            row = stats[name]
            row["starts"] = row.get("starts", 0) + 1
            for key in FIELDS.get(name, ()):
                if key in e.get("args", {}):
                    row[key] = row.get(key, 0) + e["args"][key]
        lo, hi = max(start, t), min(end, t + e.get("dur", 0))
        if hi <= lo:
            continue
        row = stats[name]
        tail = tails.get(name, start)
        row.setdefault("starts", 0)
        row["union_ms"] = row.get("union_ms", 0) + max(0, hi - max(lo, tail))
        row["peak_ms"] = max(row.get("peak_ms", 0), hi - lo)
        tails[name] = max(tail, hi)
    for row in stats.values():
        for key in ("union_ms", "peak_ms"):
            if key in row:
                row[key] /= 1000
    return {"from": left["name"], "to": right["name"], "start_ms": (start-origin)/1000,
            "end_ms": (end-origin)/1000, "duration_ms": (end-start)/1000, "layout": dict(stats)}


def visit(events, marks, number):
    origin, end = marks[0]["ts"], marks[-1]["ts"]
    bounds = [e for e in marks if e["name"] in BOUNDARIES]
    result = {"pass": number, "navigation_us": origin,
              "markers_ms": {e["name"]: (e["ts"]-origin)/1000 for e in marks},
              "phases": [phase(events, a, b, origin) for a, b in zip(bounds, bounds[1:])
                         if a["ts"] < b["ts"]]}
    # 长调用按起点归属，展示原始完整时长，不汇总嵌套调用。
    page = [e for e in events if e["cat"] == "page" and e["ph"] == "X"
            and origin <= e["ts"] < end]
    if page:
        result["long_page_calls"] = [
            {"name": e["name"], "start_ms": (e["ts"]-origin)/1000, "duration_ms": e["dur"]/1000}
            for e in sorted(page, key=lambda e: -e["dur"])[:10] if e["dur"] >= 50000]
    return result


def summarize(events):
    if isinstance(events, dict):
        events = events["traceEvents"]
    events = sorted(events, key=lambda e: e["ts"])
    marks, visits = [], []
    for e in events:
        if e["ph"] == "X" and e["dur"] < 0:
            raise ValueError("事件时长为负")
        if e["cat"] != "browser" or e["ph"] != "i":
            continue
        if e["name"] == "navigation":
            if marks:
                raise ValueError("上一轮缺少 observation.end")
            number = e.get("args", {}).get("pass", len(visits) + 1)
        elif not marks:
            continue
        marks.append(e)
        if e["name"] == "observation.end":
            if e.get("args", {}).get("pass", number) != number:
                raise ValueError("导航轮次与观察结束轮次不符")
            visits.append(visit(events, marks, number))
            marks = []
    if marks or not visits:
        raise ValueError("缺少完整的 navigation 到 observation.end 记录")
    return {"visits": visits}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("trace", type=Path, help="布局跟踪 JSON 文件")
    parser.add_argument("--out", required=True, type=Path, help="新建结果文件")
    args = parser.parse_args()
    try:
        result = summarize(json.loads(args.trace.read_bytes()))
        with args.out.open("x", encoding="utf-8") as f:
            json.dump(result, f, ensure_ascii=False, indent=2)
    except (OSError, ValueError, KeyError, TypeError) as exc:
        parser.error(f"跟踪解析或写入失败，已有文件不会覆盖。{exc}")
    for v in result["visits"]:
        print(f"第 {v['pass']} 轮，相对导航时间（毫秒）", v["markers_ms"])
    print("阶段按左闭右开统计，单名覆盖与峰值均裁剪到阶段内。不同名称不可累加。")


if __name__ == "__main__":
    main()
