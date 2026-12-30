//! 从网页宿主入口验证编译路径，扣除运行时初始化自行编译的脚本。
#![cfg(feature = "oxc-direct")]

use std::path::Path;

use boa_engine::builtins::promise::PromiseState;
use verve::{Runtime, classic_script};

const URL: &str = "https://example.test/assets/app.js";

#[track_caller]
fn assert_compiled(rt: &mut Runtime, before: [u64; 2], expected: [u64; 2]) {
    let after = rt.context().oxc_compilation_counts();
    assert_eq!([after[0] - before[0], after[1] - before[1]], expected);
}

#[test]
fn classic_script_selects_oxc_by_host_bindings() {
    let source = r"
        (function (root) {
            const rows = [{id:1,visible:true}, {id:2}, {id:3,visible:true}];
            root.ids = rows.filter(row => row.visible).map(({id}) => id).join(',');
        })(globalThis);
        globalThis.ids === '1,3'
    ";
    for web in [false, true] {
        let mut rt = if web {
            Runtime::new_web()
        } else {
            Runtime::new()
        };
        // 未构建 Node 支持时，默认构造器也使用网页绑定。
        let direct = web || !cfg!(feature = "node");
        assert_eq!(rt.context().oxc_direct(), direct);
        let before = rt.context().oxc_compilation_counts();
        let script = classic_script(source, URL, false, rt.context()).unwrap();
        let result = script.evaluate(rt.context()).unwrap();
        assert_eq!(result.as_boolean(), Some(true));
        assert_compiled(&mut rt, before, [u64::from(direct), 0]);
    }
}

#[test]
fn web_module_is_strict_and_retains_live_state() {
    let mut rt = Runtime::new_web();
    let before = rt.context().oxc_compilation_counts();
    let promise = rt
        .load_esm(
            Path::new("blob:https://example.test/app.mjs"),
            "export let count=1;
         export function next(){return this===undefined ? ++count : -1}
         globalThis.api={next,read:()=>count};",
        )
        .unwrap();
    assert!(
        matches!(promise.state(), PromiseState::Fulfilled(_)),
        "{:?}",
        promise.state()
    );
    assert_compiled(&mut rt, before, [0, 1]);
    rt.context().collect_gc();
    let result = rt
        .eval("const {next,read}=api; next()===2 && read()===2 && typeof count==='undefined'")
        .unwrap();
    assert_eq!(result.as_boolean(), Some(true));
}

#[test]
fn immediate_calls_keep_receivers_constructor_and_nested_closures() {
    for lazy in [true, false] {
        let mut rt = Runtime::new_web();
        rt.set_lazy_compile(lazy);
        let before = rt.context().oxc_compilation_counts();
        let source = r"
            function make(seed) {
                const step = ((function (n) {
                    return () => seed += this.delta + n
                })).call({delta: 2}, 3);
                const read = (function (n) {
                    return () => seed + this.delta + n
                }).apply({delta: 4}, [1]);
                return [step, read]
            }
            const box = new (function Box(n) {
                this.valid = new.target === Box;
                this.pair = make(n)
            })(10);
            const [step, read] = box.pair;
            box.valid && read() === 15
        ";
        assert_eq!(rt.eval(source).unwrap().as_boolean(), Some(true));
        rt.context().collect_gc();
        let result = rt.eval("step() === 15 && read() === 20").unwrap();
        assert_eq!(result.as_boolean(), Some(true));
        assert_compiled(&mut rt, before, [2, 0]);
    }
}

#[test]
fn immediate_call_detection_respects_overridden_methods() {
    let mut rt = Runtime::new_web();
    rt.set_lazy_compile(true);
    let source = r"
        const proto = Function.prototype;
        const call = proto.call, apply = proto.apply;
        let runs = 0, a, b;
        try {
            proto.call = function (obj, n) { return this.name + obj.tag + n };
            proto.apply = function (obj, args) { return this.name + obj.tag + args[0] };
            a = (function one() { ++runs }).call({tag: ':'}, 4);
            b = (function two() { ++runs }).apply({tag: ':'}, [5]);
        } finally {
            proto.call = call;
            proto.apply = apply;
        }
        runs === 0 && a === 'one:4' && b === 'two:5'
    ";
    assert_eq!(rt.eval(source).unwrap().as_boolean(), Some(true));
}

