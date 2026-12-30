"""冻结后端上并排组装历史区间编译器和生产 Web 直编器，所有插桩仅存在于 target 副本。"""
from pathlib import Path
import re
import shutil
import prepare_index as ix
from prepare_bridge import change

HERE = ix.HERE
WORK = ix.WORK.parent / "fast"
ROOT = HERE.parents[1]
PROD = ROOT / "crates/boa/core/core/src"
CORE = WORK / "snapshot/boa/core"
ENGINE = CORE / "core/src"
NEW = ENGINE / "bytecompiler/fast"
OLD = ENGINE / "bytecompiler/old"


def fragment_parser():
    src = WORK / "oxc_parser/src"
    lib = src / "lib.rs"
    prod = ROOT / "crates/boa/vendor/oxc_parser/src"
    shutil.copyfile(prod / "fragment.rs", src / "fragment.rs")
    actual = (prod / "lib.rs").read_text(encoding="utf-8")
    a = actual.index("        pub fn parse_fragment(")
    b = actual.index("\n    }", a)
    change(lib, "pub mod config;", "pub mod config;\npub mod fragment;")
    change(lib, "        pub fn parse_indexed(", actual[a:b] + "\n\n        pub fn parse_indexed(")
    change(lib, "        let mut program = self.parse_program();", """        self.parse_inner(None, hits)
    }
    fn parse_inner(mut self, fragment: Option<(fragment::Form, bool)>, hits: &mut Vec<Span>) -> ParserReturn<'a> {
        let mut program = match fragment {
            Some((form, strict)) => self.verve_fragment(form, strict),
            None => self.parse_program(),
        };""")


def install():
    main = WORK / "src/main.rs"
    change(CORE / "parser/src/lib.rs", "pub use parser::Parser;", """pub use parser::Parser;
std::thread_local! {
    pub static FAST_ON: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
    pub static FAST_METRICS: std::cell::Cell<[u64; 4]> = const {std::cell::Cell::new([0;4])};
}""")
    change(main, ' | "direct-index-full" => String::from("full-lazy"),',
           ' | "direct-index-full" | "direct-fast" => String::from("full-lazy"),')
    change(main, "    boa_engine::parser::INDEX_METRICS.set([0; 4]);", """    boa_engine::parser::INDEX_METRICS.set([0; 4]);
    boa_engine::parser::FAST_ON.set(mode == "direct-fast");
    boa_engine::parser::FAST_METRICS.set([0; 4]);""")
    for path in (main, WORK / "src/github.rs"):
        change(path, '    let index_counts =', """    let fast = boa_engine::parser::FAST_METRICS.get();
    let index_counts =""")
        change(path, '"index_bodies": index_counts[0],', '''"borrowed_bytes": fast[0], "fragment_parse_us":fast[1]/1000,
        "fragment_semantic_us":fast[2]/1000, "fragment_setup_us":fast[3]/1000,
        "index_bodies": index_counts[0],''')

    # 新旧路径都使用生产版共享源码存储。新编译器仅改内部方法前缀以便共用同一个 ByteCompiler。
    src = (PROD / "spanned_source_text.rs").read_text(encoding="utf-8")
    (ENGINE / "spanned_source_text.rs").write_text(src.replace('feature = "oxc-direct"', 'feature = "oxc-index"'), encoding="utf-8")
    shutil.copytree(PROD / "bytecompiler/direct", NEW)
    for path in NEW.glob("*.rs"):
        code = path.read_text(encoding="utf-8")
        code = re.sub(r"\box_", "fast_ox_", code)
        code = code.replace("LazyCode::direct(", "LazyCode::direct_fast(")
        path.write_text(code, encoding="utf-8")
    shutil.copytree(HERE / "direct", OLD)
    shutil.copytree(HERE / "preparse", OLD / "preparse")
    shutil.copyfile(HERE / "adapter/positions.rs", OLD / "positions.rs")
    change(OLD / "mod.rs", '../preparse/mod.rs', 'preparse/mod.rs')
    change(OLD / "mod.rs", '../adapter/positions.rs', 'positions.rs')
    change(ENGINE / "bytecompiler/mod.rs", f'#[path = r"{(HERE / "direct/mod.rs").as_posix()}"]',
           'pub(crate) mod fast;\n#[path = "old/mod.rs"]')
    for path, name in [(ENGINE / "script.rs","script"),(ENGINE / "module/mod.rs","module")]:
        hook = f"crate::bytecompiler::direct::{name}("
        change(path, hook, f"""(if boa_parser::FAST_ON.get() {{crate::bytecompiler::fast::{name}}}
            else {{crate::bytecompiler::direct::{name}}})(""")
    code = ENGINE / "vm/code_block.rs"
    # 冻结 VM 仅同步桩构造接口，保留原有执行器及常驻 AST 分支。
    def factory(file):
        text = file.read_text(encoding="utf-8")
        start = text.index("    pub fn new(name: JsString, length: u32, strict: bool) -> Self {")
        return text[start:text.index("\n    /// Returns `true` if `loop_pc`", start)]

    change(code, factory(code), factory(PROD / "vm/code_block.rs"))
    change(code, "enum Pending {", """enum Pending {
    Fast(Box<crate::bytecompiler::fast::Deferred>),""")
    change(code, "impl LazyCode {", """impl LazyCode {
    pub(crate) fn direct_fast(function: crate::bytecompiler::fast::Deferred) -> Self {
        Self { pending: RefCell::new(Some(Pending::Fast(Box::new(function)))), compiled: HeapRefCell::new(None) }
    }""")
    marker = "                Some(Pending::Direct(function)) => {"
    change(code, marker, """                Some(Pending::Fast(function)) => {
                    if !function.parsed_with(interner) { return Err("wrong interner"); }
                    let function = function.as_ref().clone();
                    drop(pending);
                    let code = function.compile(&stub.source_info, eager, interner, heap)?;
                    *self.pending.borrow_mut() = None;
                    (code, false)
                }
""" + marker)


