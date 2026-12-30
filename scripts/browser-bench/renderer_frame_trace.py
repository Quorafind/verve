"""汇总 VERVE_FRAME_TRACE=1 的绘制与发布耗时，不改写输入日志。"""

import argparse
from collections import defaultdict
import json
from math import ceil
from pathlib import Path
from statistics import median

FRAME = "verve_frame"
WORKER = "verve_electron_worker"
HOST = "verve_electron_host"
REQUIRED = {
    FRAME: ("grid_w", "grid_h", "damage_w", "damage_h", "tiles", "raster_us", "tile_us", "total_us"),
    WORKER: ("seq", "queue_us", "encode_us", "send_us", "write_us"),
    HOST: ("seq", "recv_us", "decode_us", "notify_us"),
}


def distribution(values):
    values = sorted(values)
    if not values:
        return None
    return dict(n=len(values), p50=median(values), p95=values[ceil(.95 * len(values)) - 1], maximum=values[-1])


def read_records(lines):
    frames = defaultdict(list)
    actors = {WORKER: {}, HOST: {}}
    for number, line in enumerate(lines, 1):
        fields = line.split()
        if not fields or fields[0] not in REQUIRED:
            continue
        tag = fields[0]
        try:
            fields = fields[1:]
            row = dict(field.split("=", 1) for field in fields)
            if len(row) != len(fields):
                raise ValueError("重复字段")
            pid = int(row["pid"])
            item = {k: int(row[k]) for k in REQUIRED[tag]}
            if pid <= 0 or min(item.values()) < 0:
                raise ValueError("无效的进程编号或计数")
            if tag == FRAME:
                if "underlay_hit" in row:
                    if row["underlay_hit"] not in ("0", "1"):
                        raise ValueError("无效的底图复用记录")
                    item["underlay_hit"] = int(row["underlay_hit"])
                frames[pid].append(item)
                continue
            key = (pid, item["seq"])
            if key in actors[tag] or not item["seq"]:
                raise ValueError("重复或无效的帧序号")
            if tag == WORKER and "repeat" in row:
                if row["repeat"] not in ("true", "false"):
                    raise ValueError("无效的短回执标记")
                item["repeat"] = row["repeat"] == "true"
            if tag == HOST:
                if row["wake"] not in ("true", "false"):
                    raise ValueError("无效的通知状态")
                item["wake"] = row["wake"] == "true"
            actors[tag][key] = item
        except (ValueError, KeyError) as error:
            raise ValueError(f"诊断日志第 {number} 行不完整或交错") from error
    if not frames:
        raise ValueError("没有共享编码器帧记录")
    return frames, actors[WORKER], actors[HOST]


def measurements(frames, workers, hosts):
    full = [v for v in frames if v["damage_w"] == v["grid_w"] > 0 and v["damage_h"] == v["grid_h"] > 0]
    unchanged = [v for v in full if v["tiles"] == 0]
    result = dict(frames=len(frames), raster_full=len(full),
                  full_without_tiles=len(unchanged),
                  full_without_tiles_raster_us=sum(v["raster_us"] for v in unchanged),
                  no_raster=sum(v["damage_w"] == 0 for v in frames),
                  raster_sum_us=sum(v["raster_us"] for v in frames),
                  tiles_sum_us=sum(v["tile_us"] for v in frames),
                  frame_us=distribution(v["total_us"] for v in frames))
    if frames and all("underlay_hit" in v for v in frames):
        result["underlay_hits"] = sum(v["underlay_hit"] for v in frames)
    if not workers and not hosts:
        return result

    # 退出时可能还有未读帧。只按两端相同的进程号与序号配对，不按行号拼接。
    samples = []
    common = workers.keys() & hosts.keys()
    for key in common:
        w, h = workers[key], hosts[key]
        transit = h["recv_us"] - w["send_us"]
        if transit < 0:
            continue
        total = w["queue_us"] + w["encode_us"] + transit + h["decode_us"] + h["notify_us"]
        samples.append(dict(queue_us=w["queue_us"], encode_us=w["encode_us"], write_us=w["write_us"],
                            transit_us=transit, decode_us=h["decode_us"], notify_us=h["notify_us"],
                            publish_us=total))
    result.update(worker=len(workers), host=len(hosts), paired=len(samples),
                  encode_sum_us=sum(w["encode_us"] for w in workers.values()),
                  unmatched=len(workers) + len(hosts) - len(common) * 2,
                  negative_clock=len(common) - len(samples),
                  coalesced=sum(not row["wake"] for row in hosts.values()))
    # 旧日志没有短回执标记。缺少标记的帧不能当成普通帧参与占比统计。
    known = [w["repeat"] for w in workers.values() if "repeat" in w]
    if known:
        result.update(repeat_known=len(known), repeat=sum(known))
    if samples:
        result["durations"] = {k: distribution(row[k] for row in samples) for k in samples[0]}
    return result


def worker_frames(frames, workers):
    # 每个 Electron 渲染器只有一条编码线程，每次 encode 后递增发送序号。
    # 只在同一 PID 下验证帧数、序号起点和连续性。退出时的缺行不能靠截短配对。
    if not workers or sum(map(len, frames.values())) != len(workers):
        return None
    result = {}
    next_seq = defaultdict(int)
    for pid, seq in workers:
        next_seq[pid] += 1
        if seq != next_seq[pid] or seq > len(frames.get(pid, ())):
            return None
        result[pid, seq] = frames[pid][seq - 1]
    return result


def analyze(lines, *, sent_between=None):
    frames, workers, hosts = read_records(lines)
    if sent_between is not None:
        start, end = sent_between
        # 先核对完整日志的逐进程序号，再按工作线程的发送时刻切段。
        # 接收可能跨过右边界，仍归在同一帧，不能冒充呈现时间。
        ordered = worker_frames(frames, workers)
        if not ordered or not 0 < start < end:
            raise ValueError("不能确定发送区间或日志中的帧顺序")
        workers = {k: w for k, w in workers.items() if start < w["send_us"] <= end}
        hosts = {k: hosts[k] for k in workers if k in hosts}
        frames = defaultdict(list)
        for key in workers:
            frames[key[0]].append(ordered[key])
    total = measurements([v for rows in frames.values() for v in rows], workers, hosts)
    pids = set(frames) | {pid for pid, _ in workers} | {pid for pid, _ in hosts}
    by_pid = {}
    for pid in sorted(pids):
        by_pid[pid] = measurements(frames[pid], {k: v for k, v in workers.items() if k[0] == pid},
                                   {k: v for k, v in hosts.items() if k[0] == pid})
    report = dict(total=total, by_pid=by_pid)
    if sent_between is None:
        ordered = worker_frames(frames, workers)
    else:
        ordered = {k: ordered[k] for k in workers}
    if ordered:
        report["by_pixels"] = {}
        for name, changed in (("changed", True), ("unchanged", False)):
            group = {k: v for k, v in ordered.items() if bool(v["tiles"]) == changed}
            report["by_pixels"][name] = measurements(
                list(group.values()), {k: workers[k] for k in group}, {k: hosts[k] for k in group if k in hosts})
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path, help="单次启动的 err.txt")
    parser.add_argument("--sent-between", type=int, nargs=2, metavar=("AFTER_US", "THROUGH_US"),
                        help="按工作线程发送的 Unix 微秒取左开右闭区间，仅用于连续的跟踪记录")
    args = parser.parse_args()
    try:
        with args.log.open(encoding="utf8", errors="replace") as stream:
            print(json.dumps(analyze(stream, sent_between=args.sent_between), indent=2))
    except (OSError, ValueError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
