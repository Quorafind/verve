//! T2 optimizing JIT tests: arithmetic, numeric loops, hoisting, constant folding, and bounds checks.

use boa_parser::Source;

use super::t2_eager_context;
use boa_core::{Context, vm::TierMode};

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
            .get(boa_core::JsString::from(name), ctx)
            .expect("get fn");
        let obj = f.as_object().expect("fn obj");
        let of = obj
            .downcast_ref::<boa_core::builtins::function::OrdinaryFunction>()
            .expect("ordinary fn");
        let fb = boa_core::object::cell::cell_function_feedback_cell(obj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let size = crate::opt::diagnose_code_block(ctx, of.codeblock(), fb)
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
            .get(boa_core::JsString::from(name), ctx)
            .expect("get fn");
        let obj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(obj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let has_opt = fb
            .and_then(boa_core::vm::feedback::FeedbackVector::optimized_code)
            .is_some();
        if !has_opt {
            let of = obj
                .downcast_ref::<boa_core::builtins::function::OrdinaryFunction>()
                .expect("ordinary fn");
            let diag = crate::opt::diagnose_code_block(ctx, of.codeblock(), fb);
            panic!("{name} should have live T2 OptCode installed; diag={diag:?}");
        }
    }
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Assert both `divModLoop` (contains `/` and `%`) and `wrappedFib` (closure self-recursion)
    // compiled all the way to live T2 OptCode instead of failing T1 or T2.
    for name in ["divModLoop", "wrappedFib"] {
        let f = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let obj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(obj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must compile to live T2 OptCode (flags={:#x})",
            boa_core::vm::feedback::FeedbackVector::flags(fb)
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut ndef);
    assert_eq!(n_got, n_expected);
    let lf = ndef
        .global_object()
        .get(boa_core::JsString::from("linSolveFn"), &mut ndef)
        .expect("linSolveFn");
    let lobj = lf.as_object().expect("linSolve obj");
    let lfb = boa_core::object::cell::cell_function_feedback_cell(lobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("linSolve fb");
    assert!(
        boa_core::vm::feedback::FeedbackVector::osr_code(lfb).is_some(),
        "linSolve inner 2D loop must install live T2 OSR code (flags={:#x})",
        boa_core::vm::feedback::FeedbackVector::flags(lfb)
    );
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Verify `typedLoop`, `tokenizeLoop`, and sequential-loop `seqOsrTyped` compiled to T2/OSR.
    for name in ["__o4_typedLoop", "__o4_tokenizeLoop", "__o4_seqOsrTyped"] {
        let f = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let has_t2 = boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some()
            || boa_core::vm::feedback::FeedbackVector::osr_code(fb).is_some();
        let diag = boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr())
            .map(|(cb, _, _)| crate::opt::diagnose_code_block(&mut def, &cb, Some(fb)));
        assert!(
            has_t2,
            "{name} must compile to T2/OSR (inv={}, ticks={}, flags={:#x}, diag={diag:?})",
            boa_core::vm::feedback::FeedbackVector::invocation_count(fb),
            boa_core::vm::feedback::FeedbackVector::profiler_ticks(fb),
            boa_core::vm::feedback::FeedbackVector::flags(fb),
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o4 eval");
    assert_eq!(got_stress, expected);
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o23 eval");
    assert_eq!(got_stress, expected);
}
