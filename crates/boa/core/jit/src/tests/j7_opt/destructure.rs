//! Object patterns must check the input before any property access.

use boa_core::Context;
use boa_parser::Source;

use super::t2_eager_context;

fn sync_context() -> Context {
    let mut ctx = t2_eager_context();
    ctx.jit_options_mut().t2_sync = true;
    ctx.jit_options_mut().background = false;
    ctx
}

fn warm(source: &str, call: &str) -> Context {
    let mut ctx = sync_context();
    let script = format!("{source} for (let i = 0; i < 128; ++i) {{ {call}; }}");
    ctx.eval(Source::from_bytes(&script))
        .expect("warm object pattern");

    // 单独调用一次，排除预热循环的 OSR 和其他函数对计数的影响。
    let before = ctx.jit_stats().t2_entries;
    let result = ctx
        .eval(Source::from_bytes(call))
        .expect("probe object pattern");
    assert_eq!(result.as_number(), Some(42.0), "{call}");
    let stats = ctx.jit_stats();
    assert!(
        stats.t2_compiled > 0 && stats.t2_entries > before,
        "expected T2 entry for {call}: {stats:?}"
    );
    ctx
}

#[test]
fn t2_object_pattern_this() {
    warm(
        "function read() { const { x } = this; return x; }
         const obj = { x: 42, read };",
        "obj.read()",
    );
}

#[test]
fn t2_object_pattern_argument() {
    let mut ctx = warm(
        "function read(obj) { const { x } = obj; return x; }
         const obj = { x: 42 };",
        "read(obj)",
    );
    ctx.eval(Source::from_bytes(
        r#"
        let hits = 0;
        const accessor = { get x() { ++hits; return 42; } };
        if (read(accessor) !== 42 || hits !== 1) throw Error("getter replayed");
    "#,
    ))
    .expect("a shape change must not replay a getter");
}

#[test]
fn t2_object_pattern_empty() {
    // 两种空值分别从热代码首次退出，避免第一次异常使后续检查全走解释器。
    for value in ["null", "undefined"] {
        let mut ctx = warm(
            "function check(obj) { const {} = obj; return 42; }",
            "check(0)",
        );
        let script = format!(
            r#"
            let caught = false;
            try {{ check({value}); }}
            catch (e) {{
                caught = e instanceof TypeError &&
                    e.message === "Cannot destructure '{value}' value";
            }}
            if (!caught) throw Error("missing or incorrect TypeError");
        "#
        );
        ctx.eval(Source::from_bytes(&script)).expect(value);
    }
}

#[test]
fn t2_object_pattern_primitives() {
    let mut ctx = warm(
        "function check(obj) { const {} = obj; return 42; }",
        "check(false)",
    );
    ctx.eval(Source::from_bytes(
        r#"
        for (const value of [0, -0, NaN, false, true, "", "abc", 0n, Symbol()]) {
            if (check(value) !== 42) throw Error("legal primitive rejected");
        }
    "#,
    ))
    .expect("only null and undefined are invalid");
}

#[test]
fn t2_object_pattern_protected_side_effects() {
    // 异常必须在第一次写入后、下一次写入前抛出，且由当前函数的 catch 捕获。
    let mut ctx = sync_context();
    ctx.eval(Source::from_bytes(
        r#"
        function guarded(state, value) {
            try {
                state.before = state.before + 1;
                const { x } = value;
                state.after = state.after + 1;
                return x;
            } catch (e) {
                return e;
            }
        }
        const state = { before: 0, after: 0 };
        const obj = { x: 42 };
        for (let i = 0; i < 128; ++i) {
            if (guarded(state, obj) !== 42) throw Error("warm-up failed");
        }
        for (const value of [null, undefined]) {
            const e = guarded(state, value);
            if (!(e instanceof TypeError) ||
                e.message !== "Cannot destructure '" + value + "' value")
                throw Error("wrong error");
        }
        let hits = 0;
        const marker = {};
        const thrown = guarded(state, { get x() { ++hits; throw marker; } });
        if (thrown !== marker || hits !== 1 || state.before !== 131 || state.after !== 128)
            throw Error("side effect skipped or repeated");
    "#,
    ))
    .expect("protected destructuring preserves abrupt completion");
}

#[test]
fn t2_object_pattern_null_deopt_preserves_writes() {
    // 空模式不读取属性，空值只能在解构检查处抛出异常。
    let mut ctx = warm(
        r#"
        const state = { before: 0, after: 0 };
        function step(state, value) {
            state.before = state.before + 1;
            const {} = value;
            state.after = state.after + 1;
            return 42;
        }
        "#,
        "step(state, state)",
    );
    let before = ctx.jit_stats();
    let result = ctx
        .eval(Source::from_bytes(
            r#"
            const start = state.before;
            const end = state.after;
            let caught = false;
            try { step(state, null); }
            catch (e) {
                caught = e instanceof TypeError && e.message === "Cannot destructure 'null' value";
            }
            caught && start === end && state.before === start + 1 && state.after === end
            "#,
        ))
        .expect("catch the null destructuring error");
    let after = ctx.jit_stats();
    assert!(
        after.t2_entries > before.t2_entries,
        "no T2 entry: {after:?}"
    );
    assert!(after.deopts > before.deopts, "no deopt: {after:?}");
    assert_eq!(result.as_boolean(), Some(true));
}

#[test]
fn object_pattern_nested_symbol_rest_excludes_once() {
    // 核心字节码测试的最小 Realm 没有 Symbol。这里用完整内建对象验证符号键。
    let mut ctx = sync_context();
    ctx.eval(Source::from_bytes(
        r#"
        const key = Symbol("nested");
        const src = { visible: 2, [key]: { value: 3 } };
        const dst = {};
        let count = 0;
        for (let i = 0; i < 256; ++i) {
            let value;
            ({ [(count++, key)]: { value }, ...dst.rest } = src);
            if (value !== 3 || key in dst.rest || dst.rest.visible !== 2)
                throw Error("wrong symbol rest");
        }
        if (count !== 256) throw Error("computed key evaluated more than once");
        let element;
        ({ [(count++, key)]: [element], ...dst.rest } = { [key]: [7], visible: 4 });
        if (count !== 257 || element !== 7 || key in dst.rest || dst.rest.visible !== 4)
            throw Error("wrong array rest");
        "#,
    ))
    .expect("exclude a nested symbol key from assignment rest");
}