def control_timers():
    path = OLD / "mod.rs"
    change(path, "                let parsed = frame.parse(input, source_type);", """                let parsed = frame.parse(input, source_type);
                let parse_end = Instant::now();
                if !frame.is_top_level() {
                    let mut m=boa_parser::FAST_METRICS.get();
                    m[1]+=start.elapsed().as_nanos() as u64; boa_parser::FAST_METRICS.set(m);
                }""")
    change(path, "                Ok(Parsed {", """                if !frame.is_top_level() {
                    let mut m=boa_parser::FAST_METRICS.get();
                    m[2]+=parse_end.elapsed().as_nanos() as u64; boa_parser::FAST_METRICS.set(m);
                }
                Ok(Parsed {""")
    change(path, "        preparse::unit_created();", """        if !frame.is_top_level() {
            let mut m=boa_parser::FAST_METRICS.get();
            m[3]+=setup.elapsed().as_nanos() as u64; boa_parser::FAST_METRICS.set(m);
        }
        preparse::unit_created();""")


def production_timers(*, reuse=False):
    path = NEW / "mod.rs"
    change(path, "struct Unit {", """use std::time::Instant;
fn metric(index:usize,value:u64){
    let mut m=boa_parser::DIRECT_METRICS.get(); m[index]+=value; boa_parser::DIRECT_METRICS.set(m);
}
struct Lifetime;
impl Lifetime {
    fn new() -> Self {
        let mut m=boa_parser::PREPARSE_METRICS.get(); m[5]+=1; boa_parser::PREPARSE_METRICS.set(m);
        Self
    }
}
impl Drop for Lifetime {
    fn drop(&mut self) {
        let mut m=boa_parser::PREPARSE_METRICS.get(); m[5]-=1; boa_parser::PREPARSE_METRICS.set(m);
    }
}
struct Unit {""")
    change(path, "    let arena = oxc_allocator::Allocator::with_capacity(", """    let start=Instant::now();
    let _live=Lifetime::new();
    let arena = oxc_allocator::Allocator::with_capacity(""")
    change(path, "    let semantic = checked.semantic;", """    metric(1,start.elapsed().as_nanos() as u64);
    let setup=Instant::now();
    let semantic = checked.semantic;""")
    change(path, "    emit(&Cx {", """    metric(2,setup.elapsed().as_nanos() as u64);
    let begin=Instant::now();
    let result=emit(&Cx {""")
    change(path, "    })\n}\n\nimpl<'a> Cx", """    });
    metric(0,1); metric(3,begin.elapsed().as_nanos() as u64);
    result
}

impl<'a> Cx""")
    source = "        let source = info.text_spanned().source_text();"
    change(path, source, "        let start=Instant::now();\n" + source)
    change(path, "        self.body\n            .materialize(", "        let result=self.body.materialize(")
    change(path, "            })\n    }\n}\n\nimpl ByteCompiler", """            });
        metric(5,1); metric(6,start.elapsed().as_nanos() as u64);
        result
    }
}

impl ByteCompiler""")
    index = NEW / "index.rs"
    change(index, "        Some(Rc::new(Self {", """        let mut m=boa_parser::INDEX_METRICS.get();
        m[0]+=bodies.len() as u64;
        m[1]+=(size_of::<Self>() + 4*size_of::<usize>() + size_of_val(&bodies[..])
              + 4*(escaped.len()+facts.arguments.len()+facts.environments.len())) as u64;
        boa_parser::INDEX_METRICS.set(m);
        Some(Rc::new(Self {""")
    frag = NEW / "preparse.rs"
    change(frag, "        let frame = &cx.unit.frame;", """        metric(4,1);
        let mut m=boa_parser::RANGE_METRICS.get(); m[0]+=1; boa_parser::RANGE_METRICS.set(m);
        let frame = &cx.unit.frame;""")
    change(frag, "        let shared = source.shared_utf8();", """        let start=Instant::now();
        let _live=Lifetime::new();
        let shared = source.shared_utf8();""")
    change(frag, "        let arena = oxc_allocator::Allocator::default();", """        let parse=Instant::now();
        let arena = oxc_allocator::Allocator::default();""")
    change(frag, "        let program = arena.alloc(parsed.program);", """        let semantics=Instant::now();
        let program = arena.alloc(parsed.program);""")
    change(frag, "        let facts = if let Some(semantic)", """        let setup=Instant::now();
        let skipped: u32 = hits.iter().map(|s| s.end-s.start).sum();
        let facts = if let Some(semantic)""")
    # 上轮对照关闭摘要，按同一局部语义路径编译。
    if not reuse:
        change(index, "        let mut candidates = replay::Candidates::new(scopes.scopes_len());", "")
        for decision in ["false", "immediate"]:
            change(index, f"candidates.inspect(semantic, scope, {decision});", "")
        change(index, "let replay = replay::Table::build(semantic, facts, candidates, &captured);",
               "let replay = replay::Table::default();")
    change(frag, "        Ok(compile(&cx, node))", """        let end=Instant::now();
        let mut m=boa_parser::FAST_METRICS.get();
        if shared.is_some() {m[0]+=text.len() as u64;}
        m[1]+=(semantics-parse).as_nanos() as u64;
        m[2]+=(setup-semantics).as_nanos() as u64;
        m[3]+=(end-setup).as_nanos() as u64;
        boa_parser::FAST_METRICS.set(m);
        let mut m=boa_parser::PREPARSE_METRICS.get();
        m[2]+=1; m[3]+=text.len() as u64; m[4]+=(end-start).as_nanos() as u64;
        boa_parser::PREPARSE_METRICS.set(m);
        let mut m=boa_parser::INDEX_METRICS.get(); m[2]+=hits.len() as u64;
        m[3]+=u64::from(skipped); boa_parser::INDEX_METRICS.set(m);
        let mut m=boa_parser::RANGE_METRICS.get(); m[1]+=1; boa_parser::RANGE_METRICS.set(m);
        Ok(compile(&cx, node))""")


def tests():
    manifest=WORK/"Cargo.toml"
    with manifest.open("a", encoding="utf-8") as out:
        for stem, path in [
            ("fast_direct", WORK / "src/index_full_direct_tests.rs"),
            ("fast_ranges", WORK / "src/index_range_tests.rs"),
            ("fast_index", HERE / "diagnostics/index_tests.rs"),
        ]:
            text=path.read_text(encoding="utf-8")
            text=text.replace("for scan in [false, true]", "for scan in [false]")
            text=text.replace("DIRECT_ON.set(", "boa_engine::parser::FAST_ON.set(true); DIRECT_ON.set(")
            (WORK / f"src/{stem}.rs").write_text(text, encoding="utf-8")
            out.write(f'\n[[test]]\nname = "{stem}"\npath = "src/{stem}.rs"\n')


if __name__ == "__main__":
    ix.WORK = WORK
    ix.main()
    fragment_parser()
    install()
    control_timers()
    production_timers()
    tests()
