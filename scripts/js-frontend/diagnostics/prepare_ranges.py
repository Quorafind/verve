"""在独立目录为 Oxc 直编加入两种按区间延迟编译模式，保留既有对照。"""
import prepare_preparse as pre
from prepare_bridge import change


HERE = pre.HERE
WORK = pre.direct.LAB / "ranges"


def main():
    pre.WORK = WORK
    pre.CORE = WORK / "snapshot/boa/core"
    pre.main()
    change(pre.CORE / "parser/src/lib.rs", "pub use parser::Parser;", """pub use parser::Parser;
std::thread_local! {
    /// 已完整解析的函数也只保存源码区间。
    pub static RANGES_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 完整解析后按区间延迟的函数个数和其中已补编译的个数。
    pub static RANGE_METRICS: std::cell::Cell<[u64;2]> = const { std::cell::Cell::new([0;2]) };
}""")
    manifest = WORK / "Cargo.toml"
    change(pre.CORE / "core/Cargo.toml", "oxc-preparse = []",
           'oxc-preparse = []\noxc-ranges = ["oxc-preparse"]')
    change(manifest, 'features = ["oxc-preparse"]', 'features = ["oxc-ranges"]')
    main = WORK / "src/main.rs"
    change(main, '    boa_engine::parser::PREPARSE_ON.set(std::env::args().nth(1).as_deref() == Some("direct-preparse"));',
           '''    let mode = std::env::args().nth(1).unwrap_or_default();
    boa_engine::parser::PREPARSE_ON.set(matches!(mode.as_str(), "direct-preparse" | "direct-ranges"));
    boa_engine::parser::RANGES_ON.set(matches!(mode.as_str(), "direct-slices" | "direct-ranges"));
    boa_engine::parser::RANGE_METRICS.set([0; 2]);''')
    change(main, '    let mode = mode.replace("direct-preparse", "direct-lazy").replacen("direct-", "full-", 1);',
           '''    let mode = match mode.as_str() {
        "direct-ranges" | "direct-slices" | "direct-preparse" => String::from("full-lazy"),
        _ => mode.replacen("direct-", "full-", 1),
    };''')
    for file in (main, WORK / "src/github.rs"):
        change(file, '"preparse": preparse,', '''"range_deferred": range_counts[0], "range_compiles": range_counts[1],
        "preparse": preparse,''')
        change(file, '    let preparse = boa_engine::parser::PREPARSE_METRICS.get();',
               '''    let range_counts = boa_engine::parser::RANGE_METRICS.get();
    let preparse = boa_engine::parser::PREPARSE_METRICS.get();''')
    with manifest.open("a", encoding="utf-8") as out:
        tests = (HERE / "diagnostics/range_tests.rs").as_posix()
        out.write(f'\n[[test]]\nname = "range_tests"\npath = "{tests}"\n')
        # 重跑已有 29 个直编场景，分别选择两种区间方案。
        template = (WORK / "src/preparse_direct_tests.rs").read_text(encoding="utf-8")
        for mode in ("ranges", "slices"):
            code = template.replace("DIRECT_ON.set(", "boa_engine::parser::RANGES_ON.set(")
            code = code.replace("boa_engine::parser::RANGES_ON.set(direct);",
                                "boa_engine::parser::RANGES_ON.set(direct && lazy); DIRECT_ON.set(direct);")
            for enabled in ("true", "false"):
                marker = f"boa_engine::parser::RANGES_ON.set({enabled});"
                code = code.replace(marker, f"{marker} DIRECT_ON.set({enabled});")
            if mode == "slices":
                code = code.replace("PREPARSE_ON.set(direct && lazy)", "PREPARSE_ON.set(false)")
                code = code.replace("PREPARSE_ON.set(true)", "PREPARSE_ON.set(false)")
            name = f"{mode}_direct_tests"
            (WORK / f"src/{name}.rs").write_text(code, encoding="utf-8")
            out.write(f'\n[[test]]\nname = "{name}"\npath = "src/{name}.rs"\n')


if __name__ == "__main__":
    main()
