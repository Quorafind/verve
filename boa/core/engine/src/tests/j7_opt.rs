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

#[test]
fn t2_inlines_monomorphic_getters_setters_and_helpers_with_exact_deopt() {
    let script = r#"
        var MASK = 3;
        function Box(v, s) {
            this.v = v;
            this.state = s;
        }
        Box.prototype.get = function () { return this.v; };
        Box.prototype.clearBit = function () { this.state = this.state & MASK; };
        function sq(x) { return x * x; }
        function norm2(a, b) { return sq(a) + sq(b); }
        function runBatch(arr, n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                const o = arr[i & 3];
                acc += o.get() + norm2(i & 7, 3);
                o.clearBit();
            }
            return acc;
        }
        const items = [new Box(1, 7), new Box(2, 6), new Box(3, 5), new Box(4, 15)];
        // Warm up callees and caller in T1/T2.
        const r1 = runBatch(items, 8);
        const r2 = runBatch(items, 500);
        // Trigger monomorphic GuardFunction / GuardShape deopt mid-loop with zero drift.
        const rogue = [
            new Box(10, 7),
            { v: 20, state: 9, get() { return 200; }, clearBit() { this.state = 99; } },
            new Box(30, 5),
            new Box(40, 15),
        ];
        const r3 = runBatch(rogue, 8);
        [r1, r2, r3, items[0].state, items[3].state, rogue[1].state].join("|")
    "#;

    let mut t2 = Context::default();
    t2.jit_options_mut().apply_tier(TierMode::T2Eager);
    let res = t2.eval(Source::from_bytes(script)).expect("t2 inline eval");

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 inline eval");
    assert_eq!(res, expected);

    // Re-run warm pure loop and assert `runBatch` holds live T2 OptCode with inlined calls.
    let mut warm = Context::default();
    warm.jit_options_mut().apply_tier(TierMode::Default);
    let warm_script = r#"
        var MASK = 3;
        function Box(v, s) { this.v = v; this.state = s; }
        Box.prototype.get = function () { return this.v; };
        Box.prototype.clearBit = function () { this.state = this.state & MASK; };
        function sq(x) { return x * x; }
        function norm2(a, b) { return sq(a) + sq(b); }
        function runBatch(arr, n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                const o = arr[i & 3];
                acc += o.get() + norm2(i & 7, 3);
                o.clearBit();
            }
            return acc;
        }
        const items = [new Box(1, 7), new Box(2, 6), new Box(3, 5), new Box(4, 15)];
        let total = 0;
        for (let k = 0; k < 250; k++) total += runBatch(items, 16);
        total
    "#;
    let w_t2 = warm
        .eval(Source::from_bytes(warm_script))
        .expect("warm t2 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut warm);
    let mut warm_t0 = Context::default();
    warm_t0.jit_options_mut().apply_tier(TierMode::T0);
    let w_t0 = warm_t0
        .eval(Source::from_bytes(warm_script))
        .expect("warm t0 eval");
    assert_eq!(w_t2, w_t0);

    let f = warm
        .global_object()
        .get(crate::JsString::from("runBatch"), &mut warm)
        .expect("runBatch");
    let obj = f.as_object().expect("runBatch obj");
    let fb = crate::object::cell::cell_function_feedback_cell(obj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
    let has_opt = fb
        .and_then(crate::vm::feedback::FeedbackVector::optimized_code)
        .is_some();
    if !has_opt {
        let of = obj
            .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
            .expect("ordinary fn");
        let diag = crate::vm::opt::diagnose_code_block(&mut warm, of.codeblock(), fb);
        panic!("runBatch should have live inlined T2 OptCode installed; diag={diag:?}");
    }
}

#[test]
fn t2_deopt_stress_first_and_random_match_t0() {
    let script = r#"
        function add2(a, b) { return a + b; }
        function sumUp(n) {
            let s = 0;
            for (let i = 0; i < n; i++) s += add2(i, 1);
            return s;
        }
        let out = 0;
        for (let k = 0; k < 40; k++) out += sumUp(25);
        out
    "#;
    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 stress eval");

    for stress in [
        crate::vm::DeoptStress::First,
        crate::vm::DeoptStress::Random {
            seed: 42,
            probability: 0.5,
        },
    ] {
        let mut ctx = Context::default();
        ctx.jit_options_mut().apply_tier(TierMode::T2Eager);
        ctx.jit_options_mut().deopt_stress = stress;
        let got = ctx
            .eval(Source::from_bytes(script))
            .expect("t2 stress eval");
        assert_eq!(got, expected, "deopt stress {stress:?} mismatch");
    }
}

#[test]
fn t2_osr_enters_hot_top_level_and_function_loops_with_exact_deopt() {
    let script = r#"
        function singleShotLoop(n, triggerOverflow) {
            const arr = new Float64Array(32);
            for (let k = 0; k < 32; k++) arr[k] = k + 0.5;
            let acc = 0;
            let bump = 1;
            for (let i = 0; i < n; i++) {
                if (triggerOverflow && i === 12000) {
                    acc = 2147483640;
                    bump = 100;
                }
                acc = acc + bump;
                arr[i & 31] = arr[i & 31] + 0.25;
            }
            return acc + arr[0] + arr[31];
        }
        const a = singleShotLoop(20000, false);
        const b = singleShotLoop(20000, true);
        const buf = new Int32Array(16);
        let topSum = 0;
        for (let i = 0; i < 30000; i++) {
            buf[i & 15] = (buf[i & 15] + i) | 0;
            topSum = (topSum + buf[i & 15]) | 0;
        }
        [a, b, topSum].join("|")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 osr eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default osr eval");
    assert_eq!(got_def, expected);

    let pure_script = r#"
        function hotOnce(n) {
            const ta = new Float64Array(16);
            let s = 0.0;
            for (let i = 0; i < n; i++) {
                ta[i & 15] = i * 0.5;
                s += ta[i & 15];
            }
            return s;
        }
        hotOnce(40000)
    "#;
    let r_def = def
        .eval(Source::from_bytes(pure_script))
        .expect("hotOnce default");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    let r_t0 = t0
        .eval(Source::from_bytes(pure_script))
        .expect("hotOnce t0");
    assert_eq!(r_def, r_t0);
    let hf = def
        .global_object()
        .get(crate::JsString::from("hotOnce"), &mut def)
        .expect("hotOnce");
    let hobj = hf.as_object().expect("hotOnce obj");
    let hfb = crate::object::cell::cell_function_feedback_cell(hobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("hotOnce fb");
    assert!(
        crate::vm::feedback::FeedbackVector::osr_code(hfb).is_some(),
        "hotOnce should install live T2 OSR OptCode on a single call (fb flags={:#x})",
        crate::vm::feedback::FeedbackVector::flags(hfb)
    );

    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    let got_gc = gc_ctx
        .eval(Source::from_bytes(script))
        .expect("gc osr eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn t2_direct_callback_accelerates_array_sort_map_filter_reduce_safely() {
    let script = r#"
        function runPipeline(scale) {
            const arr = [];
            for (let i = 0; i < 200; i++) arr.push(((i * 73 + 19) % 200) - 100);
            arr.sort((a, b) => a - b);
            const mapped = arr.map((x) => x * scale + 1);
            const filtered = mapped.filter((x) => (x & 1) === 0);
            const total = filtered.reduce((acc, x) => acc + x, 0);
            // Mutation/hole edge cases mid-iteration must match spec identically.
            const holey = [1, 2, 3, 4, 5, 6];
            const hMap = holey.map((v, idx, a) => {
                if (idx === 1) delete a[3];
                return v * 10;
            });
            let errTag = "none";
            try {
                [3, 1, 2].sort((a, b) => {
                    if (a === 1 || b === 1) throw new Error("boom");
                    return a - b;
                });
            } catch (e) {
                errTag = e.message;
            }
            return [
                arr[0], arr[199], mapped.length, filtered.length, total,
                hMap.length, 3 in hMap, hMap[4], errTag
            ].join("|");
        }
        [runPipeline(3), runPipeline(5)].join("::")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0
        .eval(Source::from_bytes(script))
        .expect("t0 array direct eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default array direct eval");
    assert_eq!(got_def, expected);

    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    let got_gc = gc_ctx
        .eval(Source::from_bytes(script))
        .expect("gc array direct eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn t1_div_mod_and_closure_self_rec_and_holey_array_compile_to_t2() {
    let script = r#"
        function divModLoop(arr, c) {
            const invC = 1.0 / c;
            let acc = 0.0;
            for (let i = 0; i < arr.length; i++) {
                arr[i] = (arr[i] + (i % 7)) * invC;
                acc += arr[i];
            }
            return acc;
        }
        var wrappedFib = (function () {
            function fib(n) {
                return n < 2 ? n : fib(n - 1) + fib(n - 2);
            }
            return fib;
        })();
        const f64 = new Float64Array(64);
        for (let i = 0; i < f64.length; i++) f64[i] = i * 0.5;
        let divSum = 0.0;
        for (let r = 0; r < 40; r++) divSum += divModLoop(f64, 4.0);
        const fibRes = wrappedFib(14);
        const holey = new Array(80);
        for (let i = 0; i < 80; i++) holey[i] = ((i * 37 + 11) % 80) - 40;
        holey.sort((a, b) => a - b);
        const sparseHoley = [3, , 1, undefined, 2, ,];
        sparseHoley.sort((a, b) => a - b);
        const mappedSum = holey
            .map((v) => v * 2 + 1)
            .filter((v) => (v & 3) === 1)
            .reduce((s, v) => s + v, 0);
        [
            Math.round(divSum * 1000),
            fibRes,
            holey[0],
            holey[79],
            sparseHoley.length,
            sparseHoley[0],
            sparseHoley[2],
            3 in sparseHoley,
            4 in sparseHoley,
            mappedSum,
        ].join("|")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("default eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Assert both `divModLoop` (contains `/` and `%`) and `wrappedFib` (closure self-recursion)
    // compiled all the way to live T2 OptCode instead of failing T1 or T2.
    for name in ["divModLoop", "wrappedFib"] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let obj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(obj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must compile to live T2 OptCode (flags={:#x})",
            crate::vm::feedback::FeedbackVector::flags(fb)
        );
    }

    // Verify nested inner 2D grid loop OSR succeeds even when an outer loop calls an uninlined
    // method (`this.setBnd(b, x)`), matching `navierstokes`'s `linSolve` shape.
    let nested_script = r#"
        class Solver {
            constructor(n) { this.n = n; this.row = n + 2; this.iters = 4; }
            setBnd(b, x) {
                const n = this.n, row = this.row;
                for (let i = 1; i <= n; i++) {
                    x[i] = b === 2 ? -x[i + row] : x[i + row];
                    x[i + (n + 1) * row] = b === 2 ? -x[i + n * row] : x[i + n * row];
                }
            }
            linSolve(b, x, x0, a, c) {
                const n = this.n, row = this.row, invC = 1.0 / c, iters = this.iters;
                for (let k = 0; k < iters; k++) {
                    for (let j = 1; j <= n; j++) {
                        let idx = j * row + 1;
                        for (let i = 1; i <= n; i++) {
                            x[idx] = (x0[idx] + a * (x[idx - 1] + x[idx + 1] + x[idx - row] + x[idx + row])) * invC;
                            idx++;
                        }
                    }
                    this.setBnd(b, x);
                }
            }
        }
        const s = new Solver(24);
        const x = new Float64Array(26 * 26), x0 = new Float64Array(26 * 26);
        for (let i = 0; i < x0.length; i++) x0[i] = (i % 13) * 0.1;
        for (let r = 0; r < 6; r++) s.linSolve(r % 3, x, x0, 1.0, 4.0);
        let sum = 0.0;
        for (let i = 0; i < x.length; i++) sum += x[i];
        var linSolveFn = Solver.prototype.linSolve;
        Math.round(sum * 10000)
    "#;
    let mut nt0 = Context::default();
    nt0.jit_options_mut().apply_tier(TierMode::T0);
    let n_expected = nt0
        .eval(Source::from_bytes(nested_script))
        .expect("t0 nested osr");
    let mut ndef = Context::default();
    ndef.jit_options_mut().apply_tier(TierMode::Default);
    let n_got = ndef
        .eval(Source::from_bytes(nested_script))
        .expect("default nested osr");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut ndef);
    assert_eq!(n_got, n_expected);
    let lf = ndef
        .global_object()
        .get(crate::JsString::from("linSolveFn"), &mut ndef)
        .expect("linSolveFn");
    let lobj = lf.as_object().expect("linSolve obj");
    let lfb = crate::object::cell::cell_function_feedback_cell(lobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("linSolve fb");
    assert!(
        crate::vm::feedback::FeedbackVector::osr_code(lfb).is_some(),
        "linSolve inner 2D loop must install live T2 OSR code (flags={:#x})",
        crate::vm::feedback::FeedbackVector::flags(lfb)
    );
}

#[test]
fn o1_holey_shift_regexp_match_template_and_osr_retry_cap() {
    let script = r#"
        // 1. Holey dense array shift with strings, holes, and length decrement.
        const a = new Array(8);
        a[0] = "alpha";
        a[2] = "gamma";
        a[5] = { x: 42 };
        const s0 = a.shift();
        const s1 = a.shift();
        const s2 = a.shift();

        // 2. Custom prototype setter must NOT be bypassed by holey shift.
        const proto = Object.create(Array.prototype);
        let protoReads = 0;
        Object.defineProperty(proto, 0, {
            get() { protoReads++; return "fromProto"; },
            configurable: true,
        });
        const custom = new Array(3);
        Object.setPrototypeOf(custom, proto);
        custom[2] = "tail";
        const sc = custom.shift();

        // 3. RegExp match array template preserves exact properties and descriptors.
        const re = /(foo)(\d+)/;
        const m = re.exec("xxfoo99yy");
        const desc = Object.getOwnPropertyDescriptor(m, "index");
        const keys = Object.keys(m).join(",");

        // 4. Loop calling Array.prototype.push now compiles directly to OSR T2 (since O7),
        //    while an unsupported loop (e.g. `delete`) caps OSR retries and sets `OSR_FAILED`.
        var pushLoop = function () {
            let out = [];
            for (let i = 0; i < 4000; i++) {
                out.push(i);
                if (out.length > 200) out = [];
            }
            return out.length;
        };
        const pLen = pushLoop();
        var osrCapLoop = function () {
            const tmp = { k: 1 };
            let s = 0;
            for (let i = 0; i < 4000; i++) {
                delete tmp.z;
                s += i & 1;
            }
            return s;
        };
        const capSum = osrCapLoop();

        [
            s0, String(s1), s2, a.length, 0 in a, a[2].x,
            sc, protoReads,
            m[0], m[1], m[2], m.index, m.input, String(m.groups),
            desc.writable, desc.enumerable, desc.configurable, keys,
            pLen, capSum,
        ].join("|")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o1 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o1 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    let pf = def
        .global_object()
        .get(crate::JsString::from("pushLoop"), &mut def)
        .expect("pushLoop");
    let pobj = pf.as_object().expect("pushLoop obj");
    let pfb = crate::object::cell::cell_function_feedback_cell(pobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("pushLoop fb");
    let pdiag = crate::object::cell::cell_function_inline_info(pobj.cell_ptr())
        .map(|(cb, _, _)| crate::vm::opt::diagnose_code_block(&mut def, &cb, Some(pfb)));
    let psfi = crate::object::cell::cell_function_inline_info(pobj.cell_ptr())
        .and_then(|(cb, _, _)| cb.sfi.get());
    let (p_deopts, p_attempts) = psfi.map_or((0, 0), |s| {
        let r = crate::vm::sfi::SharedFunctionInfo::from_cell(s);
        (r.deopt_count.get(), r.opt_attempts.get())
    });
    assert!(
        crate::vm::feedback::FeedbackVector::osr_code(pfb).is_some(),
        "pushLoop should compile directly to OSR T2 (ticks={}, flags={:#x}, deopts={p_deopts}, attempts={p_attempts}, diag={pdiag:?})",
        crate::vm::feedback::FeedbackVector::profiler_ticks(pfb),
        crate::vm::feedback::FeedbackVector::flags(pfb),
    );

    let cf = def
        .global_object()
        .get(crate::JsString::from("osrCapLoop"), &mut def)
        .expect("osrCapLoop");
    let cobj = cf.as_object().expect("osrCapLoop obj");
    let cfb = crate::object::cell::cell_function_feedback_cell(cobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("osrCapLoop fb");
    assert_ne!(
        crate::vm::feedback::FeedbackVector::flags(cfb) & boa_jit_abi::feedback_flags::OSR_FAILED,
        0,
        "osrCapLoop must cap OSR retries and set OSR_FAILED instead of spinning"
    );

    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    let got_gc = gc_ctx.eval(Source::from_bytes(script)).expect("gc o1 eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn o2_poly_ic_generic_call_cold_deopt_closure_inline_and_moving_gc() {
    let script = r#"
        (function () {
            // 1. Closure-captured constant + monomorphic small method inlining (CJS wrapper shape).
            const FLAG_HELD = 4;
            const FLAG_SUSP = 2;

            class TaskA {
                constructor(v) { this.x = v; }
                step(n) { this.x = (this.x + n) | 0; return this.x; }
            }
            class TaskB {
                constructor(v) { this.pad = 1; this.x = v; }
                step(n) { this.x = (this.x + n * 2) | 0; return this.x; }
            }
            class TaskC {
                constructor(v) { this.p1 = 1; this.p2 = 2; this.x = v; }
                step(n) { this.x = (this.x + n * 3) | 0; return this.x; }
            }
            class TaskD {
                constructor(v) { this.p1 = 1; this.p2 = 2; this.p3 = 3; this.x = v; }
                step(n) { this.x = (this.x + n * 4) | 0; return this.x; }
            }
            class TaskE {
                constructor(v) { this.p1 = 1; this.p2 = 2; this.p3 = 3; this.p4 = 4; this.x = v; }
                step(n) { this.x = (this.x + n * 5) | 0; return this.x; }
            }

            class Node {
                constructor(state, link, task) {
                    this.state = state;
                    this.link = link;
                    this.task = task;
                }
                isHeldOrSuspended() {
                    return (this.state & FLAG_HELD) !== 0 || this.state === FLAG_SUSP;
                }
                markHeld() {
                    this.state |= FLAG_HELD;
                }
            }

            // 2. Polymorphic 4-shape property load/store + polymorphic method dispatch + null/object compares.
            function runPoly(list, stepVal) {
                let sum = 0;
                let cur = list;
                while (cur !== null) {
                    if (cur && !cur.isHeldOrSuspended()) {
                        const r = cur.task.step(stepVal);
                        cur.task.x = (cur.task.x + 1) | 0;
                        sum = (sum + r + cur.task.x) | 0;
                    }
                    cur = cur.link;
                }
                return sum;
            }

            const n4 = new Node(0, null, new TaskD(4));
            const n3 = new Node(0, n4, new TaskC(3));
            const n2 = new Node(0, n3, new TaskB(2));
            const n1 = new Node(0, n2, new TaskA(1));

            let polyAcc = 0;
            for (let i = 0; i < 60; i++) {
                polyAcc = (polyAcc + runPoly(n1, 1)) | 0;
            }
            // Trigger 5th shape deopt fallback cleanly.
            const n5 = new Node(0, n1, new TaskE(5));
            const polyWith5th = runPoly(n5, 1);

            // 3. Cold branch soft-deopt: warm function compiles to T2 despite unreached cold branch,
            // then executes the cold branch later without losing precision.
            function withColdBranch(obj, cold) {
                if (cold) {
                    return obj.rareField + 100;
                }
                return obj.hotField + 1;
            }
            const oHot = { hotField: 7, rareField: 9 };
            let coldAcc = 0;
            for (let i = 0; i < 50; i++) {
                coldAcc += withColdBranch(oHot, false);
            }
            const coldHit = withColdBranch(oHot, true);

            // 4. Generic CallJs: exception propagation, RC string return, and non-pure mid-call deopt.
            let sideCalls = 0;
            function mutateAndMaybeDeopt(box, x) {
                sideCalls++;
                box.count = (box.count + 1) | 0;
                return (box.count + x) | 0;
            }
            function callerWithSideEffects(box, fn, x) {
                const a = fn(box, x);
                const b = fn(box, x);
                return (a + b) | 0;
            }
            const box = { count: 0 };
            let sideAcc = 0;
            for (let i = 0; i < 40; i++) {
                sideAcc = (sideAcc + callerWithSideEffects(box, mutateAndMaybeDeopt, 2)) | 0;
            }
            // Pass a non-int32 to trigger deopt AFTER `box.count` was already mutated once.
            const afterDeopt = callerWithSideEffects(box, mutateAndMaybeDeopt, 1.5);

            // Exception thrown inside callee propagates through T2 caller cleanly.
            function maybeThrow(flag) {
                if (flag) throw new Error("boom-o2");
                return 11;
            }
            function callMaybeThrow(flag) {
                return maybeThrow(flag) + 1;
            }
            let throwAcc = 0;
            for (let i = 0; i < 40; i++) {
                throwAcc += callMaybeThrow(false);
            }
            let caught = "";
            try {
                callMaybeThrow(true);
            } catch (e) {
                caught = e.message;
            }

            // External RC String return + GC pressure across T2 CallJs safepoint.
            function allocGarbageAndStr(n) {
                const tmp = { a: n, b: [n, n + 1, n + 2] };
                return "s" + tmp.a + "_" + tmp.b[2];
            }
            function keepAliveAcrossCall(holder, n) {
                const s = allocGarbageAndStr(n);
                return holder.tag + ":" + s;
            }
            const holder = { tag: "H" };
            let lastStr = "";
            for (let i = 0; i < 80; i++) {
                lastStr = keepAliveAcrossCall(holder, i);
            }

            // 5. ToBool & strict/abstract equality edge cases (NaN, -0, null, undefined, objects).
            function eqChecks(a, b) {
                const t1 = a ? 1 : 0;
                const t2 = a === null ? 2 : 0;
                const t3 = a == null ? 4 : 0;
                const t4 = a === b ? 8 : 0;
                return t1 | t2 | t3 | t4;
            }
            let eqSum = 0;
            const eqObj = { k: 1 };
            const inputs = [
                [null, null], [null, undefined], [undefined, undefined],
                [0, 0], [-0, 0], [NaN, NaN], [1, 1], [true, true],
                [false, true], [eqObj, eqObj], [eqObj, null],
            ];
            for (let r = 0; r < 10; r++) {
                for (let i = 0; i < inputs.length; i++) {
                    eqSum = (eqSum * 31 + eqChecks(inputs[i][0], inputs[i][1])) | 0;
                }
            }

            // 6. Export `runPoly` & `withColdBranch` so Rust can assert T2 compilation succeeded.
            globalThis.__o2_runPoly = runPoly;
            globalThis.__o2_withColdBranch = withColdBranch;

            return [
                polyAcc, polyWith5th,
                coldAcc, coldHit,
                sideAcc, sideCalls, box.count, afterDeopt,
                throwAcc, caught,
                lastStr,
                eqSum,
            ].join("|");
        })()
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o2 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o2 eval");
    assert_eq!(got_def, expected);

    // Verify `runPoly` (polymorphic 4-shape IC + closure-inlined method + CallJs) compiled to T2.
    for name in ["__o2_runPoly", "__o2_withColdBranch"] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        assert_eq!(
            crate::vm::feedback::FeedbackVector::flags(fb) & boa_jit_abi::feedback_flags::T2_FAILED,
            0,
            "{name} must not fail T2 compilation"
        );
    }

    // T2Eager mode.
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager o2 eval");
    assert_eq!(got_eager, expected);

    // Moving GC + Heap Verify + GC Zeal stress across active T2 safepoints!
    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    gc_ctx.heap_mut().set_zeal(Some(50));
    let got_gc = gc_ctx.eval(Source::from_bytes(script)).expect("gc o2 eval");
    assert_eq!(got_gc, expected);

    // DeoptStress::First mode.
    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o2 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o3_nursery_alloc_sra_ctor_inline_and_deopt_materialization() {
    let script = r#"
        (function () {
            // 1. Class constructor + pure constructor-method inlining + SRA (`raytrace` / `oo` pattern).
            class Vec3 {
                constructor(x, y, z) {
                    this.x = x;
                    this.y = y;
                    this.z = z;
                }
                sub(o) {
                    return new Vec3(this.x - o.x, this.y - o.y, this.z - o.z);
                }
                scale(s) {
                    return new Vec3(this.x * s, this.y * s, this.z * s);
                }
                dot(o) {
                    return this.x * o.x + this.y * o.y + this.z * o.z;
                }
            }
            function sraDot(a, b) {
                const d = a.sub(b);
                const s = d.scale(2.0);
                return s.dot(d);
            }
            const va = new Vec3(3.5, -1.25, 4.0);
            const vb = new Vec3(1.0, 0.75, -2.0);
            let sraSum = 0.0;
            for (let i = 0; i < 1100; i++) {
                sraSum += sraDot(va, vb);
            }

            class A {
                constructor(x) { this.x = x; }
                get() { return this.x; }
                add(o) { return new A(this.x + o.get()); }
            }
            class B extends A {
                get() { return this.x + 1; }
            }
            let curA = new A(0);
            const stepB = new B(1);
            for (let i = 0; i < 500; i++) {
                curA = curA.add(stepB);
            }

            // 2. Escaping nursery bump allocations crossing multiple 32KB Immix blocks + GC.
            class Node {
                constructor(k, next) {
                    this.key = k;
                    this.next = next;
                }
            }
            function buildChain(n) {
                let head = null;
                for (let i = 0; i < n; i++) {
                    head = new Node(i, head);
                }
                let sum = 0;
                let p = head;
                while (p !== null) {
                    sum = (sum + p.key) | 0;
                    p = p.next;
                }
                return sum;
            }
            let chainTotal = 0;
            for (let r = 0; r < 40; r++) {
                chainTotal = (chainTotal + buildChain(150)) | 0;
            }

            // 3. VirtualObject exact deoptimization materialization (shared reference + shape + proto).
            class Pt {
                constructor(x, y) {
                    this.x = x;
                    this.y = y;
                }
            }
            function matOnDeopt(x, y, flag) {
                const p = new Pt(x, y);
                const q = p;
                const s = p.x + p.y;
                if (flag === 1) {
                    // Cold block truncates to Deopt(Unreached) with virtual `p` & `q` live!
                    return [p.x, p.y, p === q, p instanceof Pt, Object.keys(p).join(",")].join(":");
                }
                return s;
            }
            let matWarm = 0;
            for (let i = 0; i < 1100; i++) {
                matWarm += matOnDeopt(i, i + 1, 0);
            }
            const matCold = matOnDeopt(17, 25, 1);

            // 4. Object literal allocation (SRA + escaping + RC string fallback).
            function makeLit(a, b, escapeFlag) {
                const o = { a: a, nested: { v: b } };
                const e = {};
                if (escapeFlag) {
                    return o.a + o.nested.v + Object.keys(e).length;
                }
                return o.a * 3 + o.nested.v;
            }
            let litAcc = 0;
            for (let i = 0; i < 1100; i++) {
                litAcc += makeLit(i, i + 2, false);
            }
            const litEsc = makeLit(10, 5, true);
            const litStr = makeLit("hi", 7, false);

            // 5. Constructor `.prototype` replacement invalidates/deopts inlined ctor.
            function Foo(v) { this.v = v; }
            Foo.prototype.tag = "old";
            function makeFoo(v) { return new Foo(v); }
            let fooSum = 0;
            for (let i = 0; i < 1100; i++) {
                const f = makeFoo(i);
                fooSum += f.v + (f.tag === "old" ? 1 : 0);
            }
            Foo.prototype = { tag: "new" };
            const fooAfter = makeFoo(99);

            // 6. Prototype chain setter added after warmup invalidates/deopts inlined ctor.
            class Bar {
                constructor(x) { this.x = x; }
            }
            function makeBar(x) { return new Bar(x); }
            let barAcc = 0;
            for (let i = 0; i < 1100; i++) {
                barAcc += makeBar(i).x;
            }
            let setterHit = 0;
            Object.defineProperty(Bar.prototype, "x", {
                set(v) { setterHit += v; },
                configurable: true,
            });
            const barAfter = makeBar(42);

            globalThis.__o3_sraDot = sraDot;
            globalThis.__o3_buildChain = buildChain;
            globalThis.__o3_makeLit = makeLit;

            return [
                Math.round(sraSum * 100),
                curA.x,
                chainTotal,
                matWarm,
                matCold,
                litAcc,
                litEsc,
                litStr,
                fooSum,
                fooAfter.v,
                fooAfter.tag,
                barAcc,
                setterHit,
                Object.prototype.hasOwnProperty.call(barAfter, "x"),
            ].join("|");
        })()
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o3 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o3 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Verify `sraDot`, `buildChain`, and `makeLit` compiled to T2 without bailing out.
    for name in ["__o3_sraDot", "__o3_buildChain"] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let diag = crate::object::cell::cell_function_inline_info(fobj.cell_ptr())
            .map(|(cb, _, _)| crate::vm::opt::diagnose_code_block(&mut def, &cb, Some(fb)));
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} should have live T2 OptCode (inv={}, flags={:#x}, diag={diag:?})",
            crate::vm::feedback::FeedbackVector::invocation_count(fb),
            crate::vm::feedback::FeedbackVector::flags(fb)
        );
    }

    // Verify SRA truly eliminates heap allocation in a pure temporary Vec3 loop!
    let sra_bench_script = r#"
        (function () {
            class V3 {
                constructor(x, y, z) { this.x = x; this.y = y; this.z = z; }
                sub(o) { return new V3(this.x - o.x, this.y - o.y, this.z - o.z); }
                dot(o) { return this.x * o.x + this.y * o.y + this.z * o.z; }
            }
            const a = new V3(3.0, 4.0, 5.0);
            const b = new V3(1.0, 2.0, 3.0);
            function hotSra(n) {
                let s = 0.0;
                for (let i = 0; i < n; i++) {
                    const d = a.sub(b);
                    s += d.dot(d);
                }
                return s;
            }
            for (let i = 0; i < 1100; i++) hotSra(20);
            globalThis.__o3_hotSra = hotSra;
            return hotSra(10);
        })()
    "#;
    drop(
        def.eval(Source::from_bytes(sra_bench_script))
            .expect("sra warmup"),
    );
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    let hf = def
        .global_object()
        .get(crate::JsString::from("__o3_hotSra"), &mut def)
        .expect("hotSra");
    let hobj = hf.as_object().expect("hotSra obj");
    let hfb = crate::object::cell::cell_function_feedback_cell(hobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("hotSra fb");
    assert!(
        crate::vm::feedback::FeedbackVector::optimized_code(hfb).is_some(),
        "__o3_hotSra must have live T2 OptCode (inv={}, flags={:#x})",
        crate::vm::feedback::FeedbackVector::invocation_count(hfb),
        crate::vm::feedback::FeedbackVector::flags(hfb)
    );
    let alloc_before = def.heap().stats().allocated_bytes;
    let sra_res = def
        .eval(Source::from_bytes("__o3_hotSra(10000)"))
        .expect("sra run");
    let alloc_after = def.heap().stats().allocated_bytes;
    assert_eq!(sra_res.as_number(), Some(120_000.0));
    // 10,000 iterations of `new V3` would allocate 560,000 bytes without SRA; allow tiny eval overhead only.
    assert!(
        alloc_after - alloc_before < 4_096,
        "expected SRA zero-alloc in hotSra(10000), allocated {} bytes",
        alloc_after - alloc_before
    );

    // T2Eager mode.
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager o3 eval");
    assert_eq!(got_eager, expected);

    // Moving GC + Heap Verify + GC Zeal stress across inline nursery allocations & safepoints!
    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    gc_ctx.heap_mut().set_zeal(Some(40));
    let got_gc = gc_ctx.eval(Source::from_bytes(script)).expect("gc o3 eval");
    assert_eq!(got_gc, expected);

    // DeoptStress::First mode.
    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o3 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o4_typed_loop_hoisting_string_len_and_regexp_exec_fast_path() {
    let script = r#"
        (function () {
            // 1. Nested Float64Array loop (LICM preheader FS synthesis + LoadTypedLength + forwarding).
            function typedLoop(f) {
                let s = 0.0;
                for (let r = 0; r < 4; r++) {
                    for (let i = 0; i < f.length; i++) {
                        f[i] = f[i] * 1.0001 + 1.0;
                        s += f[i];
                    }
                }
                return s;
            }
            const f = new Float64Array(64);
            for (let i = 0; i < f.length; i++) f[i] = i * 0.5;
            let typedSum = 0.0;
            for (let k = 0; k < 1100; k++) {
                f[0] = k * 0.25;
                typedSum = typedLoop(f);
            }

            // 2. Narrow Uint8Array truncation must NOT be mis-forwarded.
            function uint8Roundtrip(u, x) {
                let acc = 0;
                for (let i = 0; i < u.length; i++) {
                    u[i] = x + i;
                    acc += u[i];
                }
                return acc;
            }
            const u = new Uint8Array(16);
            let u8Sum = 0;
            for (let k = 0; k < 1100; k++) u8Sum = uint8Roundtrip(u, 250);

            // 3. String.length + RegExp.prototype.exec sticky tokenizer (OSR + T2 direct exec).
            const RE = /\/\/[^\n]*|\s+|[A-Za-z_$][\w$]*|\d+|'(?:[^'\\]|\\.)*'|[+\-*/=();,{}]/y;
            function tokenizeLoop(text) {
                let count = 0;
                let pos = 0;
                let singleCharHits = 0;
                while (pos < text.length) {
                    RE.lastIndex = pos;
                    const m = RE.exec(text);
                    if (m === null) {
                        pos++;
                        continue;
                    }
                    if (m[0].length === 1) singleCharHits++;
                    pos = RE.lastIndex;
                    count++;
                }
                return count * 10000 + singleCharHits;
            }
            let src = "";
            for (let i = 0; i < 60; i++) {
                src += "function f" + i + "(a, b) { return a + b + " + i + "; } // c" + i + "\n";
            }
            let tokRes = 0;
            for (let r = 0; r < 15; r++) tokRes = tokenizeLoop(src);

            // 4. Side-effectful ToLength(lastIndex) edge case on RegExp.exec.
            const weird = /ab/g;
            let gets = 0;
            weird.lastIndex = { valueOf() { gets++; return 1; } };
            const weirdHit = weird.exec("zabz");

            // 5. Sequential multi-loop OSR across repeated calls (like bench.js `typed`):
            // both the init loop and the nested compute loop must stay resident in the OSR chain.
            function seqOsrTyped() {
                const a = new Float64Array(2000);
                for (let i = 0; i < a.length; i++) a[i] = i * 0.5;
                let acc = 0;
                for (let r = 0; r < 3; r++) {
                    for (let i = 0; i < a.length; i++) {
                        a[i] = a[i] * 1.0001 + 1;
                        acc += a[i];
                    }
                }
                return Math.round(acc);
            }
            const seqRes1 = seqOsrTyped();
            const seqRes2 = seqOsrTyped();

            globalThis.__o4_typedLoop = typedLoop;
            globalThis.__o4_tokenizeLoop = tokenizeLoop;
            globalThis.__o4_seqOsrTyped = seqOsrTyped;

            return [
                Math.round(typedSum * 100),
                u8Sum,
                tokRes,
                weirdHit ? weirdHit[0] + "@" + weirdHit.index : "null",
                gets,
                seqRes1,
                seqRes2,
            ].join("|");
        })()
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o4 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o4 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Verify `typedLoop`, `tokenizeLoop`, and sequential-loop `seqOsrTyped` compiled to T2/OSR.
    for name in ["__o4_typedLoop", "__o4_tokenizeLoop", "__o4_seqOsrTyped"] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let has_t2 = crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some()
            || crate::vm::feedback::FeedbackVector::osr_code(fb).is_some();
        let diag = crate::object::cell::cell_function_inline_info(fobj.cell_ptr())
            .map(|(cb, _, _)| crate::vm::opt::diagnose_code_block(&mut def, &cb, Some(fb)));
        assert!(
            has_t2,
            "{name} must compile to T2/OSR (inv={}, ticks={}, flags={:#x}, diag={diag:?})",
            crate::vm::feedback::FeedbackVector::invocation_count(fb),
            crate::vm::feedback::FeedbackVector::profiler_ticks(fb),
            crate::vm::feedback::FeedbackVector::flags(fb),
        );
    }

    // T2Eager mode.
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager o4 eval");
    assert_eq!(got_eager, expected);

    // Moving GC + Heap Verify + GC Zeal stress.
    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    gc_ctx.heap_mut().set_verify_on_gc(true);
    gc_ctx.heap_mut().set_move_all(true);
    gc_ctx.heap_mut().set_zeal(Some(50));
    let got_gc = gc_ctx.eval(Source::from_bytes(script)).expect("gc o4 eval");
    assert_eq!(got_gc, expected);

    // DeoptStress::First mode.
    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o4 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o4_navierstokes_multi_loop_osr_and_float_bitop_t2() {
    let script = r#"
        (function () {
            class FluidSolver {
                constructor(n) {
                    this.n = n; this.row = n + 2; const size = this.row * this.row;
                    this.size = size; this.dt = 0.1; this.iterations = 4;
                    this.u = new Float64Array(size); this.v = new Float64Array(size);
                    this.uPrev = new Float64Array(size); this.vPrev = new Float64Array(size);
                    this.dens = new Float64Array(size); this.densPrev = new Float64Array(size);
                    for (let i = 0; i < size; i++) {
                        this.u[i] = (i % 7) * 0.1;
                        this.v[i] = (i % 5) * 0.1;
                        this.densPrev[i] = (i % 11) * 0.05;
                    }
                }
                setBnd(b, x) {
                    const n = this.n, row = this.row;
                    for (let i = 1; i <= n; i++) {
                        x[i] = b === 2 ? -x[i + row] : x[i + row];
                        x[i + (n + 1) * row] = b === 2 ? -x[i + n * row] : x[i + n * row];
                        x[i * row] = b === 1 ? -x[1 + i * row] : x[1 + i * row];
                        x[n + 1 + i * row] = b === 1 ? -x[n + i * row] : x[n + i * row];
                    }
                    x[0] = 0.5 * (x[1] + x[row]);
                    x[(n + 1) * row] = 0.5 * (x[1 + (n + 1) * row] + x[n * row]);
                    x[n + 1] = 0.5 * (x[n] + x[n + 1 + row]);
                    x[n + 1 + (n + 1) * row] = 0.5 * (x[n + (n + 1) * row] + x[n + 1 + n * row]);
                }
                linSolve(b, x, x0, a, c) {
                    const n = this.n, row = this.row, invC = 1.0 / c, iters = this.iterations;
                    for (let k = 0; k < iters; k++) {
                        for (let j = 1; j <= n; j++) {
                            let idx = j * row + 1;
                            for (let i = 1; i <= n; i++) {
                                x[idx] = (x0[idx] + a * (x[idx - 1] + x[idx + 1] + x[idx - row] + x[idx + row])) * invC;
                                idx++;
                            }
                        }
                        this.setBnd(b, x);
                    }
                }
                advect(b, d, d0, u, v, dt) {
                    const n = this.n, row = this.row, dt0 = dt * n, limit = n + 0.5;
                    for (let j = 1; j <= n; j++) {
                        let idx = j * row + 1;
                        for (let i = 1; i <= n; i++) {
                            let x = i - dt0 * u[idx], y = j - dt0 * v[idx];
                            if (x < 0.5) x = 0.5; else if (x > limit) x = limit;
                            if (y < 0.5) y = 0.5; else if (y > limit) y = limit;
                            const i0 = x | 0, i1 = i0 + 1, j0 = y | 0, j1 = j0 + 1;
                            const s1 = x - i0, s0 = 1.0 - s1, t1 = y - j0, t0 = 1.0 - t1;
                            const base0 = j0 * row, base1 = j1 * row;
                            d[idx] = s0 * (t0 * d0[base0 + i0] + t1 * d0[base1 + i0]) + s1 * (t0 * d0[base0 + i1] + t1 * d0[base1 + i1]);
                            idx++;
                        }
                    }
                    this.setBnd(b, d);
                }
                project(u, v, p, div) {
                    const n = this.n, row = this.row, h = -0.5 / n;
                    for (let j = 1; j <= n; j++) {
                        let idx = j * row + 1;
                        for (let i = 1; i <= n; i++) {
                            div[idx] = h * (u[idx + 1] - u[idx - 1] + v[idx + row] - v[idx - row]);
                            p[idx] = 0.0;
                            idx++;
                        }
                    }
                    this.setBnd(0, div); this.setBnd(0, p);
                    this.linSolve(0, p, div, 1.0, 4.0);
                    const halfN = 0.5 * n;
                    for (let j = 1; j <= n; j++) {
                        let idx = j * row + 1;
                        for (let i = 1; i <= n; i++) {
                            u[idx] -= halfN * (p[idx + 1] - p[idx - 1]);
                            v[idx] -= halfN * (p[idx + row] - p[idx - row]);
                            idx++;
                        }
                    }
                    this.setBnd(1, u); this.setBnd(2, v);
                }
            }
            const s = new FluidSolver(12);
            for (let k = 0; k < 25; k++) {
                s.linSolve(1, s.u, s.uPrev, 0.02, 1.08);
                s.project(s.u, s.v, s.uPrev, s.vPrev);
                s.advect(0, s.dens, s.densPrev, s.u, s.v, 0.1);
            }
            // Edge cases for float bitwise ToInt32: huge float, NaN, negative fractional.
            function floatOrZero(v) { return v | 0; }
            let edgeAcc = 0;
            for (let i = 0; i < 60; i++) edgeAcc += floatOrZero(i * 1.75 - 10.25);
            const hugeBit = floatOrZero(1e20) + floatOrZero(NaN) + floatOrZero(3e9);

            globalThis.__ns_linSolve = FluidSolver.prototype.linSolve;
            globalThis.__ns_project = FluidSolver.prototype.project;
            globalThis.__ns_advect = FluidSolver.prototype.advect;
            globalThis.__ns_setBnd = FluidSolver.prototype.setBnd;

            let sum = 0;
            for (let i = 0; i < s.size; i++) sum += s.u[i] + s.v[i] + s.dens[i];
            return Math.round(sum * 1e6) + "|" + edgeAcc + "|" + hugeBit;
        })()
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 ns eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def ns eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    for name in [
        "__ns_linSolve",
        "__ns_project",
        "__ns_advect",
        "__ns_setBnd",
    ] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must have live T2 OptCode (inv={}, ticks={}, flags={:#x})",
            crate::vm::feedback::FeedbackVector::invocation_count(fb),
            crate::vm::feedback::FeedbackVector::profiler_ticks(fb),
            crate::vm::feedback::FeedbackVector::flags(fb),
        );
    }

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager ns eval");
    assert_eq!(got_eager, expected);
}

#[test]
fn o5_global_decl_const_folding_invalidation_and_reduce_overflow_recovery() {
    let script = r#"
        const C_ADD = 7;
        let gMutable = 10;
        class Boxed {
            constructor(v) { this.v = v; }
            get() { return this.v; }
        }
        function bumpGlobal() { gMutable = 100; }
        function compute(n, trigger) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                acc += C_ADD + gMutable;
                if (trigger && i === 5) bumpGlobal();
            }
            const b = new Boxed(acc);
            return b.get();
        }
        let warm = 0;
        for (let k = 0; k < 40; k++) warm += compute(8, false);
        const midDeopt = compute(10, true);
        const afterDeopt = compute(4, false);

        // Closure-style map/filter/reduce crossing i32::MAX overflow in reduce.
        const values = new Array(80000);
        for (let i = 0; i < values.length; i++) values[i] = i;
        const scale = 3;
        const reduced = values
            .map((v) => v * scale + 1)
            .filter((v) => (v & 3) === 0)
            .reduce((sum, v) => sum + v, 0);

        // Sort numeric array crossing warmup into direct raw T2 batch.
        const arr = new Array(200);
        let x = 12345;
        for (let i = 0; i < arr.length; i++) {
            x = (x * 1103515245 + 12345) & 0x7fffffff;
            arr[i] = x;
        }
        arr.sort((p, q) => p - q);

        // Lazy finalizer stress: mix scalar-only objects and string-bearing objects/arrays.
        const mix = [];
        for (let i = 0; i < 400; i++) {
            const o = { a: i, b: i * 2 };
            if ((i & 3) === 0) o.a = 'str_' + i;
            mix.push(o);
        }

        warm + "|" + midDeopt + "|" + afterDeopt + "|" + reduced + "|" + arr[0] + "|" + arr[199] + "|" + mix[100].a;
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o5 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o5 eval");
    assert_eq!(got_def, expected);

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o5 eval");
    assert_eq!(got_eager, expected);
}

#[test]
fn o6_multiframe_inline_deopt_poly_devirt_branching_ctor_and_construct_generic() {
    let script = r#"
        // 1. Multi-frame inlining with mid-callee heap writes, VirtualObject, and exact mid-call deopt.
        class Vec2 {
            constructor(x, y, flag) {
                this.x = x;
                this.y = y;
                this.tag = flag ? 1 : 2;
            }
        }
        class Counter {
            constructor() {
                this.a = 0;
                this.b = 0;
                this.c = 0;
            }
            leaf(v, bonus, triggerThrow) {
                this.b = (this.b + 1) | 0;
                if (triggerThrow) {
                    throw new Error("o6-boom");
                }
                // Deopts on Int32 overflow / Float64 bonus AFTER `this.a` and `this.b` were mutated!
                const r = v.x + v.y + v.tag + bonus;
                this.c = (this.c + 1) | 0;
                return r;
            }
            mid(v, bonus, triggerThrow) {
                this.a = (this.a + 1) | 0;
                const inner = this.leaf(v, bonus, triggerThrow);
                return inner + this.b;
            }
        }
        function driveNested(ctr, x, y, bonus, triggerThrow) {
            const p = new Vec2(x, y, (x & 1) === 0);
            const r = ctr.mid(p, bonus, triggerThrow);
            return r + p.x + p.tag;
        }
        // Wrapper forcing `driveNested` to also be called via T2-to-T2 `try_direct_t2_call`
        // so `resume_deopted_direct_t2` multi-frame materialization is exercised too.
        function directCaller(fn, ctr, x, y, bonus) {
            return fn(ctr, x, y, bonus, false);
        }

        const ctr = new Counter();
        let warmSum = 0;
        for (let i = 0; i < 60; i++) {
            warmSum += driveNested(ctr, i, i + 1, 3, false);
        }
        // Trigger mid-leaf deopt (Float64 bonus) inside top-level T2 frame.
        const deoptTop = driveNested(ctr, 10, 20, 1.5, false);
        const snap1 = ctr.a + "," + ctr.b + "," + ctr.c;

        // Re-warm and trigger mid-leaf deopt inside direct T2-to-T2 call.
        for (let i = 0; i < 60; i++) {
            warmSum += directCaller(driveNested, ctr, i, 2, 1);
        }
        const deoptDirect = directCaller(driveNested, ctr, 7, 8, 2.25);
        const snap2 = ctr.a + "," + ctr.b + "," + ctr.c;

        // Exception thrown inside deeply inlined cold block must unwind cleanly.
        let caughtMsg = "";
        try {
            driveNested(ctr, 1, 2, 3, true);
        } catch (e) {
            caughtMsg = e.message;
        }
        const snap3 = ctr.a + "," + ctr.b + "," + ctr.c;

        // 2. 4-shape polymorphic devirtualization + shared base method + 5th shape fallback + Math.trunc.
        class BaseOp {
            constructor(v) { this.v = v; }
            scale() { return Math.trunc(this.v / 2); }
        }
        class OpA extends BaseOp {
            constructor(v) { super(v); this.k = 1; }
            apply(x) { this.v = (this.v + x + this.k) | 0; return this.v; }
        }
        class OpB extends BaseOp {
            constructor(v) { super(v); this.p1 = 0; this.k = 2; }
            apply(x) { this.v = (this.v + x * 2 + this.k) | 0; return this.v; }
        }
        class OpC extends BaseOp {
            constructor(v) { super(v); this.p1 = 0; this.p2 = 0; this.k = 3; }
            apply(x) { this.v = (this.v + x * 3 + this.k) | 0; return this.v; }
        }
        class OpD extends BaseOp {
            constructor(v) { super(v); this.p1 = 0; this.p2 = 0; this.p3 = 0; this.k = 4; }
            apply(x) { this.v = (this.v + x * 4 + this.k) | 0; return this.v; }
        }
        class OpE extends BaseOp {
            constructor(v) { super(v); this.p1 = 0; this.p2 = 0; this.p3 = 0; this.p4 = 0; this.k = 5; }
            apply(x) { this.v = (this.v + x * 5 + this.k) | 0; return this.v; }
        }

        // Non-inlineable derived constructor (`new OpA(v)`) falls back via `ConstructGeneric`
        // without blocking T2 compilation of `makeAndRun`.
        function runPolyOps(arr, step) {
            let acc = 0;
            for (let i = 0; i < arr.length; i++) {
                const o = arr[i];
                acc = (acc + o.apply(step) + o.scale()) | 0;
            }
            return acc;
        }
        function makeDerivedAndScale(n) {
            let s = 0;
            for (let i = 0; i < n; i++) {
                const o = new OpA(i * 3 - 5);
                s += o.scale();
            }
            return s;
        }

        const poly4 = [new OpA(1), new OpB(2), new OpC(3), new OpD(4)];
        let polySum = 0;
        for (let r = 0; r < 60; r++) {
            polySum = (polySum + runPolyOps(poly4, 1)) | 0;
        }
        // Trigger 5th unseen shape on the devirtualized call site (zero-deopt fallback).
        const poly5Sum = runPolyOps([new OpA(1), new OpE(9), new OpC(2)], 2);
        let derivedSum = 0;
        for (let r = 0; r < 40; r++) {
            derivedSum += makeDerivedAndScale(6);
        }

        warmSum + "|" + deoptTop + "|" + snap1 + "|" + deoptDirect + "|" + snap2 + "|" + caughtMsg + "|" + snap3 + "|" + polySum + "|" + poly5Sum + "|" + derivedSum;
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o6 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o6 eval");
    assert_eq!(got_def, expected);

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o6 eval");
    assert_eq!(got_eager, expected);
}

#[test]
fn o7_arrays_strings_rc_stores_push_pop_for_of_and_regex_bool_t2() {
    let script = r#"
        'use strict';

        // 1. StoreNewArray, StoreArrayLiteral, PushValueToArray, Array.prototype.{push,pop},
        //    StoreLiteral, String+Int32 Add, and RC object literal / fixed slot stores in T2.
        function buildAndDrain(n) {
            const stack = [];
            const cow = [1, 2, 3, 4];
            cow[0] = n;
            const dyn = [n, n + 1, "lit_" + n];
            let total = cow[0] + cow[3] + dyn.length;
            for (let i = 0; i < n; i++) {
                const item = { id: i, tag: "k" + i, rev: i + "_v", extra: "x" + "y" };
                item.tag = "m" + i;
                stack.push(item);
            }
            while (stack.length > 0) {
                const popped = stack.pop();
                total += popped.id + popped.tag.length + popped.rev.length + popped.extra.length;
            }
            const emptyPop = stack.pop();
            return total + (emptyPop === undefined ? 1 : 0);
        }

        // 2. Holey `new Array(N)` write + growth + COW + widening + out-of-bounds + custom proto setter.
        function fillHoley(n) {
            const a = new Array(n);
            for (let i = 0; i < n; i++) {
                a[i] = i * 2 + 1;
            }
            let sum = 0;
            for (let i = 0; i < a.length; i++) sum += a[i];
            a[n] = "tail";
            return sum + a.length + a[n].length;
        }
        function testCustomProtoSetter() {
            let hits = 0;
            const proto = { set 0(v) { hits += v; } };
            const a = new Array(3);
            Object.setPrototypeOf(a, proto);
            function setAt0(arr, v) { arr[0] = v; }
            const warm = [1, 2, 3];
            for (let i = 0; i < 40; i++) setAt0(warm, i);
            setAt0(a, 7);
            return hits + ":" + warm[0];
        }
        function testReadonlyLengthPushPop() {
            function doPush(a, v) { return a.push(v); }
            function doPop(a) { return a.pop(); }
            const w = [1, 2];
            for (let i = 0; i < 40; i++) {
                doPush(w, i);
                doPop(w);
            }
            const ro = [10, 20];
            Object.defineProperty(ro, "length", { writable: false });
            let errPush = 0, errPop = 0;
            try { doPush(ro, 30); } catch (e) { errPush = 1; }
            try { doPop(ro); } catch (e) { errPop = 1; }
            return errPush + ":" + errPop + ":" + ro.length;
        }

        // 3. Dead match-array elimination for `RegExp.prototype.exec` (`tokenize` pattern) vs live match.
        const TOK_RE = /[A-Za-z]+|\d+|\s+|[^\w\s]/y;
        function countTokens(text) {
            let count = 0;
            let pos = 0;
            while (pos < text.length) {
                TOK_RE.lastIndex = pos;
                const m = TOK_RE.exec(text);
                if (m === null) {
                    pos++;
                    continue;
                }
                pos = TOK_RE.lastIndex;
                count++;
            }
            return count;
        }
        function firstToken(text) {
            TOK_RE.lastIndex = 0;
            const m = TOK_RE.exec(text);
            return m === null ? "" : m[0];
        }

        // 4. OrderedMap / OrderedSet fast hasher + lazy lock + single-probe remove + iteration.
        function exerciseMapSet() {
            const m = new Map();
            const s = new Set();
            for (let i = 0; i < 120; i++) {
                m.set("k" + i, i * 3);
                s.add("k" + i);
            }
            for (let i = 0; i < 120; i += 2) {
                m.delete("k" + i);
                s.delete("k" + i);
            }
            let sum = 0;
            let seen = 0;
            for (const [k, v] of m) {
                if (seen === 5) m.delete("k13");
                if (s.has(k)) sum += v;
                seen++;
            }
            const emptyMap = new Map();
            emptyMap.set("a", 1);
            emptyMap.clear();
            return sum + ":" + m.size + ":" + s.size + ":" + emptyMap.size;
        }

        // 5. Allocation-free `for..of` on plain arrays (empty, dense, sparse, shrink, spread, custom return).
        function exerciseForOf() {
            let acc = 0;
            const empty = [];
            for (let r = 0; r < 50; r++) {
                for (const x of empty) acc += x;
            }
            const dense = [10, 20, 30, 40];
            for (const x of dense) acc += x;
            const sparse = new Array(3);
            sparse[1] = 5;
            for (const x of sparse) acc += (x === undefined ? 1 : x);
            const shrink = [1, 2, 3, 4];
            for (const x of shrink) {
                acc += x;
                if (x === 2) shrink.length = 2;
            }
            const spread = [...dense];
            acc += spread.length;
            let retCalled = 0;
            const proto = Object.getPrototypeOf([][Symbol.iterator]());
            for (const x of [1, 2, 3]) {
                if (x === 1) {
                    proto.return = function() { retCalled++; return { done: true }; };
                    break;
                }
            }
            delete proto.return;
            return acc + ":" + retCalled;
        }

        let r1 = 0;
        for (let r = 0; r < 40; r++) r1 += buildAndDrain(45);
        let r2 = 0;
        for (let r = 0; r < 40; r++) r2 += fillHoley(80);
        const r3 = testCustomProtoSetter();
        const r4 = testReadonlyLengthPushPop();
        const sample = "let x = 123 + foo(bar, 456); ".repeat(40);
        let r5 = 0;
        for (let r = 0; r < 40; r++) r5 += countTokens(sample);
        const r5Live = firstToken("hello world");
        const r6 = exerciseMapSet();
        const r7 = exerciseForOf();

        globalThis.__o7_buildAndDrain = buildAndDrain;
        globalThis.__o7_fillHoley = fillHoley;
        globalThis.__o7_countTokens = countTokens;

        r1 + "|" + r2 + "|" + r3 + "|" + r4 + "|" + r5 + "|" + r5Live + "|" + r6 + "|" + r7;
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o7 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o7 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    for name in ["__o7_buildAndDrain", "__o7_fillHoley", "__o7_countTokens"] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let has_t2 = crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some()
            || crate::vm::feedback::FeedbackVector::osr_code(fb).is_some();
        let diag = crate::object::cell::cell_function_inline_info(fobj.cell_ptr())
            .map(|(cb, _, _)| crate::vm::opt::diagnose_code_block(&mut def, &cb, Some(fb)));
        assert!(
            has_t2,
            "{name} must compile to T2 (inv={}, ticks={}, flags={:#x}, diag={diag:?})",
            crate::vm::feedback::FeedbackVector::invocation_count(fb),
            crate::vm::feedback::FeedbackVector::profiler_ticks(fb),
            crate::vm::feedback::FeedbackVector::flags(fb),
        );
    }

    // T2Eager + Moving-GC strict verification.
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o7 eval");
    assert_eq!(got_eager, expected);

    // DeoptStress::First mode.
    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o7 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o8_loop_sra_nested_sra_identity_deopt_and_moving_gc() {
    let script = r#"
        class Box {
            constructor(x) {
                this.x = x;
            }
            get() {
                return this.x;
            }
            add(other) {
                return new Box(this.x + other.get());
            }
        }
        class Bump extends Box {
            get() {
                return this.x + 1;
            }
        }
        function __o8_ooLoop(a, b, n) {
            for (let i = 0; i < n; i++) {
                a = a.add(b);
            }
            return a;
        }
        const bump = new Bump(1);
        let sumLoop = 0;
        for (let r = 0; r < 30; r++) {
            const start = new Box(r);
            const end = __o8_ooLoop(start, bump, 200);
            sumLoop += end.x;
        }
        const orig0 = new Box(77);
        const res0 = __o8_ooLoop(orig0, bump, 0);
        const idZeroOk = res0 === orig0 && res0.x === 77;
        const origOvf = new Box(2147483640);
        const resOvf = __o8_ooLoop(origOvf, bump, 10);
        const ovfOk =
            resOvf !== origOvf
            && origOvf.x === 2147483640
            && resOvf instanceof Box
            && resOvf.x === 2147483660;
        // Re-warm after overflow deopt so live T2 code is installed.
        for (let r = 0; r < 60; r++) {
            const start = new Box(r);
            sumLoop += __o8_ooLoop(start, bump, 10).x;
        }

        class Vec3 {
            constructor(x, y, z) {
                this.x = x;
                this.y = y;
                this.z = z;
            }
        }
        class Hit {
            constructor(p, n, d) {
                this.p = p;
                this.n = n;
                this.d = d;
            }
        }
        function checkHitIdentity(h, p) {
            return (h.p === p ? 1000 : -999)
                + (h instanceof Hit ? 10 : 0)
                + (p instanceof Vec3 ? 5 : 0);
        }
        function __o8_nestedTrace(k, triggerDeopt) {
            const p = new Vec3(k, k + 1, k + 2);
            const n = new Vec3(1, 0, -1);
            const h = new Hit(p, n, k * 2);
            let extra = 0;
            if (triggerDeopt) {
                extra = checkHitIdentity(h, p);
            }
            return h.p.x + h.p.y + h.p.z + h.n.x + h.n.z + h.d + extra;
        }
        let nestedSum = 0;
        for (let i = 0; i < 40; i++) {
            nestedSum += __o8_nestedTrace(i, false);
        }
        const nestedDeopt = __o8_nestedTrace(12, true);
        for (let i = 0; i < 60; i++) {
            nestedSum += __o8_nestedTrace(i, false);
        }

        let __o8_sink = 0;
        function __o8_ooSink() {
            let a = new Box(0);
            const b = new Bump(1);
            for (let i = 0; i < 10000; i++) {
                a = a.add(b);
            }
            __o8_sink = a.x;
        }
        __o8_ooSink();
        __o8_ooSink();

        function __o8_ooBench(b, n) {
            let a = new Box(0);
            for (let i = 0; i < n; i++) {
                a = a.add(b);
            }
            return a.x;
        }
        let benchSum = 0;
        for (let r = 0; r < 30; r++) {
            benchSum += __o8_ooBench(bump, 200);
        }

        function __o8_nestedPure(k) {
            const p = new Vec3(k, k + 1, k + 2);
            const n = new Vec3(1, 0, -1);
            const h = new Hit(p, n, k * 2);
            return h.p.x + h.p.y + h.p.z + h.n.x + h.n.z + h.d;
        }
        let pureSum = 0;
        for (let i = 0; i < 40; i++) {
            pureSum += __o8_nestedPure(i);
        }

        function __o8_stencilDesc(arr) {
            let acc = 0.0;
            for (let i = arr.length - 2; i >= 1; i--) {
                acc += arr[i - 1] * 0.25 + arr[i] * 0.5 + arr[i + 1] * 0.25;
            }
            return Math.round(acc * 100);
        }
        const fa = new Float64Array(64);
        for (let i = 0; i < fa.length; i++) fa[i] = i * 1.5;
        let stencilSum = 0;
        for (let r = 0; r < 30; r++) {
            stencilSum += __o8_stencilDesc(fa);
        }
        [sumLoop, idZeroOk, ovfOk, nestedSum, nestedDeopt, stencilSum].join(',');
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o8 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o8 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    for name in [
        "__o8_ooLoop",
        "__o8_ooBench",
        "__o8_ooSink",
        "__o8_nestedTrace",
        "__o8_stencilDesc",
    ] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let opt_cell = crate::vm::feedback::FeedbackVector::optimized_code(fb);
        let osr_cell = crate::vm::feedback::FeedbackVector::osr_code(fb);
        let has_t2 = opt_cell.is_some() || osr_cell.is_some();
        assert!(has_t2, "{name} must compile to T2");
        if name == "__o8_ooBench" {
            let opt = opt_cell.expect("__o8_ooBench must install whole-function T2");
            assert!(
                !unsafe { crate::vm::opt::code::OptCode::from_cell(opt).has_alloc },
                "__o8_ooBench must eliminate loop allocations via Loop Phi SRA"
            );
        }
        if name == "__o8_ooSink" {
            let osr = osr_cell.expect("__o8_ooSink must install OSR T2");
            assert!(
                !unsafe { crate::vm::opt::code::OptCode::from_cell(osr).has_alloc },
                "__o8_ooSink OSR must eliminate loop allocations via Loop Phi SRA + SetName liveness"
            );
        }
    }

    // T2Eager + Moving-GC strict verification.
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o8 eval");
    assert_eq!(got_eager, expected);

    // DeoptStress::First mode (exercises VirtualObject::existing & nested Materialize under forced deopts).
    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o8 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o9_deopt_contagion_ushr_array_length_osr_wb_and_stack_const() {
    let script = r#"
        'use strict';

        // 1. Ushr (`>>> 0`) with bit-31 set (SplayRng pattern) stays in T2 without deopt bailout.
        class Rng {
            constructor(seed) { this.state = seed >>> 0; }
            nextInt() {
                let x = this.state | 0;
                x ^= x << 13;
                x ^= x >>> 17;
                x ^= x << 5;
                this.state = x >>> 0;
                return this.state;
            }
        }
        function __o9_runRng(n) {
            const r = new Rng(49734321);
            let acc = 0;
            for (let i = 0; i < n; i++) {
                acc += (r.nextInt() & 0xff);
            }
            return acc + ":" + r.state;
        }
        let rngRes = "";
        for (let k = 0; k < 40; k++) rngRes = __o9_runRng(80);
        globalThis.__o9_rngNext = Rng.prototype.nextInt;

        // 2. Dense `array.length = write` truncation + RC drop + growth + readonly/RangeError + non-array.
        function __o9_removeItem(list, target) {
            let write = 0;
            for (let i = 0; i < list.length; i++) {
                if (list[i] !== target) list[write++] = list[i];
            }
            list.length = write;
            return list.length;
        }
        let remSum = 0;
        const dropTok = { id: -1 };
        const keepA = { id: 1 }, keepB = { id: 2 }, keepC = { id: 3 };
        for (let k = 0; k < 50; k++) {
            const arr = [keepA, dropTok, keepB, dropTok, keepC];
            remSum += __o9_removeItem(arr, dropTok) + arr.length;
        }
        // Also truncate string-bearing dense arrays to verify RC slot cleanup under Moving-GC.
        function __o9_truncStrings(arr, n) {
            arr.length = n;
            return arr.length;
        }
        for (let k = 0; k < 40; k++) {
            const sarr = ["a" + k, "b" + k, "c" + k, "d" + k];
            remSum += __o9_truncStrings(sarr, 2);
        }
        function __o9_setLen(obj, n) {
            obj.length = n;
            return obj.length;
        }
        const growArr = [1, 2, 3];
        for (let k = 0; k < 40; k++) {
            __o9_setLen(growArr, 2);
            __o9_setLen(growArr, 5);
        }
        let rangeErr = 0, roErr = 0;
        try { __o9_setLen(growArr, -1); } catch (e) { if (e instanceof RangeError) rangeErr = 1; }
        const roArr = [1, 2, 3];
        Object.defineProperty(roArr, "length", { writable: false });
        try { __o9_setLen(roArr, 1); } catch (e) { if (e instanceof TypeError) roErr = 1; }
        const plainObj = { length: 10 };
        const plainLen = __o9_setLen(plainObj, 42);

        // 3. OSR loop BEFORE a `for..of` handler must compile to OSR; loop inside `try` must catch.
        function __o9_osrBeforeForOf(n) {
            const m = new Map();
            let pre = 0;
            for (let i = 0; i < n; i++) {
                pre += (i & 7);
                if (i < 20) m.set(i, i * 2);
            }
            let post = 0;
            for (const [k, v] of m) post += k + v;
            return pre + post;
        }
        const osrForOfRes = __o9_osrBeforeForOf(4000) + __o9_osrBeforeForOf(4000);

        function __o9_tryLoop(n) {
            let caught = 0;
            try {
                for (let i = 0; i < n; i++) {
                    if (i === n - 1) throw new Error("inside-try");
                }
            } catch (e) {
                caught = e.message.length;
            }
            return caught;
        }
        const tryRes = __o9_tryLoop(3000);

        // 4. CJS-style IIFE FunctionEnvironment `StackConst` folding + mutation invalidation + closure isolation.
        function makeCounterModule(base) {
            const STEP = base;
            let bias = 10;
            class Node {
                constructor(v, next) { this.v = v; this.next = next; }
            }
            function compute(n, mutateAt) {
                let head = null;
                let acc = 0;
                for (let i = 0; i < n; i++) {
                    if (i === mutateAt) bias = 100;
                    head = new Node(STEP + bias + i, head);
                    acc += head.v;
                }
                // Mutate surviving old-gen links to stress inline dual-bitmap write barrier.
                let cur = head;
                while (cur !== null && cur.next !== null) {
                    const tmp = cur.next;
                    cur.next = tmp.next;
                    tmp.next = cur;
                    cur = cur.next;
                }
                return acc;
            }
            return compute;
        }
        const modA = makeCounterModule(5);
        const modB = makeCounterModule(50);
        let cjsSum = 0;
        for (let k = 0; k < 40; k++) {
            cjsSum += modA(20, -1) + modB(20, -1);
        }
        const cjsMut = modA(20, 10) + modA(5, -1) + modB(5, -1);

        [rngRes, remSum, rangeErr, roErr, plainLen, osrForOfRes, tryRes, cjsSum, cjsMut].join("|");
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o9 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o9 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    for (name, want_osr) in [
        ("__o9_rngNext", false),
        ("__o9_removeItem", false),
        ("__o9_osrBeforeForOf", true),
    ] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let flags = crate::vm::feedback::FeedbackVector::flags(fb);
        assert_eq!(
            flags & boa_jit_abi::feedback_flags::NO_SPECULATION,
            0,
            "{name} must not bail out to NO_SPECULATION (flags={flags:#x})"
        );
        if want_osr {
            assert!(
                crate::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
                "{name} must compile pre-for-of loop to OSR T2"
            );
        } else {
            assert!(
                crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
                "{name} must keep live T2 OptCode (flags={flags:#x})"
            );
        }
    }

    // T2Eager + strict Moving-GC verification (validates inline dual-bitmap write barrier).
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o9 eval");
    assert_eq!(got_eager, expected);

    // DeoptStress::First mode.
    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o9 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o11_super_method_ctor_empty_array_and_match_all_stepper() {
    let script = r#"
        // 1. Direct and grandparent `super.method()` in T2 + prototype mutation / shadowing /
        //    multi-closure home-object isolation.
        class Base {
            constructor(v) { this.v = v; this.log = 0; }
            baseStep(k) { this.log += this.v + k; return this.log; }
            grandStep(k) { this.log += k * 2; return this.log; }
        }
        class Mid extends Base {
            baseStep(k) { return super.baseStep(k) + 1; }
        }
        class Sub extends Mid {
            baseStep(k) { return super.baseStep(k) + 10; }
            grand(k) { return super.grandStep(k) + 3; }
        }
        const sub = new Sub(5);
        let superSum = 0;
        for (let i = 0; i < 60; i++) {
            superSum += sub.baseStep(i) + sub.grand(i);
        }
        // Mutating Mid.prototype.baseStep must invalidate T2 dictionary guard cleanly.
        const origMidStep = Mid.prototype.baseStep;
        Mid.prototype.baseStep = function(k) { return k * 100; };
        const afterMut = sub.baseStep(4);
        Mid.prototype.baseStep = origMidStep;
        // Shadowing grandparent method on Mid.prototype must invalidate missing_guards cleanly.
        Mid.prototype.grandStep = function(k) { return k + 777; };
        const afterShadow = sub.grand(2);
        delete Mid.prototype.grandStep;
        // Replacing Sub.prototype's [[Prototype]] must trigger home_shape guard deopt.
        const altProto = { baseStep(k) { return k + 555; } };
        Object.setPrototypeOf(Sub.prototype, altProto);
        const afterSetProto = sub.baseStep(3);
        Object.setPrototypeOf(Sub.prototype, Mid.prototype);
        // Re-warm after deliberate deopts so both methods recompile to T2 cleanly (now with
        // dictionary-mode `Mid.prototype` after `delete`).
        for (let i = 0; i < 60; i++) {
            superSum += sub.baseStep(i) + sub.grand(i);
        }
        // Also exercise inlining a `super.method()` callee into a hot caller function.
        function driveSuper(o, n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                acc += o.baseStep(i) + o.grand(i);
            }
            return acc;
        }
        let driveSum = 0;
        for (let i = 0; i < 40; i++) driveSum += driveSuper(sub, 8);
        globalThis.__o11_driveSuper = driveSuper;
        // Repeated class expressions share CodeBlock across distinct [[HomeObject]]s.
        function makePair(delta) {
            class P { calc(x) { return x + delta; } }
            class C extends P { calc(x) { return super.calc(x) * 2; } }
            return new C();
        }
        const c1 = makePair(1);
        const c2 = makePair(10);
        let isoSum = 0;
        for (let i = 0; i < 60; i++) {
            isoSum += c1.calc(i) + c2.calc(i);
        }

        // 2. Constructor with string arg + empty array `this.list = []` (`StoreNewArray`) inlined in T2.
        class DBVar {
            constructor(name, v) {
                this.name = name;
                this.value = v;
                this.constraints = [];
            }
        }
        class DBPlan {
            constructor() {
                this.list = [];
            }
        }
        function __o11_buildVars(n) {
            const plan = new DBPlan();
            let sum = 0;
            for (let i = 0; i < n; i++) {
                const v = new DBVar('v' + i, i);
                v.constraints.push(i + 1);
                plan.list.push(v);
                sum += v.value + v.constraints[0] + v.name.length;
            }
            return sum + plan.list.length + plan.list[0].constraints.length;
        }
        let ctorSum = 0;
        for (let i = 0; i < 40; i++) ctorSum += __o11_buildVars(20);

        // 3. `matchAll` via `Stepper::RegExpString` (normal, empty matches, early break, custom exec).
        const text = 'foo1 bar@example.com baz a_2@test.com end';
        let emails = '';
        for (const m of text.matchAll(/(\w+)@(\w+)\.com/g)) {
            emails += m[1] + ':' + m[2] + '|';
        }
        let emptyCount = 0;
        for (const m of 'ab'.matchAll(/a*/g)) {
            emptyCount += 1 + m[0].length;
        }
        let breakCount = 0;
        for (const m of '1,2,3,4'.matchAll(/\d/g)) {
            breakCount += Number(m[0]);
            if (breakCount >= 3) break;
        }
        const customRx = /\d/g;
        let customHits = 0;
        customRx.exec = function(s) {
            customHits++;
            return customHits === 1 ? ['9'] : null;
        };
        let customOut = '';
        for (const m of '123'.matchAll(customRx)) customOut += m[0];

        globalThis.__o11_sub_baseStep = Sub.prototype.baseStep;
        globalThis.__o11_sub_grand = Sub.prototype.grand;
        globalThis.__o11_buildVars = __o11_buildVars;

        [
            superSum,
            driveSum,
            afterMut,
            afterShadow,
            afterSetProto,
            isoSum,
            ctorSum,
            emails,
            emptyCount,
            breakCount,
            customHits,
            customOut,
        ].join('#');
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o11 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def.eval(Source::from_bytes(script)).expect("def o11 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Hard check: `Sub.prototype.baseStep`, `Sub.prototype.grand`, `driveSuper`, and
    // `__o11_buildVars` compiled to T2 without bailing out to `T2_FAILED`.
    for name in [
        "__o11_sub_baseStep",
        "__o11_sub_grand",
        "__o11_driveSuper",
        "__o11_buildVars",
    ] {
        let fval = def
            .global_object()
            .get(crate::js_string!(name), &mut def)
            .expect("global fn");
        let fobj = fval.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let flags = crate::vm::feedback::FeedbackVector::flags(fb);
        assert_eq!(
            flags & boa_jit_abi::feedback_flags::T2_FAILED,
            0,
            "{name} must not fail T2 compilation (flags={flags:#x})"
        );
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install T2 OptCode (flags={flags:#x}, invocs={})",
            crate::vm::feedback::FeedbackVector::invocation_count(fb),
        );
    }

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o11 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o11 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn t2_o12_array_init_regexp_leaf_and_store_field_rc() {
    let script = r#"
        // 1. O12-1: `new Array(N)` index-0 dense preallocation + hole-free primitive map/filter.
        const n = 2048;
        const arr = new Array(n);
        for (let i = 0; i < n; i++) arr[i] = i;
        // Verify sparse/uninitialized array with write at index > 0 still preserves holes.
        const sparse = new Array(128);
        sparse[5] = 42;
        const sparseCheck = (0 in sparse) ? -1 : sparse[5];
        const mapped = arr.map((x) => x * 2 + 1);
        const filtered = mapped.filter((x) => (x & 3) === 1);
        const reduced = filtered.reduce((acc, x) => acc + x, 0);

        // 2. O12-2: Sticky tokenizer exec-bool zero-handle leaf path + matchAll 2-cap stack buffer
        // + short Latin-1 slice inlining + empty-match advance + non-empty repeat mark elision.
        const tokRe = /\s+|\/\/[^\n]*|'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|\d+(?:\.\d+)?|[a-zA-Z_$]\w*|[{}()[\].,;:+\-*/=<>!&|?]/y;
        function tokenize(src) {
            let count = 0;
            tokRe.lastIndex = 0;
            while (tokRe.lastIndex < src.length) {
                const start = tokRe.lastIndex;
                if (!tokRe.exec(src)) break;
                const end = tokRe.lastIndex;
                if (end === start) break;
                count += end - start;
            }
            return count;
        }
        const sample = "let x = 'hi\\'there' + 123.45; // comment\nreturn x + foo_bar;";
        let tokSum = 0;
        for (let i = 0; i < 60; i++) tokSum += tokenize(sample);

        const capRe = /([a-z]+)=([0-9]+)/g;
        let capOut = 0;
        for (let r = 0; r < 5; r++) {
            for (const m of "a=12,bb=345,ccc=6789,longkey1234567890=9".matchAll(capRe)) {
                capOut += m[0].length + m[1].length * 10 + Number(m[2]);
            }
        }
        // Zero-width matchAll (must still advance correctly without infinite loop).
        let zwCount = 0;
        for (const m of "abcd".matchAll(/a*/g)) {
            zwCount += 1 + m[0].length;
        }
        // UTF-16 sticky exec-bool and matchAll.
        const u16Re = /[α-ω]+|\d+/y;
        u16Re.lastIndex = 0;
        let u16Hits = 0;
        const u16Src = "αβ12γδ34";
        while (u16Re.lastIndex < u16Src.length && u16Re.exec(u16Src)) u16Hits++;
        let u16Cap = "";
        for (const m of "α=1,β=2".matchAll(/([α-ω])=(\d)/g)) u16Cap += m[1] + m[2];

        // 3. O12-3: `StoreFieldRc` precise-alias store + deep small-leaf inlining (depth 6)
        // + `TypeSet::BOOL` return propagation + poly-inlined all-covered miss deopt.
        class Box {
            constructor(a, b) {
                this.kind = 1;
                this.a = a;
                this.b = b;
            }
            d6() { return this.a > 0; }
            d5() { return this.d6(); }
            d4() { return this.d5(); }
            d3() { return this.d4(); }
            d2() { return this.d3(); }
            d1() { return this.d2(); }
            tag() { return this.a + 1; }
        }
        class Box2 {
            constructor(a, b) {
                this.kind = 2;
                this.a = a;
                this.b = b;
            }
            tag() { return this.a + 2; }
        }
        const GLOBAL_BIAS = 3;
        function runO12Opt(items, labels) {
            let total = 0;
            for (let i = 0; i < items.length; i++) {
                const it = items[i];
                it.b = labels[i & 3];
                if (it.kind === 1 && it.d1()) {
                    total += it.tag() + GLOBAL_BIAS;
                } else {
                    total += it.tag();
                }
            }
            return total;
        }
        const items = [];
        for (let i = 0; i < 64; i++) {
            items.push((i & 1) === 0 ? new Box(i - 10, "init") : new Box2(i, "init"));
        }
        const labels = ["aa", "bbbb", "cccccc", "dddddddd"];
        let optSum = 0;
        for (let r = 0; r < 40; r++) optSum += runO12Opt(items, labels);
        // Verify string fields survived GC and hold exact values.
        const labelCheck = items[0].b + ":" + items[3].b;

        globalThis.__o12_tokenize = tokenize;
        globalThis.__o12_runO12Opt = runO12Opt;

        [
            sparseCheck,
            reduced,
            tokSum,
            capOut,
            zwCount,
            u16Hits,
            u16Cap,
            optSum,
            labelCheck,
        ].join('|');
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o12 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def.eval(Source::from_bytes(script)).expect("def o12 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    for name in ["__o12_tokenize", "__o12_runO12Opt"] {
        let fval = def
            .global_object()
            .get(crate::js_string!(name), &mut def)
            .expect("global fn");
        let fobj = fval.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let flags = crate::vm::feedback::FeedbackVector::flags(fb);
        assert_eq!(
            flags & boa_jit_abi::feedback_flags::T2_FAILED,
            0,
            "{name} must not fail T2 compilation (flags={flags:#x})"
        );
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install T2 OptCode (flags={flags:#x})"
        );
    }

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o12 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o12 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn t2_o13_string_cell_owned_rope_template_direct_batch_and_moving_gc() {
    let script = r##"
        // 1. Short dynamic `StringCell` allocation in nursery + in-object field store (no finalizer)
        // + Float64/Bool concatenation + JSON.stringify + Map/Set key equivalence & hashing.
        let objs = [];
        const map = new Map();
        for (let i = 0; i < 1500; i++) {
            const key = "k" + i;
            const flt = "f" + (i + 0.5);
            const flg = "b" + ((i & 1) === 0);
            const o = { id: i, k: key, f: flt, b: flg };
            objs.push(o);
            if (i < 200) map.set(key, i);
            if (objs.length > 400) objs = objs.slice(200);
        }
        // Verify cross-representation lookup (`StringCell` key inserted, literal/computed lookup).
        const mapHit = map.get("k0") + map.get("k199") + (map.has("k42") ? 10 : 0);
        const jsonLen = JSON.stringify(objs[objs.length - 1]).length;
        const boolEmpty = Boolean("" + "") ? 1 : 0;
        const boolNonEmpty = Boolean("k" + 7) ? 1 : 0;

        // 2. Uniquely-owned `Rope` in-place append (s += ...) + aliased counterexample safety.
        function buildOwned(n) {
            let s = "";
            for (let i = 0; i < n; i++) s += "ab" + i;
            return s.length + ":" + s.slice(0, 12) + ":" + s.slice(-8);
        }
        function buildAliased(n) {
            let s = "";
            let snap = "";
            for (let i = 0; i < n; i++) {
                s += "xy" + i;
                if (i === 50) snap = s;
            }
            return snap.length + ":" + s.length + ":" + snap.slice(-6) + ":" + s.slice(-6);
        }
        const ownedRes = buildOwned(400);
        const aliasedRes = buildAliased(120);

        // 3. `ConcatToString` in T2 + TLAB-backed `DirectT2Batch` in `Array.prototype.map`
        // (1,000 rows > 64 KiB, crossing multiple 32 KiB Immix TLAB blocks) + `.join('')`
        // + custom `toString()` object fallback + UTF-16 template fallback.
        const rows = new Array(1000);
        for (let i = 0; i < rows.length; i++) rows[i] = i;
        const tmplFn = (i) => `<tr><td>${i}</td><td>${i * 2}</td><td>item ${i}</td></tr>`;
        const html = "<table>" + rows.map(tmplFn).join("") + "</table>";
        const u16Html = [1, 2, 3].map((i) => `α${i}β`).join("|");
        const objToStr = [{ toString() { return "OBJ"; } }].map((x) => `[${x}]`).join("");

        // 4. `StringCell` inside RegExp `matchAll` captures and `.length` (`StringLength` intrinsic).
        let capLen = 0;
        for (const m of "foo@bar.com,baz@qux.com,hello@world.com".matchAll(/(\w+)@(\w+)\.com/g)) {
            capLen += m[0].length + m[1].length * 10 + m[2].length * 100;
        }
        function strLenSum(arr) {
            let total = 0;
            for (let i = 0; i < arr.length; i++) total += arr[i].length;
            return total;
        }
        const lenItems = [];
        for (let i = 0; i < 80; i++) lenItems.push((i & 1) === 0 ? "s" + i : "static_str");
        let lenSum = 0;
        for (let r = 0; r < 30; r++) lenSum += strLenSum(lenItems);

        globalThis.__o13_tmplFn = tmplFn;
        globalThis.__o13_strLenSum = strLenSum;

        [
            mapHit,
            jsonLen,
            boolEmpty,
            boolNonEmpty,
            ownedRes,
            aliasedRes,
            html.length,
            html.slice(0, 38),
            html.slice(-24),
            u16Html,
            objToStr,
            capLen,
            lenSum,
        ].join("#");
    "##;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o13 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def.eval(Source::from_bytes(script)).expect("def o13 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Hard check: template callback compiled to T2 with `is_pure_alloc_string == true`.
    let fval = def
        .global_object()
        .get(crate::js_string!("__o13_tmplFn"), &mut def)
        .expect("global tmplFn");
    let fobj = fval.as_object().expect("tmplFn obj");
    let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("tmplFn fb");
    let opt_cell = crate::vm::feedback::FeedbackVector::optimized_code(fb)
        .expect("tmplFn must install T2 OptCode");
    // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`.
    let is_pure_str =
        unsafe { crate::vm::opt::code::OptCode::from_cell(opt_cell).is_pure_alloc_string };
    assert!(
        is_pure_str,
        "__o13_tmplFn must be marked is_pure_alloc_string"
    );

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o13 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o13 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn t2_o14_for_of_array_map_set_thin_helpers_and_moving_gc() {
    let script = r##"
        // 1. vdomDiff-shaped function: two sequential `for (const child of arr)` loops,
        // `new Map()`, `Map.set/get/has/delete`, string `!==`/`===`, and recursive self-call.
        function mkTree(round) {
            const root = { tag: "div", key: "root", text: "", children: [] };
            for (let s = 0; s < 5; s++) {
                const sec = { tag: "section", key: "s" + s, text: "", children: [] };
                for (let i = 0; i < 12; i++) {
                    const idx = s * 12 + i;
                    const chg = idx % 5 === 0 ? round : 0;
                    sec.children.push({
                        tag: "span",
                        key: "s" + s + "-" + i,
                        text: "item " + idx + "-" + chg,
                        children: [],
                    });
                }
                root.children.push(sec);
            }
            return root;
        }
        function diff(oldNode, newNode, path, patches) {
            if (oldNode.tag !== newNode.tag || oldNode.key !== newNode.key) {
                patches.push({ op: "replace", path });
                return;
            }
            if (oldNode.text !== newNode.text) {
                patches.push({ op: "text", path, value: newNode.text });
            }
            const oldByKey = new Map();
            for (const child of oldNode.children) {
                oldByKey.set(child.key, child);
            }
            for (const child of newNode.children) {
                const old = oldByKey.get(child.key);
                if (old === undefined) {
                    patches.push({ op: "insert", path: path + "/" + child.key });
                } else {
                    diff(old, child, path + "/" + child.key, patches);
                }
            }
        }
        let prev = mkTree(0);
        let totalPatches = 0;
        for (let r = 1; r <= 4; r++) {
            const next = mkTree(r);
            const ps = [];
            diff(prev, next, "", ps);
            totalPatches += ps.length;
            prev = next;
        }

        // 2. Nested `for-of`, dynamic push during iteration, holey array deopt fallback,
        // and non-array iterable fallback (Set).
        function sumNested(matrix) {
            let acc = 0;
            for (const row of matrix) {
                for (const v of row) {
                    acc += v === undefined ? 7 : v;
                }
            }
            return acc;
        }
        let nestedSum = 0;
        const mat = [[1, 2, 3], [4, 5], [], [6]];
        for (let i = 0; i < 30; i++) nestedSum += sumNested(mat);
        nestedSum += sumNested([[1, , 3], new Set([10, 20])]);

        function mutateDuringForOf() {
            const a = [1, 2];
            let s = 0;
            for (const x of a) {
                s += x;
                if (a.length < 4) a.push(x * 10);
            }
            return s;
        }
        let mutSum = 0;
        for (let i = 0; i < 25; i++) mutSum += mutateDuringForOf();

        // 3. `OrderedMap` / `OrderedSet` HashTable single-probe delete, `-0` == `+0`,
        // `StringCell` <-> static string lookup, and locked clear/delete during iteration.
        function mapSetStress(n) {
            const m = new Map();
            const s = new Set();
            m.set(-0, 99);
            s.add(-0);
            for (let i = 0; i < n; i++) {
                const k = "k" + i;
                m.set(k, i);
                s.add(k);
                s.add(i);
            }
            let delCount = 0;
            for (let i = 0; i < n; i += 2) {
                if (m.delete("k" + i)) delCount++;
                if (s.delete("k" + i)) delCount++;
                if (s.delete(i)) delCount++;
            }
            let sum = m.get(+0) + (m.has("k1") ? 1 : 0) + (m.has("k0") ? 100 : 0) + (s.has(+0) ? 5 : 0);
            for (const [k, v] of m) {
                if (k === "k3") m.delete("k5");
                sum += v;
            }
            return sum + delCount + m.size + s.size;
        }
        let msRes = 0;
        for (let r = 0; r < 15; r++) msRes += mapSetStress(120);

        // 4. `JSON.parse` nursery `StringCell` fast path + static-string zero-finalizer objects/arrays
        // under repeated Moving-GC (both object properties and array elements, plus reviver path).
        const jsonSrc = JSON.stringify(
            Array.from({ length: 120 }, (_, i) => ({
                id: i,
                name: "item_" + i,
                empty: "",
                ch: "a",
                tags: ["a", "tag_" + i, "b"],
                nested: { x: i * 2, y: "yy_" + i },
            }))
        );
        let jsonAcc = 0;
        for (let r = 0; r < 6; r++) {
            const parsed = JSON.parse(jsonSrc);
            for (let i = 0; i < parsed.length; i++) {
                const it = parsed[i];
                if (it.name === "item_" + i && it.tags[1] === "tag_" + i && it.nested.y === "yy_" + i) {
                    jsonAcc += it.id + it.tags.length;
                }
            }
            if (r === 5) {
                jsonAcc += JSON.stringify(parsed) === jsonSrc ? 1000 : -999999;
            }
        }
        const revived = JSON.parse('{"a":"hello","b":["x","world"]}', (k, v) =>
            k === "a" ? v + "!" : v
        );
        jsonAcc += revived.a === "hello!" && revived.b[1] === "world" ? 77 : -999999;

        globalThis.__o14_diff = diff;
        [totalPatches, nestedSum, mutSum, msRes, jsonAcc].join("|");
    "##;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o14 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def.eval(Source::from_bytes(script)).expect("def o14 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Hard check: `diff` (containing two `for-of` loops with exception handlers) compiled to T2!
    let fval = def
        .global_object()
        .get(crate::js_string!("__o14_diff"), &mut def)
        .expect("global __o14_diff");
    let fobj = fval.as_object().expect("__o14_diff obj");
    let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("__o14_diff fb");
    let opt_cell = crate::vm::feedback::FeedbackVector::optimized_code(fb).unwrap_or_else(|| {
        let func = fobj
            .downcast_ref::<crate::builtins::function::OrdinaryFunction>()
            .expect("ordinary fn");
        let cb = func.codeblock();
        let diag = crate::vm::opt::diagnose_code_block(&mut def, cb, Some(fb));
        let flags = crate::vm::feedback::FeedbackVector::flags(fb);
        panic!("__o14_diff must install T2 OptCode (flags={flags:#x}, diag={diag:?})");
    });
    // SAFETY: `opt_cell` is live in `FeedbackVector::optimized_code`.
    let has_for_of =
        unsafe { crate::vm::opt::code::OptCode::from_cell(opt_cell).has_for_of_handlers };
    assert!(has_for_of, "__o14_diff must report has_for_of_handlers");

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o14 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o14 eval");
    assert_eq!(got_stress, expected);

    // 4. Spec edge case: mutating `%ArrayIteratorPrototype%.return` before throwing inside T2 `for-of`.
    let throw_script = r#"
        let closed = 0;
        function run(arr, mutate) {
            let s = 0;
            for (const x of arr) {
                s += x;
                if (mutate && x === 2) {
                    Object.getPrototypeOf([][Symbol.iterator]()).return = function () {
                        closed++;
                        return { done: true };
                    };
                    throw new Error("stop");
                }
            }
            return s;
        }
        let warm = 0;
        for (let i = 0; i < 30; i++) warm += run([1, 2, 3], false);
        let caught = "";
        try {
            run([1, 2, 3], true);
        } catch (e) {
            caught = e.message;
        }
        warm + ":" + caught + ":" + closed;
    "#;
    let mut t0_ctx = Context::default();
    t0_ctx.jit_options_mut().apply_tier(TierMode::T0);
    let t0_throw = t0_ctx
        .eval(Source::from_bytes(throw_script))
        .expect("t0 throw");
    let mut t2_ctx = Context::default();
    t2_ctx.jit_options_mut().apply_tier(TierMode::Default);
    t2_ctx.jit_options_mut().threshold = 10;
    let t2_throw = t2_ctx
        .eval(Source::from_bytes(throw_script))
        .expect("t2 throw");
    assert_eq!(t2_throw, t0_throw);
}

#[test]
fn t2_o15_derived_ctor_poly_fusion_nullable_sra_and_loop_predication() {
    let script = r##"
        "use strict";
        // 1. Multi-level derived constructors (explicit super + default SuperCallDerived + tail call + super.method).
        const BASE_TAG = 7;
        class NodeBase {
            constructor(id) {
                this.id = id;
                this.tag = BASE_TAG;
            }
            score() {
                return this.id + this.tag;
            }
        }
        class NodeMid extends NodeBase {
            constructor(id, scale, log) {
                super(id);
                this.scale = scale;
                this.log = log;
                this.register();
            }
            register() {
                this.log.push(this.id);
            }
            score() {
                return super.score() * this.scale;
            }
        }
        class NodeDefaultLeaf extends NodeMid {}
        class NodeScaleLeaf extends NodeMid {
            constructor(id, scale, bias, log) {
                super(id, scale, log);
                this.bias = bias;
            }
            score() {
                return super.score() + this.bias;
            }
        }
        class NodeNegLeaf extends NodeMid {
            score() {
                return -super.score();
            }
        }
        class NodeConstLeaf extends NodeMid {
            score() {
                return this.id * 3 + 1;
            }
        }
        function buildAndScore(n) {
            const log = [];
            const items = [];
            for (let i = 0; i < n; i++) {
                const k = i & 3;
                if (k === 0) items.push(new NodeDefaultLeaf(i, 2, log));
                else if (k === 1) items.push(new NodeScaleLeaf(i, 2, 5, log));
                else if (k === 2) items.push(new NodeNegLeaf(i, 3, log));
                else items.push(new NodeConstLeaf(i, 1, log));
            }
            let sum = 0;
            for (let i = 0; i < items.length; i++) {
                sum += items[i].score();
            }
            return sum + log.length;
        }
        let ctorAcc = 0;
        for (let r = 0; r < 35; r++) ctorAcc += buildAndScore(16);

        // 2. Nullable-Phi SRA (`Hit | null` with nested Vec3 + null/object deopt materialization).
        class Pt {
            constructor(x, y) { this.x = x; this.y = y; }
        }
        class Hit {
            constructor(d, pt) { this.d = d; this.pt = pt; }
        }
        class ShapeA {
            constructor(k) { this.k = k; }
            hit(v) {
                if (v < 0) return null;
                return new Hit(v * this.k, new Pt(v, v + 1));
            }
        }
        class ShapeB {
            constructor(k) { this.k = k; }
            hit(v) {
                if (v > 10) return null;
                return new Hit(v + this.k, new Pt(v - 1, v));
            }
        }
        const shapes = [new ShapeA(2), new ShapeB(3)];
        function occluded(v, limit) {
            for (let i = 0; i < shapes.length; i++) {
                const h = shapes[i].hit(v);
                if (h !== null && h.d < limit) return 1;
            }
            return 0;
        }
        let occAcc = 0;
        for (let r = 0; r < 60; r++) {
            occAcc += occluded(-1, 5) + occluded(2, 5) + occluded(12, 5) + occluded(3, 2);
        }

        // 3. Affine secondary-IV Loop Predication (normal, zero-trip n=0, and OOB deopt).
        function stencil(arr, n, row) {
            let acc = 0.0;
            for (let j = 1; j <= n; j++) {
                let idx = j * row + 1;
                for (let i = 1; i <= n; i++) {
                    const v = arr[idx - 1] + arr[idx + 1] + arr[idx - row] + arr[idx + row];
                    arr[idx] = v * 0.25;
                    acc += arr[idx];
                    idx++;
                }
            }
            return acc;
        }
        const grid = new Float64Array(64);
        for (let i = 0; i < 64; i++) grid[i] = (i % 7) + 1.0;
        let stenAcc = 0.0;
        for (let r = 0; r < 40; r++) stenAcc += stencil(grid, 6, 8);
        const zeroTrip = stencil(grid, 0, 8);
        // Trigger preheader OOB deopt on a fresh copy function so `stencil`'s hot feedback stays clean.
        function stencilOob(arr, n, row) {
            let acc = 0.0;
            for (let j = 1; j <= n; j++) {
                let idx = j * row + 1;
                for (let i = 1; i <= n; i++) {
                    const v = arr[idx - 1] + arr[idx + 1] + arr[idx - row] + arr[idx + row];
                    arr[idx] = v * 0.25;
                    acc += arr[idx];
                    idx++;
                }
            }
            return acc;
        }
        for (let r = 0; r < 25; r++) stencilOob(grid, 6, 8);
        const oobNan = Number.isNaN(stencilOob(new Float64Array(16), 6, 8));

        // 4. Spec guard: mutating derived constructor [[Prototype]] via `Object.setPrototypeOf`.
        class DynBase { constructor(x) { this.x = x; } }
        class DynSub extends DynBase { constructor(x) { super(x); this.y = x + 1; } }
        class AltBase { constructor(x) { this.x = x * 10; } }
        function mkDyn(x) { return new DynSub(x); }
        let dynSum = 0;
        for (let i = 0; i < 35; i++) {
            const o = mkDyn(i);
            dynSum += o.x + o.y;
        }
        Object.setPrototypeOf(DynSub, AltBase);
        const afterSwap = mkDyn(4);

        // 5. TypedArray 2-hop dictionary prototype dispatch (`Float64Array.prototype` -> `%TypedArray%.prototype`)
        //    coexisting with `Array.prototype.fill` + mid-prototype shadowing invalidation guard.
        function fillAndSum(ta, arr, v) {
            ta.fill(v);
            arr.fill(v);
            let s = 0;
            for (let i = 0; i < ta.length; i++) s += ta[i] + arr[i];
            return s;
        }
        const fta = new Float64Array(8);
        const farr = [0, 0, 0, 0, 0, 0, 0, 0];
        let fillAcc = 0;
        for (let r = 0; r < 30; r++) fillAcc += fillAndSum(fta, farr, r & 3);
        const origFill = Object.getOwnPropertyDescriptor(Float64Array.prototype, "fill");
        Object.defineProperty(Float64Array.prototype, "fill", {
            value: function () { return 777; },
            configurable: true,
        });
        const shadowedFill = fillAndSum(fta, farr, 1);
        if (origFill) {
            Object.defineProperty(Float64Array.prototype, "fill", origFill);
        } else {
            delete Float64Array.prototype.fill;
        }

        globalThis.__o15_occ = occluded;
        globalThis.__o15_sten = stencil;
        [
            ctorAcc,
            occAcc,
            Math.round(stenAcc * 1000),
            zeroTrip,
            oobNan,
            dynSum,
            afterSwap.x,
            afterSwap.y,
            fillAcc,
            shadowedFill,
        ].join("|");
    "##;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o15 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().threshold = 10;
    let got_def = def.eval(Source::from_bytes(script)).expect("def o15 eval");
    assert_eq!(got_def, expected);

    for (name, check_no_alloc) in [("__o15_occ", true), ("__o15_sten", false)] {
        let fval = def
            .global_object()
            .get(crate::js_string!(name), &mut def)
            .expect(name);
        let fobj = fval.as_object().expect("obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let (cb, _, _) =
            crate::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("cb");
        let mir = crate::vm::opt::debug_optimized_mir(&mut def, &cb, fb).expect("build mir");
        if check_no_alloc {
            let allocs = mir
                .blocks
                .iter_enumerated()
                .flat_map(|(_, b)| b.insts.iter())
                .filter(|&&iid| matches!(mir.insts[iid].op, boa_mir::Op::Allocate(_, _)))
                .count();
            assert_eq!(
                allocs, 0,
                "__o15_occ must scalar-replace all nullable Hit and nested Pt allocations"
            );
        } else {
            let inner_bounds = mir
                .blocks
                .iter_enumerated()
                .filter(|(_, b)| {
                    b.insts
                        .iter()
                        .any(|&iid| matches!(mir.insts[iid].op, boa_mir::Op::StoreTypedRaw(..)))
                })
                .flat_map(|(_, b)| b.insts.iter())
                .filter(|&&iid| {
                    matches!(
                        mir.insts[iid].op,
                        boa_mir::Op::GuardBounds(..)
                            | boa_mir::Op::AddI32(_, _, boa_mir::OnOverflow::Deopt)
                            | boa_mir::Op::SubI32(_, _, boa_mir::OnOverflow::Deopt)
                    )
                })
                .count();
            assert_eq!(
                inner_bounds, 0,
                "__o15_sten inner loop must have zero GuardBounds and zero overflow Deopt checks"
            );
        }
    }

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o15 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o15 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o16_perm_strings_fused_add_chains_and_pre_eval_object_literals() {
    let script = r#"
        function __o16_make_obj(i) {
            return { tag: 'span', id: i, child: { x: i + 1, k: 'k' } };
        }
        function __o16_add_chain(a, i) {
            return 's' + a + '-' + i;
        }
        function __o16_append_chain(n) {
            let out = '';
            for (let i = 0; i < n; i++) {
                out += 'u_' + i + '@x ';
            }
            return out.length;
        }
        function __o16_grow_arr(n) {
            const a = [];
            for (let i = 0; i < n; i++) a.push(i);
            return a[0] + a[n - 1] + a.length;
        }
        let sum = 0;
        let last = '';
        for (let i = 0; i < 60; i++) {
            const o = __o16_make_obj(i);
            sum += o.id + o.child.x + o.tag.length + o.child.k.length;
            last = __o16_add_chain('v', i);
        }
        // Verify JS `+` ToPrimitive(default) semantics (`valueOf` before `toString`) on AddChain slow path.
        const custom = { valueOf() { return 7; }, toString() { return 'BAD'; } };
        const coerced = __o16_add_chain(custom, 9);
        let appLen = 0;
        for (let k = 0; k < 20; k++) appLen = __o16_append_chain(40);
        const arrRes = __o16_grow_arr(2048);
        sum + '|' + last + '|' + coerced + '|' + appLen + '|' + arrRes;
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o16 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o16 eval");
    assert_eq!(got_def, expected);
    assert_eq!(
        def.heap.stats().large_objects,
        0,
        "2048-slot dense array must stay in ImmixSpace"
    );

    let inspect = |ctx: &mut Context, name: &str| {
        let fval = ctx
            .global_object()
            .get(crate::js_string!(name), ctx)
            .expect(name);
        let fobj = fval.as_object().expect("obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let (cb, _, _) =
            crate::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("cb");
        crate::vm::opt::debug_optimized_mir(ctx, &cb, fb)
            .unwrap_or_else(|e| panic!("build mir for {name} failed: {e}"))
    };

    let make_mir = inspect(&mut def, "__o16_make_obj");
    let rc_or_wb = make_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                make_mir.insts[iid].op,
                boa_mir::Op::StoreFieldRc(..)
                    | boa_mir::Op::StoreFieldChecked(..)
                    | boa_mir::Op::TestNotRc(..)
                    | boa_mir::Op::StoreField(_, _, _, _, true)
            )
        })
        .count();
    assert_eq!(
        rc_or_wb, 0,
        "__o16_make_obj with PermSpace string literals and pre-evaluated child must have 0 RC stores/tests and 0 write barriers"
    );

    let chain_mir = inspect(&mut def, "__o16_add_chain");
    let add_chains = chain_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                chain_mir.insts[iid].op,
                boa_mir::Op::CallRuntime(boa_jit_abi::RuntimeFn::AddChain, ref args)
                    if args.len() == 4
            )
        })
        .count();
    assert_eq!(
        add_chains, 1,
        "__o16_add_chain must fuse into 1 AddChain(4)"
    );

    let app_mir = inspect(&mut def, "__o16_append_chain");
    let app_chains = app_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                app_mir.insts[iid].op,
                boa_mir::Op::CallRuntime(boa_jit_abi::RuntimeFn::StringAppendChain, ref args)
                    if args.len() == 4
            )
        })
        .count();
    assert_eq!(
        app_chains, 1,
        "__o16_append_chain must fuse into 1 StringAppendChain(4)"
    );

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o16 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o16 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o17_fast_self_lazy_map_and_generic_for_of_match_all() {
    let script = r#"
        // 1. Pure Int32 self-recursion (global + closure-scoped + float/overflow deopt).
        function __o17_fib(n) {
            if (n < 2) return n;
            return __o17_fib(n - 1) + __o17_fib(n - 2);
        }
        function __o17_closure_fib_driver(k) {
            function fib(n) {
                if (n < 2) return n;
                return fib(n - 1) + fib(n - 2);
            }
            let s = 0;
            for (let i = 0; i < 40; i++) s = fib(k);
            return s + fib(1.5);
        }
        (function () {
            'use strict';
            function __o17_cjs_fib(n) {
                return n < 2 ? n : __o17_cjs_fib(n - 1) + __o17_cjs_fib(n - 2);
            }
            for (let i = 0; i < 40; i++) __o17_cjs_fib(16);
            globalThis.__o17_cjs_fib = __o17_cjs_fib;
        })();

        // 2. Lazy MapObjectCell + T2 inline TLAB `new Map()` (empty & populated + GC survival).
        function __o17_lazy_maps(n) {
            let acc = 0;
            const keep = [];
            for (let i = 0; i < n; i++) {
                const m = new Map();
                if (m.has("k") || m.get("k") !== undefined || m.delete("k") || m.size !== 0) {
                    return -1;
                }
                if ((i & 7) === 0) {
                    const obj = { v: i };
                    m.set("k", obj);
                    m.set(i, i * 3);
                    keep.push(m);
                }
            }
            for (let i = 0; i < keep.length; i++) {
                const m = keep[i];
                const idx = i * 8;
                acc += m.get("k").v + m.get(idx);
                if (!m.has("k") || m.size !== 2) return -2;
                if (!m.delete(idx) || m.delete(idx)) return -3;
                acc += m.size;
            }
            return acc;
        }

        function __o17_new_map_hot(n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                const m = new Map();
                if (!m.has("a") && m.get("a") === undefined && !m.delete("a")) {
                    acc += 1;
                }
                if ((i & 3) === 0) {
                    m.set("a", i);
                    acc += m.get("a");
                    if (m.delete("a")) acc += 2;
                }
            }
            return acc;
        }

        // 3. Generic synchronous `for-of` in T2: matchAll + custom iterable + throw IteratorClose
        //    + nested array/matchAll mixed iteration.
        function __o17_match_all(text, re) {
            let count = 0;
            for (const m of text.matchAll(re)) {
                count += m[1].length + m[2].length;
            }
            return count;
        }
        function __o17_mixed_nested(arr, text, re) {
            let total = 0;
            for (const w of arr) {
                for (const m of text.matchAll(re)) {
                    total += w + m[1].length;
                }
            }
            return total;
        }
        function __o17_custom_close(iterable, shouldThrow) {
            let sum = 0;
            for (const x of iterable) {
                sum += x;
                if (shouldThrow && x === 2) {
                    throw new Error("boom");
                }
            }
            return sum;
        }

        let fib_res = 0;
        for (let i = 0; i < 40; i++) fib_res = __o17_fib(18);
        const cfib_res = __o17_closure_fib_driver(16);
        const map_res = __o17_lazy_maps(160);
        let map_hot = 0;
        for (let i = 0; i < 30; i++) map_hot = __o17_new_map_hot(32);

        let text = "";
        for (let i = 0; i < 12; i++) {
            text += "foo" + i + " user" + i + "@example.com baz 2024-01-" + ((i % 28) + 1) + "\n";
        }
        const emailRe = /(\w+)@(\w+)\.com/g;
        const dateRe = /(\d{4})-(\d\d)-(\d+)/g;
        let ma_sum = 0;
        for (let i = 0; i < 30; i++) {
            ma_sum = __o17_match_all(text, emailRe) + __o17_match_all(text, dateRe);
        }
        let nest_sum = 0;
        for (let i = 0; i < 30; i++) {
            nest_sum = __o17_mixed_nested([1, 2, 3], text, emailRe);
        }

        let closedCount = 0;
        const makeCustom = () => ({
            [Symbol.iterator]() {
                let cur = 0;
                return {
                    next() {
                        cur++;
                        if (cur <= 4) return { value: cur, done: false };
                        return { value: undefined, done: true };
                    },
                    return() {
                        closedCount++;
                        return { value: undefined, done: true };
                    },
                };
            },
        });
        let customOk = 0;
        for (let i = 0; i < 40; i++) customOk = __o17_custom_close(makeCustom(), false);
        let caught = 0;
        for (let i = 0; i < 5; i++) {
            try {
                __o17_custom_close(makeCustom(), true);
            } catch (e) {
                if (e.message === "boom") caught++;
            }
        }
        `${fib_res}|${cfib_res}|${map_res}|${map_hot}|${ma_sum}|${nest_sum}|${customOk}|${caught}|${closedCount}`;
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o17 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o17 eval");
    assert_eq!(got_def, expected);

    // Verify MIR: `__o17_lazy_maps` lowers `new Map()` to inline `Op::Allocate(_, 5)` (0 `NewMap` calls)
    // and `__o17_match_all` compiles cleanly in T2 with `GetSyncIter` + `IterStep`.
    let inspect = |ctx: &mut Context, name: &str| -> boa_mir::Func {
        let fobj = ctx
            .global_object()
            .get(crate::JsString::from(name), ctx)
            .expect("get fn")
            .as_object()
            .expect("fn object");
        let (cb, _, _) =
            crate::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("inline info");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
        crate::vm::opt::debug_optimized_mir_with_self(ctx, &cb, fb, Some(fobj.cell_ptr()))
            .expect("debug_optimized_mir_with_self must succeed")
    };

    let fib_mir = inspect(&mut def, "__o17_fib");
    assert!(
        boa_mir::lower::is_fast_self_eligible(&fib_mir),
        "__o17_fib must be eligible for fast_self:\n{fib_mir}"
    );
    let cjs_fib_mir = inspect(&mut def, "__o17_cjs_fib");
    assert!(
        boa_mir::lower::is_fast_self_eligible(&cjs_fib_mir),
        "__o17_cjs_fib must be eligible for fast_self:\n{cjs_fib_mir}"
    );

    let map_mir = inspect(&mut def, "__o17_new_map_hot");
    let new_map_calls = map_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                map_mir.insts[iid].op,
                boa_mir::Op::CallRuntime(boa_jit_abi::RuntimeFn::NewMap, _)
            )
        })
        .count();
    let inline_map_allocs = map_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| matches!(map_mir.insts[iid].op, boa_mir::Op::Allocate(_, 5)))
        .count();
    assert_eq!(
        new_map_calls, 0,
        "__o17_new_map_hot must inline `new Map()` via TLAB Op::Allocate"
    );
    assert!(
        inline_map_allocs >= 1,
        "__o17_new_map_hot must emit Op::Allocate(_, 5) for `new Map()`"
    );

    let ma_mir = inspect(&mut def, "__o17_match_all");
    let has_iter_step = ma_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .any(|&iid| {
            matches!(
                ma_mir.insts[iid].op,
                boa_mir::Op::CallRuntime(boa_jit_abi::RuntimeFn::IterStep, _)
            )
        });
    assert!(
        has_iter_step,
        "__o17_match_all must compile generic for-of with RuntimeFn::IterStep"
    );

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o17 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o17 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o18_native_call_tlab_arrays_poly_sort_and_stencil_disp() {
    let script = r#"
        'use strict';

        // 1. Deep native T2-to-T2 mutual/tree recursion, megamorphic virtual dispatch (>4 shapes
        //    forcing CallJs through the native trampoline), TLAB sharing across frames, GC,
        //    mid-chain deopt, Error.stack accuracy, external-RC string return, and >48 deep recursion.
        class T0 { constructor(v) { this.v = v; this.a = 1; } run(x) { return this.v + x; } }
        class T1 { constructor(v) { this.v = v; this.b = 2; } run(x) { return this.v * 2 + x; } }
        class T2 { constructor(v) { this.v = v; this.c = 3; } run(x) { return this.v + x + 3; } }
        class T3 { constructor(v) { this.v = v; this.d = 4; } run(x) { return this.v + x + 4; } }
        class T4 { constructor(v) { this.v = v; this.e = 5; } run(x) { return this.v + x + 5; } }

        const dispatchTargets = [new T0(1), new T1(2), new T2(3), new T3(4), new T4(5)];
        function callVirt(obj, x) {
            return obj.run(x);
        }
        function allocNode(d, k) {
            if (d <= 0) return { val: k, left: null, right: null };
            return { val: k, left: allocNode(d - 1, k + 1), right: allocNode(d - 1, k + 2) };
        }
        function sumTree(n) {
            if (n === null) return 0;
            return n.val + sumTree(n.left) + sumTree(n.right);
        }
        function deepMutualA(n, acc) {
            if (n <= 0) return acc;
            return deepMutualB(n - 1, acc + 1);
        }
        function deepMutualB(n, acc) {
            if (n <= 0) return acc;
            return deepMutualA(n - 1, acc + 2);
        }

        // Captured closure env through native T2 call trampoline.
        const closureBias = 17;
        function withClosure(x) { return x + closureBias; }
        function callClosure(x) { return withClosure(x) + withClosure(x + 1); }

        // External-RC long string returned across native T2-to-T2 call.
        const longSeed = '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef';
        function makeLongRc(k) { return longSeed + longSeed + k; }
        function wrapLongRc(k) { return makeLongRc(k).length; }

        // Mid-chain deopt & exception + Error.stack capture through 2-hop native T2 trampoline.
        // Dispatch through a 5-function table so `middleNativeFrame` is never inlined into
        // `outerNativeFrame` and genuinely traverses `NativeT2Link` + `NativeShadowSyncGuard`.
        function innerMaybeDeopt(x, mode) {
            if (mode === 1) {
                const err = new Error('boom');
                return err.stack.indexOf('innerMaybeDeopt') >= 0
                    && err.stack.indexOf('middleNativeFrame') >= 0
                    && err.stack.indexOf('outerNativeFrame') >= 0 ? 111 : err.stack;
            }
            if (mode === 2) throw new RangeError('native-throw');
            return x + 1;
        }
        function middleAlt1(x, mode) { return innerMaybeDeopt(x, mode); }
        function middleAlt2(x, mode) { return innerMaybeDeopt(x, mode); }
        function middleAlt3(x, mode) { return innerMaybeDeopt(x, mode); }
        function middleAlt4(x, mode) { return innerMaybeDeopt(x, mode); }
        function middleNativeFrame(x, mode) { return innerMaybeDeopt(x, mode); }
        const midTable = [middleNativeFrame, middleAlt1, middleAlt2, middleAlt3, middleAlt4];
        function outerNativeFrame(x, mode, pick) { return midTable[pick](x, mode); }

        // 2. Empty array TLAB push, `[x]` PushValueToArray, `arr.length = 0` + reuse push, and edge cases.
        function __o18_tlab_arrays(n) {
            let sum = 0;
            const reused = [];
            for (let i = 0; i < n; i++) {
                const a = [];
                a.push(i);
                a.push(i + 1);
                const b = [i * 2];
                reused.push({ v: i });
                reused.push({ v: i + 1 });
                sum += a[0] + a[1] + b[0] + reused.length + reused[0].v;
                reused.length = 0;
            }
            return sum;
        }

        // Edge cases for `arr.length = 0` & `push`: non-extensible / RC elements / non-zero shrink.
        function clearArr(a, len) { a.length = len; return a.length; }
        function pushOne(a, v) { return a.push(v); }

        // 3. Stencil Float64Array indexing (`x[idx - 1] + x[idx + 1]`) for disp folding.
        function __o18_stencil(arr, n) {
            let acc = 0;
            for (let i = 1; i < n - 1; i++) {
                arr[i] = (arr[i - 1] + arr[i + 1]) * 0.5;
                acc += arr[i];
            }
            return acc;
        }

        let virtAcc = 0;
        let treeAcc = 0;
        let clsAcc = 0;
        let rcLen = 0;
        let stackOk = 0;
        let caughtMsg = '';
        for (let i = 0; i < 40; i++) {
            virtAcc += callVirt(dispatchTargets[i % 5], i);
            clsAcc += callClosure(i);
            rcLen = wrapLongRc(i);
            stackOk += outerNativeFrame(i, 0, i % 5);
        }
        for (let i = 0; i < 25; i++) {
            treeAcc += sumTree(allocNode(5, i));
        }
        // Warm `middleNativeFrame` itself past T2 threshold so both hops execute via native trampoline.
        for (let i = 0; i < 30; i++) stackOk += outerNativeFrame(i, 0, 0);
        // Exceed MAX_T2_NATIVE_DEPTH (48) to verify seamless fallback to flat VM stack.
        let deepRes = 0;
        for (let i = 0; i < 25; i++) deepRes = deepMutualA(80, i);
        // Trigger mid-chain type-change deopt, Error.stack capture, and exception unwinding.
        const deoptStr = outerNativeFrame('abc', 0, 0);
        const stackCheck = outerNativeFrame(1, 1, 0);
        try {
            outerNativeFrame(1, 2, 0);
        } catch (e) {
            caughtMsg = e.name + ':' + e.message + ':' + (e.stack.indexOf('middleNativeFrame') >= 0);
        }

        let arrAcc = 0;
        for (let i = 0; i < 30; i++) arrAcc += __o18_tlab_arrays(20);
        const rcArr = [longSeed + 'a', longSeed + 'b'];
        for (let i = 0; i < 30; i++) {
            const tmp = [1, 2, 3];
            clearArr(tmp, 0);
            pushOne(tmp, 9);
            clearArr(tmp, 1);
        }
        const clearedRc = clearArr(rcArr, 0);
        let frozenErr = false;
        try {
            pushOne(Object.freeze([]), 1);
        } catch (_) {
            frozenErr = true;
        }

        const f64 = new Float64Array(32);
        for (let i = 0; i < 32; i++) f64[i] = i + 1;
        let stenAcc = 0;
        for (let r = 0; r < 30; r++) stenAcc += __o18_stencil(f64, 32);

        globalThis.__o18_tlab_arrays = __o18_tlab_arrays;
        [
            virtAcc,
            treeAcc,
            clsAcc,
            rcLen,
            deepRes,
            stackOk,
            deoptStr,
            stackCheck,
            caughtMsg,
            arrAcc,
            clearedRc,
            frozenErr,
            Math.round(stenAcc * 100),
        ].join('|');
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o18 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o18 eval");
    assert_eq!(got_def, expected);

    // Verify MIR: `__o18_tlab_arrays` emits `Op::AllocElements` for inline TLAB array backing.
    let fobj = def
        .global_object()
        .get(crate::JsString::from("__o18_tlab_arrays"), &mut def)
        .expect("get __o18_tlab_arrays")
        .as_object()
        .expect("fn object");
    let (cb, _, _) =
        crate::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("inline info");
    let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
    let mir = crate::vm::opt::debug_optimized_mir(&mut def, &cb, fb)
        .expect("debug_optimized_mir must succeed");
    let elem_allocs = mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| matches!(mir.insts[iid].op, boa_mir::Op::AllocElements(_, _)))
        .count();
    assert!(
        elem_allocs >= 2,
        "__o18_tlab_arrays must emit inline Op::AllocElements for empty push and array literal"
    );

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o18 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o18 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o19_deep_ctor_inline_and_loop_exit_nullable_sra() {
    let script = r#"
        'use strict';

        class Vec3 {
            constructor(x, y, z) { this.x = x; this.y = y; this.z = z; }
            add(o) { return new Vec3(this.x + o.x, this.y + o.y, this.z + o.z); }
            scale(s) { return new Vec3(this.x * s, this.y * s, this.z * s); }
            dot(o) { return this.x * o.x + this.y * o.y + this.z * o.z; }
        }
        class Hit {
            constructor(t, p) { this.t = t; this.p = p; }
        }
        class Sphere {
            constructor(cx, cy, cz, r) { this.center = new Vec3(cx, cy, cz); this.r = r; }
            intersect(ox, oy, oz, dx, dy, dz) {
                const oc = new Vec3(ox - this.center.x, oy - this.center.y, oz - this.center.z);
                const b = oc.dot(new Vec3(dx, dy, dz));
                const c = oc.dot(oc) - this.r * this.r;
                const disc = b * b - c;
                if (disc < 0) return null;
                const t = -b - Math.sqrt(disc);
                if (t <= 0) return null;
                return new Hit(t, new Vec3(ox + dx * t, oy + dy * t, oz + dz * t));
            }
        }

        // 1. Loop-carried immutable object with conditional merge back-edge + post-loop `return`.
        function __o19_accum_color(n) {
            let color = new Vec3(0, 0, 0);
            for (let i = 0; i < n; i++) {
                if ((i & 1) === 0) {
                    color = color.add(new Vec3(i * 0.25, i * 0.5, 1.0));
                }
            }
            return color;
        }

        // 2. Nullable loop phi (`let closest = null`) + deep pure-data ctor inlining + exit return.
        function __o19_find_closest(spheres, ox, oy, oz, dx, dy, dz) {
            let closest = null;
            let bestT = 1e9;
            for (let i = 0; i < spheres.length; i++) {
                const hit = spheres[i].intersect(ox, oy, oz, dx, dy, dz);
                if (hit !== null && hit.t < bestT) {
                    bestT = hit.t;
                    closest = hit;
                }
            }
            return closest;
        }

        // 3. Outer caller consuming `__o19_accum_color` and `__o19_find_closest` (also verifying
        //    null exit path when ray misses every sphere).
        function runAll(spheres) {
            let acc = 0;
            for (let k = 0; k < 20; k++) {
                const c = __o19_accum_color(8);
                acc += c.x + c.y + c.z;
                const h1 = __o19_find_closest(spheres, 0, 0, 0, 0, 0, 1);
                if (h1 !== null) acc += h1.t + h1.p.z;
                const h2 = __o19_find_closest(spheres, 0, 100, 0, 0, 1, 0);
                if (h2 !== null) acc += 9999;
            }
            return Math.round(acc * 1000);
        }

        const spheres = [
            new Sphere(0, 0, 10, 2),
            new Sphere(0, 0, 5, 1),
            new Sphere(5, 0, 7, 1),
        ];
        // Warm constructors & helpers before compiling outer functions.
        for (let i = 0; i < 30; i++) {
            __o19_accum_color(6);
            __o19_find_closest(spheres, 0, 0, 0, 0, 0, 1);
        }
        const total = runAll(spheres);
        globalThis.__o19_accum_color = __o19_accum_color;
        globalThis.__o19_find_closest = __o19_find_closest;
        String(total);
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o19 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o19 eval");
    assert_eq!(got_def, expected);

    // Verify MIR: `__o19_accum_color` has at most 1 `Op::Allocate` (the single lazy exit
    // materialization, 0 inside the loop) and `__o19_find_closest` inlines `Vec3`/`Hit` ctors.
    let inspect = |ctx: &mut Context, name: &str| -> boa_mir::Func {
        let fobj = ctx
            .global_object()
            .get(crate::JsString::from(name), ctx)
            .expect("get fn")
            .as_object()
            .expect("fn object");
        let (cb, _, _) =
            crate::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("inline info");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
        crate::vm::opt::debug_optimized_mir_with_self(ctx, &cb, fb, Some(fobj.cell_ptr()))
            .expect("debug_optimized_mir_with_self must succeed")
    };

    let color_mir = inspect(&mut def, "__o19_accum_color");
    let color_allocs = color_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| matches!(color_mir.insts[iid].op, boa_mir::Op::Allocate(_, _)))
        .count();
    assert!(
        color_allocs <= 1,
        "__o19_accum_color must eliminate loop-body Vec3 allocations leaving <= 1 exit allocation (got {color_allocs})"
    );

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o19 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o19 eval");
    assert_eq!(got_stress, expected);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn t2_o20_fast_call_no_overflow_checked_store_and_poly_group() {
    use crate::vm::TierMode;

    let script = r#"
        globalThis.gFactor = 7;

        class Base {
            constructor(a, b) {
                this.a = a;
                this.b = b;
                this.tag = 0;
            }
            // Shared medium-sized inherited method (>48 bytes) across multiple subclasses.
            compute(x, y) {
                let s = this.a * x + this.b * y + gFactor;
                if (s > 100) {
                    s = s - 17;
                } else {
                    s = s + 13;
                }
                this.tag = (s & 1023);
                return s + this.tag;
            }
            superStep(k) {
                return this.a + k * gFactor;
            }
        }
        class Sub1 extends Base {
            constructor(a, b, c) {
                super(a, b);
                this.c = c;
            }
            superStep(k) {
                return super.superStep(k) + this.c;
            }
        }
        class Sub2 extends Base {
            constructor(a, b, d) {
                super(a, b);
                this.d = d;
            }
        }
        class Sub3 extends Base {
            constructor(a, b, e) {
                super(a, b);
                this.e = e;
            }
        }

        // O20-4: polymorphic method call with OwnFixedLoad field argument + shared-body grouping.
        function __o20_poly_caller(list, argHolder) {
            let acc = 0;
            for (let i = 0; i < list.length; i++) {
                acc += list[i].compute(argHolder.x, argHolder.y);
            }
            return acc;
        }

        // O20-1: super.method() + global dict load (`gFactor`) must stay OPT_FAST_OK.
        function __o20_super_caller(s1) {
            let acc = 0;
            for (let i = 0; i < 16; i++) {
                acc += s1.superStep(i);
            }
            return acc;
        }

        // O20-2: NoOverflow displacement folding vs explicit `(x + k) | 0` wrap semantics.
        function __o20_stencil(arr, n) {
            let sum = 0;
            for (let i = 1; i < n - 1; i++) {
                arr[i] = 0.25 * (arr[i - 1] + arr[i + 1]) + 0.5 * arr[i];
                sum += arr[i];
            }
            return sum;
        }
        function __o20_wrap_edge(arr, idx) {
            const wrapped = (idx + (-1)) | 0;
            return wrapped < 0 ? wrapped : arr[wrapped];
        }

        // O20-3: StoreFieldChecked degrades to pure StoreField for scalars & handles external RC strings.
        function __o20_store_scalar(o, n) {
            for (let i = 0; i < n; i++) {
                o.a = i;
                o.b = i + 1;
            }
            return o.a + o.b;
        }
        function __o20_store_rc(o, s1, s2, n) {
            for (let i = 0; i < n; i++) {
                o.tag = (i & 1) === 0 ? s1 : s2;
            }
            return o.tag.length;
        }

        const list = [
            new Base(1, 2),
            new Sub1(2, 3, 4),
            new Sub2(3, 4, 5),
            new Sub3(4, 5, 6),
        ];
        const holder = { x: 3, y: 5 };
        const s1 = new Sub1(10, 20, 30);
        const buf = new Float64Array(32);
        for (let i = 0; i < buf.length; i++) buf[i] = i * 0.5;
        const longA = "a".repeat(120);
        const longB = "b".repeat(140);

        let total = 0;
        for (let r = 0; r < 60; r++) {
            total += __o20_poly_caller(list, holder);
            total += __o20_super_caller(s1);
            total += Math.round(__o20_stencil(buf, 32) * 100);
            total += __o20_store_scalar(list[0], 10);
            total += __o20_store_rc(list[1], longA, longB, 8);
        }
        const wrapCheck = __o20_wrap_edge(buf, -2147483648);
        globalThis.__o20_poly_caller = __o20_poly_caller;
        globalThis.__o20_super_caller = __o20_super_caller;
        globalThis.__o20_store_scalar = __o20_store_scalar;
        globalThis.__o20_sub1_step = Sub1.prototype.superStep;
        globalThis.__o20_base_compute = Base.prototype.compute;
        globalThis.__o20_s1 = s1;
        String(total) + ":" + String(wrapCheck);
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o20 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o20 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // O20-1: verify `Sub1.prototype.superStep` (uses `super` + global `gFactor`) has `OPT_FAST_OK`.
    for fn_name in ["__o20_sub1_step", "__o20_base_compute"] {
        let fobj = def
            .global_object()
            .get(crate::JsString::from(fn_name), &mut def)
            .expect(fn_name)
            .as_object()
            .expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        let opt_cell = crate::vm::feedback::FeedbackVector::optimized_code(fb).expect("opt_code");
        // SAFETY: `opt_cell` is a live `OptCode` cell rooted by `fb`.
        let flags = unsafe {
            crate::vm::opt::code::OptCode::from_cell(opt_cell)
                .fast
                .flags
        };
        assert_ne!(
            flags & crate::vm::opt::code::OPT_FAST_OK,
            0,
            "{fn_name} must unlock OPT_FAST_OK (flags={flags:#x})"
        );
    }

    // O20-1 soundness: adding a new global lexical binding resizes `GlobalEnvironment::bindings`
    // and invalidates `bindings_len_validity`, so subsequent calls must deopt & observe shadowing.
    let shadow_script = r#"
        let gFactor = 100;
        __o20_super_caller(__o20_s1);
    "#;
    let expected_shadow = interp
        .eval(Source::from_bytes(shadow_script))
        .expect("t0 o20 shadow");
    let got_shadow = def
        .eval(Source::from_bytes(shadow_script))
        .expect("default o20 shadow");
    assert_eq!(got_shadow, expected_shadow);

    // O20-3: `__o20_store_scalar` stores only Int32 values into fields previously written with Int32,
    // so after warming `escape.rs` / `StoreFieldChecked` leaves zero `TestNotRc`/`StoreFieldRc`.
    let scalar_fobj = def
        .global_object()
        .get(crate::JsString::from("__o20_store_scalar"), &mut def)
        .expect("scalar fn")
        .as_object()
        .expect("fn obj");
    let (cb, _, _) =
        crate::object::cell::cell_function_inline_info(scalar_fobj.cell_ptr()).expect("cb");
    let fb = crate::object::cell::cell_function_feedback_cell(scalar_fobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
    let scalar_mir = crate::vm::opt::debug_optimized_mir_with_self(
        &mut def,
        &cb,
        fb,
        Some(scalar_fobj.cell_ptr()),
    )
    .expect("mir");
    let legacy_diamonds = scalar_mir
        .blocks
        .iter_enumerated()
        .flat_map(|(_, b)| b.insts.iter())
        .filter(|&&iid| {
            matches!(
                scalar_mir.insts[iid].op,
                boa_mir::Op::TestNotRc(..) | boa_mir::Op::StoreFieldRc(..)
            )
        })
        .count();
    assert_eq!(
        legacy_diamonds, 0,
        "__o20_store_scalar must not emit legacy TestNotRc/StoreFieldRc diamond CFG"
    );

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o20 eval");
    assert_eq!(got_eager, expected);
    let got_eager_shadow = eager
        .eval(Source::from_bytes(shadow_script))
        .expect("eager moving-gc o20 shadow");
    assert_eq!(got_eager_shadow, expected_shadow);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o20 eval");
    assert_eq!(got_stress, expected);
    let got_stress_shadow = stress
        .eval(Source::from_bytes(shadow_script))
        .expect("stress o20 shadow");
    assert_eq!(got_stress_shadow, expected_shadow);
}

#[test]
fn t2_o21_fast_reg_sort_closure_regex_split_join_hash_and_map_entry_for_of() {
    let script = r##"
        // 1. O21-A: FastReg comparator + zero-copy in-place stable merge sort (incl. mid-sort deopt).
        function testSort() {
            const arr = new Array(1500);
            let s = 12345;
            for (let i = 0; i < arr.length; i++) {
                s = (s * 1103515245 + 12345) & 0x7fffffff;
                arr[i] = (s % 401) - 200;
            }
            const cmp = (a, b) => a - b;
            arr.sort(cmp);
            let acc = 0;
            for (let i = 1; i < arr.length; i++) {
                if (arr[i] < arr[i - 1]) return -999;
                acc += arr[i] * ((i & 7) + 1);
            }
            // Mid-sort deopt when comparator flips to floating/side-effecting mode.
            let flips = 0;
            const deoptArr = [9, 3, 7, 1, 8, 2, 6, 4, 5, 0, 12, 11, 10, -5, -1, 15, 14, 13, 19, 18,
                              17, 16, 25, 24, 23, 22, 21, 20, 31, 30, 29, 28, 27, 26, 35, 34, 33, 32];
            deoptArr.sort((a, b) => {
                flips++;
                if (flips === 40) return (a - b) + 0.5 - 0.5;
                return a - b;
            });
            for (let i = 1; i < deoptArr.length; i++) {
                if (deoptArr[i] < deoptArr[i - 1]) return -888;
            }
            globalThis.__o21_sort_cmp = cmp;
            return acc + deoptArr[0] + deoptArr[deoptArr.length - 1];
        }

        // 2. O21-A: FastReg map/filter/reduce chain with >= 1024 direct ElementsCell allocation
        // and dynamic Int32 -> Float64 / Object kind transitions.
        function testClosure(scale) {
            const data = new Array(1200);
            for (let i = 0; i < data.length; i++) data[i] = i;
            const mapFn = (v) => v * scale + 1;
            const fltFn = (v) => (v & 3) === 0;
            const redFn = (acc, v) => acc + v;
            const res = data.map(mapFn).filter(fltFn).reduce(redFn, 0);
            const mixed = data.map((v) => (v === 1050 ? v + 0.5 : v));
            const objs = data.map((v) => (v === 1100 ? { n: v } : v));
            globalThis.__o21_map_fn = mapFn;
            return res + Math.round(mixed[1050] * 10) + objs[1100].n;
        }

        // 3. O21-B: RegExp literal replace (Latin-1 incl. non-ASCII 0xE9, global + single + zero-width),
        // dead-value matchAll & live-value matchAll.
        function testRegex() {
            const hay = "caf\u00e9 123 foo 4567 bar 89 baz 01234";
            const r1 = hay.replace(/\d+/g, "D");
            const r2 = hay.replace(/\d+/, "X");
            const r3 = "abc".replace(/\d+/g, "Z");
            const r4 = "ab".replace(/(?:)/g, "|");
            const re = /[a-z]+/g;
            let deadCnt = 0;
            for (const _ of "alpha beta gamma delta epsilon".matchAll(re)) {
                deadCnt++;
            }
            let liveLen = 0;
            for (const m of "alpha beta gamma delta".matchAll(/[a-z]+/g)) {
                liveLen += m[0].length;
            }
            return r1 + "#" + r2 + "#" + r3 + "#" + r4 + "#" + deadCnt + "#" + liveLen;
        }

        // 4. O21-B: Single-byte Latin-1 split into nursery StringCells + Latin-1 join builder.
        function testSplitJoin() {
            const parts = [];
            for (let i = 0; i < 600; i++) parts.push("caf\u00e9_" + i);
            const s = parts.join("a");
            const split = s.split("a");
            const rejoined = split.join("-");
            const edge = "a,,b,".split(",").join("|");
            const longSeg = "x".repeat(300) + "," + "y".repeat(300);
            const longSplit = longSeg.split(",");
            return split.length + ":" + rejoined.length + ":" + edge + ":" + longSplit[0].length + ":" + longSplit[1].length;
        }

        // 5. O21-C: StringCell 31-bit hash parity with JsString, Map/Set raw ops, and T2 `for (const [k, v] of m)`.
        function __o21_map_sum_val(m) {
            let sum = 0;
            for (const [k, v] of m) {
                sum += v;
            }
            return sum;
        }
        function __o21_map_sum_key(m) {
            let len = 0;
            for (const [k, v] of m) {
                len += k.length;
            }
            return len;
        }
        function testMapSet() {
            const m = new Map();
            const s = new Set();
            for (let i = 0; i < 400; i++) {
                const k = "k" + i;
                m.set(k, i);
                s.add(k);
                s.add(i);
            }
            // Verify lookup parity between freshly constructed nursery StringCells and literal/sliced JsStrings.
            const longKey = "long_prefix_".repeat(30) + "end";
            m.set(longKey, 777);
            s.add(longKey);
            const utf16Key = "key_\u4e2d\u6587";
            m.set(utf16Key, 888);
            for (let i = 0; i < 400; i += 2) {
                m.delete("k" + i);
                s.delete(i);
            }
            let sumV = 0;
            let sumK = 0;
            for (let r = 0; r < 60; r++) {
                sumV += __o21_map_sum_val(m);
                sumK += __o21_map_sum_key(m);
            }
            // Non-Map iterable falling back cleanly via ITER_STEP_DEOPT_BITS -> loop_pc.
            const pairs = [[1, 10], [2, 20], [3, 30]];
            const nonMapSum = __o21_map_sum_val(pairs);
            let badThrew = 0;
            try {
                __o21_map_sum_val([123]);
            } catch (e) {
                if (e instanceof TypeError) badThrew = 1;
            }
            // Re-warm on `Map` after intentional non-Map deopt so T2 re-installs cleanly.
            for (let r = 0; r < 30; r++) {
                sumV += __o21_map_sum_val(m);
            }
            globalThis.__o21_map_sum_val = __o21_map_sum_val;
            globalThis.__o21_map_ref = m;
            return (
                sumV
                + ":" + sumK
                + ":" + nonMapSum
                + ":" + badThrew
                + ":" + m.get("k1")
                + ":" + m.get(longKey)
                + ":" + m.get(utf16Key)
                + ":" + s.has(longKey)
                + ":" + s.size
            );
        }

        let rSort = 0;
        let rCls = 0;
        let rReg = "";
        let rSj = "";
        for (let i = 0; i < 40; i++) {
            rSort = testSort();
            rCls = testClosure(3);
            rReg = testRegex();
            rSj = testSplitJoin();
        }
        const rMs = testMapSet();
        rSort + "|" + rCls + "|" + rReg + "|" + rSj + "|" + rMs;
    "##;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o21 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o21 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Verify `fast_reg_entry` compiled for comparator and closure callback, and `__o21_map_sum_val` compiled to T2.
    for fn_name in ["__o21_sort_cmp", "__o21_map_fn"] {
        let fobj = def
            .global_object()
            .get(crate::JsString::from(fn_name), &mut def)
            .expect(fn_name)
            .as_object()
            .expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        let opt_cell =
            crate::vm::feedback::FeedbackVector::optimized_code(fb).unwrap_or_else(|| {
                panic!(
                    "{fn_name} missing opt_code (flags={:#x}, inv={})",
                    crate::vm::feedback::FeedbackVector::flags(fb),
                    crate::vm::feedback::FeedbackVector::invocation_count(fb),
                )
            });
        // SAFETY: `opt_cell` is a live `OptCode` cell rooted by `fb`.
        let has_fast_reg =
            unsafe { crate::vm::opt::code::OptCode::from_cell(opt_cell).fast_reg_entry != 0 };
        assert!(has_fast_reg, "{fn_name} must compile a FastReg entry");
    }
    {
        let fobj = def
            .global_object()
            .get(crate::JsString::from("__o21_map_sum_val"), &mut def)
            .expect("map_sum_val")
            .as_object()
            .expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        if crate::vm::feedback::FeedbackVector::optimized_code(fb).is_none() {
            let (cb, _, _) =
                crate::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("cb");
            panic!(
                "__o21_map_sum_val must compile to T2 OptCode (flags={:#x}, inv={})\n{}",
                crate::vm::feedback::FeedbackVector::flags(fb),
                crate::vm::feedback::FeedbackVector::invocation_count(fb),
                &*cb,
            );
        }
    }

    // Protector invalidation soundness: patching `Array.prototype[Symbol.iterator]` must deopt
    // `__o21_map_sum_val` and observe custom destructuring on Map entry arrays!
    let proto_script = r#"
        let calls = 0;
        const orig = Array.prototype[Symbol.iterator];
        Array.prototype[Symbol.iterator] = function() {
            calls++;
            return orig.call(this);
        };
        const m2 = new Map([["a", 10], ["b", 20]]);
        const s = __o21_map_sum_val(m2);
        Array.prototype[Symbol.iterator] = orig;
        s + ":" + calls;
    "#;
    let expected_proto = interp
        .eval(Source::from_bytes(proto_script))
        .expect("t0 o21 proto");
    let got_proto = def
        .eval(Source::from_bytes(proto_script))
        .expect("default o21 proto");
    assert_eq!(got_proto, expected_proto);

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o21 eval");
    assert_eq!(got_eager, expected);
    let got_eager_proto = eager
        .eval(Source::from_bytes(proto_script))
        .expect("eager moving-gc o21 proto");
    assert_eq!(got_eager_proto, expected_proto);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o21 eval");
    assert_eq!(got_stress, expected);
    let got_stress_proto = stress
        .eval(Source::from_bytes(proto_script))
        .expect("stress o21 proto");
    assert_eq!(got_stress_proto, expected_proto);
}

#[test]
fn t2_o22_thin_wb_cross_tlab_young_branchless_push_and_direct_concat() {
    let script = r##"
        // 1. Cross-TLAB young-set retention + non-GC diamond intersection: `parent` allocated
        // before `child` and a non-GC `if/else` branch, then `parent.child = child` omits its
        // write barrier on the fast path while `dirty_live_t2_objects_after_gc` protects GC.
        function __o22_build_pair(i) {
            const tag = "k" + i;
            const parent = { id: i, child: null, sibling: null, label: "" };
            const child = { val: i * 2, tag };
            const sibling = { val: i * 3, tag };
            if ((i & 1) === 0) {
                parent.id = i + 1;
            } else {
                parent.id = i + 2;
            }
            parent.child = child;
            parent.sibling = sibling;
            parent.label = "node-" + i + "-" + child.tag + "-end";
            return parent;
        }

        // 2. Old->old edge filtering (`mark_dirty_edge`) + compact Immix WB under heavy churn.
        function makeNode(k) {
            return { k, left: null, right: null };
        }
        function rotateTree(root, rounds) {
            let cur = root;
            for (let r = 0; r < rounds; r++) {
                const l = cur.left;
                if (l !== null) {
                    cur.left = l.right;
                    l.right = cur;
                    cur = l;
                }
                const rr = cur.right;
                if (rr !== null) {
                    cur.right = rr.left;
                    rr.left = cur;
                    cur = rr;
                }
            }
            return cur;
        }

        // 3. Branchless `TestDenseStore`/`GuardDenseStore` across Int32/Float64/Object/StringCell/LongString.
        function pushMixed(n) {
            const ints = [];
            const objs = [];
            const strs = [];
            const longStr = "L".repeat(300);
            for (let i = 0; i < n; i++) {
                ints.push(i);
                objs.push({ v: i, s: "k" + i });
                strs.push((i & 15) === 0 ? longStr : ("p" + i + "_" + (i & 7)));
            }
            // Also widen PackedInt32 -> PackedNumber -> PackedAny cleanly via slow path.
            ints.push(1.5);
            ints.push("tail");
            let s = 0;
            for (const o of objs) {
                s += o.v + o.s.length;
            }
            return ints.length + objs.length + strs.length + s + strs[0].length + strs[1].length;
        }

        // 4. Nursery `StringCell` kept live across repeated allocations (tests String stack_map!).
        function stringAcrossAlloc(n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                const liveStr = "live_" + i;
                const liveChain = "c_" + i + "_" + (i * 3);
                const trash = { a: { b: i }, c: [i, i + 1, i + 2, i + 3] };
                acc += liveStr.length + liveChain.length + trash.a.b + trash.c[2];
            }
            return acc;
        }

        // Build a long-lived tree first, then churn allocations so nodes promote to old-gen,
        // then rotate old->old edges and also link young nodes into old nodes.
        let root = makeNode(0);
        let tail = root;
        for (let i = 1; i < 64; i++) {
            const n = makeNode(i);
            if ((i & 1) === 0) {
                tail.left = n;
            } else {
                tail.right = n;
            }
            tail = n;
        }

        let checksum = 0;
        const keep = [];
        for (let i = 0; i < 600; i++) {
            const p = __o22_build_pair(i);
            checksum += p.id + p.child.val + p.sibling.val + p.label.length;
            if ((i & 7) === 0) keep.push(p);
        }
        root = rotateTree(root, 400);
        // Old-to-young link after promotion must survive subsequent allocations/GC.
        root.left = makeNode(9999);
        for (let r = 0; r < 12; r++) {
            checksum += pushMixed(120);
            checksum += stringAcrossAlloc(150);
        }
        let keepCheck = 0;
        for (const p of keep) {
            keepCheck += p.child.val + p.sibling.val + p.label.length;
        }
        globalThis.__o22_build_pair = __o22_build_pair;
        checksum + ":" + keepCheck + ":" + root.k + ":" + root.left.k;
    "##;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o22 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o22 eval");
    assert_eq!(got_def, expected);

    // Verify O22-2: `__o22_build_pair` eliminates write barriers on `parent.child = child` and
    // `parent.arr = arr` even though `child` and `arr` are allocated AFTER `parent`.
    let pair_fobj = def
        .global_object()
        .get(crate::JsString::from("__o22_build_pair"), &mut def)
        .expect("pair fn")
        .as_object()
        .expect("fn obj");
    let (cb, _, _) =
        crate::object::cell::cell_function_inline_info(pair_fobj.cell_ptr()).expect("cb");
    let fb = crate::object::cell::cell_function_feedback_cell(pair_fobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector());
    let mir = crate::vm::opt::debug_optimized_mir_with_self(
        &mut def,
        &cb,
        fb,
        Some(pair_fobj.cell_ptr()),
    )
    .expect("mir");
    // Only `parent.label = ...` (after `CallRuntime(AddChain)`) may retain a write barrier;
    // `parent.child = child` and `parent.arr = arr` (separated only by `Allocate`/`AllocElements`)
    // must have `wb == false`!
    let wb_stores: Vec<String> = mir
        .blocks
        .iter_enumerated()
        .flat_map(|(bid, b)| b.insts.iter().map(move |&iid| (bid, iid)))
        .filter(|&(_, iid)| {
            matches!(
                mir.insts[iid].op,
                boa_mir::Op::StoreField(_, _, _, _, true)
                    | boa_mir::Op::StoreFieldChecked(_, _, _, true, _)
            )
        })
        .map(|(bid, iid)| format!("{bid:?}:{iid:?}: {:?}", mir.insts[iid].op))
        .collect();
    assert!(
        wb_stores.len() <= 1,
        "expected <= 1 write-barriered store in __o22_build_pair (only post-AddChain label), found {}:\n{}",
        wb_stores.len(),
        wb_stores.join("\n"),
    );

    // Moving-GC strict (`move_all` + `verify`) + `T2Eager` stress test!
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o22 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o22 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn t2_o23_lcg_toint32_holey_sort_has_rc_store_regexp_unroll_and_scaled_bce() {
    let script = r#"
        // 1. LCG `|f| < 2^63` bit-op range + exact ECMA-262 ToInt32 boundary (`2^63 + 2048`, NaN, Inf).
        function lcgFill(n) {
            const a = new Array(n);
            let x = 12345;
            for (let i = 0; i < a.length; i++) {
                x = (x * 1103515245 + 12345) & 0x7fffffff;
                a[i] = x;
            }
            return a;
        }
        function bitBoundary(v) {
            return v & 0x7fffffff;
        }
        let lcgSum = 0;
        for (let r = 0; r < 6; r++) {
            const arr = lcgFill(256);
            arr.sort((p, q) => p - q);
            lcgSum = (lcgSum + arr[0] + arr[127] + arr[255]) | 0;
        }
        let bbAcc = 0;
        for (let i = 0; i < 30; i++) {
            bbAcc = (bbAcc + bitBoundary(12345.9 * 1103515245)) | 0;
        }
        // `2^63 + 2048` has low 32 bits == 2048 (must deopt cleanly and NOT saturate).
        const bigBoundary = bitBoundary(9223372036854775808.0 + 2048.0);
        const negBigBoundary = bitBoundary(-(9223372036854775808.0 + 2048.0));
        const nanBoundary = bitBoundary(NaN);
        const infBoundary = bitBoundary(Infinity);

        // 2. Holey arrays with real holes + `undefined` must sort per ECMA-262 spec.
        const holey = new Array(6);
        holey[0] = 30;
        holey[2] = undefined;
        holey[4] = 10;
        holey[5] = 20;
        holey.sort((p, q) => p - q);
        const holeyCheck =
            holey[0] === 10 &&
            holey[1] === 20 &&
            holey[2] === 30 &&
            holey[3] === undefined &&
            !(4 in holey) &&
            !(5 in holey);

        // 3. Hoisted `fast_reg` map/filter/reduce over pre-sized `new Array(N)` + HAS_RC store/push.
        function mapFilterReduce(n) {
            const vals = new Array(n);
            for (let i = 0; i < vals.length; i++) vals[i] = i;
            const scale = 3;
            return vals
                .map((v) => v * scale + 1)
                .filter((v) => (v & 3) === 0)
                .reduce((acc, v) => acc + v, 0);
        }
        let mfrSum = 0;
        for (let r = 0; r < 4; r++) mfrSum += mapFilterReduce(1200);

        function rcOverwriteAndPush() {
            const arr = [];
            for (let i = 0; i < 64; i++) arr.push("str_" + i + "_long_external_payload");
            for (let i = 0; i < 32; i++) arr[i] = i * 2;
            arr.push("tail");
            return arr[0] + arr[31] + arr[64].length;
        }
        let rcSum = 0;
        for (let r = 0; r < 25; r++) rcSum += rcOverwriteAndPush();

        // 4. `StoreRegexp` inside T2-compiled function with dead-value `matchAll` loop.
        function countRegexMatches(s) {
            let c = 0;
            for (const m of s.matchAll(/(\w+)@(\w+)\.com/g)) c++;
            c += s.replace(/\d{4}-\d\d-\d+/g, "D").length;
            return c;
        }
        let reText = "";
        for (let i = 0; i < 40; i++) reText += "u" + i + "@ex.com 2026-12-07\n";
        let reSum = 0;
        for (let r = 0; r < 25; r++) reSum += countRegexMatches(reText);

        // 5. Scaled affine BCE (`setBnd`), float clamp (`advect`), and 4x unrolled stencil (`linSolve`)
        // across tail lengths `0..=17` plus negative-stride & NaN deopt safety.
        function setBndLike(x, n, row) {
            for (let i = 1; i <= n; i++) {
                x[i * row] = x[1 + i * row];
                x[n + 1 + i * row] = x[n + i * row];
            }
            return x[row] + x[n + 1 + n * row];
        }
        function stencilRun(n) {
            const x = new Float64Array(n + 2);
            const x0 = new Float64Array(n + 2);
            for (let i = 0; i < n + 2; i++) {
                x[i] = i * 0.25;
                x0[i] = i * 0.5;
            }
            let acc = 0.0;
            for (let i = 1; i <= n; i++) {
                x[i] = (x0[i] + 0.5 * (x[i - 1] + x[i + 1])) * 0.5;
                acc += x[i];
            }
            return acc;
        }
        function clampLookup(arr, x, limit) {
            if (x < 0.5) x = 0.5;
            else if (x > limit) x = limit;
            const i0 = x | 0;
            return arr[i0] + arr[i0 + 1];
        }
        let numSum = 0;
        const grid = new Float64Array(64);
        for (let i = 0; i < 64; i++) grid[i] = i + 1;
        for (let r = 0; r < 25; r++) {
            numSum += setBndLike(grid, 6, 8);
            numSum += clampLookup(grid, r * 0.7 - 2.0, 50.5);
        }
        // NaN clamp & negative stride edge cases must still match interpreter exactly.
        const nanClamp = clampLookup(grid, NaN, 50.5);
        const negStrideArr = new Float64Array(16);
        negStrideArr[0] = 7;
        const negStrideOut = setBndLike(negStrideArr, 0, -4);
        let tailSum = 0;
        for (let len = 0; len <= 17; len++) {
            for (let r = 0; r < 4; r++) tailSum += stencilRun(len);
        }

        [
            lcgSum,
            bbAcc,
            bigBoundary,
            negBigBoundary,
            nanBoundary,
            infBoundary,
            holeyCheck ? 1 : 0,
            mfrSum,
            rcSum,
            reSum,
            Math.round(numSum * 100),
            Math.round(nanClamp * 100),
            Math.round(negStrideOut * 100),
            Math.round(tailSum * 1000),
        ].join(",");
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o23 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o23 eval");
    assert_eq!(got_def, expected);

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager
        .eval(Source::from_bytes(script))
        .expect("eager moving-gc o23 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().deopt_stress = crate::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o23 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o24_real_svg_pathdata_parser_osr_and_builtins() {
    let script = r#"
        const Ce = {
            CLOSE_PATH: 1, MOVE_TO: 2, HORIZ_LINE_TO: 4, VERT_LINE_TO: 8,
            LINE_TO: 16, CURVE_TO: 32, SMOOTH_CURVE_TO: 64, QUAD_TO: 128,
            SMOOTH_QUAD_TO: 256, ARC: 512,
        };
        const AP = {};
        AP[1] = 0; AP[2] = 2; AP[4] = 1; AP[8] = 1; AP[16] = 2;
        AP[32] = 6; AP[64] = 4; AP[128] = 4; AP[256] = 2; AP[512] = 7;

        const mP = function(e) { return e === " " || e === "\t" || e === "\r" || e === "\n"; };
        const Xv = function(e) { return 48 <= e.charCodeAt(0) && e.charCodeAt(0) <= 57; };

        function Parser() {
            this.curNumber = "";
            this.curCommandType = -1;
            this.curCommandRelative = false;
            this.canParseCommandOrComma = true;
            this.curNumberHasExp = false;
            this.curNumberHasExpDigits = false;
            this.curNumberHasDecimal = false;
            this.curArgs = [];
        }
        Parser.prototype.parse = function(n) {
            for (var r = this, i = arguments.length > 1 && arguments[1] !== void 0 ? arguments[1] : [], a = function(d) {
                i.push(d), r.curArgs.length = 0, r.canParseCommandOrComma = !0;
            }, o = 0; o < n.length; o++) {
                var s = n[o],
                    c = !(this.curCommandType !== Ce.ARC || this.curArgs.length !== 3 && this.curArgs.length !== 4 || this.curNumber.length !== 1 || this.curNumber !== "0" && this.curNumber !== "1"),
                    l = Xv(s) && (this.curNumber === "0" && s === "0" || c);
                if (!Xv(s) || l)
                    if (s !== "e" && s !== "E")
                        if (s !== "-" && s !== "+" || !this.curNumberHasExp || this.curNumberHasExpDigits)
                            if (s !== "." || this.curNumberHasExp || this.curNumberHasDecimal || c) {
                                if (this.curNumber && this.curCommandType !== -1) {
                                    var u = Number(this.curNumber);
                                    if (isNaN(u)) throw new SyntaxError("Invalid number ending at " + o);
                                    if (this.curCommandType === Ce.ARC) {
                                        if (this.curArgs.length === 0 || this.curArgs.length === 1) {
                                            if (0 > u) throw new SyntaxError("Expected positive");
                                        } else if ((this.curArgs.length === 3 || this.curArgs.length === 4) && this.curNumber !== "0" && this.curNumber !== "1") {
                                            throw new SyntaxError("Expected flag");
                                        }
                                    }
                                    this.curArgs.push(u), this.curArgs.length === AP[this.curCommandType] && (
                                        Ce.HORIZ_LINE_TO === this.curCommandType ? a({ type: Ce.HORIZ_LINE_TO, relative: this.curCommandRelative, x: u }) :
                                        Ce.VERT_LINE_TO === this.curCommandType ? a({ type: Ce.VERT_LINE_TO, relative: this.curCommandRelative, y: u }) :
                                        this.curCommandType === Ce.MOVE_TO || this.curCommandType === Ce.LINE_TO || this.curCommandType === Ce.SMOOTH_QUAD_TO ? (
                                            a({ type: this.curCommandType, relative: this.curCommandRelative, x: this.curArgs[0], y: this.curArgs[1] }),
                                            Ce.MOVE_TO === this.curCommandType && (this.curCommandType = Ce.LINE_TO)
                                        ) :
                                        this.curCommandType === Ce.CURVE_TO ? a({ type: Ce.CURVE_TO, relative: this.curCommandRelative, x1: this.curArgs[0], y1: this.curArgs[1], x2: this.curArgs[2], y2: this.curArgs[3], x: this.curArgs[4], y: this.curArgs[5] }) :
                                        this.curCommandType === Ce.SMOOTH_CURVE_TO ? a({ type: Ce.SMOOTH_CURVE_TO, relative: this.curCommandRelative, x2: this.curArgs[0], y2: this.curArgs[1], x: this.curArgs[2], y: this.curArgs[3] }) :
                                        this.curCommandType === Ce.QUAD_TO ? a({ type: Ce.QUAD_TO, relative: this.curCommandRelative, x1: this.curArgs[0], y1: this.curArgs[1], x: this.curArgs[2], y: this.curArgs[3] }) :
                                        this.curCommandType === Ce.ARC && a({ type: Ce.ARC, relative: this.curCommandRelative, rX: this.curArgs[0], rY: this.curArgs[1], xRot: this.curArgs[2], lArcFlag: this.curArgs[3], sweepFlag: this.curArgs[4], x: this.curArgs[5], y: this.curArgs[6] })
                                    ), this.curNumber = "", this.curNumberHasExpDigits = !1, this.curNumberHasExp = !1, this.curNumberHasDecimal = !1, this.canParseCommandOrComma = !0;
                                }
                                if (!mP(s))
                                    if (s === "," && this.canParseCommandOrComma) this.canParseCommandOrComma = !1;
                                    else if (s !== "+" && s !== "-" && s !== ".")
                                        if (l) this.curNumber = s, this.curNumberHasDecimal = !1;
                                        else {
                                            if (this.curArgs.length !== 0) throw new SyntaxError("Unterminated");
                                            if (!this.canParseCommandOrComma) throw new SyntaxError("Unexpected");
                                            if (this.canParseCommandOrComma = !1, s !== "z" && s !== "Z")
                                                if (s === "h" || s === "H") this.curCommandType = Ce.HORIZ_LINE_TO, this.curCommandRelative = s === "h";
                                                else if (s === "v" || s === "V") this.curCommandType = Ce.VERT_LINE_TO, this.curCommandRelative = s === "v";
                                                else if (s === "m" || s === "M") this.curCommandType = Ce.MOVE_TO, this.curCommandRelative = s === "m";
                                                else if (s === "l" || s === "L") this.curCommandType = Ce.LINE_TO, this.curCommandRelative = s === "l";
                                                else if (s === "c" || s === "C") this.curCommandType = Ce.CURVE_TO, this.curCommandRelative = s === "c";
                                                else if (s === "s" || s === "S") this.curCommandType = Ce.SMOOTH_CURVE_TO, this.curCommandRelative = s === "s";
                                                else if (s === "q" || s === "Q") this.curCommandType = Ce.QUAD_TO, this.curCommandRelative = s === "q";
                                                else if (s === "t" || s === "T") this.curCommandType = Ce.SMOOTH_QUAD_TO, this.curCommandRelative = s === "t";
                                                else {
                                                    if (s !== "a" && s !== "A") throw new SyntaxError("Unexpected char");
                                                    this.curCommandType = Ce.ARC, this.curCommandRelative = s === "a";
                                                }
                                            else i.push({ type: Ce.CLOSE_PATH }), this.canParseCommandOrComma = !0, this.curCommandType = -1;
                                        }
                                    else this.curNumber = s, this.curNumberHasDecimal = s === ".";
                            } else this.curNumber += s, this.curNumberHasDecimal = !0;
                        else this.curNumber += s;
                    else this.curNumber += s, this.curNumberHasExp = !0;
                else this.curNumber += s, this.curNumberHasExpDigits = this.curNumberHasExp;
            }
            return i;
        };
        globalThis.__o24_parse = Parser.prototype.parse;

        const d = "M12.5 3.25C15.1 3.25 18.75 6.4 18.75 10.5S15.2 17.8 11.4 17.8L4.2 17.8Q2.1 14.5 3.5 10.2T9.8 4.1H14.5V9.2A3 3 0 0 1 17 12Z ".repeat(10);
        let total = 0;
        let lastSum = 0;
        for (let k = 0; k < 5; k++) {
            const cmds = new Parser().parse(d);
            total += cmds.length;
            lastSum = cmds.reduce((acc, c) => acc + c.type + (c.x || 0) + (c.y || 0), 0);
        }

        // Number(x), isNaN(x), dictionary keyed access, and megamorphic named get/set checks.
        function numAndNan(xs) {
            let acc = 0;
            for (let i = 0; i < xs.length; i++) {
                const v = Number(xs[i]);
                if (!isNaN(v)) acc += v;
            }
            return acc;
        }
        const mix = ["1.5", "-0", "42", "bad", " 3.25 ", "", null, true, false, undefined, 7];
        let nn = 0;
        for (let r = 0; r < 50; r++) nn += numAndNan(mix);

        function megaReadWrite(objs, dict, keys) {
            let sum = 0;
            for (let i = 0; i < objs.length; i++) {
                const o = objs[i];
                const k = keys[i % keys.length];
                o.v = (o.v || 0) + (dict[k] || 0);
                sum += o.v;
            }
            return sum;
        }
        const megaObjs = [
            { a: 1, v: 1 },
            { b: 1, v: 2 },
            { c: 1, v: 3 },
            { d: 1, v: 4 },
            { e: 1, v: 5 },
            { f: 1, v: 6 },
        ];
        const strDict = { alpha: 3, beta: 5, gamma: 7 };
        const dictKeys = ["alpha", "beta", "gamma"];
        let megaSum = 0;
        for (let r = 0; r < 60; r++) megaSum += megaReadWrite(megaObjs, strDict, dictKeys);
        globalThis.__o24_mega = megaReadWrite;
        globalThis.__o24_num = numAndNan;

        // Cold throw inside compiled T2 function still throws properly when triggered.
        let threwMsg = "";
        try {
            new Parser().parse("M12.5!");
        } catch (e) {
            threwMsg = e.name;
        }

        [
            total,
            Math.round(lastSum * 100),
            Math.round(nn * 100),
            Object.is(Number("-0"), -0),
            megaSum,
            threwMsg,
        ].join("|");
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o24 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o24 eval");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    let f = def
        .global_object()
        .get(crate::JsString::from("__o24_parse"), &mut def)
        .expect("__o24_parse");
    let fobj = f.as_object().expect("fn obj");
    let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("fn fb");
    let flags = crate::vm::feedback::FeedbackVector::flags(fb);
    assert!(
        crate::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
        "real SVGPathDataParser.parse must compile and stay in OSR T2 (flags={flags:#x})"
    );
    assert_eq!(
        flags
            & (boa_jit_abi::feedback_flags::OSR_FAILED
                | boa_jit_abi::feedback_flags::NO_SPECULATION),
        0,
        "real SVGPathDataParser.parse must not bail out (flags={flags:#x})"
    );

    for name in ["__o24_mega", "__o24_num"] {
        let mf = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let mobj = mf.as_object().expect("fn obj");
        let mfb = crate::object::cell::cell_function_feedback_cell(mobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(mfb).is_some(),
            "{name} must compile to T2 despite megamorphic/dictionary/Number/isNaN ops"
        );
    }

    // Strict Moving-GC verification across all newly added safepoint-backed fallbacks & ToBool(STRING_TAG).
    let mut gc_ctx = Context::default();
    gc_ctx.jit_options_mut().apply_tier(TierMode::Default);
    {
        let mut heap_opts = gc_ctx.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_gc = gc_ctx
        .eval(Source::from_bytes(script))
        .expect("moving-gc o24 eval");
    assert_eq!(got_gc, expected);
}

#[test]
fn o25_es_module_t2_and_svg_parser_osr() {
    let module_src = r#"
        var Ce = {
            CLOSE_PATH: 1, MOVE_TO: 2, HORIZ_LINE_TO: 4, VERT_LINE_TO: 8,
            LINE_TO: 16, CURVE_TO: 32, SMOOTH_CURVE_TO: 64, QUAD_TO: 128,
            SMOOTH_QUAD_TO: 256, ARC: 512,
        };
        var AP = {};
        AP[1] = 0; AP[2] = 2; AP[4] = 1; AP[8] = 1; AP[16] = 2;
        AP[32] = 6; AP[64] = 4; AP[128] = 4; AP[256] = 2; AP[512] = 7;
        var mP = function(e) { return e === " " || e === "\t" || e === "\r" || e === "\n"; };
        var Xv = function(e) { return 48 <= e.charCodeAt(0) && e.charCodeAt(0) <= 57; };

        let modBias = 1;
        function readModBindings(x) {
            return x + modBias + AP[2];
        }
        function Parser() {
            this.curNumber = "";
            this.curCommandType = -1;
            this.curCommandRelative = false;
            this.canParseCommandOrComma = true;
            this.curNumberHasExp = false;
            this.curNumberHasExpDigits = false;
            this.curNumberHasDecimal = false;
            this.curArgs = [];
        }
        Parser.prototype.parse = function(n) {
            for (var r = this, i = arguments.length > 1 && arguments[1] !== void 0 ? arguments[1] : [], a = function(d) {
                i.push(d), r.curArgs.length = 0, r.canParseCommandOrComma = !0;
            }, o = 0; o < n.length; o++) {
                var s = n[o],
                    c = !(this.curCommandType !== Ce.ARC || this.curArgs.length !== 3 && this.curArgs.length !== 4 || this.curNumber.length !== 1 || this.curNumber !== "0" && this.curNumber !== "1"),
                    l = Xv(s) && (this.curNumber === "0" && s === "0" || c);
                if (!Xv(s) || l)
                    if (s !== "e" && s !== "E")
                        if (s !== "-" && s !== "+" || !this.curNumberHasExp || this.curNumberHasExpDigits)
                            if (s !== "." || this.curNumberHasExp || this.curNumberHasDecimal || c) {
                                if (this.curNumber && this.curCommandType !== -1) {
                                    var u = Number(this.curNumber);
                                    if (isNaN(u)) throw new SyntaxError("Invalid number ending at ".concat(o));
                                    if (this.curCommandType === Ce.ARC) {
                                        if (this.curArgs.length === 0 || this.curArgs.length === 1) {
                                            if (0 > u) throw new SyntaxError("Expected positive");
                                        } else if ((this.curArgs.length === 3 || this.curArgs.length === 4) && this.curNumber !== "0" && this.curNumber !== "1") {
                                            throw new SyntaxError("Expected flag");
                                        }
                                    }
                                    this.curArgs.push(u), this.curArgs.length === AP[this.curCommandType] && (
                                        Ce.HORIZ_LINE_TO === this.curCommandType ? a({ type: Ce.HORIZ_LINE_TO, relative: this.curCommandRelative, x: u }) :
                                        Ce.VERT_LINE_TO === this.curCommandType ? a({ type: Ce.VERT_LINE_TO, relative: this.curCommandRelative, y: u }) :
                                        this.curCommandType === Ce.MOVE_TO || this.curCommandType === Ce.LINE_TO || this.curCommandType === Ce.SMOOTH_QUAD_TO ? (
                                            a({ type: this.curCommandType, relative: this.curCommandRelative, x: this.curArgs[0], y: this.curArgs[1] }),
                                            Ce.MOVE_TO === this.curCommandType && (this.curCommandType = Ce.LINE_TO)
                                        ) :
                                        this.curCommandType === Ce.CURVE_TO ? a({ type: Ce.CURVE_TO, relative: this.curCommandRelative, x1: this.curArgs[0], y1: this.curArgs[1], x2: this.curArgs[2], y2: this.curArgs[3], x: this.curArgs[4], y: this.curArgs[5] }) :
                                        this.curCommandType === Ce.SMOOTH_CURVE_TO ? a({ type: Ce.SMOOTH_CURVE_TO, relative: this.curCommandRelative, x2: this.curArgs[0], y2: this.curArgs[1], x: this.curArgs[2], y: this.curArgs[3] }) :
                                        this.curCommandType === Ce.QUAD_TO ? a({ type: Ce.QUAD_TO, relative: this.curCommandRelative, x1: this.curArgs[0], y1: this.curArgs[1], x: this.curArgs[2], y: this.curArgs[3] }) :
                                        this.curCommandType === Ce.ARC && a({ type: Ce.ARC, relative: this.curCommandRelative, rX: this.curArgs[0], rY: this.curArgs[1], xRot: this.curArgs[2], lArcFlag: this.curArgs[3], sweepFlag: this.curArgs[4], x: this.curArgs[5], y: this.curArgs[6] })
                                    ), this.curNumber = "", this.curNumberHasExpDigits = !1, this.curNumberHasExp = !1, this.curNumberHasDecimal = !1, this.canParseCommandOrComma = !0;
                                }
                                if (!mP(s))
                                    if (s === "," && this.canParseCommandOrComma) this.canParseCommandOrComma = !1;
                                    else if (s !== "+" && s !== "-" && s !== ".")
                                        if (l) this.curNumber = s, this.curNumberHasDecimal = !1;
                                        else {
                                            if (this.curArgs.length !== 0) throw new SyntaxError("Unterminated");
                                            if (!this.canParseCommandOrComma) throw new SyntaxError("Unexpected");
                                            if (this.canParseCommandOrComma = !1, s !== "z" && s !== "Z")
                                                if (s === "h" || s === "H") this.curCommandType = Ce.HORIZ_LINE_TO, this.curCommandRelative = s === "h";
                                                else if (s === "v" || s === "V") this.curCommandType = Ce.VERT_LINE_TO, this.curCommandRelative = s === "v";
                                                else if (s === "m" || s === "M") this.curCommandType = Ce.MOVE_TO, this.curCommandRelative = s === "m";
                                                else if (s === "l" || s === "L") this.curCommandType = Ce.LINE_TO, this.curCommandRelative = s === "l";
                                                else if (s === "c" || s === "C") this.curCommandType = Ce.CURVE_TO, this.curCommandRelative = s === "c";
                                                else if (s === "s" || s === "S") this.curCommandType = Ce.SMOOTH_CURVE_TO, this.curCommandRelative = s === "s";
                                                else if (s === "q" || s === "Q") this.curCommandType = Ce.QUAD_TO, this.curCommandRelative = s === "q";
                                                else if (s === "t" || s === "T") this.curCommandType = Ce.SMOOTH_QUAD_TO, this.curCommandRelative = s === "t";
                                                else {
                                                    if (s !== "a" && s !== "A") throw new SyntaxError("Unexpected char");
                                                    this.curCommandType = Ce.ARC, this.curCommandRelative = s === "a";
                                                }
                                            else i.push({ type: Ce.CLOSE_PATH }), this.canParseCommandOrComma = !0, this.curCommandType = -1;
                                        }
                                    else this.curNumber = s, this.curNumberHasDecimal = s === ".";
                            } else this.curNumber += s, this.curNumberHasDecimal = !0;
                        else this.curNumber += s;
                    else this.curNumber += s, this.curNumberHasExp = !0;
                else this.curNumber += s, this.curNumberHasExpDigits = this.curNumberHasExp;
            }
            return i;
        };

        const d = "M12.5 3.25C15.1 3.25 18.75 6.4 18.75 10.5S15.2 17.8 11.4 17.8L4.2 17.8Q2.1 14.5 3.5 10.2T9.8 4.1H14.5V9.2A3 3 0 0 1 17 12Z ".repeat(10);
        let total = 0;
        for (let k = 0; k < 5; k++) total += new Parser().parse(d).length;

        let b1 = 0;
        for (let k = 0; k < 50; k++) b1 += readModBindings(k);
        modBias = 10;
        let b2 = 0;
        for (let k = 0; k < 60; k++) b2 += readModBindings(k);

        globalThis.__o25_parse = Parser.prototype.parse;
        globalThis.__o25_read = readModBindings;
        globalThis.__o25_out = `${total}|${b1}|${b2}`;
    "#;

    let run_mod = |tier: TierMode, moving_gc: bool| -> (Context, JsValue) {
        let mut ctx = Context::default();
        ctx.jit_options_mut().apply_tier(tier);
        if moving_gc {
            let mut heap_opts = ctx.heap_options_mut();
            heap_opts.move_all = true;
            heap_opts.verify = true;
        }
        let m = crate::Module::parse(Source::from_bytes(module_src), None, &mut ctx)
            .expect("parse esm");
        let p = m.load_link_evaluate(&mut ctx);
        ctx.run_jobs().expect("run jobs");
        assert!(
            p.state().as_fulfilled().is_some(),
            "module eval failed: {:?}",
            p.state()
        );
        let out = ctx
            .global_object()
            .get(crate::JsString::from("__o25_out"), &mut ctx)
            .expect("__o25_out");
        (ctx, out)
    };

    let (_, expected) = run_mod(TierMode::T0, false);
    let (mut def, got_def) = run_mod(TierMode::Default, false);
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    let f = def
        .global_object()
        .get(crate::JsString::from("__o25_parse"), &mut def)
        .expect("__o25_parse");
    let fobj = f.as_object().expect("fn obj");
    let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("fn fb");
    let flags = crate::vm::feedback::FeedbackVector::flags(fb);
    assert!(
        crate::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
        "ES module SVGPathDataParser.parse must compile and stay in OSR T2 (flags={flags:#x})"
    );

    let rf = def
        .global_object()
        .get(crate::JsString::from("__o25_read"), &mut def)
        .expect("__o25_read");
    let robj = rf.as_object().expect("read fn obj");
    let rfb = crate::object::cell::cell_function_feedback_cell(robj.cell_ptr())
        .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("read fb");
    assert!(
        crate::vm::feedback::FeedbackVector::optimized_code(rfb).is_some(),
        "ES module function reading mutable + immutable module bindings must compile to T2"
    );

    let (_, got_gc) = run_mod(TierMode::Default, true);
    assert_eq!(got_gc, expected);
}

#[test]
fn o26_uncacheable_proxy_and_accessor_ic_no_deopt_loop() {
    let script = r#"
        function readVal(obj) {
            const a = obj.value;
            const b = obj.extra;
            return (a === undefined ? 0 : a) + (b === undefined ? 0 : b);
        }
        function writeVal(obj, v) {
            obj.value = v;
            return obj.value;
        }
        const plain = { value: 10, extra: 1 };
        const missing = { value: 20 };
        const dictObj = { tmp: 1, value: 25, extra: 2 };
        delete dictObj.tmp;
        const getterObj = {};
        let gBacking = 30;
        Object.defineProperty(getterObj, "value", {
            get() { return gBacking; },
            set(x) { gBacking = x; },
            configurable: true,
        });
        Object.defineProperty(getterObj, "extra", {
            get() { return 3; },
            configurable: true,
        });
        const target = { value: 40, extra: 4 };
        const proxyObj = new Proxy(target, {
            get(t, k) { return t[k]; },
            set(t, k, v) { t[k] = v; return true; },
        });
        const objs = [plain, missing, dictObj, getterObj, proxyObj];

        // First warm mono IC on plain object, then mix Proxy/accessor/dictionary/missing receivers.
        let sum = 0;
        for (let i = 0; i < 40; i++) {
            sum += readVal(plain);
            sum += writeVal(plain, (i % 7) + 1);
        }
        for (let i = 0; i < 600; i++) {
            const o = objs[i % 5];
            sum += readVal(o);
            sum += writeVal(o, (i % 11) + 1);
        }
        globalThis.__o26_read = readVal;
        globalThis.__o26_write = writeVal;
        sum
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o26");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got = def.eval(Source::from_bytes(script)).expect("def o26");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    // Run another batch after background install so T2 executes and must not deopt-loop.
    let got2 = def
        .eval(Source::from_bytes(
            "let s2 = 0; for (let i = 0; i < 200; i++) { const o = objs[i % 5]; s2 += readVal(o) + writeVal(o, i & 7); } s2",
        ))
        .expect("def o26 post");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    let exp2 = t0
        .eval(Source::from_bytes(
            "let s2 = 0; for (let i = 0; i < 200; i++) { const o = objs[i % 5]; s2 += readVal(o) + writeVal(o, i & 7); } s2",
        ))
        .expect("t0 o26 post");
    assert_eq!(got, expected);
    assert_eq!(got2, exp2);
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);

    for name in ["__o26_read", "__o26_write"] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        let flags = crate::vm::feedback::FeedbackVector::flags(fb);
        assert_eq!(
            flags & boa_jit_abi::feedback_flags::NO_SPECULATION,
            0,
            "{name} must not bail out to NO_SPECULATION on Proxy/accessor/missing IC (flags={flags:#x})"
        );
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must remain compiled in T2 (flags={flags:#x})"
        );
    }
}

#[test]
fn o27_bg_t2_compilation_moving_gc_safe() {
    let script = r#"
        function hotAdd(a, b) {
            let s = 0;
            for (let i = 0; i < 40; i++) {
                s = (s + a + b + i) | 0;
            }
            return s;
        }
        function hotOsr(n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                acc = (acc + ((i * 3) ^ (i >> 1))) | 0;
            }
            return acc;
        }
        let total = 0;
        for (let k = 0; k < 250; k++) {
            total = (total + hotAdd(k & 7, k & 3)) | 0;
        }
        total = (total + hotOsr(80000)) | 0;
        globalThis.__o27_add = hotAdd;
        globalThis.__o27_osr = hotOsr;
        total
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o27");

    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::Default);
    {
        let mut heap_opts = ctx.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got = ctx.eval(Source::from_bytes(script)).expect("bg gc o27");
    // Force full moving GC while background jobs may still be in-flight, then wait & install.
    let _ = ctx.collect_heap();
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut ctx);
    let _ = ctx.collect_heap();
    assert_eq!(got, expected);

    // Re-execute installed T2 & OSR code after moving GC.
    let post = ctx
        .eval(Source::from_bytes("((hotAdd(3, 5) + hotOsr(40000)) | 0)"))
        .expect("bg gc post");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut ctx);
    let exp_post = t0
        .eval(Source::from_bytes("((hotAdd(3, 5) + hotOsr(40000)) | 0)"))
        .expect("t0 post");
    assert_eq!(post, exp_post);

    for (name, check_osr) in [("__o27_add", false), ("__o27_osr", true)] {
        let f = ctx
            .global_object()
            .get(crate::JsString::from(name), &mut ctx)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        if check_osr {
            assert!(
                crate::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
                "{name} must install live OSR OptCode via background compiler"
            );
        } else {
            assert!(
                crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
                "{name} must install live T2 OptCode via background compiler"
            );
        }
    }
}

