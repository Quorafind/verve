"""汇总同一组版本的真实三站 --no-capture 目录，保留原始配对。"""

import argparse
import json
from math import ceil, isclose, isfinite
from pathlib import Path
import re
from statistics import median
from typing import NamedTuple

from renderer_real_windows import MIB, SITES
from renderer_switch_windows import STAGES, STEPS, summarize
from renderer_windows import check_stage

# 按 GitHub、Python.org、Wikipedia 展开，每站依次为脚本数、图片像素和、元素数。
GROUPS = ((0, "全部"), (2, "GitHub 脚本、像素相同"), (3, "GitHub 脚本、像素、元素相同"),
          (9, "三站各自脚本、像素、元素相同"))


class Sample(NamedTuple):
    signature: tuple
    metrics: dict
    times: list


def number(x, *, positive=False):
    if type(x) not in (int, float) or not isfinite(x) or x < 0 or (positive and x == 0):
        raise ValueError(f"无效计数 {x!r}")
    return x


def job_deltas(run, count):
    # 单进程版三个窗口共享 PID。两版都直接对整树 Job 的累计计数做差。
    # 旧记录完全没有分项时仍能比较总量，不能将分项缺失或回退补成零。
    if not any("job" in run[s] for s in STAGES) and not {"user_ms", "kernel_ms"} & run["job"].keys():
        return {}
    previous = (0, 0, 0)
    result = {}
    for phase in (*STAGES, "job"):
        final = phase == "job"
        job = run["job"] if final else run[phase]["job"]
        if job["process_count"] != count or job["active"] != (0 if final else count):
            raise ValueError(f"{phase} Job 进程数不符")
        current = tuple(number(job[k]) for k in ("cpu_ms", "user_ms", "kernel_ms"))
        cpu, user, kernel = (number(b - a) for a, b in zip(previous, current, strict=True))
        if not isclose(cpu, user + kernel, rel_tol=0, abs_tol=1e-8):
            raise ValueError(f"{phase} Job 分项与总 CPU 不符")
        if not final and cpu != run[phase]["cpu_ms"]:
            raise ValueError(f"{phase} 区间 CPU 与 Job 累计差不符")
        result[phase] = user, kernel
        previous = current
    return result


def switch_cpu(run, count):
    parts = job_deltas(run, count)
    steps = list(STEPS)
    later = steps[3:]
    metrics = {}
    for label, stages in (("九次切换", steps), ("首三次", steps[:3]), ("后六次", later),
                          ("后六次 GitHub 前台", [s for s in later if STEPS[s] == 0]),
                          ("后六次其他前台", [s for s in later if STEPS[s] != 0])):
        metrics[label + " CPU ms"] = sum(run[s]["cpu_ms"] for s in stages)
        if parts:
            metrics[label + "用户态 CPU ms"] = sum(parts[s][0] for s in stages)
            metrics[label + "内核态 CPU ms"] = sum(parts[s][1] for s in stages)
    return metrics