#[test]
fn synchronous_module_entry_distinguishes_nested_and_top_level_await() {
    use boa_engine::{Source, module::Module};

    let mut rt = Runtime::new_web();
    rt.set_lazy_compile(true);
    let before = rt.context().oxc_compilation_counts();
    let sync = Module::parse(
        Source::from_bytes(
            "export async function later() { await 1 }
             export const arrow = async () => await 2;
             globalThis.entered = 1;",
        ),
        None,
        rt.context(),
    )
    .unwrap();
    sync.load_link_evaluate_sync(rt.context()).unwrap();
    // 模块顶层的语句块仍属于入口，必须在执行首条语句前拒绝同步求值。
    for body in ["if (true) { await 1 }", "for await (const x of []) {}"] {
        let src = format!("globalThis.entered = 2; {body}");
        let module = Module::parse(Source::from_bytes(&src), None, rt.context()).unwrap();
        let err = module.load_link_evaluate_sync(rt.context()).unwrap_err();
        assert!(err.to_string().contains("top-level await"), "{body}: {err}");
    }
    assert_compiled(&mut rt, before, [0, 3]);
    assert_eq!(rt.eval("entered").unwrap().as_number(), Some(1.0));
}

#[test]
fn deferred_closure_keeps_unicode_source_and_named_recursion_across_gc() {
    let mut rt = Runtime::new_web();
    rt.set_lazy_compile(true);
    let before = rt.context().oxc_compilation_counts();
    let inner = "function 累加(n){return n>0 ? 累加(n-1)+1 : ++总数}";
    let source = format!(
        "const 标记='😀';\r\nfunction make(总数=4){{return {inner}}}
        const run=make(); typeof 累加==='undefined'"
    );
    assert_eq!(rt.eval(&source).unwrap().as_boolean(), Some(true));
    drop(source);
    rt.context().collect_gc();
    assert_eq!(rt.eval("run(3)").unwrap().as_number(), Some(8.0));
    rt.context().collect_gc();
    let result = rt
        .eval(&format!("run(1)===7 && run.toString()==='{inner}'"))
        .unwrap();
    assert_eq!(result.as_boolean(), Some(true));
    assert_compiled(&mut rt, before, [3, 0]);
}

#[test]
fn nested_methods_restore_arguments_this_and_outer_bindings_after_gc() {
    let mut rt = Runtime::new_web();
    rt.set_lazy_compile(true);
    let before = rt.context().oxc_compilation_counts();
    let source = r"
        function factory(seed = 1) {
            return {
                value: 3,
                make(step) {
                    return () => () => seed += this.value + arguments[0]
                }
            }
        }
        const a = factory(), b = factory(10);
        const left = a.make(2), right = b.make(4);
        left.toString().includes('arguments[0]')
    ";
    assert_eq!(rt.eval(source).unwrap().as_boolean(), Some(true));
    rt.context().collect_gc();
    rt.eval("const next = left(), other = right()").unwrap();
    rt.context().collect_gc();
    let ok = rt
        .eval("next()===6 && other()===17 && next()===11")
        .unwrap();
    assert_eq!(ok.as_boolean(), Some(true));
    assert_compiled(&mut rt, before, [3, 0]);
}

#[test]
fn invalid_cold_bodies_do_not_run_top_level_or_leak_bindings() {
    let mut rt = Runtime::new_web();
    rt.set_lazy_compile(true);
    let before = rt.context().oxc_compilation_counts();
    for body in [
        "return /(/",
        "let a; let a;",
        "return (function (x = 1) { 'use strict'; return x }).call(null)",
        "class C { accessor field = 1 }",
        "using handle = null",
    ] {
        let source = format!("globalThis.ran=true; let free=1; function cold(){{{body}}}");
        let error = rt.eval(&source).unwrap_err();
        assert!(error.contains("SyntaxError"), "{body} {error}");
    }
    assert_compiled(&mut rt, before, [0, 0]);
    let ok = rt
        .eval("let free=2; free===2 && !('ran' in globalThis)")
        .unwrap();
    assert_eq!(ok.as_boolean(), Some(true));
    assert_compiled(&mut rt, before, [1, 0]);
}

