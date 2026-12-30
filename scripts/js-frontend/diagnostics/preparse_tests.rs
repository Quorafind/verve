//! 源码、函数和上下文跨多次求值存活，Oxc 语法树应在每次求值结束前释放。
use boa_engine::module::MapModuleLoader;
use boa_engine::parser::{DIRECT_METRICS, DIRECT_ON, PREPARSE_METRICS, PREPARSE_ON};
use boa_engine::{Context, Module, Source, js_string};
use std::rc::Rc;

struct Experiment;

impl Experiment {
    fn enable(ctx: &mut Context) -> Self {
        ctx.set_lazy_compile(true);
        DIRECT_METRICS.set([0; 8]);
        PREPARSE_METRICS.set([0; 6]);
        DIRECT_ON.set(true);
        PREPARSE_ON.set(true);
        Self
    }
}

impl Drop for Experiment {
    fn drop(&mut self) {
        PREPARSE_ON.set(false);
        DIRECT_ON.set(false);
    }
}

#[track_caller]
fn released() -> [u64; 6] {
    let metrics = PREPARSE_METRICS.get();
    assert_eq!(metrics[5], 0, "仍有函数持有语法树 {metrics:?}");
    assert_eq!(DIRECT_METRICS.get()[7], 0, "调用了旧解析器");
    metrics
}

#[track_caller]
fn check(ctx: &mut Context, script: &str) -> [u64; 6] {
    let before = DIRECT_METRICS.get()[0];
    let result = ctx
        .eval(Source::from_bytes(script))
        .unwrap_or_else(|error| panic!("{script}\n{error}"));
    assert_eq!(result.as_boolean(), Some(true), "{script}");
    assert_eq!(DIRECT_METRICS.get()[0], before + 1, "{script}");
    released()
}

#[test]
fn cold_functions_release_ast_and_reparse_once() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    // 先释放传入的 Rust 字符串，再经另一个脚本调用原函数。未调用者继续可达。
    let mut src =
        String::from("function twice(x){let doubled=x+x;return doubled} function cold(x){");
    src.push_str(&"x=x+1;".repeat(1024));
    src.push_str("return x} twice.length===1 && cold.name==='cold'");
    let cold = check(&mut ctx, &src);
    drop(src);
    assert_eq!(cold[0], 2, "{cold:?}");
    assert!(cold[1] >= 6144, "{cold:?}");
    assert_eq!((cold[2], cold[3]), (0, 0), "{cold:?}");
    assert_eq!(DIRECT_METRICS.get()[5], 0);

    let first = check(&mut ctx, "twice(6)===12 && typeof cold==='function'");
    assert_eq!(first[2], 1, "{first:?}");
    assert!(first[3] > 0 && first[3] < cold[1], "{first:?}");
    assert_eq!(DIRECT_METRICS.get()[5], 1);
    let again = check(&mut ctx, "twice(7)===14 && twice(3)===6");
    assert_eq!(again[2..4], first[2..4]);
    assert_eq!(DIRECT_METRICS.get()[5], 1);
    let last = check(&mut ctx, "cold(1)===1025 && cold(2)===1026");
    assert_eq!(last[2], 2, "{last:?}");
    assert!(last[3] >= first[3] + 6144, "{last:?}");
}

#[test]
fn detached_closures_observe_separate_mutable_environments() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    check(
        &mut ctx,
        "function make(n){let count=n;return function step(by){count+=by;return count}}
         const a=make(1), b=make(10); a!==b",
    );
    check(&mut ctx, "a(2)===3 && b(5)===15 && a(1)===4");
}

#[test]
fn expression_name_survives_only_through_nested_reference() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    check(
        &mut ctx,
        "let f=function self(){return function inner(){return self}};
         const keep=f; f=null; typeof self==='undefined'",
    );
    check(&mut ctx, "const read=keep(); typeof read==='function'");
    check(&mut ctx, "read()===keep");
}

#[test]
fn block_arrow_captures_arguments_and_this() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    check(
        &mut ctx,
        "function make(n){return (x)=>{return this.offset+arguments[0]+x}}
         const add=make.call({offset:10}, 3); add.length===1",
    );
    check(&mut ctx, "add.call({offset:50}, 4)===17");
}

#[test]
fn strictness_is_inherited_from_definition_not_caller() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    check(
        &mut ctx,
        "'use strict'; function strict(a){arguments[0]=8;return a===3 && this===undefined} true",
    );
    check(
        &mut ctx,
        "function sloppy(a){arguments[0]=8;return a===8 && this===globalThis} strict(3)",
    );
    check(&mut ctx, "'use strict'; sloppy(3)");
}

#[test]
fn function_text_uses_original_offsets_across_reparses() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    let text = "function inner(字){/*😀*/return prefix+字}";
    check(
        &mut ctx,
        &format!(
            "const marker='中文😀';\r\nfunction outer(prefix){{\r\nreturn {text}\r\n}}
             const fn=outer(marker); fn.toString()===\"{text}\""
        ),
    );
    check(
        &mut ctx,
        &format!("fn('!')==='中文😀!' && fn.toString()===\"{text}\""),
    );
}

