"""只在隔离副本安装 Oxc 直编入口及计数器。每个替换点必须唯一。"""
import shutil
from pathlib import Path

from prepare_bridge import change


HERE = Path(__file__).resolve().parents[1]
LAB = HERE.parents[1] / "target/js-front-v1"
WORK = LAB / "direct"
CORE = WORK / "snapshot/boa/core"
ENGINE = CORE / "core/src"


def hook_parser():
    parser = CORE / "parser/src"
    change(parser / "lib.rs", "pub use source::Source;", """pub use source::Source;
std::thread_local! {
    /// Active only for the offline benchmark inputs.
    pub static DIRECT_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Compiled inputs, parse ns, setup ns, root emit ns, stubs, realized, realization ns, parser calls.
    pub static DIRECT_METRICS: std::cell::Cell<[u64;8]> = const { std::cell::Cell::new([0;8]) };
}""")
    # 全局解析入口与冷函数入口双重核对。创建输入读取器不会触发语法分析。
    file = parser / "parser/mod.rs"
    text = file.read_text(encoding="utf-8")
    for name in ("parse_script", "parse_module", "parse_lazy_function_body"):
        start = text.index(f"pub fn {name}(")
        body = text.index("{", start) + 1
        text = text[:body] + """
        if crate::DIRECT_ON.get() {
            let mut values=crate::DIRECT_METRICS.get();
            values[7]+=1;
            crate::DIRECT_METRICS.set(values);
        }
""" + text[body:]
    file.write_text(text, encoding="utf-8", newline="\n")


def hook_backend():
    deps = ("oxc_allocator", "oxc_ast", "oxc_parser", "oxc_semantic", "oxc_span", "oxc_syntax")
    change(ENGINE.parent / "Cargo.toml", "[dependencies]",
           '[dependencies]\nself_cell = "=1.3.0"\n' + "\n".join(f'{dep} = "=0.146.0"' for dep in deps))
    change(ENGINE.parent / "Cargo.toml", "[features]", "[features]\noxc-preparse = []")
    for method in ("create_mutable_binding_with_sym", "create_immutable_binding_with_sym",
                   "mark_arrow", "set_index"):
        change(CORE / "ast/src/scope.rs", f"pub(crate) fn {method}(", f"pub fn {method}(")
    scope = CORE / "ast/src/scope.rs"
    old = scope.read_text(encoding="utf-8")
    method = "fn reorder_binding_indices(&self)"
    if old.count(f"pub(crate) {method}") != 2:
        raise ValueError("Scope 和 FunctionScopes 的索引方法已变化")
    scope.write_text(old.replace(f"pub(crate) {method}", f"pub {method}", 1), encoding="utf-8", newline="\n")
    module = (HERE / "direct/mod.rs").as_posix()
    change(ENGINE / "bytecompiler/mod.rs", "mod class;", f'#[path = r"{module}"]\npub(crate) mod direct;\nmod class;')
    file = ENGINE / "vm/code_block.rs"
    change(file, "enum Pending {", """enum Pending {
    Direct(Box<crate::bytecompiler::direct::Deferred>),""")
    change(file, "impl LazyCode {", """impl LazyCode {
    pub(crate) fn direct(function: crate::bytecompiler::direct::Deferred) -> Self {
        Self {
            pending: RefCell::new(Some(Pending::Direct(Box::new(function)))),
            compiled: HeapRefCell::new(None),
        }
    }
""")
    marker = "                Some(Pending::Ast(function)) => {"
    change(file, marker, """                Some(Pending::Direct(function)) => {
                    if !function.parsed_with(interner) {
                        return Err("Oxc lazy function belongs to a different interner");
                    }
                    let Some(Pending::Direct(function)) = pending.take() else {
                        return Err("a function's code is being made already");
                    };
                    drop(pending);
                    (function.compile(eager, interner, heap)?, false)
                }
""" + marker)