#[test]
fn utf16_and_host_strict_scripts_keep_their_parser_context() {
    use boa_engine::Source;

    let mut rt = Runtime::new_web();
    let before = rt.context().oxc_compilation_counts();
    let utf16: Vec<u16> = "'中文😀'.length".encode_utf16().collect();
    let result = rt.context().eval(Source::from_utf16(&utf16)).unwrap();
    assert_eq!(result.as_number(), Some(4.0));
    rt.context().strict(true);
    let result = rt.eval("(function(){return this===undefined})()").unwrap();
    assert_eq!(result.as_boolean(), Some(true));
    assert_compiled(&mut rt, before, [0, 0]);
    rt.context().strict(false);
    assert_eq!(rt.eval("2+2").unwrap().as_number(), Some(4.0));
    assert_compiled(&mut rt, before, [1, 0]);
}

#[test]
fn replay_preserves_hoisting_captures_and_operand_order() {
    for lazy in [true, false] {
        let mut rt = Runtime::new_web();
        rt.set_lazy_compile(lazy);
        let before = rt.context().oxc_compilation_counts();
        let source = r"
            function make(seed) {
                var seed;
                let x = seed;
                const ready = later === undefined;
                var later = x + (x = 2);
                return {
                    read: () => ready && later === 7,
                    add: function recur(n) { return n ? recur(n - 1) : ++x }
                }
            }
            const a = make(5), b = make(10);
            a.read() && !b.read()
        ";
        assert_eq!(rt.eval(source).unwrap().as_boolean(), Some(true));
        rt.context().collect_gc();
        let result = rt
            .eval("a.add(2)===3 && a.add(0)===4 && b.add(1)===3")
            .unwrap();
        assert_eq!(result.as_boolean(), Some(true));
        assert_compiled(&mut rt, before, [2, 0]);
    }
}

#[test]
fn replay_and_local_analysis_interoperate_in_sibling_functions() {
    let mut rt = Runtime::new_web();
    rt.set_lazy_compile(true);
    let source = r"
        function build(seed) {
            const bump = delta => seed += delta;
            function shadow(delta) {
                if (delta) { let seed = 40; return seed + delta }
                return seed
            }
            const escaped = function(\u0078) { return seed + x };
            return [bump, shadow, escaped]
        }
        const [bump, shadow, escaped] = build(4);
        bump(2) === 6 && shadow(2) === 42 && escaped(1) === 7
    ";
    assert_eq!(rt.eval(source).unwrap().as_boolean(), Some(true));
    rt.context().collect_gc();
    let result = rt
        .eval("bump(3)===9 && shadow(0)===9 && escaped(2)===11")
        .unwrap();
    assert_eq!(result.as_boolean(), Some(true));
}

// 分开定义、首次调用与再次调用，在两次调用前回收，核对延迟和立即编译的语义相同。
#[track_caller]
fn check_web_calls(definition: &str, first: &str, second: &str) {
    for lazy in [true, false] {
        let mut rt = Runtime::new_web();
        rt.set_lazy_compile(lazy);
        let before = rt.context().oxc_compilation_counts();
        rt.eval(definition).unwrap();
        for invocation in [first, second] {
            rt.context().collect_gc();
            let result = rt.eval(invocation).unwrap();
            assert_eq!(result.as_boolean(), Some(true), "lazy={lazy} {invocation}");
        }
        assert_compiled(&mut rt, before, [3, 0]);
    }
}

#[test]
fn constructor_stub_keeps_class_source_across_gc_and_compilation() {
    // 构造器只补解析自己的区间，Function.prototype.toString 应始终返回整个类。
    let class = "class 计数 { constructor(x=1){this.read=()=>x} next(){return this.read()+1} }";
    check_web_calls(
        &format!("const marker='😀';\r\n{class}\nfunction make(x){{return new 计数(x)}}"),
        &format!("计数.name==='计数' && 计数.toString()==='{class}' && make(7).next()===8"),
        &format!("make().next()===2 && 计数.toString()==='{class}'"),
    );
}