#[test]
fn o28_t2_try_catch_finally_and_weakmap_reflect_proxy() {
    let script = r#"
        // 1. Vue 3 `ReactiveEffect.run()`-shaped `try { return this.fn(); } finally { ... }`
        let activeEffect = null;
        let finallyCount = 0;
        function Effect(fn) {
            this.fn = fn;
            this.active = true;
        }
        Effect.prototype.run = function () {
            if (!this.active) return this.fn();
            const prev = activeEffect;
            try {
                activeEffect = this;
                return this.fn();
            } finally {
                activeEffect = prev;
                finallyCount++;
            }
        };

        // 2. `try / catch` swallowing exceptions from both dynamic `CallJs` and inlined callees,
        // preserving pre-call local variable value when `x = mayThrow()` throws.
        function inlineBoom(flag, v) {
            if (flag) throw new Error("boom:" + v);
            return v * 2;
        }
        function tryCatchHelper(cb, flag, v) {
            let kept = 77;
            try {
                kept = cb(flag, v);
                return kept + 1;
            } catch (e) {
                return kept + (e.message === "boom:" + v ? 1000 : -9999);
            }
        }
        function altBoom(flag, v) {
            if (flag) throw new Error("boom:" + v);
            return v * 3;
        }
        function callerOfTryCatch(n) {
            let sum = 0;
            for (let i = 0; i < n; i++) {
                // Alternate between two callees so `cb` stays a dynamic call; every 17th iteration
                // throws inside callee and is caught; caller must NOT see a stale `pending_exception`
                // flag across native T2-to-T2 call, and `tryCatchHelper` must stay in T2!
                const cb = (i & 1) === 0 ? inlineBoom : altBoom;
                sum += tryCatchHelper(cb, (i % 17) === 16, i);
            }
            return sum;
        }

        // 3. Vue-style Proxy.get + Reflect.get + WeakMap/Map tracking with zero ShapeMismatch bail.
        const targetMap = new WeakMap();
        function track(target, key) {
            let depsMap = targetMap.get(target);
            if (!depsMap) {
                targetMap.set(target, (depsMap = new Map()));
            }
            let dep = depsMap.get(key);
            if (!dep) {
                depsMap.set(key, (dep = 1));
            } else {
                depsMap.set(key, dep + 1);
            }
            return dep;
        }
        function makeReactive(raw) {
            return new Proxy(raw, {
                get(t, k, r) {
                    const res = Reflect.get(t, k, r);
                    track(t, k);
                    return res;
                },
            });
        }

        const state = makeReactive({ a: 3, b: 5, c: 7 });
        const eff = new Effect(function () {
            return state.a + state.b + state.c;
        });
        let effSum = 0;
        for (let i = 0; i < 120; i++) {
            effSum += eff.run();
        }

        // Throw through `Effect.prototype.run`'s `try/finally` after T2 compilation:
        // `finally` MUST restore `activeEffect` and increment `finallyCount`!
        let thrownCaught = 0;
        const badEff = new Effect(function () {
            if (activeEffect !== badEff) throw new Error("bad active");
            throw new Error("expected");
        });
        for (let i = 0; i < 5; i++) {
            try {
                badEff.run();
            } catch (e) {
                if (e.message === "expected" && activeEffect === null) thrownCaught++;
            }
        }
        // Must remain valid and runnable in T2 after throwing!
        effSum += eff.run();

        const tcSum = callerOfTryCatch(120);
        const wmHas = targetMap.has(state) ? 1 : 0;
        const rawObj = { x: 1 };
        targetMap.set(rawObj, 42);
        const wmOps =
            (targetMap.has(rawObj) ? 1 : 0) +
            (targetMap.get(rawObj) === 42 ? 2 : 0) +
            (targetMap.delete(rawObj) ? 4 : 0) +
            (!targetMap.has(rawObj) ? 8 : 0);

        globalThis.__o28_run = Effect.prototype.run;
        globalThis.__o28_tc = tryCatchHelper;
        globalThis.__o28_track = track;
        [effSum, finallyCount, thrownCaught, tcSum, wmHas, wmOps, activeEffect === null ? 1 : 0].join("|")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o28");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o28");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Run once more after background compilation completes to exercise installed T2 code
    // without mutating `global_env_len` (which legitimately invalidates global-decl T2 code).
    let post_src = r#"
        (function () {
            let r = 0;
            for (let i = 0; i < 20; i++) {
                const cb = (i & 1) === 0 ? inlineBoom : altBoom;
                r += eff.run() + tryCatchHelper(cb, (i & 3) === 0, i);
            }
            let threw = 0;
            try { badEff.run(); } catch (e) { if (e.message === "expected" && activeEffect === null) threw = 1; }
            // Also verify Vue-style IIFE module closure (`FunctionEnvironment`) `try/finally` with
            // mutable Object `activeEffect` compiles and stays in T2.
            const mod = (function () {
                let cur = null;
                let fin = 0;
                function runEff(fn) {
                    const prev = cur;
                    try {
                        cur = fn;
                        return fn();
                    } finally {
                        cur = prev;
                        fin++;
                    }
                }
                let s = 0;
                const f = function () { return cur === f ? 3 : -100; };
                for (let i = 0; i < 80; i++) s += runEff(f);
                return { s, fin, runEff };
            })();
            globalThis.__o28_mod_run = mod.runEff;
            return r + threw * 10000 + mod.s + mod.fin;
        })()
    "#;
    let exp_post = t0.eval(Source::from_bytes(post_src)).expect("t0 o28 post");
    let got_post = def
        .eval(Source::from_bytes(post_src))
        .expect("def o28 post");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_post, exp_post);

    // Verify all four hot functions compiled to T2 and remained valid (not invalidated by try throws).
    for name in ["__o28_run", "__o28_tc", "__o28_track", "__o28_mod_run"] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install and retain live T2 OptCode (flags={:#x}, diag={:?})",
            crate::vm::feedback::FeedbackVector::flags(fb),
            crate::object::cell::cell_function_inline_info(fobj.cell_ptr())
                .map(|(cb, _, _)| crate::vm::opt::diagnose_code_block(&mut def, &cb, Some(fb)))
        );
    }

    // Also validate under `T2Eager` + Moving-GC (`move_all = true, verify = true`).
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager.eval(Source::from_bytes(script)).expect("eager o28");
    assert_eq!(got_eager, expected);
    let got_eager_post = eager
        .eval(Source::from_bytes(post_src))
        .expect("eager o28 post");
    assert_eq!(got_eager_post, exp_post);
}

