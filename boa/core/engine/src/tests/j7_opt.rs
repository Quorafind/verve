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
        let fb = crate::object::cell::cell_function_feedback_cell(obj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let size = crate::vm::opt::diagnose_code_block(ctx, of.codeblock(), fb)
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

#[test]
fn t2_optimizes_objects_prototypes_dense_and_typed_arrays() {
    let ctx = &mut t2_eager_context();
    ctx.heap_mut().set_move_all(true);
    ctx.heap_mut().set_verify_on_gc(true);

    let script = r#"
        const proto = { bonus: 7 };
        function makeObj(x, y) {
            const o = Object.create(proto);
            o.x = x;
            o.y = y;
            o.z = 1; o.w = 2; o.extra = 3;
            return o;
        }
        function sumObj(o, n) {
            let s = 0;
            for (let i = 0; i < n; i++) {
                o.x = o.x + 1;
                o.extra = o.extra + 2;
                s = s + o.x + o.y + o.extra + o.bonus;
            }
            return s;
        }
        function sumAndBumpArray(arr) {
            let s = 0;
            for (let i = 0; i < arr.length; i++) {
                arr[i] = arr[i] + 1;
                s = s + arr[i];
            }
            return s;
        }
        function dotFloat64(a, b) {
            let s = 0.0;
            for (let i = 0; i < a.length; i++) {
                a[i] = a[i] * 1.5 + b[i];
                s = s + a[i];
            }
            return s;
        }
        const o1 = makeObj(1, 10);
        const r1 = sumObj(o1, 20);
        const r2 = sumObj(o1, 20);
        // Mutating prototype invalidates ProtoLoad ValidityCell cleanly.
        proto.bonus = 100;
        const r3 = sumObj(o1, 5);
        // Writing RC leaf string into previously Int32 slot deopts cleanly without RC corruption.
        o1.x = "hi";
        const arr = [1, 2, 3, 4, 5, 6, 7, 8];
        const a1 = sumAndBumpArray(arr);
        const a2 = sumAndBumpArray(arr);
        const fa = new Float64Array([1.0, 2.0, 3.0, 4.0]);
        const fb = new Float64Array([0.5, 1.5, 2.5, 3.5]);
        const f1 = dotFloat64(fa, fb);
        const f2 = dotFloat64(fa, fb);
        [r1, r2, r3, o1.x, a1, a2, f1, f2].join("|")
    "#;
    let res = ctx.eval(Source::from_bytes(script)).expect("t2 mem eval");

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 mem eval");
    assert_eq!(res, expected);

    for name in ["sumObj", "sumAndBumpArray", "dotFloat64"] {
        let f = ctx
            .global_object()
            .get(crate::JsString::from(name), ctx)
            .expect("get fn");
        let obj = f.as_object().expect("fn obj");
        let of = obj
            .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
            .expect("ordinary fn");
        let fb = crate::object::cell::cell_function_feedback_cell(obj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let has_opt = fb
            .and_then(crate::vm::feedback::FeedbackVector::optimized_code)
            .is_some();
        if !has_opt {
            let of = obj
                .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
                .expect("ordinary fn");
            let diag = crate::vm::opt::diagnose_code_block(ctx, of.codeblock(), fb);
            panic!("{name} should have live T2 OptCode installed; diag={diag:?}");
        }
        assert!(of.codeblock().register_count > 0);
    }
}

#[test]
fn t2_optimizes_self_recursion_math_intrinsics_this_and_closures() {
    let ctx = &mut t2_eager_context();
    ctx.heap_mut().set_move_all(true);
    ctx.heap_mut().set_verify_on_gc(true);

    let script = r#"
        const GLOBAL_BIAS = 5;
        function fib(n) {
            return n < 2 ? n : fib(n - 1) + fib(n - 2);
        }
        function mathMix(x, a, b) {
            return Math.sqrt(Math.abs(x)) + Math.floor(x * 0.3) + Math.ceil(x * 0.2)
                + Math.imul(a, b) + Math.clz32(a) + GLOBAL_BIAS;
        }
        class Vec2 {
            constructor(x, y) { this.x = x; this.y = y; }
            normSq() { return this.x * this.x + this.y * this.y; }
        }
        function makeScaler(scale) {
            return function scaleVal(v) {
                return v * scale + 1;
            };
        }
        const v = new Vec2(3, 4);
        const scaler = makeScaler(7);
        const f1 = fib(10);
        const f2 = fib(20);
        const m1 = mathMix(-16.0, 12, 34);
        const m2 = mathMix(-25.0, 100, 200);
        const n1 = v.normSq();
        const n2 = v.normSq();
        const s1 = scaler(10);
        const s2 = scaler(20);
        [f1, f2, m1, m2, n1, n2, s1, s2].join("|")
    "#;
    let res = ctx.eval(Source::from_bytes(script)).expect("t2 call eval");

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 call eval");
    assert_eq!(res, expected);

    for name in ["fib", "mathMix"] {
        let f = ctx
            .global_object()
            .get(crate::JsString::from(name), ctx)
            .expect("get fn");
        let obj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(obj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let has_opt = fb
            .and_then(crate::vm::feedback::FeedbackVector::optimized_code)
            .is_some();
        if !has_opt {
            let of = obj
                .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
                .expect("ordinary fn");
            let diag = crate::vm::opt::diagnose_code_block(ctx, of.codeblock(), fb);
            panic!("{name} should have live T2 OptCode installed; diag={diag:?}");
        }
    }
}
