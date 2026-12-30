"""把同一轮的检查摘要与布局阶段写成初步定位记录。"""
import argparse
import json
from pathlib import Path

import warnings

LABELS = {"navigation": "导航", "text": "首段文字", "load": "load",
          "large_text.half": "大字半显", "observation.end": "观察结束"}


def verify_phases(visits, phases):
    if [v["pass"] for v in phases] != [1, 2]:
        raise ValueError("布局跟踪必须完整记录首访与复访")
    for visit, phase in zip(visits, phases, strict=True):
        for key, name in (("load_ms", "load"), ("first_large_text_list_ms", "large_text.half")):
            expected, actual = visit[key], phase["markers_ms"].get(name)
            label = f"第 {visit['pass']} 轮 {name}"
            if (expected is None) != (actual is None):
                raise ValueError(f"{label} 在跟踪和检查日志中缺失情况不同")
            # 检查时间先取样并截断到整数毫秒，跟踪记录发生在稍后，调度延迟可能放大差距。
            if actual is not None and abs(actual - expected) > 5:
                warnings.warn(f"{label} 时间偏差超过 5 ms，跟踪 {actual}，检查 {expected}，请核查")


def format_ms(value):
    return "缺失" if value is None else f"{value:,.1f} ms"


def visit_notes(check, trace):
    half = check["first_large_text_list_ms"]
    load = check["load_ms"]
    lines = [
        f"- 文档提交 {format_ms(check.get('commit_ms'))}，首段文字 {format_ms(check.get('first_text_list_ms'))}，"
        f"load {format_ms(load)}，大字半显 {format_ms(half)}。",
        f"- 绘制门控 {check.get('gate', '缺失')}，持有 {format_ms(check.get('gate_ms'))}。"
        "这段等待与其他工作可能重叠。",
    ]
    if check.get("gate") == "timeout":
        lines.append("- 已触及保护时间。核对阻塞样式的发现、连接、最后字节和应用时刻。")
    if half is None:
        lines.append("- 未观察到大字半显。检查截图、字体、有效透明度与观察窗口。")
    elif load is not None:
        gap = half - load
        if gap == 0:
            lines.append("- 大字半显与 load 落在同一毫秒。")
        else:
            lines.append(f"- 大字半显在 load {'之后' if gap > 0 else '之前'} {format_ms(abs(gap))}。")

    # 不把固定观察尾段当成卡顿。若大字缺失，只比较已有完整里程碑。
    phases = [p for p in trace["phases"] if p["to"] != "observation.end"]
    if phases:
        focus = max(phases, key=lambda p: p["duration_ms"])
        lines.extend(["", "| 阶段 | 墙钟 | 渲染更新覆盖 | 单次峰值 | 重算节点 |",
                      "|---|---:|---:|---:|---:|"])
        for p in phases:
            stats = p["layout"].get("renderer.update", {})
            name = LABELS[p["from"]] + " → " + LABELS[p["to"]]
            lines.append(f"| {name} | {format_ms(p['duration_ms'])} | {format_ms(stats.get('union_ms'))} "
                         f"| {format_ms(stats.get('peak_ms'))} | {stats.get('restyled', '缺失')} |")
        lo, hi = focus["from"], focus["to"]
        lines.extend(["", f"完整阶段中最长的是 **{LABELS[lo]} → {LABELS[hi]}**。"])
        if hi == "large_text.half":
            lines.append("对齐字体、站点脚本、回调和首帧。检查同一时段的原生长任务与空闲。")
        elif hi == "load":
            lines.append("将阻塞资源到齐、脚本执行、同步读取和 load 派发分别标时。")
        else:
            lines.append("比较提交、阻塞样式、首次布局与第一份文字显示列表。")
    if trace.get("long_page_calls"):
        first = trace["long_page_calls"][0]
        lines.append(f"本轮最长的已记录页面调用为 `{first['name']}`，"
                     f"从 {format_ms(first['start_ms'])} 开始，持续 {format_ms(first['duration_ms'])}。")
    return lines


def render(summary, phases):
    visits = summary["visits"]
    if [v["pass"] for v in visits] != [1, 2]:
        raise ValueError("需要首访和复访的检查摘要")
    verify_phases(visits, phases)
    lines = ["# 首屏定位记录", "", "这是有采样的诊断数据。最长阶段只提示调查顺序。"
             "渲染更新覆盖按阶段取并集，重算节点按起点累计。缺失不按零计算。"]
    if summary.get("console_errors"):
        lines.append(f"控制台错误共 {summary['console_errors']} 次。先检查两轮页面是否完整。")
    for label, check, trace in zip(("首访", "复访"), visits, phases, strict=True):
        lines.extend(["", f"## {label}", "", *visit_notes(check, trace)])
    lines.extend(["", "## 交叉检查", "",
                  "用 repeat.png 验证页面，用 phases.json 检查未列出的观察尾段。"
                  "整轮 JS 火焰图无法单独说明某个阶段的耗时。"
                  "比较改动时另跑无采样交错计时。"])
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path, help="包含 summary.json 与 phases.json 的采样目录")
    parser.add_argument("--out", type=Path, required=True, help="新的 Markdown 文件")
    args = parser.parse_args()
    try:
        report = render(json.loads((args.folder / "summary.json").read_bytes()),
                        json.loads((args.folder / "phases.json").read_bytes())["visits"])
        with args.out.open("x", encoding="utf8") as file:
            file.write(report)
    except (OSError, ValueError, KeyError, TypeError) as exc:
        parser.error(f"无法生成定位记录，已有文件不会覆盖。{exc}")


if __name__ == "__main__":
    main()