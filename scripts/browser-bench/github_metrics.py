"""读取 GitHub 首页两轮检查和窗口缩放基准。只返回固定名称的数值指标。"""

import math
import re


_REPORT = re.compile(
    r'url=https://github\.com/ final_url=https://github\.com/ '
    r'title="GitHub\b(?:[^"\\]|\\.)*" elapsed_ms=([0-9]+) '
    r'paint_items=([0-9]+) sandbox_clean=true'
)
_CHECK = (
    "pass commit_ms first_list_ms first_text_list_ms first_large_text_start_ms "
    "first_large_text_list_ms first_large_text_opaque_ms load_ms display_revisions settle_ms"
)
_ACCOUNTS = (
    "script compile timers micro events frames turn style_forced style_frame "
    "layout_forced layout_frame idle"
)
_COUNTERS = "style_dirty style_restyled style_full layout_nodes layout_full"
_STYLE = "passes dirty visited changed refresh_ms diff_ms animation_ms"
_RESOURCE = "count unique first_start_ms last_end_ms longest_ms"
_DECIMAL = r"[0-9]+(?:\.[0-9]+)?"
_ACCOUNT = re.compile(rf"({_DECIMAL})ms\(([0-9]+)\)")
SETTLE_MS = 6500


def complete_window(row: dict, settle_ms: int = SETTLE_MS) -> bool:
    """配置的等待时间不等于实际观察时长。排除因总超时而提前结束的访问。"""
    return (row["settle_ms"] == settle_ms and math.isfinite(row["elapsed_ms"])
            and row["elapsed_ms"] >= row["load_ms"] + settle_ms)


def _integer(value: str) -> int:
    if not re.fullmatch(r"[0-9]+", value):
        raise ValueError("expected a non-negative integer")
    return int(value)


def _ms(value: str) -> float:
    if not re.fullmatch(_DECIMAL, value) or not math.isfinite(float(value)):
        raise ValueError("expected a finite non-negative duration")
    return float(value)


def _fields(lines: list[str], prefix: str, required: str) -> dict[str, str]:
    rows = [line.removeprefix(prefix) for line in lines if line.startswith(prefix)]
    if len(rows) != 1:
        raise ValueError(f"expected exactly one {prefix.strip()} row per pass")
    fields = {}
    for token in rows[0].split():
        key, _, value = token.partition("=")
        if not key or not value or key in fields:
            raise ValueError(f"invalid or duplicate field in {prefix.strip()}")
        fields[key] = value
    # 不把日志中的任意字段名或文本透传给报告。
    try:
        return {key: fields[key] for key in required.split()}
    except KeyError as error:
        raise ValueError(f"missing {error.args[0]} in {prefix.strip()}") from None


def load_window(line: str) -> dict[str, int]:
    """回环页面无需外站资源计数，仍按同一检查行协议读取观察期。"""
    return {key: _integer(value) for key, value in
            _fields([line], "[check] ", "pass load_ms settle_ms").items()}


