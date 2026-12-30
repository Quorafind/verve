"""独立于计时在 Web 环境中验证框架函数、虚拟节点和 DOM 挂载。"""
import argparse
import json
from pathlib import Path
import tempfile

from compare_direct import WORK, frozen_inputs, run


CASES = {
    "react": (
        ("elements", """
            const e = React.createElement("button", {id: "n"}, "first");
            const copy = React.cloneElement(e, {id: "m"}, "second");
            return [React.isValidElement(copy), copy.props.id, e.props.id,
                    React.Children.count([copy, e]), copy.props.children].join("|");
        """, "true|m|n|2|second"),
        ("mount", """
            const host = document.createElement("div");
            const root = ReactDOM.createRoot(host);
            const update = n => ReactDOM.flushSync(() =>
                root.render(React.createElement("span", null, String(n))));
            update(17);
            const before = host.textContent;
            update(31);
            const after = host.textContent;
            root.unmount();
            return [before, after, host.childNodes.length].join("|");
        """, "17|31|0"),
    ),
    "vue": (
        ("reactive", """
            const state = Vue.reactive({n: 2});
            const value = Vue.computed(() => 3 * state.n);
            const before = value.value;
            state.n = 7;
            const vnode = Vue.h("div", {id: "x"}, String(value.value));
            return [before, value.value, vnode.type, vnode.props.id, vnode.children].join("|");
        """, "6|21|div|x|21"),
        ("mount", """
            const host = document.createElement("div");
            const app = Vue.createApp({render(){return Vue.h("span", null, "17")}});
            app.mount(host);
            const before = host.textContent;
            app.unmount();
            return [before, host.childNodes.length].join("|");
        """, "17|0"),
    ),
}


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    group = cli.add_mutually_exclusive_group()
    group.add_argument("--entry", action="store_true", help="验证首次执行优化及三条对照路径")
    group.add_argument("--start", action="store_true", help="验证启动优化与三条对照路径")
    group.add_argument("--reuse", action="store_true", help="验证首次语义摘要复用及四路对照")
    group.add_argument("--fast", action="store_true", help="生产片段解析器与冻结对照")
    group.add_argument("--index", action="store_true", help="包含嵌套函数索引的七路对照")
    group.add_argument("--preparse", action="store_true", help="使用含 Oxc 预解析器的三路对照程序")
    group.add_argument("--ranges", action="store_true", help="包含按区间重建完整函数的五路对照")
    args = cli.parse_args()
    if args.entry:
        from compare_entry import MODES, REPARSED, WORK as work, program as select, validate as validate_reuse
        modes = MODES
    elif args.start:
        from compare_start import MODES, REPARSED, WORK as work, program as select, validate as validate_reuse
        modes = MODES
    elif args.reuse:
        from compare_reuse import MODES, REUSE, WORK as work, validate as validate_reuse
        REPARSED = (REUSE,)
        program = work / "reuse-time.exe"
        modes = MODES
    elif args.fast:
        from compare_fast import MODES, WORK as work
        program = work / "fast-time.exe"
        modes = MODES
    elif args.index:
        from compare_index import MODES, WORK as work
        program = work / "index-time.exe"
        modes = MODES
    elif args.ranges:
        from compare_ranges import MODES, WORK as work
        program = work / "ranges-time.exe"
        modes = MODES
    else:
        work = run.LAB / "preparse" if args.preparse else WORK
        program = work / ("preparse-time.exe" if args.preparse else "direct-time.exe")
        modes = ("lazy-lazy", "direct-lazy", "direct-preparse" if args.preparse else "direct-eager")
    _, sources = frozen_inputs()
    failed = 0
    for name, checks in CASES.items():
        source = sources[name][0].read_bytes()
        for check, body, expected in checks:
            with tempfile.TemporaryDirectory(dir=work) as tmp:
                folder = Path(tmp)
                file = folder / (name + ".js")
                script = "\nconst __out = (() => {\n" + body + "\n})();\n"
                file.write_bytes(source + script.encode())
                info = dict(name=name, probe="__out", expected=expected)
                (folder / "manifest.json").write_text(json.dumps(dict(scripts=[info])), encoding="utf-8")
                for mode in modes:
                    try:
                        if args.start or args.entry:
                            program, command = select(mode, False)
                        else:
                            command = mode
                        row = run.execute(program, name, command,
                                          [file if mode in run.EXEC else folder], False)
                        direct = mode.startswith("direct-")
                        if not row["ok"] or row["direct_count"] != int(direct) or row["old_parser"]:
                            raise ValueError(f"输出或路径不符 {row}")
                        if mode == "direct-preparse" and (row["live_units"] or not row["reparse_count"]):
                            raise ValueError(f"预解析行为不符 {row}")
                        if mode in ("direct-ranges", "direct-slices", "direct-index", "direct-index-full", "direct-fast"):
                            if row["live_units"] or not row["range_compiles"]:
                                raise ValueError(f"区间重解行为不符 {row}")
                        details = []
                        if args.reuse or args.start or args.entry:
                            # 每个探针与框架合并为一个脚本。复用计数必须来自本次执行。
                            validate_reuse(dict(row, case=name, mode=mode, round=0), 1)
                            if mode in REPARSED:
                                details.append(f"reuse={row['reuse_count']}/{row['reparse_count']}")
                        print(name, check, mode, row["version"], *details, flush=True)
                    except (ValueError, RuntimeError) as error:
                        print(name, check, mode, str(error)[:420], flush=True)
                        failed += 1
    if failed:
        raise SystemExit(f"未通过 {failed} 项")


if __name__ == "__main__":
    main()
