"""沿用语义复用基准的计时点，组装当前 Web 直编器，保留上轮程序。"""
import argparse
from pathlib import Path

import prepare_reuse as reuse


def assemble(work: Path):
    # 所有插桩均写入独立副本，不改动生产代码，也不覆盖已测过的程序。
    reuse.WORK = work
    reuse.main()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--entry", action="store_true", help="组装到 entry，保留原 start 对照")
    assemble(reuse.WORK.parent / ("entry" if parser.parse_args().entry else "start"))
