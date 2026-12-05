//! Targeted unit tests for JIT v2 Phase J6-1 (T1 baseline JIT framework & trampoline):
//! - Eager T1 compilation & execution (`BOA_TIER=t1-eager`) across loops, recursion, closures,
//!   constructors, `try/catch/finally`, and generators
//! - OSR transition from T0 into T1 on hot loops under default threshold
//! - `CodeCell` moving-GC relocation and executable-memory reclamation via finalizer drop

#![cfg(all(feature = "jit", target_arch = "x86_64"))]

use boa_parser::Source;

use crate::{
    Context, JsValue,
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

    // Run full moving GC after the IIFE closure is unreachable; CodeCell finalizer must unmap pages.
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
