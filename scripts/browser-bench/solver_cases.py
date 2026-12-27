"""生成固定种子的离线布局样本。用 --check 只读校验样本。
附加 --bench EXE --run-id NAME 可用 viewport_bench 或 provider_bench 逐页验证。
"""
import json
import re
import subprocess
from argparse import ArgumentParser
from hashlib import sha256
from html.parser import HTMLParser
from pathlib import Path
from random import Random

from github_metrics import SWEEP_STEPS, _SWEEP_CHECK

DEFAULT_OUTPUT = Path(__file__).resolve().parents[2] / "target/browser-bench/solver-cases"
SEED = 407681012
# 基础样式、宽度断点一、仅高度变化、宽度断点二、宽度断点三。
CASES = {
    "clamp": (
        ".item{width:48%;min-width:155px;max-width:28vw}.copy{width:fit-content}",
        ".item{min-width:33%;max-width:210px}.copy{min-width:min-content}",
        ".item{min-height:11vh;max-height:58px;overflow:auto}",
        ".item{min-width:0;max-width:max-content}.copy{max-width:calc(19vw - 3px)}",
        ".item{width:max-content;min-width:22%;max-width:fit-content}"),
    "pseudo": (
        ".copy::before{content:'Note';display:inline-block;margin-right:auto}.item::after{content:'尾'}",
        ".copy::before{display:block;width:min-content;content:'New preface'}",
        ".item::after{display:none}.copy::after{content:'★';position:absolute;right:-7px}",
        ".item:nth-child(odd)::before{content:'Lead';display:grid}.copy::before{content:none}",
        ".copy::before{content:'Summary';display:inline}.item::after{display:block}"),
    "inset": (
        ".item{position:relative}.tag{position:absolute;left:-8%;right:-15px;top:-5px;margin:auto;width:auto}",
        ".item:nth-child(odd){position:static}.tag{left:93%;right:12%;min-width:18px}",
        ".tag{top:85%;bottom:27%;height:auto;margin-block:auto}",
        ".tag{left:auto;right:auto;top:auto;bottom:-4vh;width:max-content}",
        ".item{position:relative}.tag{inset:-4px -6% auto auto;width:35%}"),
    "tracks": (
        ".item{display:grid;grid-template-columns:minmax(0,1fr) auto}.copy{display:flex;flex-wrap:wrap}.tag{margin-left:auto}",
        ".copy{flex-direction:row-reverse}.mark{margin-top:auto;align-self:end}",
        ".item{min-height:14vh;align-content:space-around}.tag{margin-block:auto}",
        ".item{grid-template-columns:auto minmax(0,1fr)}.copy{grid-column:span 2;justify-self:stretch}",
        ".item{display:flex;flex-wrap:wrap}.copy{display:grid;grid-template-columns:auto 1fr}"),
    "orthogonal": (
        ".item{height:24vh;writing-mode:vertical-rl}.copy{writing-mode:horizontal-tb;width:115px}",
        ".item{writing-mode:vertical-lr}.tag{writing-mode:vertical-rl;margin-inline:auto}",
        ".copy{height:15vh;overflow:auto}.item{max-height:175px}",
        ".item{writing-mode:horizontal-tb}.copy{writing-mode:vertical-lr;max-height:18vh}",
        ".item{direction:rtl}.copy{writing-mode:horizontal-tb;max-width:70%}"),
    "float": (
        ".copy{display:flow-root}.lead{float:left;width:37%;margin-right:5px}.tag{float:right;width:39%}",
        ".lead{float:right;margin-top:-3px}.tail{clear:both;display:block}",
        ".tag{float:left;height:6vh}.lead{width:48%}",
        ".copy{display:block}.tag{float:none;display:inline-block}.mark{clear:both}",
        ".lead{float:none}.tag{float:right;width:max-content;max-width:55%}"),
    "container": (
        ".host{container:outer / inline-size}.item{container:inner / inline-size}.copy{padding:2cqi;font-size:clamp(11px,6cqw,21px)}",
        ".tag{display:inline-block;width:26cqi}.mark{margin-left:5cqw}",
        ".item{container-type:size;height:18vh}.mark{height:22cqh}",
        ".item:nth-child(2){container-type:normal}.lead{letter-spacing:.2cqi}",
        ".item{container-type:inline-size}.copy{padding:1cqi 8cqi}"),
    "baseline": (
        ".item{display:flex;align-items:baseline}.copy{min-width:0}.tag{display:inline-grid;grid-template-columns:auto;vertical-align:middle}",
        ".tag{display:inline-flex;align-items:last baseline}.mark{margin-left:auto}",
        ".tag{min-height:7vh;vertical-align:bottom}.mark{margin-top:auto}",
        ".copy{display:grid;grid-template-columns:1fr auto;align-items:baseline}.tag{margin-inline:auto}",
        ".copy{display:block}.tag{display:inline-block;overflow:hidden;vertical-align:top}"),
    "subgrid": (
        ".row{display:grid;grid-template-columns:1fr 2fr 1fr}.item{display:grid;grid-column:span 2;grid-template-columns:subgrid}",
        ".row{grid-template-columns:repeat(4,minmax(0,1fr))}.copy{display:flex;flex-wrap:wrap}.tag{margin-left:auto}",
        ".mark{min-height:8vh;align-self:end}.item{padding-inline:3%}",
        ".row{grid-template-columns:auto minmax(0,1fr) auto}.item:nth-child(even){grid-column:span 3}",
        ".item{grid-template-columns:1fr auto}.mark{justify-self:end}"),
    "overflow": (
        ".item{overflow:auto;height:98px;direction:rtl}.copy{overflow:clip;overflow-clip-margin:12px;width:92%}.tag{display:inline-block;width:125%}",
        ".item{display:flex;flex-direction:row-reverse}.copy{flex:none;direction:ltr}",
        ".copy{height:9vh}.tag{height:19vh;position:relative;top:-8px}",
        ".item{direction:ltr;scrollbar-width:thin}.tag{width:145%;left:-13px}",
        ".item{flex-direction:column-reverse;scrollbar-width:none}.copy{overflow:visible}"),
}