def sample(run, count):
    ready, job = run["ready"], run["job"]
    if "fixture" in ready or job["active"] != 0 or job["process_count"] != count:
        raise ValueError("混入固定样本或 Job 进程不符")
    signature = []
    for i, (_, url) in enumerate(SITES, 1):
        page = ready["pages"][str(i)]
        if page["url"] != url or page["state"] != "complete" or page["draft"] is not True:
            raise ValueError("三站页面或草稿不符")
        signature.extend(number(page[key], positive=True) for key in ("scripts", "pixels", "elements"))

    for phase in STAGES:
        row = run[phase]
        check_stage(phase, row["pids"], ready["pids"][0], ready["pids"], count == 4, STAGES)
        number(row["working"], positive=True)
        number(row["cpu_ms"])
        if "all_pixels_ms" in row:
            raise ValueError("不接受读图计时")
        if phase in ("single", "cold"):
            continue
        checks = run[phase]["checks"]
        indices = [STEPS[phase]] if phase in STEPS else [0, 1, 2]
        if [c["index"] for c in checks] != indices:
            raise ValueError(f"{phase} 核验缺失或窗口顺序错误")
        for c in checks:
            if "pixel_ms" in c or "captures" in c:
                raise ValueError("不接受读图计时")
            number(c["script_ms"])
            if c["page"]["url"] != SITES[c["index"]][1] or c["page"]["draft"] is not True:
                raise ValueError(f"{phase} 站点或草稿不符")

    # 从九个原始采样点复算，防止把丢步或已损坏的汇总值当成有效结果。
    for phase, totals in summarize(run, no_capture=True).items():
        saved = run[phase]
        number(saved["cpu_ms"])
        if {"pixel_ms", "max_pixel_ms"} & saved.keys() or any(saved[k] != v for k, v in totals.items()):
            raise ValueError(f"{phase} 汇总与无截图逐步记录不符")
    times = {k: run[k]["checks"][0]["script_ms"] for k in STEPS}
    metrics = switch_cpu(run, count)
    metrics["重显 CPU ms"] = run["awake"]["cpu_ms"]
    metrics["全程 CPU ms"] = number(job["cpu_ms"])
    metrics["首次切回 GitHub 脚本 ms"] = times["github_first"]
    metrics["轮换驻留中位 MiB"] = run["switch"]["median_working"] / MIB
    metrics["轮换驻留最高 MiB"] = run["switch"]["max_working"] / MIB
    for phase, name in (("ready", "初始"), ("cold", "隐藏五秒"), ("awake", "重显")):
        metrics[name + "驻留 MiB"] = number(run[phase]["working"], positive=True) / MIB
    metrics["同时提交峰值 MiB"] = number(job["peak_commit_bytes"], positive=True) / MIB
    return Sample(tuple(signature), metrics, list(times.values()))


class Pairs(list):
    """保留每个原始编号，未完成批次单列，不参与分层或分位数。"""

    def __init__(self):
        super().__init__()
        self.skipped = []
        self.empty = []


def read_pairs(folders, include_completed_pairs=False):
    pairs, seen, batch = Pairs(), set(), None
    for folder in folders:
        path = (folder / "summary.json").resolve(strict=True)
        if path in seen:
            raise ValueError(f"重复目录 {folder}")
        seen.add(path)
        try:
            data = json.loads(path.read_bytes())
            runs = data["runs"]
            partial = include_completed_pairs and data["status"] in ("incomplete", "failed", "partial")
            if (not isinstance(runs, list) or data["graphical"] is not True or data["gpu_memory"] is not False
                    or (not partial and (data["status"] != "complete" or not runs))):
                raise ValueError("需要已完成且未开启 GPU 诊断的三窗图形测试")
            isolated = data["baseline_renderer_process"]
            hashes = tuple(data["sha256"][k] for k in ("baseline", "isolated", "app"))
            key = (isolated, hashes)
            if (type(isolated) is not bool or not all(re.fullmatch(r"[a-f0-9]{64}", h) for h in hashes)
                    or (batch and batch != key)):
                raise ValueError("版本、应用指纹或基线模式不一致")
            batch = key
            counts = {"baseline": 4 if isolated else 1, "isolated": 4}
            if partial:
                # 运行器先追加空配对，再逐侧写入成功记录。两侧全在却未完成，
                # 可能是收尾时指纹复核失败，不能作为普通加载中断处理。
                if not runs:
                    pairs.empty.append(folder.name)
                    continue
                tail = runs[-1]
                if not tail.keys() < counts.keys():
                    raise ValueError("未完成批次缺少可辨认的末尾中断记录")
                for role, row in tail.items():
                    sample(row, counts[role])
                note = f"仅完成 {next(iter(tail))}" if tail else "两侧均未完成"
                pairs.skipped.append(f"{folder.name}#{len(runs)}（{note}）")
                runs = runs[:-1]
            for i, pair in enumerate(runs, 1):
                if pair.keys() != counts.keys():
                    raise ValueError(f"第 {i} 对不完整或包含未知侧")
                pairs.append((f"{folder.name}#{i}", sample(pair["baseline"], counts["baseline"]),
                              sample(pair["isolated"], counts["isolated"])))
        except (KeyError, TypeError, IndexError, ValueError, AttributeError, OverflowError) as exc:
            raise ValueError(f"{path} 无效，{exc}") from exc
    if include_completed_pairs and not pairs:
        raise ValueError("没有完整配对，未纳入 " + "、".join(pairs.skipped + pairs.empty))
    return pairs


