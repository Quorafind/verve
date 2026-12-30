"""只比较同口径结果，保留单次异常和未观察到的里程碑。"""

from __future__ import annotations

import json
import math
from pathlib import Path
from statistics import median

from github_metrics import POSITIONS, RESIZE, SWEEP_STEPS, complete_window, valid_layout_counts

SCENES = {
    "width": "改宽", "height": "改高", "both": "宽高同变", "breakpoint": "跨全局断点",
    "class": "切换类名", "paint": "仅改外观", "geometry": "改变元素尺寸",
}
FIELDS = {
    "commit_ms": "文档提交",
    "first_text_list_ms": "首段文字", "load_ms": "加载结束",
    "first_large_text_list_ms": "大字出现", "micro_ms": "微任务",
    "style_ms": "样式", "layout_ms": "布局",
}
COUNTERS = {
    "style_visited": "样式检查节点", "style_restyled": "重算样式节点",
    "layout_nodes": "布局节点", "layout_full": "完整布局次数",
    "display_revisions": "绘制列表更新", "paint_items": "最终绘制项",
}


def usable(data: dict) -> bool:
    """不把未完成、旧格式或损坏的运行结果作为基线。"""
    try:
        if data["schema"] != 1 or data["status"] not in ("complete", "offline"):
            return False
        if data["verified"] != {"resize": 7, "mutate": 6} or data["errors"]:
            return False
        if not data["fixture_sha256"] or not data["platform"] or not data["target"]:
            return False
        for key in SCENES:
            scene = data["engine"][key]
            if not isinstance(scene["full"], int) or not 0 <= scene["full"] <= 32:
                return False
            for phase in ("event", "style", "layout", "list", "total"):
                pair = scene[phase]
                if len(pair) != 2 or not 0 <= pair[0] <= pair[1] or not math.isfinite(pair[1]):
                    return False
        if not valid_layout_counts(data["engine"]):
            return False
        if data.get("extended"):
            route = tuple((r["leg"], r["start"], r["end"]) for r in data["sweep"])
            if route != SWEEP_STEPS or set(data["positions"]) != set(POSITIONS):
                return False
        if data["rounds"] != len(data["live"]):
            return False
        if (data["status"] == "offline") != (data["rounds"] == 0):
            return False
        for i, sample in enumerate(data["live"], 1):
            if sample["round"] != i or [row["pass"] for row in sample["visits"]] != [1, 2]:
                return False
            for row in sample["visits"]:
                if not complete_window(row) or not row["display_revisions"] or not row["paint_items"]:
                    return False
                if not row["css_unique"] or not row["script_unique"]:
                    return False
                for key in (*FIELDS, *COUNTERS, "css_unique", "script_unique"):
                    if row[key] is None and key == "first_large_text_list_ms":
                        continue
                    if not math.isfinite(row[key]) or row[key] < 0:
                        return False
        return isinstance(data["reduced_motion"], bool)
    except (KeyError, TypeError, ValueError, OverflowError):
        return False


def baseline_for(folder: Path, label: str | None, *, offline=False, reduced=False,
                 renderer_process=True) -> dict | None:
    parent = folder.parent
    if label:
        candidates = [parent / label / "summary.json"]
    else:
        candidates = sorted(parent.glob("*/summary.json"),
                            key=lambda f: f.stat().st_mtime_ns, reverse=True)
    for path in candidates:
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if not usable(data) or data.get("label") != path.parent.name:
            continue
        if label or offline or (data["status"] == "complete" and data["reduced_motion"] == reduced
                                and data.get("renderer_process") is renderer_process):
            return data
    if label:
        raise ValueError(f"找不到完整可用的基线 {label}")
    return None


def number(value: float | None) -> str:
    return "—" if value is None else f"{value:.2f}"


def difference(now: float | None, before: float | None) -> str:
    if now is None or before is None:
        return "—"
    change = now - before
    ratio = f" ({change / before:+.1%})" if before else ""
    return f"{change:+.2f}{ratio}"


def center(values: list[float | None]) -> float | None:
    # 缺少大字样本时不剔除慢轮后再算中位数。
    return median(values) if values and None not in values else None


def resource_counts(data: dict) -> set[tuple[int, int]]:
    return {(v["css_unique"], v["script_unique"])
            for sample in data["live"] for v in sample["visits"]}


