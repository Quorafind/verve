"""只在独立副本启用 Oxc 的已校验函数边界索引。"""
import prepare_ranges as ranges
from prepare_bridge import change


HERE = ranges.HERE
WORK = ranges.WORK.parent / "index"


def parser():
    src = WORK / "oxc_parser/src"
    lib = src / "lib.rs"
    hook = (HERE / "preparse/seek.rs").as_posix()
    change(lib, "pub mod verve;", f'pub mod verve;\n#[path = r"{hook}"]\npub mod seek;')
    change(lib, "    verve: Option<Box<verve::Scan>>,", """    verve: Option<Box<verve::Scan>>,
    known: Option<Box<seek::Cursor>>,""")
    change(lib, "            verve: None,", """            verve: None,
            known: None,""")
    change(lib, "        /// 仅供直编器按需解析使用，命中的函数体只包含作用域摘要。", """
        /// 仅用于补解同一份已经校验的源码，跳转结果单独返回供核对。
        pub fn parse_indexed(self, cursor: seek::Cursor) -> (ParserReturn<'a>, Vec<Span>) {
            let mut parser = ParserImpl::<NoTokensParserConfig>::new(
                self.allocator, self.source_text, self.source_type, self.options,
                self.config, UniquePromise::new(),
            );
            parser.known = Some(Box::new(cursor));
            let mut hits = Vec::new();
            let parsed = parser.parse_recorded(&mut hits);
            (parsed, hits)
        }
        /// 仅供直编器按需解析使用，命中的函数体只包含作用域摘要。""")
    change(lib, "            *hits = scan.hits;", """            *hits = scan.hits;
        } else if let Some(cursor) = self.known {
            *hits = cursor.hits;""")
    change(src / "cursor.rs", "        self.lexer.rewind(lexer);", """        if let Some(cursor) = &mut self.known {
            cursor.rewind(cur_token.start());
        }
        self.lexer.rewind(lexer);""")
    change(src / "lexer/mod.rs", "        self.source.back(from_end);",
           "        if from_end != 0 { self.source.back(from_end); }")
    for name in ("function", "arrow"):
        change(src / f"js/{name}.rs", "            let summary = if self.verve.is_some()",
               """            let summary = if self.known.is_some() {
                self.verve_known_block(start)
            } else if self.verve.is_some()""")
    change(src / "js/arrow.rs", """        } else {
            // Remove TopLevel context for arrow function expression body""", """        } else if let Some(body) = self.verve_known_expression(start) {
            ArrowFunctionBody::from(body)
        } else {
            // Remove TopLevel context for arrow function expression body""")


def main():
    ranges.WORK = WORK
    ranges.main()
    parser()
    core = WORK / "snapshot/boa/core"
    change(core / "parser/src/lib.rs", "pub use parser::Parser;", """pub use parser::Parser;
std::thread_local! {
    pub static INDEX_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// 函数体条目数、索引字节、实际跳过的函数体数和字节。
    pub static INDEX_METRICS: std::cell::Cell<[u64;4]> = const { std::cell::Cell::new([0;4]) };
}""")
    change(core / "core/Cargo.toml", 'oxc-ranges = ["oxc-preparse"]',
           'oxc-ranges = ["oxc-preparse"]\noxc-index = ["oxc-ranges"]')
    manifest = WORK / "Cargo.toml"
    change(manifest, 'features = ["oxc-ranges"]', 'features = ["oxc-index"]')
    main = WORK / "src/main.rs"
    change(main, '"direct-preparse" | "direct-ranges"', '"direct-preparse" | "direct-ranges" | "direct-index"')
    change(main, '"direct-slices" | "direct-ranges"', '"direct-slices" | "direct-ranges" | "direct-index" | "direct-index-full"')
    change(main, '    boa_engine::parser::RANGE_METRICS.set([0; 2]);',
           '''    boa_engine::parser::RANGE_METRICS.set([0; 2]);
    boa_engine::parser::INDEX_ON.set(matches!(mode.as_str(), "direct-index" | "direct-index-full"));
    boa_engine::parser::INDEX_METRICS.set([0; 4]);''')
    change(main, '"direct-ranges" | "direct-slices" | "direct-preparse" =>',
           '"direct-ranges" | "direct-slices" | "direct-preparse" | "direct-index" | "direct-index-full" =>')
    for path in (main, WORK / "src/github.rs"):
        change(path, "    let range_counts = boa_engine::parser::RANGE_METRICS.get();",
               """    let index_counts = boa_engine::parser::INDEX_METRICS.get();
    let range_counts = boa_engine::parser::RANGE_METRICS.get();""")
        change(path, '"range_deferred": range_counts[0],', '''"index_bodies": index_counts[0], "index_bytes": index_counts[1],
        "skip_bodies": index_counts[2], "skip_bytes": index_counts[3],
        "range_deferred": range_counts[0],''')
    with manifest.open("a", encoding="utf-8") as out:
        tests = (HERE / "diagnostics/index_tests.rs").as_posix()
        out.write(f'\n[[test]]\nname = "index_tests"\npath = "{tests}"\n')
        for previous, name in (("ranges", "index"), ("slices", "index_full")):
            source = WORK / f"src/{previous}_direct_tests.rs"
            body = source.read_text(encoding="utf-8")
            body = body.replace("boa_engine::parser::RANGES_ON.set(",
                                "boa_engine::parser::INDEX_ON.set(true); boa_engine::parser::RANGES_ON.set(")
            test = f"{name}_direct_tests"
            (WORK / f"src/{test}.rs").write_text(body, encoding="utf-8")
            out.write(f'\n[[test]]\nname = "{test}"\npath = "src/{test}.rs"\n')
        body = (HERE / "diagnostics/range_tests.rs").read_text(encoding="utf-8")
        if body.count("RANGES_ON.set(true);") != 1:
            raise ValueError("区间测试初始化入口不符")
        body = body.replace("RANGES_ON.set(true);", "RANGES_ON.set(true); boa_engine::parser::INDEX_ON.set(true);")
        (WORK / "src/index_range_tests.rs").write_text(body, encoding="utf-8")
        out.write('\n[[test]]\nname = "index_range_tests"\npath = "src/index_range_tests.rs"\n')


if __name__ == "__main__":
    main()
