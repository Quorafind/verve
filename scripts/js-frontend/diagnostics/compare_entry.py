"""交错对照改进版 Boa、常驻 AST、上轮启动优化及本轮首次执行优化。"""
from pathlib import Path

import compare_start as before
from compare_reuse import HERE, REUSE, main, run
from compare_start import ROOT_TIMES, START


WORK = run.LAB / "entry"
ENTRY = "direct-entry"
MODES = ("lazy-lazy", "direct-lazy", START, ENTRY)
REPARSED = (START, ENTRY)
EXECUTABLES = ("target/js-front-v1/start/start", "target/js-front-v1/entry/entry")


def program(mode, memory):
    if mode == START:
        return before.program(mode, memory)
    exe = WORK / ("entry-memory.exe" if memory else "entry-time.exe")
    return exe, REUSE if mode == ENTRY else mode


def fingerprints(memory):
    hashes = before.paired_fingerprints(memory, before.WORK, WORK)
    root = HERE.parents[1]
    src = root / "crates/boa/core/core/src"
    for path in (Path(__file__).resolve(), HERE / "diagnostics/framework_checks.py",
                 HERE / "diagnostics/reuse_matrix.py", src / "vm/code_block.rs",
                 *sorted((src / "bytecompiler/direct").rglob("*.rs"))):
        hashes[path.relative_to(root).as_posix()] = run.digest(path)
    return hashes


def validate(row, count):
    if row["mode"] not in MODES:
        raise ValueError(f"未知首次执行对照路径 {row['mode']}")
    before.validate(dict(row, mode=START) if row["mode"] == ENTRY else row, count)


if __name__ == "__main__":
    main(modes=MODES, select=program, check=validate, digest=fingerprints, description=__doc__)
