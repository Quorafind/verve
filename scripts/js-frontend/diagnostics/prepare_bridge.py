"""从同一快照另组装一个可切换前端的测试程序，不覆盖原始基准。"""
from pathlib import Path
import shutil


HERE = Path(__file__).resolve().parents[1]
LAB = HERE.parents[1] / "target/js-front-v1"
OUT = LAB / "integration"
PARSER = OUT / "snapshot/boa/core/parser"


def change(file, before, after):
    text = file.read_text(encoding="utf-8")
    if text.count(before) != 1:
        raise ValueError(f"{file} 插入点失效 {before!r}")
    file.write_text(text.replace(before, after), encoding="utf-8", newline="\n")


def install_parser():
    crates = ("oxc_allocator", "oxc_ast", "oxc_parser", "oxc_semantic", "oxc_span", "oxc_syntax")
    change(PARSER / "Cargo.toml", "[dependencies]",
           "[dependencies]\n" + "\n".join(f'{name} = "=0.146.0"' for name in crates))
    lib = PARSER / "src/lib.rs"
    change(lib, "pub use source::Source;", """pub use source::Source;
std::thread_local! {
    /// Use Oxc for the measured inputs only.
    pub static FRONT_ADAPTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Entries, Oxc parser & checks, conversion, Boa scope analysis. Times in nanoseconds.
    pub static FRONT_ADAPTED: std::cell::Cell<[u64; 4]> = const { std::cell::Cell::new([0;4]) };
}""")
    parser = PARSER / "src/parser/mod.rs"
    adapter = (HERE / "adapter/mod.rs").as_posix()
    change(parser, "mod cursor;", f'#[path = r"{adapter}"]\nmod adapter;\nmod cursor;')
    cursor = PARSER / "src/parser/cursor/mod.rs"
    change(cursor, "    identifier: u32,", "    pub(super) identifier: u32,")
    for kind, var, parse in [
        ("script", "ast", "ScriptParser::new(false).parse_ast"),
        ("module", "module", "ModuleParser::parse_ast"),
    ]:
        original = f"let mut {var} = {parse}(&mut self.cursor, interner)?;"
        hook = f"""let via_oxc = crate::FRONT_ADAPTER.get();
        let mut {var} = if via_oxc {{
            let source = self.cursor.utf8_source().ok_or_else(||
                Error::general("Oxc requires UTF-8", Position::default()))?;
            adapter::{kind}(source, interner, self.cursor.strict(),
                self.cursor.lazy_preparse(), self.cursor.identifier)
                .map_err(|e| Error::general(e, Position::default()))?
        }} else {{
            {parse}(&mut self.cursor, interner)?
        }};
        let scope_start = std::time::Instant::now();"""
        change(parser, original, hook)
        before = f"if let Err(reason) = {var}.analyze_scope(scope, interner) {{"
        change(parser, before, f"""let analysis = {var}.analyze_scope(scope, interner);
        let mut counters = crate::FRONT_ADAPTED.get();
        counters[3] += scope_start.elapsed().as_nanos() as u64;
        crate::FRONT_ADAPTED.set(counters);
        if let Err(reason) = analysis {{""")


def install_runner():
    main = OUT / "src/main.rs"
    change(main, "fn sample() -> Outcome {", """fn activate() {
    let enabled = std::env::args().nth(1).is_some_and(|m| m.starts_with("via-"));
    boa_engine::parser::FRONT_ADAPTED.set([0; 4]);
    boa_engine::parser::FRONT_ADAPTER.set(enabled);
}

fn sample() -> Outcome {""")
    change(main, '    let lazy = mode.starts_with("lazy");',
           '''    let mode = mode.strip_prefix("via-").unwrap_or(mode).to_owned();
    let lazy = mode.starts_with("lazy");''')
    change(main, "    let baseline = memory::start();\n    let start = Instant::now();\n    let global",
           "    activate();\n    let baseline = memory::start();\n    let start = Instant::now();\n    let global")
    change(main, "    reset_counts();\n    let baseline = memory::start();",
           "    reset_counts();\n    activate();\n    let baseline = memory::start();")
    change(main, "    black_box(&result);",
           "    boa_engine::parser::FRONT_ADAPTER.set(false);\n    black_box(&result);")
    change(main, "    Ok(output)", """    let [adapted, frontend, lower, scope] = boa_engine::parser::FRONT_ADAPTED.get();
    output["adapted"] = adapted.into();
    output["oxc_us"] = (frontend / 1000).into();
    output["convert_us"] = (lower / 1000).into();
    output["scope_us"] = (scope / 1000).into();
    Ok(output)""")
    github = OUT / "src/github.rs"
    change(github, "    FRONT_GRAPH.set([0; 5]);", "    FRONT_GRAPH.set([0; 5]);\n    crate::activate();")


def main():
    OUT.mkdir()
    shutil.copytree(LAB / "snapshot", OUT / "snapshot")
    shutil.copytree(HERE / "src", OUT / "src")
    shutil.copyfile(HERE / "Cargo.lock", OUT / "Cargo.lock")
    manifest = (HERE / "Cargo.toml").read_text(encoding="utf-8")
    manifest = manifest.replace("[workspace]", '[workspace]\nexclude = ["snapshot"]')
    test = (HERE / "diagnostics/behavior.rs").as_posix()
    manifest += f'\n[[test]]\nname = "behavior"\npath = "{test}"\n'
    (OUT / "Cargo.toml").write_text(manifest.replace("../../target/js-front-v1/", ""), encoding="utf-8")
    install_parser()
    install_runner()


if __name__ == "__main__":
    main()