def paired(left, right):
    changes = [b - a for a, b in zip(left, right, strict=True)]
    ratio = median(b / a - 1 for a, b in zip(left, right)) if all(left) else None
    return median(left), median(right), median(changes), ratio, sum(x < 0 for x in changes)


def report(pairs):
    lines = ["# 三站无截图切换分层复核", "",
             "仅按初始可见时的计数分层，相同计数不能证明内容完全一致。各层重叠，未跨轮重配。"
             "CPU 和私有工作集均为整树。变化先在每对内计算候选减基线及相对变化，再取中位数。"
             "基线含零时比例不列。P95 汇集每侧每轮九次脚本应答取最近秩，不代表屏幕呈现。",
             "后六次按目标前台窗口划分为两次 GitHub 和四次其他站点。每段含上一窗仍可见的约 150 ms、"
             "窗口交接和后台任务，不能视为纯隐藏 CPU。用户态和内核态来自相邻 Job 采样点，"
             "组内任一侧无分项时整组只列总量。各项分别取中位，不能直接相加。"]
    if isinstance(pairs, Pairs) and (pairs.skipped or pairs.empty):
        attempted = len(pairs) + len(pairs.skipped)
        lines.extend(["", f"已启动配对中纳入 {len(pairs)}/{attempted} 对，分层分母仅计完整配对。"
                      "中断批次只核对记录的启动摘要，未完成结束时的指纹复核。"])
        if pairs.skipped:
            lines.append("- 跳过末尾未完成的配对 " + "、".join(pairs.skipped))
        if pairs.empty:
            lines.append("- 无配对记录，未计入启动数 " + "、".join(pairs.empty))
    for width, name in GROUPS:
        group = [(key, a, b) for key, a, b in pairs if a.signature[:width] == b.signature[:width]]
        lines.extend(["", f"## {name}（{len(group)}/{len(pairs)} 对）"])
        if not group:
            continue
        keys, old, new = zip(*group)
        lines.extend(["", "、".join(keys), "",
                      "|指标|基线中位|候选中位|配对差|配对变化|候选较低|", "|---|---:|---:|---:|---:|---:|"])
        for label in old[0].metrics:
            if not all(label in r.metrics for r in (*old, *new)):
                continue
            a, b, diff, ratio, lower = paired(*([r.metrics[label] for r in side] for side in (old, new)))
            pct = "–" if ratio is None else f"{ratio:+.2%}"
            lines.append(f"|{label}|{a:.2f}|{b:.2f}|{diff:+.2f}|{pct}|{lower}/{len(group)}|")
        lines.append("")
        for role, side in (("基线", old), ("候选", new)):
            times = sorted(t for row in side for t in row.times)
            lines.append(f"- {role} {len(times)} 次脚本 P50 / P95 / 最大值 ms 为 "
                         f"{median(times):.2f} / {times[ceil(len(times) * .95) - 1]:.2f} / {times[-1]:.2f}")
    return "\n".join(lines)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folders", type=Path, nargs="+", help="一个或多个含 summary.json 的测试目录")
    parser.add_argument("--include-completed-pairs", action="store_true",
                        help="同时纳入中断批次中已核验的完整原配对，单列末尾未完成的编号")
    args = parser.parse_args()
    try:
        print(report(read_pairs(args.folders, include_completed_pairs=args.include_completed_pairs)))
    except (OSError, ValueError) as error:
        parser.error(str(error))
