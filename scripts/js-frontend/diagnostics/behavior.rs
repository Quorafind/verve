//! 用同一快照的原前端核对输出，也确保整份脚本使用指定转换器。
use boa_engine::parser::{FRONT_ADAPTED, FRONT_ADAPTER, FRONT_LAZY, FRONT_PREPARSE};
use boa_engine::{Context, Source};

use boa_engine::ast as b;
#[path = "../adapter/positions.rs"]
mod positions;

fn evaluate(source: &str, adapter: bool, lazy: bool) -> (String, usize) {
    FRONT_ADAPTER.set(false);
    FRONT_PREPARSE.set(true);
    let mut ctx = Context::default();
    ctx.set_lazy_compile(true);
    FRONT_ADAPTED.set([0; 4]);
    FRONT_LAZY.set((0, 0));
    FRONT_ADAPTER.set(adapter);
    FRONT_PREPARSE.set(lazy);
    let result = ctx.eval(Source::from_bytes(source)).expect("脚本执行");
    let count = FRONT_LAZY.get().0;
    assert_eq!(FRONT_ADAPTED.get()[0], u64::from(adapter));
    if !lazy {
        assert_eq!(count, 0);
    }
    FRONT_ADAPTER.set(false);
    (
        result
            .to_string(&mut ctx)
            .expect("转换结果")
            .to_std_string_escaped(),
        count,
    )
}

#[test]
fn script_behavior() {
    for source in [
        r"let x=7; function f(a){ return a+x } f(4)",
        r"const p={a:{x:4}}; let {a:{x:y}}=p; p?.a?.x + y",
        r"let [a,,...r] = [5,6,7,8]; a += r[0]; a",
        r"const g = (x=1)=> (y)=> x+y; g()(2)",
        r"class A{#v=4; get v(){return this.#v}} new A().v",
        r"const a={m(v){return this.x+v},x:3}; a.m?.(7)",
        r"let count=0; for(const e of [1,3,5]) count+=e; count",
        r#"let s="\ud800\ufffd"; s.charCodeAt(0)+s.charCodeAt(1)"#,
        "const marker='😀';\r\nconst a=function xy(){return '中文'}; a.toString()",
        r"const t=(a,b)=>a.raw[0]+b; t`abc${3}`",
        r"function f(s){'use strict'; return this===undefined && /yes/.test(s)} f('yes')",
    ] {
        let expected = evaluate(source, false, true).0;
        for lazy in [false, true] {
            assert_eq!(
                evaluate(source, true, lazy).0,
                expected,
                "{source}, lazy={lazy}"
            );
        }
    }
}

#[test]
fn function_preparse_is_exercised() {
    let source = "function square(n) { return n*n } square(7)";
    assert!(evaluate(source, true, true).1 > 0);
    assert_eq!(evaluate(source, true, false), ("49".to_owned(), 0));
}

#[test]
fn syntax_errors_do_not_reach_execution() {
    let mut ctx = Context::default();
    FRONT_ADAPTER.set(true);
    for source in ["let x; let x;", "let = ;", "return 1"] {
        assert!(ctx.eval(Source::from_bytes(source)).is_err(), "{source}");
    }
    FRONT_ADAPTER.set(false);
}
