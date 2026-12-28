//! Targeted unit tests for JIT v2 Phase J6-1 (T1 baseline JIT framework & trampoline):
//! - Eager T1 compilation & execution (`BOA_TIER=t1-eager`) across loops, recursion, closures,
//!   constructors, `try/catch/finally`, and generators
//! - OSR transition from T0 into T1 on hot loops under default threshold
//! - `CodeCell` moving-GC relocation and executable-memory reclamation via finalizer drop

#![cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]

use boa_parser::Source;

use boa_core::{
    Context, JsValue, NativeFunction, js_string,
    vm::{JitOptions, TierMode},
};

fn eager_context() -> Context {
    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::T1Eager);
    ctx
}

#[test]
fn t1_eager_executes_loops_recursion_closures_exceptions_and_generators() {
    let ctx = &mut eager_context();
    let res = ctx
        .eval(Source::from_bytes(
            r#"
            function fib(n) {
                if (n <= 1) return n;
                return fib(n - 1) + fib(n - 2);
            }
            function makeAdder(base) {
                return function(x) { return base + x; };
            }
            function tryCatchLoop(n) {
                let acc = 0;
                for (let i = 0; i < n; i++) {
                    try {
                        if (i % 3 === 0) throw i;
                        acc += i;
                    } catch (e) {
                        acc += e * 10;
                    } finally {
                        acc += 1;
                    }
                }
                return acc;
            }
            function* gen(n) {
                for (let i = 1; i <= n; i++) yield i * i;
            }
            let gsum = 0;
            for (const v of gen(5)) gsum += v;
            const add10 = makeAdder(10);
            [fib(10), add10(32), tryCatchLoop(6), gsum].join(",")
            "#,
        ))
        .expect("t1-eager eval should succeed");

    assert_eq!(
        res.as_string().expect("string").to_std_string_escaped(),
        "55,42,48,55"
    );
    let stats = ctx.jit_stats();
    assert!(stats.compiled >= 5, "expected compiled >= 5, got {stats:?}");
    assert!(stats.entries >= 5, "expected entries >= 5, got {stats:?}");
    assert!(stats.code_bytes > 0, "expected code_bytes > 0");
}

#[test]
fn t1_call_reg_resumes_after_moving_gc_and_exception_unwind() {
    for tier in [TierMode::T0, TierMode::T1Eager] {
        let ctx = &mut Context::default();
        ctx.jit_options_mut().apply_tier(tier);
        ctx.heap_mut().set_move_all(true);
        ctx.heap_mut().set_verify_on_gc(true);
        ctx.register_global_callable(
            js_string!("moveHeap"),
            0,
            NativeFunction::from_fn_ptr(|_, _, ctx| {
                ctx.collect_heap();
                Ok(JsValue::undefined())
            }),
        )
        .expect("register moving GC callback");
        let result = ctx
            .eval(Source::from_bytes(
                r#"
                function inner(token, fail) {
                    moveHeap();
                    if (fail) throw token;
                    return token.value;
                }
                function outer() {
                    const token = { value: 40 };
                    try {
                        inner(token, true);
                        return -1;
                    } catch (error) {
                        if (error !== token) return -2;
                        token.value++;
                    } finally {
                        token.value++;
                    }
                    return inner(token, false);
                }
                outer()
                "#,
            ))
            .expect("catch the original object and resume the caller");
        assert_eq!(result.as_number(), Some(42.0));
        if tier == TierMode::T1Eager {
            assert!(ctx.jit_stats().t1_entries >= 3);
        }
    }
}

#[test]
fn t1_integer_case_keeps_strict_equality_and_switch_control_flow() {
    let script = r#"
        function select(tag) {
            let n = 0;
            switch (tag) {
                case 0: return 10;
                case 1:
                case 2: n = 20; break;
                default: n = 40; break;
                case 3: n = 30;
                case 4: n += 1; break;
                case 3: return -1;
                case 300: return 50;
                case 70000: return 60;
                case "3": return 70;
            }
            return n;
        }
        const obj = { valueOf() { throw new Error('unexpected coercion'); } };
        [0, -0, 1, 2, 3.0, 4, 300, 70000, 3.5, NaN, Infinity, obj,
         new Number(3), "3", "0", true, 3n].map(select).join(',')
    "#;
    for tier in [TierMode::T0, TierMode::T1Eager] {
        let mut ctx = Context::default();
        ctx.jit_options_mut().apply_tier(tier);
        let result = ctx.eval(Source::from_bytes(script)).expect("switch result");
        assert_eq!(
            result.as_string().expect("string").to_std_string_escaped(),
            "10,10,20,20,31,1,50,60,40,40,40,40,40,70,40,40,40"
        );
        if tier == TierMode::T1Eager {
            assert!(ctx.jit_stats().t1_entries >= 17);
        }
    }
}

#[test]
fn t1_hot_loop_triggers_osr_and_collects_dead_code_cells_on_gc() {
    let ctx = &mut Context::default();
    *ctx.jit_options_mut() = JitOptions {
        enabled: true,
        threshold: 200,
        ..JitOptions::default()
    };
    ctx.heap_mut().set_move_all(true);
    ctx.heap_mut().set_verify_on_gc(true);

    let res = ctx
        .eval(Source::from_bytes(
            r#"
            (function() {
                function hot(n) {
                    let s = 0;
                    for (let i = 0; i < n; i++) {
                        s = (s + i) | 0;
                    }
                    return s;
                }
                return hot(2000) + hot(2000);
            })()
            "#,
        ))
        .expect("hot loop should succeed");
    assert_eq!(res, JsValue::new(3_998_000));
    let before = ctx.jit_stats();
    assert!(
        before.compiled >= 1,
        "hot function must compile: {before:?}"
    );
    assert!(
        before.entries >= 1,
        "hot function must enter T1: {before:?}"
    );
    assert!(before.live_functions >= 1);

    // Drain any in-flight background T2 compile holding roots to the short-lived IIFE's CodeCell,
    // then run full moving GC; CodeCell finalizer must unmap its executable pages.
    crate::opt::bg::wait_bg_compiles_for_test(ctx);
    ctx.collect_heap();
    let after = ctx.jit_stats();
    assert!(
        after.live_functions < before.live_functions,
        "dead CodeCell should be reclaimed on GC: before={before:?}, after={after:?}"
    );
}