def _live_pass(report: str, lines: list[str], number: int) -> dict:
    match = _REPORT.fullmatch(report)
    if not match or not int(match[2]):
        raise ValueError(f"pass {number}: invalid public GitHub homepage or empty paint")
    result = {"elapsed_ms": int(match[1]), "paint_items": int(match[2])}
    for key, value in _fields(lines, "[check] ", _CHECK).items():
        if key.startswith("first_large_text_") and value == "-":
            result[key] = None
        else:
            result[key] = _integer(value)
    if result["pass"] != number or not result["display_revisions"]:
        raise ValueError(f"expected pass {number} with a display update")

    for kind in ("css", "script"):
        row = _fields(lines, f"[resources] {kind} ", _RESOURCE)
        for key, value in row.items():
            result[f"{kind}_{key}"] = _integer(value)
        if not 0 < result[f"{kind}_unique"] <= result[f"{kind}_count"]:
            raise ValueError(f"invalid {kind} resource counts")

    for key, value in _fields(lines, "[trace] accounts: ", _ACCOUNTS).items():
        account = _ACCOUNT.fullmatch(value)
        if not account:
            raise ValueError(f"invalid {key} account")
        result[f"{key}_ms"] = _ms(account[1])
        result[f"{key}_calls"] = int(account[2])
    for kind in ("style", "layout"):
        total = result[f"{kind}_forced_ms"] + result[f"{kind}_frame_ms"]
        if not math.isfinite(total):
            raise ValueError(f"invalid {kind} total")
        result[f"{kind}_ms"] = round(total, 1)

    for key, value in _fields(lines, "[trace] counters: ", _COUNTERS).items():
        result[key] = _integer(value)
    for kind in ("style_full", "style_incremental"):
        for key, value in _fields(lines, f"[trace] {kind}: ", _STYLE).items():
            result[f"{kind}_{key}"] = _ms(value) if key.endswith("_ms") else _integer(value)
    result["style_visited"] = result["style_full_visited"] + result["style_incremental_visited"]
    return result


def parse_live(stdout: str, stderr: str) -> list[dict]:
    """每次导航独立校验；不能用第二轮的统计补齐第一轮缺失的字段。"""
    reports = [line.strip() for line in stdout.splitlines() if line.strip()]
    passes = []
    for line in stderr.splitlines():
        line = line.strip()
        if line.startswith("[check] pass="):
            passes.append([])
        if passes and not line.startswith("[check] screenshot_and_png_ms="):
            passes[-1].append(line)
    if len(reports) != 2 or len(passes) != 2:
        raise ValueError("expected two complete GitHub homepage passes")
    return [_live_pass(report, lines, i)
            for i, (report, lines) in enumerate(zip(reports, passes), 1)]


_PHASES = ("event", "style", "layout", "list", "total")
RESIZE = ("width", "height", "both", "breakpoint")
_BENCH = re.compile(
    r"(\S+)"
    + "".join(rf"\s+{phase}\s+({_DECIMAL})/({_DECIMAL})" for phase in _PHASES)
    + r"\s+ms \(p50/p95\)\s+full=(?P<full>[0-9]+)/32"
    + r"(?:\s+layout_full=(?P<layout_full>[0-9]+)/32\s+relayout_nodes=(?P<nodes>[0-9]+/[0-9]+))?"
)


def valid_layout_counts(scenes: dict) -> bool:
    """旧版整组无布局计数。新版四项缩放必须同时提供完整计数。"""
    if not any("layout_full" in row or "relayout_nodes" in row for row in scenes.values()):
        return True
    for name, row in scenes.items():
        if name not in RESIZE:
            if "layout_full" in row or "relayout_nodes" in row:
                return False
            continue
        full, pair = row.get("layout_full"), row.get("relayout_nodes")
        if type(full) is not int or not 0 <= full <= 32:
            return False
        if not isinstance(pair, list) or len(pair) != 2 or not all(type(n) is int for n in pair):
            return False
        if not 0 <= pair[0] <= pair[1]:
            return False
    return True


def parse_bench(stdout: str, expected: tuple[str, ...]) -> dict[str, dict]:
    """只接收预期场景各一组的 32 次测量，时间单位为毫秒。"""
    if not expected or len(set(expected)) != len(expected):
        raise ValueError("expected distinct benchmark scenario names")
    result = {}
    for line in stdout.splitlines():
        if not line.strip():
            continue
        match = _BENCH.fullmatch(line.strip())
        if not match or match[1] not in expected or match[1] in result:
            raise ValueError("invalid, unexpected or duplicate benchmark row")
        row = {}
        for index, phase in enumerate(_PHASES):
            median = _ms(match[2 + 2 * index])
            p95 = _ms(match[3 + 2 * index])
            if p95 < median:
                raise ValueError(f"{phase} p95 is below its median")
            row[phase] = [median, p95]
        row["full"] = int(match["full"])
        if row["full"] > 32:
            raise ValueError("full count exceeds sample count")
        if match["layout_full"] is not None:
            row["layout_full"] = int(match["layout_full"])
            row["relayout_nodes"] = list(map(int, match["nodes"].split("/")))
        result[match[1]] = row
    if len(result) != len(expected):
        raise ValueError("missing benchmark scenarios")
    if not valid_layout_counts(result):
        raise ValueError("invalid or incomplete resize layout counts")
    return result


