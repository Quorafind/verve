"""离线核对两个版本的成对资源差，不启动浏览器。

从 target/renderer-process/<label>/summary.json 读取已通过校验的三轮以上负载对照。
默认列出增量和缺失项，--all 展开全部，--check 遇到任意正的配对差时返回 1。
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import json
import math
import re
from statistics import median

from github_metrics import complete_window
from renderer_process import TARGET
from renderer_samples import MAX_MEMORY_INTERVAL_MS, MIN_MEMORY_SAMPLES
from renderer_table import SETTLE_MS

GITHUB_RUNS = TARGET.parent / "browser-bench" / "github-home" / "runs"


@dataclass(frozen=True)
class Comparison:
    name: str
    baseline: float | None
    isolated: float | None
    delta: float | None
    increases: int

    @property
    def missing(self):
        return self.delta is None

    @property
    def increased(self):
        return self.delta is not None and self.delta > 0


def valid(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


def memory_covered(visit):
    count, ticks = visit.get("samples"), visit.get("cpu_samples")
    if type(count) is not int or type(ticks) is not int or not MIN_MEMORY_SAMPLES <= count <= ticks:
        return False
    if "memory_comparable" in visit or "max_memory_interval_ms" in visit:
        gap = visit.get("max_memory_interval_ms")
        return (visit.get("memory_comparable") is True and valid(gap) and
                gap <= MAX_MEMORY_INTERVAL_MS and
                visit.get("skipped_samples", ticks - count) == ticks - count and
                all(valid(visit.get(k, 0)) and visit.get(k, 0) <= gap
                    for k in ("first_blind_ms", "last_blind_ms", "max_interval_ms")))
    # 旧记录没有内存盲区长度。保守假设所有漏读都连续，利用轮询间隔求上界。
    interval = visit.get("max_interval_ms")
    return valid(interval) and (ticks - count + 1) * interval <= MAX_MEMORY_INTERVAL_MS


def animation_covered(animation):
    # 动画在放行前和结束后各读取一次全组内存，间隔已包含两端。
    count, gap = animation.get("samples"), animation.get("max_sample_interval_ms")
    return (type(count) is int and count >= MIN_MEMORY_SAMPLES and valid(gap)
            and gap <= MAX_MEMORY_INTERVAL_MS)


def metric(pairs, name, path):
    """先对每轮的原始数值做差，最后才换单位和舍入。缺少任一侧时不缩小样本。"""
    def value(row):
        for key in path.split("."):
            if isinstance(row, list) and key.isdigit() and int(key) < len(row):
                row = row[int(key)]
            elif isinstance(row, dict):
                if path.startswith("samples.visits.") and key.startswith("peak_") and not memory_covered(row):
                    return None
                if path.startswith("animation.peak.") and key == "peak" and not animation_covered(row):
                    return None
                row = row.get(key)
            else:
                return None
        return row if valid(row) else None

    scale = 2**20 if path.endswith("_bytes") else 1
    old, new = ([value(p[mode]) for p in pairs] for mode in ("baseline", "isolated"))
    if None in old or None in new:
        return Comparison(name, None, None, None, 0)
    differences = [b - a for a, b in zip(old, new)]
    return Comparison(name, median(old) / scale, median(new) / scale,
                      median(differences) / scale, sum(d > 0 for d in differences))


def cpu_columns(label, path):
    yield label + " CPU", path + ".cpu_ms"
    yield label + "用户态 CPU", path + ".user_ms"
    yield label + "内核态 CPU", path + ".kernel_ms"


def desktop_phases(count, long_idle, *, images=False, gpu=False):
    """GPUI 连续 Job 差值。校验期间的浏览器 CPU 也单列，不混到关页和退出。"""
    for index in range(1, count + 1):
        yield f"第 {index} 页打开至点击", f"page_{index}"
    yield "等待静置", "settle"
    yield "静置 Job 分段", "idle_job"
    if images:
        yield "静置后映像采集", "idle_images"
    if gpu:
        yield "静置后显存采集", "idle_gpu"
    yield "交互", "interaction"
    if gpu:
        yield "交互后显存采集", "interaction_gpu"
    if count > 1:
        yield "关页前校验", "close_validation"
        yield "关页", "close_page"
        yield "切回幸存页", "survivor"
        if long_idle:
            yield "延迟回收前校验", "reclaim_validation"
            yield "延迟回收 Job 分段", "reclaim_job"
    yield "退出前校验", "exit_validation"
    yield "退出", "exit"


def memory_columns(label, path):
    yield label + "提交", path + ".private_bytes"
    yield label + "私有工作集", path + ".private_working_set_bytes"
    yield label + "分页池", path + ".paged_pool_bytes"
    yield label + "非分页池", path + ".nonpaged_pool_bytes"


def diagnostic_columns(result, tabs):
    """诊断轮只比较映像和显存，不能用插入了额外采集阶段的 CPU 代替正常值。"""
    phases = [("静置", "idle")]
    if "normal_close" in result and int(tabs) > 1:
        phases.append(("关页后", "after_close"))
    if result.get("image_stats"):
        for label, path in phases:
            for title, part in (("主映像", "exe"), ("其他映像", "dll"), ("映像合计", "total")):
                yield label + title + "去重驻留", f"{path}.images.{part}.union_bytes"
    if result.get("gpu_stats"):
        phases.insert(1, ("交互后", "after_interaction"))
        for label, path in phases:
            for title, key in (("专用", "dedicated"), ("共享", "shared"), ("总提交", "total_committed")):
                yield label + "宿主 GPU " + title, f"{path}.gpu.host.{key}_bytes"


def check_gpu_members(row, count):
    """采集器保存的宿主计数必须来自此时点的宿主 PID。子进程只在明细中保留。"""
    parent = str(row.get("parent_pid"))
    phases = ["idle", "after_interaction"]
    if count > 1:
        phases.append("after_close")
    for key in phases:
        sample = row.get(key, {})
        gpu = sample.get("gpu", {})
        members = {str(pid) for pid in sample.get("processes", {})}
        values = {str(pid): info for pid, info in gpu.get("processes", {}).items()}
        if (parent not in members or set(values) != members or
                not isinstance(gpu.get("host"), dict) or gpu["host"] != values[parent]):
            raise ValueError("GPU 采样进程集合或宿主身份不匹配")

def measurements(result, tabs):
    if tabs:
        desktop = "normal_close" in result
        startup = "idle_job.job" if desktop else "idle.job_end"
        if desktop:
            for label, path in desktop_phases(int(tabs), result.get("long_idle")):
                yield from cpu_columns(label, path)
                if path.startswith("page_"):
                    yield label + "末 Job 累计提交峰值", path + ".job.peak_commit_bytes"
        yield from cpu_columns("启动至静置末", startup)
        yield "静置末累计提交峰值", startup + ".peak_commit_bytes"
        yield from cpu_columns("静置", "idle")
        yield from memory_columns("静置", "idle")
        if not desktop or result.get("scenario", "button") != "button":
            yield "静置末至动画开始 CPU", "animation.gap_cpu_ms"
            yield from cpu_columns("动画", "animation")
            yield "动画末累计 CPU", "animation.cumulative_cpu_ms"
            yield "动画放行前 Job 累计提交峰值", "animation.job_start.peak_commit_bytes"
            yield "动画末 Job 累计提交峰值", "animation.job_end.peak_commit_bytes"
            yield "动画提交采样峰值", "animation.peak.private_bytes"
            yield "动画私有工作集采样峰值", "animation.peak.private_working_set_bytes"
        if desktop:
            yield from memory_columns("交互后", "after_interaction")
            if int(tabs) > 1:
                yield from memory_columns("关页后", "after_close")
                if result.get("long_idle"):
                    yield from cpu_columns("关页后等待", "reclaimed")
                    yield from memory_columns("延迟回收后", "reclaimed")
    else:
        for i, visit in enumerate(("首访", "复访")):
            path = f"samples.visits.{i}"
            yield from cpu_columns(visit, path)
            yield visit + "末 Job 累计提交峰值", path + ".job_peak_commit_bytes"
            yield visit + "提交采样峰值", path + ".peak_private_bytes"
            yield visit + "私有工作集采样峰值", path + ".peak_private_working_set_bytes"
        yield from cpu_columns("截图及退出", "samples.tail")
    job = "job." if tabs else ""
    yield "全程用户态 CPU", job + "user_ms"
    yield "全程内核态 CPU", job + "kernel_ms"
    yield "全程 CPU", job + "cpu_ms"
    yield "全程提交峰值", job + "peak_commit_bytes"


def check_cpu(total, parts, label):
    # 分段分别舍入到毫秒后三位。缺数由对应指标标为不可比，不能当成零补入。
    if all(valid(x) for x in [total, *parts]):
        if abs(total - sum(parts)) > (len(parts) + 1) * 0.0005 + 1e-8:
            raise ValueError(f"{label} CPU 分项与总数不符")


def check_parts(phase):
    check_cpu(phase.get("cpu_ms"), [phase.get("user_ms"), phase.get("kernel_ms")], "阶段")


def check_visits(result, row):
    work = "paint_items" if result.get("scenario") in ("github-inline", "modules") else "checksum"
    if (not result.get("screenshot_sha256") or type(result.get(work)) is not int or result[work] < 1 or
            any(row.get(k) != result[k] for k in ("screenshot_sha256", work))):
        raise ValueError("缺少一致的复访截图或工作量记录")
    timings = row.get("timings", [])
    if ([v.get("pass") for v in timings] != [1, 2] or
            any(not all(valid(v.get(k)) for k in ("load_ms", "elapsed_ms", "settle_ms"))
                or not complete_window(v, SETTLE_MS) for v in timings)):
        raise ValueError("首访或复访缺少完整观察窗口")
    check_trace(row)


def check_trace(row):
    trace = row.get("samples", {})
    visits, tail = trace.get("visits", []), trace.get("tail", {})
    if ([v.get("pass") for v in visits] != [1, 2] or
            not all(v.get("available") is True for v in [*visits, tail])):
        raise ValueError("首访、复访或收尾 CPU 边界缺失")
    peaks = [v.get("job_peak_commit_bytes") for v in visits] + [row.get("peak_commit_bytes")]
    if all(map(valid, peaks)) and peaks != sorted(peaks):
        raise ValueError("两访期间 Job 累计峰值倒退")
    for phase in [*visits, tail]:
        check_parts(phase)
    for key in ("cpu_ms", "user_ms", "kernel_ms"):
        check_cpu(row.get(key), [v.get(key) for v in [*visits, tail]], "两访及收尾")


def check_desktop(result, row, count):
    if row.get("close_method") != ("cli_close" if count > 1 else "quit_only"):
        raise ValueError("关闭方法不同或未记录正常关闭")
    states = row["retired_pages"]
    if (not isinstance(states, dict) or not isinstance(states.get("idle_start"), list) or
            states["idle_start"] != states.get("idle_end")):
        raise ValueError("静置时存活文档未核验")
    if count > 1:
        closed = states.get("after_close")
        if (not isinstance(closed, list) or closed != states.get("survivor") or
                (result.get("long_idle") and closed != states.get("reclaimed"))):
            raise ValueError("关页后存活文档未核验")
    if "page_states" in row:
        from renderer_desktop import TAB_STATES
        lifecycle = row["page_states"]
        if not isinstance(lifecycle, dict) or lifecycle.keys() != states.keys():
            raise ValueError("各阶段标签状态不完整")
        for step, pages in lifecycle.items():
            expected = count if step in ("idle_start", "idle_end") else count - 1
            if (not isinstance(pages, list) or len(pages) != expected or
                    not all(isinstance(s, str) and s in TAB_STATES for s in pages) or
                    [i for i, s in enumerate(pages, 1) if s == "discarded"] != states[step]):
                raise ValueError("各阶段标签状态与回收记录不符")
    # 只合计 stage() 写出的连续 Job 差值，避免重复加入重叠的逐进程快照。
    phases = desktop_phases(count, result.get("long_idle"), images=result.get("image_stats"),
                            gpu=result.get("gpu_stats"))
    stages = [row.get(key, {}) for _, key in phases]
    for stage in stages:
        check_parts(stage)
    peaks = [stage.get("job", {}).get("peak_commit_bytes") for stage in stages]
    known = [peak for peak in peaks if valid(peak)]
    if known != sorted(known):
        raise ValueError("窗口各阶段 Job 累计峰值倒退")
    for key in ("cpu_ms", "user_ms", "kernel_ms"):
        check_cpu(row["job"].get(key), [s.get(key) for s in stages], "窗口分段")
    check_parts(row.get("idle_job", {}).get("job", {}))
    if "reclaimed" in row:
        check_parts(row["reclaimed"])


def check_animation(row):
    animation = row.get("animation", {})
    check_parts(animation)
    idle = row.get("idle", {}).get("cumulative_cpu_ms")
    if not valid(idle) or animation.get("signal") != "done-120-544px":
        raise ValueError("缺少静置累计 CPU 或动画完成信号")
    check_cpu(animation.get("cumulative_cpu_ms"),
              [idle, animation.get("gap_cpu_ms"), animation.get("cpu_ms")], "动画末")
    # 进程退出也不会降低操作系统已记录的累计峰值。
    checkpoints = [animation.get(k, {}) for k in ("job_start", "job_end")] + [row["job"]]
    peaks = [point.get("peak_commit_bytes") for point in checkpoints]
    if all(map(valid, peaks)) and peaks != sorted(peaks):
        raise ValueError("动画期间 Job 累计峰值倒退")


def groups(result, *, diagnostics=False):
    if result.get("status") != "complete" or not result.get("runs"):
        raise ValueError("采样未完成")
    flags = [result.get(k, False) for k in ("gpu_stats", "image_stats")]
    if any(type(flag) is not bool for flag in flags) or any(flags) != diagnostics:
        raise ValueError("额外采集显存或映像的诊断轮须单独分析，请单独使用 --diagnostics")
    if diagnostics and (not isinstance(result["runs"], dict) or
                        (result.get("gpu_stats") and "normal_close" not in result)):
        raise ValueError("仅支持窗口映像诊断，显存诊断需使用 GPUI")
    runs = result["runs"]
    desktop = "normal_close" in result
    # 旧版脚本只能生成单进程基线，保留这些已核验过的历史记录。
    baseline_isolated = result.get("baseline_renderer_process", False)
    if type(baseline_isolated) is not bool or (desktop and baseline_isolated):
        raise ValueError("基线进程模式无效")
    scenarios = (("table", "github-inline", "modules") if isinstance(runs, list) else
                 ("button", "cards", "gallery") if desktop else ("cards", "gallery"))
    if result.get("scenario", scenarios[0]) not in scenarios:
        raise ValueError("负载场景与测量类型不符")
    if desktop and (type(result["normal_close"]) is not bool or isinstance(runs, list)):
        raise ValueError("正常关闭标记无效")
    for tabs, pairs in ({None: runs} if isinstance(runs, list) else runs).items():
        if tabs is not None and (not str(tabs).isdigit() or not 1 <= int(tabs) <= 8):
            raise ValueError("仅支持正常窗口和固定两访负载")
        if not isinstance(pairs, list) or len(pairs) < 3 or any(
                not isinstance(p, dict) or set(p) != {"baseline", "isolated"} for p in pairs):
            raise ValueError("需要至少三轮完整配对")
        count = int(tabs) if tabs else 2
        if desktop:
            from renderer_desktop import check_geometry
            if count > 1 and not result["normal_close"]:
                raise ValueError("强制结束不能用来比较正常关页开销")
            check_geometry(tabs, pairs)
        reference = pairs[0]["baseline"]
        if tabs and not desktop:
            live = reference.get("live_documents")
            if (not isinstance(live, list) or not live or
                    any(not isinstance(doc, list) or len(doc) != 2 or
                        any(type(n) is not int for n in doc) or not 1 <= doc[0] <= count for doc in live)
                    or len({doc[0] for doc in live}) != len(live) or live[-1][0] != count):
                raise ValueError("存活文档记录无效")
        for pair in pairs:
            a, b = pair["baseline"], pair["isolated"]
            if tabs:
                field = "retired_pages" if desktop else "live_documents"
                if not a.get(field) or a[field] != b.get(field):
                    raise ValueError("存活文档不同或缺少核验记录")
                if desktop and a.get("page_states") != b.get("page_states"):
                    raise ValueError("配对的标签冻结或活动状态不同")
                if not desktop and any("viewport_rect" in row for row in (reference, a, b)):
                    from renderer_workload import viewport_rect
                    if any(viewport_rect(row.get("viewport_rect")) != reference.get("viewport_rect")
                           for row in (a, b)):
                        raise ValueError("Rune 实测视口不一致")
                    diff = b.get("viewport_diff", {})
                    _, _, width, height = map(round, reference["viewport_rect"])
                    if (diff.get("pixels") != width * height or min(width, height) < 1 or
                            diff.get("above_three") != 0 or not valid(diff.get("max_channel_delta")) or
                            diff["max_channel_delta"] > 3):
                        raise ValueError("Rune 整块网页像素不同或缺少核验记录")
                if not desktop and any(not reference.get(k) or a.get(k) != reference[k] or b.get(k) != reference[k]
                                       for k in (field, "pixels")):
                    raise ValueError("跨轮存活文档或截图采样不一致")
            for mode, row in pair.items():
                job = row.get("job", {}) if tabs else row
                if tabs and (type(job.get("active")) is not int or job["active"] != 0):
                    raise ValueError("存在未退出进程或缺少退出记录")
                expected = 1 + count if mode == "isolated" or baseline_isolated else 1
                if type(job.get("process_count")) is not int or job["process_count"] != expected:
                    raise ValueError("Job 进程数与负载不符")
                check_cpu(job.get("cpu_ms"), [job.get("user_ms"), job.get("kernel_ms")], "全程")
                if not tabs:
                    check_visits(result, row)
                else:
                    check_parts(row.get("idle", {}))
                    if desktop:
                        check_desktop(result, row, count)
                        if result.get("gpu_stats"):
                            check_gpu_members(row, count)
                    else:
                        check_parts(row.get("idle", {}).get("job_end", {}))
                    if not desktop or result.get("scenario", "button") != "button":
                        check_animation(row)
                    elif "animation" in row:
                        raise ValueError("按钮场景包含额外动画负载")
        columns = diagnostic_columns if diagnostics else measurements
        yield tabs, len(pairs), [metric(pairs, name, path) for name, path in columns(result, tabs)]


def github_report(baseline, isolated, show_all=False):
    """两套公开首页结果按轮号对齐。动态资源可能不同，正差需在固定输入复核。"""
    from github_report import usable

    baseline_isolated = baseline.get("renderer_process")
    if type(baseline_isolated) is not bool or isolated.get("renderer_process") is not True:
        raise ValueError("公开首页需要明确的基线进程模式，候选必须为独立渲染进程")
    for data in (baseline, isolated):
        if (not usable(data) or data["status"] != "complete" or data["rounds"] < 3 or
                data["reduced_motion"] or
                data.get("process_stats") is not True or data.get("process_samples") is not True):
            raise ValueError("公开首页需要至少三轮默认动效和完整采样")
    if any(baseline[key] != isolated[key] for key in ("platform", "fixture_sha256", "target", "rounds")):
        raise ValueError("公开首页的平台、固定样本、离线变更目标或轮数不同")
    pairs = []
    for a, b in zip(baseline["live"], isolated["live"], strict=True):
        pair = {"baseline": a["process_stats"], "isolated": b["process_stats"]}
        for role, row in pair.items():
            expected = 3 if role == "isolated" or baseline_isolated else 1
            if type(row.get("process_count")) is not int or row["process_count"] != expected:
                raise ValueError("公开首页两访进程数不符")
            check_parts(row)
            check_trace(row)
        pairs.append(pair)
    data = [metric(pairs, name, path) for name, path in measurements({}, None)]
    code, text = format_report("GitHub 公开首页", [(None, len(pairs), data)], show_all, baseline_isolated)
    return code, text + "\n联网两组按轮号对齐。动态内容和网络会变化，差额须用固定输入复核。\n"


def report(label, result, show_all=False, *, diagnostics=False):
    return format_report(label, groups(result, diagnostics=diagnostics), show_all,
                         result.get("baseline_renderer_process", False))


def format_report(label, comparisons, show_all, baseline_isolated):
    lines = []
    status = 0
    base = "隔离基线" if baseline_isolated else "单进程基线"
    for tabs, rounds, data in comparisons:
        suffix = f" · {tabs} 页" if tabs else ""
        higher = sum(row.increased for row in data)
        missing = sum(row.missing for row in data)
        status = max(status, 2 if missing else 1 if higher else 0)
        lines += [f"## {label}{suffix}（{base}与隔离候选）", "",
                  f"{rounds} 对样本，{len(data)} 项中 {higher} 项增加，{missing} 项缺失或采样不足。", ""]
        if not show_all and not (higher or missing):
            continue
        lines += [f"| 指标 | {base} | 隔离候选 | 配对差 | 增加轮数 |", "|---|---:|---:|---:|---:|"]
        for row in data:
            if row.missing:
                lines.append(f"| {row.name} | – | – | 不可比 | – |")
            elif row.increased or show_all:
                lines.append(f"| {row.name} | {row.baseline:.4f} | {row.isolated:.4f} | "
                             f"{row.delta:+.5g} | {row.increases}/{rounds} |")
        lines.append("")
    return status, "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("labels", nargs="*", help="已有成对测量的目录名")
    parser.add_argument("--github-pair", nargs=2, metavar=("BASE", "ISOLATED"),
                        help="两个已使用 --process-samples 的 GitHub 首页测量名称")
    parser.add_argument("--diagnostics", action="store_true", help="单独核对映像去重驻留与宿主显存")
    parser.add_argument("--all", action="store_true", help="同时列出持平与下降项")
    parser.add_argument("--check", action="store_true", help="任何配对差中位数大于零时返回 1")
    args = parser.parse_args()
    if args.diagnostics and args.github_pair:
        parser.error("请将映像和显存诊断单独运行")
    if not args.labels and not args.github_pair:
        parser.error("请提供负载目录名或 --github-pair")
    for name in [*args.labels, *(args.github_pair or [])]:
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}", name):
            parser.error("无效的结果目录名")
    print("# 渲染进程资源核对\n\nCPU 单位为毫秒，内存为 MiB。两版分列中位数，配对差为候选减基线的中位数。"
          "各阶段存在交叠，不相加抵消。正差只标记本次样本，需复测确认原因。\n")
    if args.diagnostics:
        print("仅比较映像和显存诊断。多进程共享页已包含在去重驻留中，另见原始报告。"
              "显存只列宿主，各 PID 及不同资源口径不能相加。\n")
    status = 0
    if args.github_pair:
        try:
            a, b = (json.loads((GITHUB_RUNS / name / "summary.json").read_bytes())
                    for name in args.github_pair)
            status, text = github_report(a, b, args.all)
        except (OSError, KeyError, ValueError, TypeError, AttributeError) as error:
            parser.error(f"公开首页无法比较，{error}")
        print(text)
    for name in args.labels:
        try:
            data = json.loads((TARGET / name / "summary.json").read_bytes())
            code, text = report(name, data, args.all, diagnostics=args.diagnostics)
        except (OSError, KeyError, ValueError, TypeError, AttributeError) as error:
            parser.error(f"{name} 无法比较，{error}")
        print(text)
        status = max(status, code)
    return status if args.check or status == 2 else 0


if __name__ == "__main__":
    raise SystemExit(main())