#[test]
fn braces_in_regex_comments_and_templates_do_not_end_the_body() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    check(
        &mut ctx,
        r"function render(s,n){
              /* } */ const ok=/^[}]{2}$/u.test(s);
              return `}${ok ? `x${n/2}` : 'bad'}{`;
          }
          const after=7; after===7",
    );
    check(
        &mut ctx,
        "render('}}',8)==='}x4{' && render('',2)==='}bad{'",
    );
}

#[test]
fn early_errors_in_uninvoked_functions_prevent_execution() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    for src in [
        "function bad(x){let x=1;return x}",
        "function bad(){let x=1;var x=2}",
        "function bad(){break;}",
        "function bad(){continue;}",
        "function bad(){a:a:while(true){}}",
        "function bad(){a:{continue a;}}",
        "function bad(a,b){return -a ** b}",
        "function bad(a,b,c){return a ?? b || c}",
        "function bad(a,a){'use strict';return a}",
        "'use strict'; function bad(x){delete x}",
        "function outer(){function bad(){const x;}return bad}",
    ] {
        assert!(ctx.eval(Source::from_bytes(src)).is_err(), "{src}");
        assert_eq!(DIRECT_METRICS.get()[0], 0, "{src}");
        assert_eq!(released()[2], 0, "{src}");
    }
}

#[test]
fn cold_function_survives_release_and_gc() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    let text = "function mul(x) { return x * factor; }";
    let src = format!("(function init(){{ const factor=6; globalThis.mul={text}; }})();true");
    let script = boa_engine::Script::parse(Source::from_bytes(&src), None, &mut ctx).unwrap();
    script.evaluate(&mut ctx).unwrap();
    let cold = released();
    assert_eq!((cold[0], cold[2]), (1, 0));
    script.release_codeblock();
    drop(script);
    drop(src);
    ctx.collect_gc();
    check(
        &mut ctx,
        &format!("mul.toString() === '{text}' && mul(7) === 42"),
    );
    assert_eq!(released()[2], 1);
}

#[test]
fn compiling_parent_preserves_nested_cold_function() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    let first = check(
        &mut ctx,
        "function outer(base) {
            const factor = 10;
            function innerCold(x) { const deep = (y) => base + factor * x + y; return deep(3); }
            return {run:innerCold}
        }
        const obj=outer(2); typeof obj.run==='function'",
    );
    assert!(first[0] >= 2, "{first:?}");
    assert_eq!(first[2], 1);
    ctx.collect_gc();
    let second = check(&mut ctx, "obj.run(4)===45 && obj.run(5)===55");
    assert_eq!(second[2], 2);
}

#[test]
fn arrows_keep_lexical_new_target_this_and_arguments() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    check(
        &mut ctx,
        "function Box(v) {
            const self = () => { const nested = () => this.v; return nested() };
            const target = () => { return new.target === Box ? 1 : 0 };
            const args = () => { return arguments[0] + arguments.length };
            this.v=v; this.total=self()+target()*100+args()
        }
        new Box(20).total===141",
    );
}

#[test]
fn default_export_with_no_identifier() {
    let mut ctx = Context::default();
    let _experiment = Experiment::enable(&mut ctx);
    let module = Module::parse(
        Source::from_bytes("const base = 10; export default function(x){return base+x}"),
        None,
        &mut ctx,
    )
    .unwrap();
    module.load_link_evaluate_sync(&mut ctx).unwrap();
    let f = module.get_value(js_string!("default"), &mut ctx).unwrap();
    assert_eq!(released()[2], 0);
    let value = f
        .as_callable()
        .unwrap()
        .call(&boa_engine::JsValue::undefined(), &[32.into()], &mut ctx)
        .unwrap();
    assert_eq!(value.as_number(), Some(42.0));
    assert_eq!(released()[2], 1);
}

#[test]
fn module_closures_read_live_imports_after_both_trees_drop() {
    let loader = Rc::new(MapModuleLoader::new());
    let mut ctx = Context::builder()
        .module_loader(loader.clone())
        .build()
        .expect("创建模块上下文");
    let _experiment = Experiment::enable(&mut ctx);
    let state = Module::parse(
        Source::from_bytes("export let count=1; export function inc(){count+=1;return count}"),
        None,
        &mut ctx,
    )
    .expect("解析被导入模块");
    loader.insert("state", state);
    released();
    let entry = Module::parse(
        Source::from_bytes(
            "import {count,inc} from 'state';
             function read(){return count}
             export default read()===1 && inc()===2 && read()===2;",
        ),
        None,
        &mut ctx,
    )
    .expect("解析入口模块");
    assert_eq!(DIRECT_METRICS.get()[0], 2);
    assert_eq!(released()[2], 0);
    entry.load_link_evaluate_sync(&mut ctx).expect("求值模块图");
    let result = entry
        .get_value(js_string!("default"), &mut ctx)
        .expect("读取默认导出");
    assert_eq!(result.as_boolean(), Some(true));
    released();
}