#[test]
fn t1_inline_arith_bitwise_float_nan_neg_zero_and_branches_match_spec() {
    let ctx = &mut eager_context();
    let res = ctx
        .eval(Source::from_bytes(
            r#"
            function edgeCases() {
                const addOv = 2147483647 + 1;
                const subOv = -2147483648 - 1;
                const mulNegZero = Object.is(-1 * 0, -0);
                const negZero = Object.is(-(0), -0);
                const negMin = -(-2147483648);
                const ushr = (-1) >>> 0;
                const div = 7 / 2;
                const nanCheck = Number.isNaN(0 / 0) && !(NaN < 1) && !(NaN <= 1) && !(NaN > 1) && !(NaN >= 1) && (NaN !== NaN);
                const bits = ((0xF0 & 0x3C) | 0x03) ^ 0x55;
                const shifts = ((1 << 5) >> 2) + (17 % 5);
                let sum = 0.5;
                for (let i = 0; i < 100; i++) {
                    if (i === 50) continue;
                    sum += i * 1.5;
                }
                let nullish = 0;
                for (const x of [null, undefined, 0, 1, false, true, "", "a"]) {
                    if (x ?? false) nullish += 1;
                }
                return [
                    addOv, subOv, mulNegZero, negZero, negMin,
                    ushr, div, nanCheck, bits, shifts, sum, nullish
                ].join("|");
            }
            edgeCases()
            "#,
        ))
        .expect("t1 arithmetic edge cases should succeed");

    assert_eq!(
        res.as_string().expect("string").to_std_string_escaped(),
        "2147483648|-2147483649|true|true|2147483648|4294967295|3.5|true|102|10|7350.5|3"
    );
}

#[test]
fn t1_native_ic_stubs_handle_named_proto_dense_gc_barriers_and_rc_leaves() {
    let ctx = &mut eager_context();
    ctx.heap_mut().set_move_all(true);
    ctx.heap_mut().set_verify_on_gc(true);

    let res = ctx
        .eval(Source::from_bytes(
            r#"
            const proto = { p: 100 };
            const a = Object.create(proto);
            a.x = 1; a.y = 2; a.z = 3; a.w = 4; a.dyn0 = 10; a.dyn1 = "hello"; a.child = { k: 0 };
            const b = { y: 20, x: 5, dyn0: 30, dyn1: "world", child: { k: 0 } };

            function readNamed(o) { return o.x + o.dyn0; }
            function writeNamed(o, v, child) {
                o.x = v;
                o.child = child;
                return o.x + o.child.k;
            }
            function readProto(o) { return o.p; }
            function readStr(o) { return o.dyn1; }

            let acc = 0;
            for (let i = 0; i < 40; i++) {
                const target = (i & 1) === 0 ? a : b;
                acc += readNamed(target);
                acc += writeNamed(target, i, { k: i * 2 });
                acc += readProto(a);
                if (readStr(target).length !== 5) throw new Error("bad string ic");
            }

            // Invalidate prototype ValidityCell and verify T1 IC observes new value.
            proto.p = 777;
            const afterProto = readProto(a);

            // Dense array length, Int32/Number/Any element loads & stores (including object write barrier).
            const arr = [1, 2, 3, 4, 5, 6, 7, 8];
            let arrSum = 0;
            for (let i = 0; i < arr.length; i++) {
                arr[i] = arr[i] + i;
                arrSum += arr[i];
            }
            arr[0] = 1.5;
            arr[1] = { m: 9 };
            arr[2] = "str_rc";
            const mixed = arr[0] + arr[1].m + arr[2].length;

            // Megamorphic transition (> 4 shapes) stays exact.
            const shapes = [{ k: 1 }, { a: 0, k: 2 }, { b: 0, k: 3 }, { c: 0, k: 4 }, { d: 0, k: 5 }, { e: 0, k: 6 }];
            function mega(o) { return o.k; }
            let megaSum = 0;
            for (let r = 0; r < 5; r++) {
                for (let i = 0; i < shapes.length; i++) megaSum += mega(shapes[i]);
            }

            [acc, afterProto, arrSum, mixed, megaSum].join(",")
            "#,
        ))
        .expect("t1 native IC test should succeed");

    // Verify exact values match JS spec:
    // After loop i=0..39:
    //   readProto(a) = 100 * 40 = 4000
    //   arr: [1+0, 2+1, 3+2, 4+3, 5+4, 6+5, 7+6, 8+7] = [1,3,5,7,9,11,13,15] -> sum = 64
    //   mixed = 1.5 + 9 + 6 = 16.5
    //   megaSum = 5 * (1+2+3+4+5+6) = 105
    let s = res.as_string().expect("string").to_std_string_escaped();
    let parts: Vec<&str> = s.split(',').collect();
    assert_eq!(parts.len(), 5, "unexpected output: {s}");
    assert_eq!(parts[1], "777");
    assert_eq!(parts[2], "64");
    assert_eq!(parts[3], "16.5");
    assert_eq!(parts[4], "105");
}