def web_table(data: dict, base: dict | None) -> list[str]:
    if not data["live"]:
        return ["本次没有可用的联网数据。"]
    counts = resource_counts(data)
    lines = [
        f"成功 {len(data['live'])} / {data['rounds']} 组。每个新进程连续访问两次。",
        "资源记录中的 CSS / 脚本去重数为 " +
        "、".join(f"{a} / {b}" for a, b in sorted(counts)) + "。",
    ]
    if len(counts) > 1 or (base and counts != resource_counts(base)):
        lines.append("**资源数量发生变化，页面内容或加载路径可能不同。**")
    if base and data["rounds"] != base["rounds"]:
        lines.append("两轮样本数量不同，差异仅供定位。")
    if any(v["first_large_text_list_ms"] is None
           for r in data["live"] for v in r["visits"]):
        lines.append("部分访问未观察到大字阈值，相应中位数不参与比较。")
    lines += ["", "| 访问 | 阶段 | 每轮样本 | 中位数 | 基线中位数 | 变化 |",
              "| --- | --- | --- | ---: | ---: | ---: |"]
    for i, label in enumerate(["首次", "重复"]):
        for key, heading in FIELDS.items():
            values = [r["visits"][i][key] for r in data["live"]]
            prev = center([r["visits"][i][key] for r in base["live"]]) if base else None
            now = center(values)
            fields = [label, heading, "、".join(map(number, values)),
                      number(now), number(prev), difference(now, prev)]
            lines.append("| " + " | ".join(fields) + " |")
    lines += [
        "", "首段文字与大字出现来自绘制列表。大字需达到 32 CSS 像素和 50% 不透明度。",
        "微任务、样式和布局包含加载结束后 6.5 秒的观察期。联网波动、页面改版和系统缓存都会影响耗时。",
        "未测量物理上屏、FCP 或 LCP。各组重复访问截图见 " +
        "、".join(f"[第 {r['round']} 组](live-{r['round']:02}.png)" for r in data["live"]) + "。",
        "", "### CSS、DOM 与绘制工作量", "",
        "各列取多组计数的中位数。同一节点可能参与多次样式检查或排版，累计次数可超过页面元素总数。",
        "", "| 访问 | " + " | ".join(COUNTERS.values()) + " |", "| --- |" + " ---: |" * len(COUNTERS),
    ]
    for i, label in enumerate(["首次", "重复"]):
        counts = [median(r["visits"][i][key] for r in data["live"]) for key in COUNTERS]
        lines.append("| " + label + " | " + " | ".join(f"{value:g}" for value in counts) + " |")
    return lines


def engine_table(data: dict, base: dict | None) -> list[str]:
    if not data["engine"]:
        return ["没有可用的离线结果。"]
    lines = [f"固定样本 SHA-256 `{data['fixture_sha256']}`。",
             f"全量对照通过 {sum(data['verified'].values())} / 13 组。每个计时场景预热 2 步，采样 32 步。"]
    if source := data.get("source_counts"):
        lines += [
            "",
            f"片段中有 {source['tags']} 个起始标签，含 {source['style_blocks']} 个样式块。"
            f"样式文本里出现 {source['media']} 处 `@media`、{source['container']} 处 `@container`、"
            f"{source['supports']} 处 `@supports`、{source['property']} 处 `@property` 和 "
            f"{source['has']} 处 `:has()`。这里保留重复引用，实际匹配情况随视口和 DOM 状态变化。",
        ]
    if base and data["fixture_sha256"] != base["fixture_sha256"]:
        lines.append("**固定样本不同，已停用离线差异计算。**")
        base = None
    if "target" in data:
        lines.append(f"DOM 变更目标为 `{data['target']}`。序号从 0 开始。")
    same_target = base and data.get("target") == base["target"]
    if base and not same_target:
        lines.append("变更目标不同，已停用 DOM 变更耗时的对比。")
    lines += ["", "| 场景 | 通知或操作 | 样式 | 布局 | 合计 | P95 | 整页样式次数 | 中位数变化 | P95 变化 |",
              "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"]
    for key, label in SCENES.items():
        if key not in data["engine"]:
            continue
        row = data["engine"][key]
        now = row["total"]
        comparable = base and (same_target or key not in {"class", "paint", "geometry"})
        prev = base["engine"][key]["total"] if comparable else [None, None]
        fields = [label, number(row["event"][0]), number(row["style"][0]), number(row["layout"][0]),
                  number(now[0]), number(now[1]), str(row["full"]),
                  difference(now[0], prev[0]), difference(now[1], prev[1])]
        lines.append("| " + " | ".join(fields) + " |")
    lines += ["", "阶段和合计列为中位数。合计包含快照与绘制列表生成，各列分位数独立计算。"]
    if "layout_full" in data["engine"].get("width", {}):
        lines += [
            "", "### 缩放时的布局工作量", "",
            "整树重建次数按 32 步统计。重排节点数为每步的中位数 / P95。旧版未记录的指标显示为 —。",
            "", "| 场景 | 整树重建次数 | 基线重建次数 | 重排节点数 | 基线重排节点数 |",
            "| --- | ---: | ---: | ---: | ---: |",
        ]
        for key in RESIZE:
            current = data["engine"][key]
            previous = base["engine"][key] if base else {}
            fields = [SCENES[key], str(current["layout_full"]), str(previous.get("layout_full", "—")),
                      " / ".join(map(str, current["relayout_nodes"])),
                      " / ".join(map(str, previous.get("relayout_nodes", ["—"])))]
            lines.append("| " + " | ".join(fields) + " |")
    return lines


