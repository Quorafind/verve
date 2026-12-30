"""交错比较改进版 Boa、常驻 AST、上轮语义摘要和本轮启动优化。"""
import json
from pathlib import Path

import compare_reuse as previous
from compare_reuse import HERE, REUSE, run


WORK = run.LAB / "start"
START = "direct-start"
MODES = ("lazy-lazy", "direct-lazy", REUSE, START)
REPARSED = (REUSE, START)
EXECUTABLES = (*previous.EXECUTABLES, "target/js-front-v1/start/start")
ROOT_TIMES = ("oxc", "setup", "root_emit")


def program(mode, memory):
    # 复用上轮计时协议。仅上轮对照读取原二进制，其余三组共用本轮编译产物。
    if mode == REUSE:
        return previous.program(mode, memory)
    exe = WORK / ("start-memory.exe" if memory else "start-time.exe")
    return exe, REUSE if mode == START else mode


def paired_fingerprints(memory, control, work):
    reference = run.LAB / f"runs/{control.name}-01/inputs.json"
    original = json.loads(reference.read_bytes())["sha256"]
    hashes = previous.fingerprints(memory, control)
    # 旧版只读已冻结的程序、清单及编译源码。组装脚本已更新，另记本轮指纹。
    prefix = f"target/js-front-v1/{control.name}/"
    expected = {key: value for key, value in original.items() if key.startswith(prefix)}
    if not memory:
        expected.pop(f"{prefix}{control.name}-memory.exe", None)
    actual = {key: value for key, value in hashes.items() if key.startswith(prefix)}
    for key in sorted(expected.keys() | actual.keys()):
        if expected.get(key) != actual.get(key):
            raise ValueError(f"上轮构建与 {control.name}-01 不符 {key}")
    paths = [work / f"{work.name}-time.exe", reference, work / "Cargo.toml", work / "Cargo.lock",
             Path(__file__).resolve(), HERE / "diagnostics/prepare_start.py"]
    if memory:
        paths.append(work / f"{work.name}-memory.exe")
    for root in (work / "src", work / "snapshot", work / "oxc_parser"):
        paths.extend(sorted(root.rglob("*.rs")))
        paths.extend(sorted(root.rglob("Cargo.toml")))
    for file in paths:
        hashes[file.relative_to(HERE.parents[1]).as_posix()] = run.digest(file)
    return hashes


def fingerprints(memory):
    return paired_fingerprints(memory, previous.WORK, WORK)


def validate(row, count):
    mode = row["mode"]
    if mode not in MODES:
        raise ValueError(f"未知启动对照路径 {mode}")
    previous.validate(dict(row, mode=REUSE) if mode == START else row, count)
    if mode.startswith("direct-"):
        for field in ROOT_TIMES:
            value = row.get(field + "_us")
            if type(value) is not int or value < 0:
                raise ValueError(f"{mode} 缺少有效的 {field} 耗时")
    if row["case"] == "github":
        if (not row["cache_off"] or row["module_count"] != count or row["console_errors"]
                or row["fulfilled"] != 5 or len(row["entries"]) != 5
                or any(entry["error"] for entry in row["entries"])):
            raise ValueError(f"{mode} GitHub 模块未全部完成或未关闭缓存")


if __name__ == "__main__":
    previous.main(modes=MODES, select=program, check=validate, digest=fingerprints, description=__doc__)