# 与 viewport_bench 的两条独立路线一致，不能只按终点配对。
_SIZES = (
    "740x660 767x660 768x660 769x660 975x660 975x695 1011x695 1012x695 "
    "1013x695 1190x748 1279x748 1280x748 1281x748 1366x768"
).split()
SWEEP_STEPS = tuple(
    (leg, start, end)
    for route in (_SIZES, ["740x660", "975x660"])
    for leg, path in (("first", route), ("return", route[::-1]))
    for start, end in zip(path, path[1:])
)
_SWEEP_FLAGS = r"full=(true|false) elements=([0-9]+)"
_SWEEP_CHECK = re.compile(_SWEEP_FLAGS + r" containers=(?:true|false) boxes=[0-9]+ ok")
_SWEEP_TIME = re.compile(
    "".join(rf"{phase}\s+({_DECIMAL})\s+" for phase in _PHASES)
    + r"ms\s+" + _SWEEP_FLAGS + r" layout_full=(true|false) relayout_nodes=([0-9]+)"
)
POSITIONS = tuple(
    f"{kind}.{axis}"
    for kind in ("absolute", "relative", "translate", "transform", "svg")
    for axis in ("x", "y")
)


def _rows(text: str) -> list[str]:
    return [line.strip() for line in text.splitlines() if line.strip()]


def parse_sweep(verified: str, timed: str) -> list[dict]:
    """逐步核对尺寸、方向与级联工作量，保留全量重算和零重算的真实结果。"""
    result = []
    for (leg, start, end), check, perf in zip(
        SWEEP_STEPS, _rows(verified), _rows(timed), strict=True
    ):
        prefix = f"{leg} {start}->{end} CSS px "
        valid = check.startswith(prefix) and _SWEEP_CHECK.fullmatch(check[len(prefix):].lstrip())
        sample = perf.startswith(prefix) and _SWEEP_TIME.fullmatch(perf[len(prefix):].lstrip())
        if not valid or not sample:
            raise ValueError(f"invalid sweep step: expected {prefix.strip()}")
        *times, full, elements, layout_full, nodes = sample.groups()
        if (full, elements) != valid.groups():
            raise ValueError(f"inconsistent sweep verification at {prefix.strip()}")
        result.append({
            "leg": leg, "start": start, "end": end,
            **dict(zip(_PHASES, map(_ms, times), strict=True)),
            "full": full == "true", "elements": _integer(elements),
            "layout_full": layout_full == "true", "relayout_nodes": _integer(nodes),
        })
    return result


def parse_positions(verified: str, timed: str) -> dict[str, dict]:
    """移动场景复用 32 次测量校验，另检查重排节点数的分位数。"""
    if _rows(verified) != [f"{name} move and restore ok" for name in POSITIONS]:
        raise ValueError("incomplete or invalid position verification")
    timings = []
    nodes = {}
    for name, line in zip(POSITIONS, _rows(timed), strict=True):
        timing, sep, pair = line.rpartition(" relayout_nodes=")
        if not sep or not timing.startswith(name + " "):
            raise ValueError(f"expected position sample for {name}")
        median, p95 = map(_integer, pair.split("/"))
        if p95 < median:
            raise ValueError("relayout_nodes p95 is below its median")
        nodes[name] = [median, p95]
        timings.append(timing)
    result = parse_bench("\n".join(timings), POSITIONS)
    for name, counts in nodes.items():
        result[name]["relayout_nodes"] = counts
    return result
