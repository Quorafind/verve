//! Targeted unit tests for JIT v2 Phase J7-1 (T2 SSA optimizing compiler + deoptimization).

#![cfg(all(feature = "jit", target_arch = "x86_64"))]

use boa_parser::Source;

use crate::{Context, JsValue, vm::TierMode};

fn t2_eager_context() -> Context {
    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::T2Eager);
    ctx
}

#[test]
fn t2_optimizes_unboxed_int32_and_float64_loops_accurately() {
    let ctx = &mut t2_eager_context();
    let res = ctx
        .eval(Source::from_bytes(
            r#"
            function sumInt(n) {
                let s = 0;
                for (let i = 0; i < n; i++) {
                    s = (s + i) | 0;
                }
                return s;
            }
            function sumFloat(n, dt) {
                let x = 0.5;
                for (let i = 0; i < n; i++) {
                    x = x + dt * 1.5;
                }
                return x;
            }
            function bitMix(n) {
                let acc = 0x123456;
                for (let i = 0; i < n; i++) {
                    acc = ((acc << 1) ^ (acc >> 2) ^ (i & 0xFF)) | 0;
                }
                return acc;
            }
            [sumInt(10000), sumFloat(100, 0.25), bitMix(50)].join(",")
            "#,
        ))
        .expect("t2 loop eval should succeed");

    // Verify exact parity with T0 interpreter.
    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0
        .eval(Source::from_bytes(
            r#"
            function sumInt(n) {
                let s = 0;
                for (let i = 0; i < n; i++) {
                    s = (s + i) | 0;
                }
                return s;
            }
            function sumFloat(n, dt) {
                let x = 0.5;
                for (let i = 0; i < n; i++) {
                    x = x + dt * 1.5;
                }
                return x;
            }
            function bitMix(n) {
                let acc = 0x123456;
                for (let i = 0; i < n; i++) {
                    acc = ((acc << 1) ^ (acc >> 2) ^ (i & 0xFF)) | 0;
                }
                return acc;
            }
            [sumInt(10000), sumFloat(100, 0.25), bitMix(50)].join(",")
            "#,
        ))
        .expect("t0 eval");

    assert_eq!(res, expected);
    for name in ["sumInt", "sumFloat", "bitMix"] {
        let f = ctx
            .global_object()
            .get(crate::JsString::from(name), ctx)
            .expect("get fn");
        let obj = f.as_object().expect("fn obj");
        let of = obj
            .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
            .expect("ordinary fn");
        let size = crate::vm::opt::diagnose_code_block(of.codeblock())
            .unwrap_or_else(|e| panic!("T2 failed for {name}: {e}"));
        assert!(size > 0, "{name} should produce non-empty T2 machine code");
    }
    let stats = ctx.jit_stats();
    assert!(
        stats.compiled >= 6,
        "expected T1+T2 compilations: {stats:?}"
    );
}

#[test]
fn t2_deoptimizes_mid_loop_on_overflow_neg_zero_and_type_change() {
    let ctx = &mut t2_eager_context();
    ctx.heap_mut().set_move_all(true);
    ctx.heap_mut().set_verify_on_gc(true);

    let res = ctx
        .eval(Source::from_bytes(
            r#"
            function addLoop(n, step) {
                let s = 0;
                for (let i = 0; i < n; i++) {
                    s = s + step;
                }
                return s;
            }
            function mulPair(a, b) {
                return a * b;
            }
            // Warm up as Int32, then overflow Int32 mid-loop (triggers exact deopt & resume!).
            const a = addLoop(10, 5);
            const b = addLoop(5, 1000000000);
            // Re-run with float after deopt re-specialization.
            const c = addLoop(4, 1.5);
            // Warm up mul as Int32, then trigger -0.0 deopt.
            const m1 = mulPair(3, 4);
            const m2 = Object.is(mulPair(-1, 0), -0);
            // Type change to string triggers deopt and returns exact string concat.
            const d = addLoop(2, "x");
            [a, b, c, m1, m2, d].join("|")
            "#,
        ))
        .expect("t2 deopt eval should succeed");

    assert_eq!(
        res,
        JsValue::from(crate::js_string!("50|5000000000|6|12|true|0xx"))
    );
}
