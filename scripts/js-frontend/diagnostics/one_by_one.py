"""单文件内存对照。逐个测 36 个模块，不把各进程的峰值相加。"""
import argparse
import json
import os
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import run


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("label", help="复用该轮冻结的输入和内存版程序")
    args = cli.parse_args()
    if not args.label.replace("-", "").isalnum():
        cli.error("无效的轮次名")
    folder = run.LAB / "runs" / args.label
    meta = json.loads((folder / "inputs.json").read_bytes())
    exe = run.LAB / ("front-memory.exe" if os.name == "nt" else "front-memory")
    manifest = run.LAB / "github/manifest.json"
    if (run.digest(exe) != meta["sha256"][exe.name]
            or run.digest(manifest) != meta["manifests"]["github"]):
        raise ValueError("内存版程序或 GitHub 样本已变化")
    files = run.sources()["github"]
    if len(files) != meta["cases"]["github"]["count"]:
        raise ValueError("可达模块数量不符")
    results = {}
    for mode in run.FRONT:
        samples = []
        for path in files:
            row = run.execute(exe, "github", mode, [path], memory=True)
            if not row["ok"]:
                raise ValueError(f"{path.name} 解析失败")
            samples.append(dict(path=path.name, size=path.stat().st_size, **row["memory"]))
        largest = max(samples, key=lambda item: item["peak"])
        print(mode, largest["path"], largest["size"], round(largest["peak"] / run.MIB, 3))
        results[mode] = samples
    with (folder / "one-by-one.json").open("x", encoding="utf-8") as output:
        json.dump(results, output, indent=2)


if __name__ == "__main__":
    main()