class Elements(HTMLParser):
    count = 0

    def handle_starttag(self, tag, attrs):
        self.count += 1


def render(name, variant, seed):
    rng = Random(seed)
    a, b, c, d, e = CASES[name]
    outer = [
        "display:grid;grid-template-columns:repeat(3,minmax(0,1fr))",
        "display:flex;flex-wrap:wrap;align-items:flex-start",
        "display:grid;grid-template-columns:2fr minmax(0,3fr)",
        "display:flex;flex-direction:row-reverse;align-items:stretch",
    ][variant % 4]
    base = variant // 4
    sample = ["alpha beta gamma / delta", "量度 Mixed 字体", "unbrokenLongWord_047", "short note"]
    parts = []
    for n in range(2 + variant % 3):
        label = sample[(base + n) % 4]
        words = " ".join(rng.choices(sample, k=1 + base % 2))
        parts.append(f'<section class="item"><div class="copy"><b class="lead">{label}</b> {words} '
                     f'<span class="tag"><i>#{n}</i> item</span> <span class="tail">end</span></div>'
                     '<div class="mark">ref</div></section>')
    size = rng.randrange(12, 19)
    gap = rng.randrange(2, 15)
    anchor = [768, 1012, 1280, 975][base]
    widths = [768, 1012, 1280]
    if base == 3:
        widths[0] = 975
    css = [
        f"body{{margin:0;font:{size}px/1.35 sans-serif}}*{{box-sizing:border-box}}",
        f".host{{position:relative;width:100%}}.row{{{outer};gap:{gap}px;background:#f1f3fe}}",
        f".item{{flex:1 1 {rng.randrange(165,265)}px;min-width:0;border:1px solid #715;padding:{gap}px}}",
        ".copy{background:#cfe}.tag{background:#fea}.mark{background:#acf}.stable{width:79px;height:15px}",
        a,
        f"@media(min-width:{widths[0]}px){{{b}}}",
        f"@media(min-height:{[661,680,695,694][base]}px){{{c}}}",
        f"@media(min-width:{widths[1]}px){{{d}}}",
        f"@media(min-width:{widths[2]}px){{{e}}}",
        f"@media(min-width:{anchor}px){{.item:nth-child(2){{padding-right:{gap+3}px}}}}",
    ]
    if name == "container":
        css.append(f"@container outer (min-width:{anchor}px){{.tail{{display:block;margin-left:4cqi}}}}")
        css.append("@container inner (min-width:270px){.tag{font-weight:bold;padding:1cqw}}")
    return ("<style>\n" + "\n".join(css) + '\n</style>\n<main class="host"><div class="row">\n'
            + "\n".join(parts) + '\n</div></main><div class="stable">stable</div>\n')


