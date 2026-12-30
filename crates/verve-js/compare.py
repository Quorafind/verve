"""给支持 -p 的本地 CLI 输入完全相同的脚本，只比较结果，不比较进程耗时。"""

import argparse
import hashlib
import subprocess
from pathlib import Path


def cases():
    fixtures = Path(__file__).parent / "fixtures"
    for name in ("fib.js", "jit-probe.js", "props.js"):
        yield name, (fixtures / name).read_text(encoding="utf-8")
    yield "rounding", "0x10000000000000801 - 0x10000000000000000"
    yield "negative-zero", "(-0)"
    yield "non-finite", "1 / -0"
    yield "nan", "0 / 0"
    yield "strict-equality", "NaN !== NaN && -0 === 0 && null !== undefined"
    yield "argument-order", "function f(a,b){return a*10+b} let i=1; f(i++,i++,i++)+i"
    yield "short-circuit", "let n=0; false && ++n; true || ++n; n"
    yield "shadow", "let n=2; { let n=3; n++ } n"
    yield "compound", "let n=2; n += (n=4); n"
    yield "identity", "let a={}; let b={a}; b.a===a && a!=={}"
    yield "absent", "({ x:1 }).y"
    yield "null", "null"


def evaluate(engine, source):
    result = subprocess.run(
        [engine, "-p", source], capture_output=True, encoding="utf-8", timeout=59
    )
    if result.returncode or not result.stdout.strip():
        raise SystemExit(f"{engine} 执行失败 ({result.returncode}) {result.stderr}")
    return result.stdout.strip()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("candidate", help="verve-js 可执行文件")
    parser.add_argument("references", nargs="+", help="现有 verve 或 node 可执行文件")
    args = parser.parse_args()
    engines = [args.candidate, *args.references]
    for name, source in cases():
        results = [evaluate(engine, source) for engine in engines]
        if len(set(results)) != 1:
            raise SystemExit(f"{name} 结果不一致 {list(zip(engines, results))}")
        digest = hashlib.sha256(source.encode()).hexdigest()[:12]
        print(f"{name:18} {digest}  {results[0]}")


if __name__ == "__main__":
    main()