#[test]
fn o29_t2_typeof_in_instanceof_and_for_each_batch() {
    let script = r#"
        // 1. Babel `G6` + `ft` (`typeof` + `in` + keyed property assignment).
        function G6(e) {
            return typeof e === "symbol" ? e : e + "";
        }
        function ft(e, t, n) {
            return (t = G6(t)) in e
                ? Object.defineProperty(e, t, { value: n, enumerable: true, configurable: true, writable: true })
                : (e[t] = n), e;
        }
        function checkTypes(v) {
            return typeof v + ":" + typeof 1 + ":" + typeof "s" + ":" + typeof true + ":" + typeof null + ":" + typeof undefined;
        }
        class Base {}
        class Sub extends Base {}
        function checkInst(x, C) {
            return x instanceof C;
        }

        globalThis.__o29_G6 = G6;
        globalThis.__o29_ft = ft;
        globalThis.__o29_inst = checkInst;
        globalThis.__o29_checkIn = checkIn;
        globalThis.__o29_inner = null;

        let ftSum = 0;
        const sym = Symbol("k");
        // Warm `G6` directly first so it compiles standalone even when `BOA_BG_JIT=0` lets `ft`
        // inline `G6` synchronously on invocation 48.
        for (let i = 0; i < 80; i++) {
            G6(i & 1 ? "k" : sym);
        }
        for (let i = 0; i < 120; i++) {
            const obj = {};
            ft(obj, "a", i);
            ft(obj, "b", i + 1);
            ft(obj, "a", i * 2);
            ft(obj, sym, 7);
            ftSum += obj.a + obj.b + obj[sym] + ("toString" in obj ? 1 : 0) + ("missing" in obj ? 100 : 0);
        }
        let typeHits = 0;
        const sampleVals = [1, 1.5, "x", true, null, undefined, {}, () => 1, sym, 1n];
        for (let i = 0; i < 80; i++) {
            const s = checkTypes(sampleVals[i % sampleVals.length]);
            if (s.endsWith(":number:string:boolean:object:undefined")) typeHits++;
        }
        const sub = new Sub();
        const customCtor = { [Symbol.hasInstance](v) { return v && v.tag === 9; } };
        let instHits = 0;
        for (let i = 0; i < 80; i++) {
            if (checkInst(sub, Base)) instHits++;
            if (checkInst(sub, Sub)) instHits++;
            if (!checkInst({}, Base)) instHits++;
            if (checkInst({ tag: 9 }, customCtor)) instHits++;
        }
        // Proxy `has` trap must still fire through `in`.
        let hasTrapCalls = 0;
        const pObj = new Proxy({ a: 1 }, {
            has(t, k) { hasTrapCalls++; return k === "magic" || k in t; }
        });
        function checkIn(k, o) { return k in o; }
        let pHits = 0;
        for (let i = 0; i < 70; i++) {
            if (checkIn("magic", pObj)) pHits++;
            if (!checkIn("nope", pObj)) pHits++;
        }

        // 2. Stateful nested `Array.prototype.forEach` batch T2 execution + mutation/hole/throw fallback.
        const cmdsA = [];
        const cmdsB = [];
        for (let i = 0; i < 30; i++) {
            cmdsA.push({ x: i, y: i + 1, z: i + 2 });
            cmdsB.push({ x: i * 2, y: i * 2 + 1, z: i * 2 + 2 });
        }
        const keys = ["x", "y", "z"];
        let feTotal = 0;
        let innerCbRef = null;
        for (let r = 0; r < 10; r++) {
            const out = [];
            cmdsA.forEach(function (E, O) {
                const S = cmdsB[O];
                const cur = {};
                const inner = function (L) {
                    if (E[L] !== undefined && S[L] !== undefined) {
                        cur[L] = (S[L] - E[L]) * 0.5;
                    }
                };
                innerCbRef = inner;
                keys.forEach(inner);
                out.push(cur);
            });
            for (let j = 0; j < out.length; j++) feTotal += out[j].x + out[j].y + out[j].z;
        }

        // Mutation creating a hole mid-`forEach` + exception propagation.
        const mutArr = [10, 20, 30, 40];
        let mutSum = 0;
        const mutCb = function (v, idx, arr) {
            mutSum += v + idx;
            if (idx === 1) delete arr[2];
        };
        for (let i = 0; i < 60; i++) {
            const a = [1, 2, 3, 4];
            a.forEach(mutCb);
        }
        mutArr.forEach(mutCb);

        let feErr = 0;
        const throwCb = function (v) {
            if (v === 3) throw new Error("fe-stop");
            mutSum += v;
        };
        for (let i = 0; i < 60; i++) {
            [1, 2].forEach(throwCb);
        }
        try {
            [1, 2, 3, 4].forEach(throwCb);
        } catch (e) {
            if (e.message === "fe-stop") feErr = 1;
        }

        globalThis.__o29_inner = innerCbRef;
        [ftSum, typeHits, instHits, hasTrapCalls, pHits, feTotal, mutSum, feErr].join("|")
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o29");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o29");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Re-run once after bg T2 compilation completes to exercise installed T2 code & forEach batch.
    let post_src = r#"
        (function () {
            let s = 0;
            for (let i = 0; i < 20; i++) {
                const o = {};
                ft(o, "k", i);
                s += o.k + (checkInst(sub, Base) ? 1 : 0);
            }
            // Invoke standalone targets via `.call` so outer sync OSR (`BOA_BG_JIT=0`)
            // cannot swallow all invocations via inlining before T1->T2 tier-up.
            for (let i = 0; i < 300; i++) {
                checkInst.call(null, sub, Base);
                checkIn.call(null, "magic", pObj);
            }
            const arr = [1, 2, 3, 4];
            let acc = 0;
            arr.forEach(mutCb);
            cmdsA.forEach(function (E, O) {
                const S = cmdsB[O];
                const cur = {};
                keys.forEach(function (L) { cur[L] = S[L] - E[L]; });
                acc += cur.x + cur.y + cur.z;
            });
            return s + acc + mutSum;
        })()
    "#;
    let exp_post = t0.eval(Source::from_bytes(post_src)).expect("t0 o29 post");
    let got_post = def
        .eval(Source::from_bytes(post_src))
        .expect("def o29 post");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_post, exp_post);

    for name in [
        "__o29_G6",
        "__o29_ft",
        "__o29_inst",
        "__o29_checkIn",
        "__o29_inner",
    ] {
        let f = def
            .global_object()
            .get(crate::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = crate::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| crate::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        assert!(
            crate::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install live T2 OptCode (flags={:#x}, diag={:?})",
            crate::vm::feedback::FeedbackVector::flags(fb),
            crate::object::cell::cell_function_inline_info(fobj.cell_ptr())
                .map(|(cb, _, _)| crate::vm::opt::diagnose_code_block(&mut def, &cb, Some(fb)))
        );
    }

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager.eval(Source::from_bytes(script)).expect("eager o29");
    assert_eq!(got_eager, expected);
    let got_eager_post = eager
        .eval(Source::from_bytes(post_src))
        .expect("eager o29 post");
    assert_eq!(got_eager_post, exp_post);
}

#[test]
fn o30_t2_nested_for_of_break_does_not_corrupt_iterators() {
    let script = r#"
        const map = { 1: "tok-a", 2: "tok-b", 3: "tok-c" };
        const style = (e) => {
            let t = null;
            for (let n of e) {
                for (let x of n.set) {
                    let c = map[x.id];
                    if (c) {
                        t = t ? t + " " + c : c;
                        break;
                    }
                }
            }
            return t;
        };
        const miss = [{ set: [{ id: 9 }, { id: 8 }] }, { set: [{ id: 7 }] }];
        const hit = [{ set: [{ id: 9 }, { id: 1 }, { id: 2 }] }, { set: [{ id: 3 }, { id: 1 }] }];
        let out = "";
        for (let i = 0; i < 80; i++) {
            out = String(style(miss));
        }
        out += "|" + String(style(hit)) + "|" + String(style(hit));
        out
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o30");

    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    let got_eager = eager.eval(Source::from_bytes(script)).expect("eager o30");
    assert_eq!(got_eager, expected);

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got_def = def.eval(Source::from_bytes(script)).expect("def o30");
    crate::vm::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);
}