def extended_tables(data: dict) -> list[str]:
    lines = []
    if sweep := data.get("sweep"):
        lines += [
            "", "## 多断点往返", "",
            f"通过 {len(sweep)} 步全量对照。表内每行为单次测量，单位为毫秒。"
            "级联元素数含样式共享命中，另一次执行中独立计数。完整路径见 [全部尺寸](sweep.out)。",
            "", "| 方向 | CSS 像素 | 通知 | 样式 | 布局 | 合计 | 级联元素 | 整页样式 | 整树重建 | 重排节点 |",
            "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
        ]
        for row in sweep:
            a, b = sorted(int(row[k].split("x")[0]) for k in ("start", "end"))
            if (a, b) not in {(767, 768), (1011, 1012), (1279, 1280), (740, 975)}:
                continue
            fields = ["首次" if row["leg"] == "first" else "返回", f"{row['start']} → {row['end']}",
                      *(number(row[k]) for k in ("event", "style", "layout", "total")),
                      str(row["elements"]), "是" if row["full"] else "否",
                      "是" if row["layout_full"] else "否", str(row["relayout_nodes"])]
            lines.append("| " + " | ".join(fields) + " |")
    if positions := data.get("positions"):
        lines += [
            "", "## X / Y 移动专项", "",
            "独立合成页面含 400 个无关兄弟元素。每项先对照完整布局，再预热两步、采样 32 步。"
            "时间与重排节点数均为中位数 / P95。完整布局次数由布局引擎报告。",
            "", "| 场景 | 布局耗时 | 合计耗时 | 重排节点数 | 完整布局次数 |",
            "| --- | ---: | ---: | ---: | ---: |",
        ]
        for key in POSITIONS:
            row = positions[key]
            fields = [f"`{key}`", *(" / ".join(f"{n:.3f}" for n in row[k]) for k in ("layout", "total")),
                      " / ".join(map(str, row["relayout_nodes"])), f"{row['full']} / 32"]
            lines.append("| " + " | ".join(fields) + " |")
    return lines


def render_mode(data: dict) -> str:
    if data.get("renderer_process") is True:
        mode = "独立渲染进程"
    elif data.get("renderer_process") is False:
        mode = "单进程"
    else:
        return "未记录进程模式"
    if data.get("rebuilt") is False and not data.get("process_stats"):
        mode += "，复用已有程序，未核验进程数"
    return mode


def make_report(data: dict, baseline: dict | None) -> str:
    state = {"incomplete": "未完成", "offline": "仅离线，缺少联网复测", "complete": "已完成"}
    motion = "减少动效" if data["reduced_motion"] else "默认动效"
    lines = [
        f"# Verve · GitHub 首页复测 · {data['label']}", "",
        f"**{state[data['status']]}**　{' / '.join(data['platform'])}　{data['utc']}",
        "", "耗时单位为毫秒。变化为本次减基线，正数表示变慢。",
    ]
    if data["live"]:
        lines.append(f"本次联网模式为{render_mode(data)}。")
    if baseline:
        mode = f"（{render_mode(baseline)}）" if baseline["live"] else "（仅离线）"
        lines.append(f"对照基线为 `{baseline['label']}`{mode}。")
    if data["errors"]:
        lines += ["", "**缺失或无效的数据**", ""] + ["- " + str(err) for err in data["errors"]]
        baseline = None
    if baseline and data["platform"] != baseline["platform"]:
        lines.append("平台或架构不同，已停用差异计算。")
        baseline = None
    online = baseline
    if baseline and (data["reduced_motion"] != baseline["reduced_motion"] or not baseline["live"]):
        lines.append("基线动效条件不同或没有联网数据，已停用联网差异计算。")
        online = None
    lines += ["", f"## 联网首页 · {motion} · 1280 × 800", ""] + web_table(data, online)
    lines += ["", "## 离线 DOM 与样式", ""] + engine_table(data, baseline)
    lines += extended_tables(data)
    return "\n".join(lines) + "\n"
