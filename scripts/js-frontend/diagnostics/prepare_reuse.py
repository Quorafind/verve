"""在与 direct-fast 相同的冻结后端上，只对 direct-reuse 构造并使用首轮作用域摘要。"""
import prepare_fast as fast
from prepare_bridge import change

WORK = fast.WORK.parent / "reuse"


def instrument():
    parser = fast.CORE / "parser/src/lib.rs"
    change(parser, "pub use parser::Parser;", """pub use parser::Parser;
std::thread_local! {
    pub static REUSE_ON: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
    // 成功跳过语义分析的次数、构建的摘要数组总字节。
    pub static REUSE_METRICS: std::cell::Cell<[u64; 2]> = const {std::cell::Cell::new([0;2])};
}""")
    main = WORK / "src/main.rs"
    change(main, '| "direct-fast" => String::from("full-lazy"),',
           '| "direct-fast" | "direct-reuse" => String::from("full-lazy"),')
    change(main, 'boa_engine::parser::FAST_ON.set(mode == "direct-fast");',
           """boa_engine::parser::REUSE_ON.set(mode == "direct-reuse");
    boa_engine::parser::REUSE_METRICS.set([0;2]);
    boa_engine::parser::FAST_ON.set(matches!(mode.as_str(), "direct-fast" | "direct-reuse"));""")
    for path in (main, WORK / "src/github.rs"):
        change(path, "    let fast =", """    let reuse=boa_engine::parser::REUSE_METRICS.get();
    let fast =""")
        change(path, '"borrowed_bytes": fast[0],', '''"reuse_count":reuse[0], "reuse_bytes":reuse[1],
        "borrowed_bytes": fast[0],''')


def instrument_compiler():
    index = fast.NEW / "index.rs"
    change(index, "let mut candidates = replay::Candidates::new(scopes.scopes_len());",
           "let mut candidates = boa_parser::REUSE_ON.get().then(|| replay::Candidates::new(scopes.scopes_len()));")
    for decision in ["false", "immediate"]:
        step = f"candidates.inspect(semantic, scope, {decision});"
        change(index, step, "if let Some(candidates) = &mut candidates { " + step + " }")
    change(index, "let replay = replay::Table::build(semantic, facts, candidates, &captured);",
           """let replay = candidates.map_or_else(replay::Table::default,
           |candidates| replay::Table::build(semantic, facts, candidates, &captured));""")
    change(fast.NEW / "replay.rs", "        Self {\n            entries: entries.into_boxed_slice(),",
           """        let mut m = boa_parser::REUSE_METRICS.get();
        m[1] += (size_of_val(&entries[..])+size_of_val(&bindings[..])) as u64;
        boa_parser::REUSE_METRICS.set(m);
        Self {
            entries: entries.into_boxed_slice(),""")
    change(fast.NEW / "preparse.rs", "        let end=Instant::now();",
           """        let end=Instant::now();
        if layout.is_some() {
            let mut r=boa_parser::REUSE_METRICS.get();
            r[0]+=1;
            boa_parser::REUSE_METRICS.set(r);
        }""")


def tests():
    with (WORK / "Cargo.toml").open("a", encoding="utf-8") as out:
        for name in ("direct", "ranges", "index"):
            source = (WORK / f"src/fast_{name}.rs").read_text("utf-8")
            before = "boa_engine::parser::FAST_ON.set(true);"
            if before not in source:
                raise ValueError("测试初始化标记不符")
            source = source.replace(before, "boa_engine::parser::REUSE_ON.set(true); " + before)
            path = f"src/reuse_{name}.rs"
            (WORK / path).write_text(source, encoding="utf-8")
            out.write(f'\n[[test]]\nname = "reuse_{name}"\npath = "{path}"\n')
        file = fast.HERE / "diagnostics/reuse_tests.rs"
        out.write(f'\n[[test]]\nname = "reuse_tests"\npath = "{file.as_posix()}"\n')


def main():
    fast.WORK = fast.ix.WORK = WORK
    fast.CORE = WORK / "snapshot/boa/core"
    fast.ENGINE = fast.CORE / "core/src"
    fast.NEW = fast.ENGINE / "bytecompiler/fast"
    fast.OLD = fast.ENGINE / "bytecompiler/old"
    fast.ix.main()
    fast.fragment_parser()
    fast.install()
    fast.control_timers()
    fast.production_timers(reuse=True)
    instrument_compiler()
    fast.tests()
    instrument()
    tests()


if __name__ == "__main__":
    main()
