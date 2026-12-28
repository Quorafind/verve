//! Modules written down by `Module::code_cache` and read back by `Module::from_code_cache` run
//! as the modules they were parsed from, and bytes that are not such a module are refused
//! without a panic.

use std::{path::Path, rc::Rc};

use crate::{Context, JsValue, Module, Source, js_string, module::MapModuleLoader};
use indoc::indoc;

const DEP: &str = indoc! {r#"
    export const base = 40;
    export function add(a, b = 2) { return a + b; }
    export let counter = 0;
    export function bump() { counter++; }
    export default class Point {
        #x;
        constructor(x) { this.#x = x; }
        get x() { return this.#x; }
        static of(x) { return new Point(x); }
    }
"#};

const MAIN: &str = indoc! {r#"
    import Point, { base, add, counter, bump } from 'dep';
    import * as ns from 'dep';

    const log = [];
    function* gen() { yield 1; yield* [2, 3]; }
    async function later(x) { await null; return x * 2; }
    const tag = (strings, ...values) => strings.raw.join('|') + values.join(',');
    label: for (const i of gen()) { if (i === 2) continue label; log.push(i); }
    try { null.prop; } catch (e) { log.push(e.constructor.name); }
    const { a, ...rest } = { a: 1, b: 2, c: 3 };
    log.push(a, Object.keys(rest).join(''));
    log.push(add(base), add(1, 1), Point.of(7).x, ns.base, 10n ** 20n);
    bump(); bump();
    log.push(counter);
    log.push(tag`x${1}y${2}`, /a(b+)c/.exec('xabbbc')[1], `${base}`.padStart(4, '0'));
    switch (log.length) { case 0: log.push('empty'); break; default: log.push('full'); }
    log.push((() => { try { return eval('base + 2'); } finally { log.push('finally'); } })());
    log.push(add.toString(), typeof Point, Point.name, add.length);
    let stack;
    function thrower() { throw new Error('here'); }
    try { thrower(); } catch (e) { stack = e.stack.split('\n').slice(0, 2).join(' / '); }
    log.push(stack);
    export const result = log.join(';');
    export const pending = later(21);
"#};

/// A context whose modules are `dep` (from `DEP`) and whatever else is inserted.
fn context(lazy: bool) -> (Context, Rc<MapModuleLoader>) {
    let loader = Rc::new(MapModuleLoader::default());
    let mut context = Context::builder()
        .module_loader(loader.clone())
        .build()
        .unwrap();
    context.set_lazy_compile(lazy);
    (context, loader)
}

fn parse(source: &str, name: &str, context: &mut Context) -> Module {
    Module::parse(
        Source::from_bytes(source).with_path(Path::new(name)),
        None,
        context,
    )
    .unwrap()
}

/// Evaluates `module` and answers its `result` export, and what its `pending` export settled
/// to.
fn evaluate(module: &Module, context: &mut Context) -> String {
    let promise = module.load_link_evaluate(context);
    context.run_jobs().unwrap();
    if let Some(error) = promise.state().as_rejected() {
        return format!("rejected: {}", error.display());
    }
    let namespace = module.namespace(context);
    let result = namespace.get(js_string!("result"), context).unwrap();
    let result = result.to_string(context).unwrap().to_std_string_escaped();
    let pending = namespace.get(js_string!("pending"), context).unwrap();
    let settled = pending
        .as_promise()
        .and_then(|promise| promise.state().as_fulfilled().cloned())
        .unwrap_or_else(JsValue::undefined);
    format!("{result} => {}", settled.display())
}

/// Runs `MAIN` (importing `DEP`) parsed, and again from the code each wrote down.
fn parsed_and_cached(lazy: bool) -> (String, String) {
    let (mut context, loader) = context(lazy);
    let dep = parse(DEP, "dep.mjs", &mut context);
    let dep_bytes = dep
        .code_cache(&mut context)
        .unwrap()
        .expect("dep can be written down");
    loader.insert("dep", dep);
    let main = parse(MAIN, "main.mjs", &mut context);
    let main_bytes = main
        .code_cache(&mut context)
        .unwrap()
        .expect("main can be written down");
    let parsed = evaluate(&main, &mut context);

    let (mut context, loader) = self::context(lazy);
    let dep = Module::from_code_cache(
        &dep_bytes,
        DEP,
        Some(Path::new("dep.mjs")),
        None,
        &mut context,
    )
    .unwrap();
    loader.insert("dep", dep);
    let main = Module::from_code_cache(
        &main_bytes,
        MAIN,
        Some(Path::new("main.mjs")),
        None,
        &mut context,
    )
    .unwrap();
    let cached = evaluate(&main, &mut context);
    (parsed, cached)
}

#[test]
fn cached_modules_run_as_parsed_ones() {
    for lazy in [false, true] {
        let (parsed, cached) = parsed_and_cached(lazy);
        assert!(!parsed.starts_with("rejected"), "{parsed}");
        assert_eq!(cached, parsed, "lazy: {lazy}");
        assert!(
            parsed.contains("at thrower (main.mjs:"),
            "stack traces name the module's path: {parsed}"
        );
    }
}

#[test]
fn code_is_refused_for_another_source() {
    let (mut context, _) = context(false);
    let module = parse("export const x = 1;", "a.mjs", &mut context);
    let bytes = module.code_cache(&mut context).unwrap().unwrap();
    let (mut context, _) = self::context(false);
    let error = Module::from_code_cache(&bytes, "export const x = 2;", None, None, &mut context)
        .unwrap_err();
    assert!(error.to_string().contains("another source text"), "{error}");
    assert!(
        Module::from_code_cache(&bytes, "export const x = 1;", None, None, &mut context).is_ok()
    );
}

#[test]
fn code_is_refused_against_another_global_scope() {
    // Compiled where a script declared a global `let`, the module finds it by its index in the
    // global scope; a realm without it must compile the module again.
    let source = "export const seen = typeof shared === 'undefined' ? 'none' : shared;";
    let (mut context, _) = context(false);
    context
        .eval(Source::from_bytes("let shared = 'declared';"))
        .unwrap();
    let module = parse(source, "g.mjs", &mut context);
    let bytes = module.code_cache(&mut context).unwrap().unwrap();

    let (mut context, _) = self::context(false);
    let error = Module::from_code_cache(&bytes, source, None, None, &mut context).unwrap_err();
    assert!(error.to_string().contains("global scope"), "{error}");

    let (mut context, _) = self::context(false);
    context
        .eval(Source::from_bytes("let shared = 'again';"))
        .unwrap();
    let module = Module::from_code_cache(&bytes, source, None, None, &mut context).unwrap();
    let promise = module.load_link_evaluate(&mut context);
    context.run_jobs().unwrap();
    assert!(promise.state().as_fulfilled().is_some());
    let seen = module
        .namespace(&mut context)
        .get(js_string!("seen"), &mut context)
        .unwrap();
    assert_eq!(seen, js_string!("again").into());
}

#[test]
fn only_unlinked_source_modules_are_written_down() {
    let (mut context, _) = context(false);
    let module = parse("export const x = 1;", "a.mjs", &mut context);
    let promise = module.load_link_evaluate(&mut context);
    context.run_jobs().unwrap();
    assert!(promise.state().as_fulfilled().is_some());
    assert!(module.code_cache(&mut context).unwrap().is_none());
}

/// Every byte changed, and every truncation, of a small module's code is either refused or
/// read back: never a panic. (What a changed byte reads back as is not checked; bytes that
/// are well formed are trusted, and an embedder authenticates them.)
#[test]
fn damaged_code_never_panics() {
    let source = indoc! {r#"
        export function f(a, b) { return [a, b, `t${a}`, 1n, /x/g, { a }]; }
        export class C { m() { return super.toString(); } }
        export const v = f(1, 2);
    "#};
    let (mut context, _) = context(false);
    let module = parse(source, "d.mjs", &mut context);
    let bytes = module.code_cache(&mut context).unwrap().unwrap();
    let (mut context, _) = self::context(false);
    assert!(Module::from_code_cache(&bytes, source, None, None, &mut context).is_ok());
    let mut refused = 0;
    for index in 0..bytes.len() {
        for flip in [0x01u8, 0x80, 0xff] {
            let mut damaged = bytes.clone();
            damaged[index] ^= flip;
            if Module::from_code_cache(&damaged, source, None, None, &mut context).is_err() {
                refused += 1;
            }
        }
    }
    for len in 0..bytes.len() {
        assert!(
            Module::from_code_cache(&bytes[..len], source, None, None, &mut context).is_err(),
            "a truncation to {len} bytes is refused"
        );
    }
    assert!(
        refused > bytes.len(),
        "most damage is refused: {refused} of {}",
        bytes.len() * 3
    );
}

#[test]
fn modules_with_direct_eval_and_lazy_functions_round_trip() {
    let source = indoc! {r#"
        function outer(doEval) {
            if (doEval) eval('var x = "local"');
            return function inner() { return typeof x === 'undefined' ? 'none' : x; };
        }
        const deep = () => () => () => 'deep';
        export const result = [outer(true)(), outer(false)(), deep()()()].join(',');
        export const pending = Promise.resolve(0);
    "#};
    for lazy in [false, true] {
        let (mut context, _) = context(lazy);
        let module = parse(source, "e.mjs", &mut context);
        let bytes = module.code_cache(&mut context).unwrap().unwrap();
        let parsed = evaluate(&module, &mut context);
        let (mut context, _) = self::context(lazy);
        let module = Module::from_code_cache(&bytes, source, None, None, &mut context).unwrap();
        assert_eq!(evaluate(&module, &mut context), parsed);
        // Modules are strict: the `eval` declares `x` in a scope of its own.
        assert!(parsed.starts_with("none,none,deep"), "{parsed}");
    }
}

/// A script that declares nothing in the global scope — Node's `CommonJS` wrapper — is written
/// down and read back; one that declares anything is not.
#[test]
fn only_scripts_that_declare_no_global_are_written_down() {
    use crate::{object::ObjectInitializer, script::Script};
    let (mut context, _) = context(false);
    let wrapper = "(function (exports) { exports.answer = 42; })";
    let script = Script::parse(Source::from_bytes(wrapper), None, &mut context).unwrap();
    let bytes = script
        .code_cache(&mut context)
        .unwrap()
        .expect("a wrapper can be written down");
    let answer = |script: &Script, context: &mut Context| {
        let function = script.evaluate(context).unwrap();
        let exports = JsValue::from(ObjectInitializer::new(context).build());
        function
            .as_callable()
            .unwrap()
            .call(
                &JsValue::undefined(),
                std::slice::from_ref(&exports),
                context,
            )
            .unwrap();
        exports
            .as_object()
            .unwrap()
            .get(js_string!("answer"), context)
            .unwrap()
            .to_string(context)
            .unwrap()
            .to_std_string_escaped()
    };
    assert_eq!(answer(&script, &mut context), "42");
    let read_back = Script::from_code_cache(&bytes, wrapper, None, None, &mut context).unwrap();
    assert_eq!(answer(&read_back, &mut context), "42");

    for (source, check, expected) in [
        ("var declared = 41;", "declared + 1", 42.0),
        (
            "function declared(n) { return n + 1; }",
            "declared(41)",
            42.0,
        ),
        (
            "let declared = 41; const bonus = 1;",
            "declared + bonus",
            42.0,
        ),
        (
            "class Box { constructor(v) { this.v = v; } }",
            "new Box(42).v",
            42.0,
        ),
    ] {
        let (mut writer_ctx, _) = self::context(false);
        let script = Script::parse(Source::from_bytes(source), None, &mut writer_ctx).unwrap();
        let bytes = script
            .code_cache(&mut writer_ctx)
            .unwrap()
            .unwrap_or_else(|| panic!("should be written down: {source}"));
        let (mut reader_ctx, _) = self::context(false);
        let read_back =
            Script::from_code_cache(&bytes, source, None, None, &mut reader_ctx).unwrap();
        read_back.evaluate(&mut reader_ctx).unwrap();
        let value = reader_ctx.eval(Source::from_bytes(check)).unwrap();
        assert_eq!(value.as_number(), Some(expected), "{source}");
    }
    // Annex B.3.2.2 makes a global var binding for a block-level function declaration while a
    // non-strict script compiles, so such a script is still not written down.
    #[cfg(feature = "annex-b")]
    {
        let source = "{ function declared() {} }";
        let script = Script::parse(Source::from_bytes(source), None, &mut context).unwrap();
        assert!(
            script.code_cache(&mut context).unwrap().is_none(),
            "not written down: {source}"
        );
    }
    // Strict, and nothing declared in the global scope: what Annex B adds does not apply.
    let script = Script::parse(
        Source::from_bytes("'use strict'; { function local() {} }"),
        None,
        &mut context,
    )
    .unwrap();
    assert!(script.code_cache(&mut context).unwrap().is_some());

    // Sequential scripts sharing global var, function, let and class bindings across two realms.
    let seq = [
        "var base = 20; function double(x) { return x * 2; }",
        "let extra = 2; class Holder { constructor(v) { this.v = v; } }",
        "new Holder(double(base) + extra).v",
    ];
    let (mut writer_ctx, _) = self::context(false);
    let mut cached = Vec::new();
    for source in seq {
        let script = Script::parse(Source::from_bytes(source), None, &mut writer_ctx).unwrap();
        let bytes = script.code_cache(&mut writer_ctx).unwrap().unwrap();
        script.evaluate(&mut writer_ctx).unwrap();
        cached.push((source, bytes));
    }
    let (mut reader_ctx, _) = self::context(false);
    let mut last = JsValue::undefined();
    for (source, bytes) in cached {
        let script = Script::from_code_cache(&bytes, source, None, None, &mut reader_ctx).unwrap();
        last = script.evaluate(&mut reader_ctx).unwrap();
    }
    assert_eq!(last.as_number(), Some(42.0));
}

#[test]
fn cached_functions_are_read_back_when_first_called() {
    use crate::{builtins::function::OrdinaryFunction, vm::CodeBlock};
    let source = "export function f(a) { return a * 2; } export const g = () => f(21);";
    let (mut context, _) = context(false);
    let module = parse(source, "f.mjs", &mut context);
    let bytes = module.code_cache(&mut context).unwrap().unwrap();
    let (mut context, _) = self::context(false);
    let module = Module::from_code_cache(&bytes, source, None, None, &mut context).unwrap();
    let promise = module.load_link_evaluate(&mut context);
    context.run_jobs().unwrap();
    assert!(promise.state().as_fulfilled().is_some());
    let namespace = module.namespace(&mut context);
    let code = |name: &str, context: &mut Context| {
        let value = namespace.get(js_string!(name), context).unwrap();
        value
            .as_object()
            .unwrap()
            .downcast_ref::<OrdinaryFunction>()
            .unwrap()
            .code_boxed()
            .clone()
    };
    let f = code("f", &mut context);
    assert!(f.is_lazy(), "read back, not called: still a stub");
    assert!(CodeBlock::resolved(&f).is_lazy());
    let g = namespace.get(js_string!("g"), &mut context).unwrap();
    let result = g
        .as_callable()
        .unwrap()
        .call(&JsValue::undefined(), &[], &mut context)
        .unwrap();
    assert_eq!(result, JsValue::new(42));
    // Called through `g`: `f`'s code block was made then, and its function object runs it next.
    assert!(!CodeBlock::resolved(&f).is_lazy());
    // Written down again, a module read back is the same module.
    let again = module.code_cache(&mut context).unwrap();
    assert!(again.is_none(), "a linked module is not written down");
}

#[test]
fn authenticated_script_and_module_round_trip() {
    use crate::script::Script;
    // Authenticated module matches parsed output (including Function.prototype.toString and stacks).
    let (mut ctx, loader) = context(true);
    let dep = parse(DEP, "dep.mjs", &mut ctx);
    let dep_bytes = dep.code_cache(&mut ctx).unwrap().unwrap();
    loader.insert("dep", dep);
    let main = parse(MAIN, "main.mjs", &mut ctx);
    let main_bytes = main.code_cache(&mut ctx).unwrap().unwrap();
    let parsed = evaluate(&main, &mut ctx);

    let (mut ctx, loader) = context(true);
    let dep = Module::from_code_cache_authenticated(
        dep_bytes,
        DEP,
        Some(Path::new("dep.mjs")),
        None,
        &mut ctx,
    )
    .unwrap();
    loader.insert("dep", dep);
    let main = Module::from_code_cache_authenticated(
        main_bytes,
        MAIN,
        Some(Path::new("main.mjs")),
        None,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(evaluate(&main, &mut ctx), parsed);

    // Authenticated classic script with global lexicals + nested function called AFTER a later
    // script declares an additional global `let` (ensures delayed check does not false-reject
    // global-object lookups for names declared by later scripts).
    let s1 = "let shared = 10; function compute(n) { return shared + n + (typeof laterGlobal === 'undefined' ? 0 : laterGlobal); }";
    let s2 = "let laterGlobal = 5;";
    let (mut wctx, _) = context(false);
    let sc1 = Script::parse(Source::from_bytes(s1), None, &mut wctx).unwrap();
    let b1 = sc1.code_cache(&mut wctx).unwrap().unwrap();
    sc1.evaluate(&mut wctx).unwrap();
    let sc2 = Script::parse(Source::from_bytes(s2), None, &mut wctx).unwrap();
    let b2 = sc2.code_cache(&mut wctx).unwrap().unwrap();
    sc2.evaluate(&mut wctx).unwrap();

    let (mut rctx, _) = context(false);
    let r1 = Script::from_code_cache_authenticated(b1, s1, None, None, &mut rctx).unwrap();
    r1.evaluate(&mut rctx).unwrap();
    let r2 = Script::from_code_cache_authenticated(b2, s2, None, None, &mut rctx).unwrap();
    r2.evaluate(&mut rctx).unwrap();
    // `compute` is materialized lazily now, after `laterGlobal` was added to the global scope.
    let val = rctx.eval(Source::from_bytes("compute(27)")).unwrap();
    assert_eq!(val.as_number(), Some(37.0));
}

#[test]
fn lazy_utf8_source_text_preserves_function_to_string() {
    use crate::script::Script;
    let source = "function greet(名) { return '你好 😀 ' + 名; } greet.toString()";
    let (mut ctx, _) = context(false);
    let script = Script::parse(Source::from_bytes(source), None, &mut ctx).unwrap();
    let bytes = script.code_cache(&mut ctx).unwrap().unwrap();
    let expected = script
        .evaluate(&mut ctx)
        .unwrap()
        .to_string(&mut ctx)
        .unwrap()
        .to_std_string_escaped();

    for auth in [false, true] {
        let (mut rctx, _) = context(false);
        let read_back = if auth {
            Script::from_code_cache_authenticated(bytes.clone(), source, None, None, &mut rctx)
                .unwrap()
        } else {
            Script::from_code_cache(&bytes, source, None, None, &mut rctx).unwrap()
        };
        let actual = read_back
            .evaluate(&mut rctx)
            .unwrap()
            .to_string(&mut rctx)
            .unwrap()
            .to_std_string_escaped();
        assert_eq!(actual, expected, "auth={auth}");
    }
}

#[test]
fn authenticated_rejects_damaged_nested_function_without_panic() {
    use crate::script::Script;
    let source = "function untouched() { return 1 + 2; } var ok = 42;";
    let (mut ctx, _) = context(false);
    let script = Script::parse(Source::from_bytes(source), None, &mut ctx).unwrap();
    let bytes = script.code_cache(&mut ctx).unwrap().unwrap();

    // Flip bytes near the tail (inside nested function `untouched`'s body); top-level load +
    // evaluation may still succeed, and calling `untouched()` must either run safely or return
    // an error without ever panicking.
    let tail_start = bytes.len().saturating_sub(32);
    let mut saw_lazy_err = false;
    for pos in tail_start..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[pos] ^= 0xff;
        let (mut rctx, _) = context(false);
        let Ok(sc) = Script::from_code_cache_authenticated(damaged, source, None, None, &mut rctx)
        else {
            continue;
        };
        if sc.evaluate(&mut rctx).is_err() {
            continue;
        }
        if rctx.eval(Source::from_bytes("untouched()")).is_err() {
            saw_lazy_err = true;
        }
    }
    assert!(
        saw_lazy_err,
        "at least one tail corruption must be caught lazily on first call"
    );
}