#[test]
fn discarded_expressions_preserve_short_circuit_and_reference_errors() {
    let invocation = "check() === 'UT1'";
    check_web_calls(
        r"
            function check() {
                let log = '', calls = 0;
                try { void (true && missingName) }
                catch (e) { if (e instanceof ReferenceError) log += 'U' }
                try { !void (null ?? later); let later = 1 }
                catch (e) { if (e instanceof ReferenceError) log += 'T' }
                0 && missingName;
                0 ?? missingName;
                1 || missingName;
                null ?? (false ? missingName : calls++);
                return log + calls
            }
        ",
        invocation,
        invocation,
    );
}

#[test]
fn function_entry_instantiates_hoisted_bindings_per_call() {
    check_web_calls(
        r"
            function make(seed, init) {
                const fresh = value === undefined;
                var value = init();
                function init() { return -1 }
                function init() { return seed + 2 }
                return () => fresh ? ++value : -1
            }
        ",
        "const a = make(3, null); a() === 6",
        "const b = make(10); b() === 13 && a() === 7",
    );
}

#[test]
fn captured_lexical_is_uninitialized_again_on_reentry() {
    check_web_calls(
        r"
            function read(early) {
                const load = () => later;
                if (early) return load();
                let later = 42;
                return load()
            }
        ",
        "read(false) === 42",
        r"
            let threw = false;
            try { read(true) } catch (e) { threw = e instanceof ReferenceError }
            threw && read(false) === 42
        ",
    );
}

#[test]
fn calls_snapshot_receiver_callee_and_arguments_before_side_effects() {
    let invocation = "run() === 'get,arg,call:7:2:5:9' && swap() === 12";
    check_web_calls(
        r"
            function run() {
                let order = '', n = 2;
                let target = {
                    id: 7,
                    get method() {
                        order += 'get,';
                        target = {id: 9};
                        return function(a,b,c) {
                            return order + 'call:' + this.id + ':' + a + ':' + b + ':' + c
                        }
                    }
                };
                return target.method(n, (order += 'arg,', n = 5), target.id)
            }
            function swap() {
                let f = (a,b) => a + b();
                return f(2, f = () => 10)
            }
        ",
        invocation,
        invocation,
    );
}

#[test]
fn conflicting_global_declaration_prevents_script_side_effects() {
    let mut rt = Runtime::new_web();
    let before = rt.context().oxc_compilation_counts();
    rt.eval("'use strict'; let id=7; function strict(){return this===undefined}")
        .unwrap();
    assert_compiled(&mut rt, before, [1, 0]);
    let err = rt.eval("globalThis.ran=true; var id=3;").unwrap_err();
    assert!(err.contains("SyntaxError"), "{err}");
    let result = rt
        .eval("strict() && id===7 && !('ran' in globalThis)")
        .unwrap();
    assert_eq!(result.as_boolean(), Some(true));
}

#[cfg(feature = "code-cache")]
#[test]
fn cached_web_script_runs_in_fresh_runtime_without_recompiling() {
    use boa_engine::script::Script;

    let source = "const base=40; function add(n){return base+n} add(2)";
    let bytes = {
        let mut rt = Runtime::new_web();
        rt.set_lazy_compile(false);
        let before = rt.context().oxc_compilation_counts();
        let script = classic_script(source, URL, false, rt.context()).unwrap();
        let bytes = script
            .code_cache(rt.context())
            .unwrap()
            .expect("普通网页脚本可缓存");
        assert_compiled(&mut rt, before, [1, 0]);
        bytes
    };
    let mut rt = Runtime::new_web();
    let before = rt.context().oxc_compilation_counts();
    let script =
        Script::from_code_cache(&bytes, source, Some(Path::new(URL)), None, rt.context()).unwrap();
    assert_eq!(
        script.evaluate(rt.context()).unwrap().as_number(),
        Some(42.0)
    );
    assert_compiled(&mut rt, before, [0, 0]);
    assert_eq!(rt.eval("add(3)").unwrap().as_number(), Some(43.0));
}