def hook_entries():
    script = ENGINE / "script.rs"
    marker = "        let parsed = parser.parse_script_with_lazy_source(&scope, context.interner_mut());"
    change(script, marker, """        if boa_parser::DIRECT_ON.get() {
            let text = parser.utf8_source().ok_or_else(||
                crate::JsNativeError::syntax().with_message("direct script requires UTF-8"))?;
            let source_text = SourceText::from_utf8(text);
            let compiled = crate::bytecompiler::direct::script(
                text, source_text.clone(), path.clone(), scope.clone(), context);
            let global_lexicals = before..scope.num_bindings();
            scope.withdraw_bindings(global_lexicals.clone());
            let code = compiled?;
            return Ok(Self {
                inner: RootedBox::new_in(Inner {
                    realm: realm.unwrap_or_else(|| context.realm().clone()),
                    phase: HeapRefCell::new(ScriptPhase::Codeblock(code)),
                    global_scope: scope,
                    global_lexicals,
                    declared: std::cell::Cell::new(false),
                    annex_b_binding: std::cell::Cell::new(false),
                    source_text,
                    loaded_modules: HeapRefCell::default(),
                    host_defined: HostDefined::default(),
                    path,
                }, &mut context.heap),
            });
        }
""" + marker)
    module = ENGINE / "module/mod.rs"
    change(module, "\nmod source;", "\npub(crate) mod source;")
    start = "        let (module, source) =\n            parser.parse_module_with_lazy_source(realm.scope(), context.interner_mut())?;"
    change(module, start, """        let src = if boa_parser::DIRECT_ON.get() {
            let text = parser.utf8_source().ok_or_else(||
                crate::JsNativeError::syntax().with_message("direct module requires UTF-8"))?;
            let source_text = SourceText::from_utf8(text);
            let (code, compiled) = crate::bytecompiler::direct::module(
                text, source_text.clone(), path.clone(), realm.scope().clone(), context)?;
            SourceTextModule::from_compiled(code, compiled, source_text)
        } else {
""" + start)
    end = "        let src = SourceTextModule::new(module, context.interner(), source_text, path.clone());"
    change(module, end, """            SourceTextModule::new(module, context.interner(), source_text, path.clone())
        };""")


def hook_runner():
    main = WORK / "src/main.rs"
    change(main, "fn sample() -> Outcome {", """fn activate() {
    let direct = std::env::args().nth(1).is_some_and(|s| s.starts_with("direct-"));
    boa_engine::parser::DIRECT_METRICS.set([0;8]);
    boa_engine::parser::DIRECT_ON.set(direct);
}

fn sample() -> Outcome {""")
    old = '    let lazy = mode.starts_with("lazy");'
    change(main, old, """    let mode = mode.replacen("direct-", "full-", 1);
""" + old)
    change(main, "    reset_counts();\n    let baseline = memory::start();",
           "    reset_counts();\n    activate();\n    let baseline = memory::start();")
    change(main, "    black_box(&result);",
           "    boa_engine::parser::DIRECT_ON.set(false);\n    black_box(&result);")
    change(main, "    Ok(output)", """    let [direct_count, parse, setup, emit, deferred, materialized, lazy, old_parser] =
        boa_engine::parser::DIRECT_METRICS.get();
    output["direct_count"] = direct_count.into();
    output["oxc_us"] = (parse/1000).into();
    output["setup_us"] = (setup/1000).into();
    output["root_emit_us"] = (emit/1000).into();
    output["deferred"] = deferred.into();
    output["materialized"] = materialized.into();
    output["lazy_emit_us"] = (lazy/1000).into();
    output["old_parser"] = old_parser.into();
    Ok(output)""")
    github = WORK / "src/github.rs"
    change(github, "    FRONT_GRAPH.set([0; 5]);", "    FRONT_GRAPH.set([0; 5]);\n    crate::activate();")


def main():
    WORK.mkdir()
    shutil.copytree(LAB / "snapshot", WORK / "snapshot")
    shutil.copytree(HERE / "src", WORK / "src")
    shutil.copyfile(HERE / "Cargo.lock", WORK / "Cargo.lock")
    manifest = (HERE / "Cargo.toml").read_text(encoding="utf-8")
    manifest = manifest.replace("[workspace]", '[workspace]\nexclude = ["snapshot"]')
    tests = (HERE / "diagnostics/direct_tests.rs").as_posix()
    manifest += f'\n[[test]]\nname = "direct_tests"\npath = "{tests}"\n'
    (WORK / "Cargo.toml").write_text(manifest.replace("../../target/js-front-v1/", ""), encoding="utf-8")
    hook_parser()
    hook_backend()
    hook_entries()
    hook_runner()
    print(WORK)


if __name__ == "__main__":
    main()