def samples():
    outputs, hashes, manifest = {}, set(), []
    for group, name in enumerate(CASES):
        for variant in range(16):
            index = group * 16 + variant
            filename = f"case-{index:03d}-{name}-{variant:02d}.html.txt"
            html = render(name, variant, SEED + index)
            elements = Elements()
            elements.feed(html)
            elements.close()
            if not 10 <= elements.count <= 50:
                raise ValueError(filename)
            data = html.encode("utf-8")
            digest = sha256(data).hexdigest()
            if digest in hashes:
                raise ValueError(f"duplicate {filename}")
            hashes.add(digest)
            manifest.append(f"{digest}  {filename}\n")
            outputs[filename] = data
    outputs["manifest.sha256"] = "".join(manifest).encode("ascii")
    return outputs


def prepare(output, files, check):
    if not check:
        output.mkdir(parents=True, exist_ok=True)
    extra = {p.name for p in output.glob("case-*.html.txt")} - files.keys()
    if extra:
        raise ValueError(f"unexpected sample: {min(extra)}")
    # 先核对所有已存在的同名文件，避免发现冲突前写入部分样本。
    missing = []
    for name, data in files.items():
        path = output / name
        if path.is_symlink():
            raise ValueError(f"unexpected symlink: {path}")
        if not check and not path.exists():
            missing.append(path)
        elif path.read_bytes() != data:
            raise ValueError(f"mismatch: {path}")
    for path in missing:
        with path.open("xb") as dest:
            dest.write(files[path.name])


def verify_steps(text):
    rows = [line.strip() for line in text.splitlines() if line.strip()]
    if len(rows) != len(SWEEP_STEPS):
        raise ValueError(f"expected {len(SWEEP_STEPS)} steps, got {len(rows)}")
    for row, (leg, start, end) in zip(rows, SWEEP_STEPS, strict=True):
        prefix = f"{leg} {start}->{end} CSS px "
        if not row.startswith(prefix) or not _SWEEP_CHECK.fullmatch(row[len(prefix):].lstrip()):
            raise ValueError(f"invalid step: expected {prefix.strip()}")
    return len(rows)


def run_bench(output, files, bench, run_id):
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}", run_id):
        raise ValueError("run-id must be a simple directory name")
    bench = bench.resolve(strict=True)
    if not bench.is_file():
        raise ValueError(f"not a program: {bench}")
    digest = sha256()
    with bench.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    run = output / run_id
    run.mkdir()
    failures = {}
    # manifest 逐项列出样本的 SHA-256，汇总中记录整个清单的摘要。
    manifest = files["manifest.sha256"]
    with (run / "manifest.sha256").open("xb") as dest:
        dest.write(manifest)
    cases = [name for name in files if name.endswith(".html.txt")]
    steps = 0
    for name in cases:
        sample = output / name
        log = run / name.removesuffix(".html.txt")
        try:
            if sample.read_bytes() != files[name]:
                raise ValueError("sample changed")
            with log.with_suffix(".log").open("xb") as stdout, log.with_suffix(".err").open("xb") as stderr:
                subprocess.run([bench, sample, "--sweep", "--verify"], stdout=stdout,
                               stderr=stderr, timeout=59, check=True,
                               creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
            steps += verify_steps(log.with_suffix(".log").read_text(encoding="utf-8"))
        except subprocess.TimeoutExpired:
            failures[name] = "timeout after 59s"
        except subprocess.CalledProcessError as error:
            failures[name] = f"exit {error.returncode}"
        except ValueError as error:
            failures[name] = str(error)
    result = {
        "bench": str(bench), "bench_sha256": digest.hexdigest(), "seed": SEED,
        "manifest_sha256": sha256(manifest).hexdigest(), "cases": len(cases),
        "expected_steps": len(cases) * len(SWEEP_STEPS), "verified_steps": steps,
        "failures": failures,
    }
    with (run / "result.json").open("x", encoding="utf-8") as dest:
        json.dump(result, dest, indent=2, ensure_ascii=False)
        dest.write("\n")
    return result


def main():
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="校验现有样本，不生成缺失文件")
    parser.add_argument("--output", type=Path, default=DEFAULT_OUTPUT)
    parser.add_argument("--bench", type=Path)
    parser.add_argument("--run-id")
    args = parser.parse_args()
    if (args.bench is None) != (args.run_id is None):
        parser.error("--bench and --run-id must be specified together")
    files = samples()
    try:
        output = args.output.resolve()
        prepare(output, files, args.check)
        print(f"seed={SEED} cases={len(files)-1} output={output}", flush=True)
        if args.bench:
            result = run_bench(output, files, args.bench, args.run_id)
            print(json.dumps(result, ensure_ascii=False))
            return int(bool(result["failures"]))
    except (OSError, ValueError) as error:
        parser.error(str(error))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
