//! T2 optimizing JIT tests: object shapes, prototype chains, polymorphic ICs, and fast native calls.

use boa_parser::Source;

use super::t2_eager_context;
use boa_core::{Context, vm::TierMode};

#[test]
fn t2_missing_named_reads_recheck_the_live_prototype() {
    let ctx = &mut t2_eager_context();
    ctx.heap_mut().set_move_all(true);
    ctx.heap_mut().set_verify_on_gc(true);
    ctx.eval(Source::from_bytes(
        r#"
        const row = { id: 42 };
        function readProbe(o) { return o.probeField; }
        function readKey(o, k) { return o[k]; }
        function check(actual, expected) {
            if (actual !== expected) throw Error("unexpected property result");
        }
        for (let i = 0; i < 256; ++i) {
            check(readProbe(row), undefined);
            check(readKey(row, "probeField"), undefined);
        }
        "#,
    ))
    .expect("warm missing named reads");
    crate::opt::bg::wait_bg_compiles_for_test(ctx);
    ctx.collect_heap();
    ctx.eval(Source::from_bytes(
        r#"
        check(readProbe(row), undefined);
        Object.prototype.probeField = 17;
        check(readProbe(row), 17);
        check(readKey(row, "probeField"), 17);
        delete Object.prototype.probeField;
        check(readProbe(row), undefined);

        let calls = 0;
        const parent = Object.create(null);
        Object.setPrototypeOf(row, parent);
        check(readProbe(row), undefined);
        Object.defineProperty(parent, "probeField", {
            configurable: true, get() { ++calls; return this.id; }
        });
        check(readProbe(row), 42);
        check(Reflect.get(row, "probeField", { id: 91 }), 91);
        check(calls, 2);
        delete parent.probeField;
        check(readProbe(row), undefined);
        const key = Symbol("probeField");
        parent[key] = 3;
        parent[7] = 4;
        check(readKey(row, key), 3);
        check(readKey(row, "7"), 4);
        Object.setPrototypeOf(parent, { probeField: 5 });
        check(readProbe(row), 5);
        const proxy = new Proxy(Object.create(null), {
            get(t, k, receiver) { ++calls; return receiver.id + 1; }
        });
        Object.setPrototypeOf(row, proxy);
        check(readProbe(row), 43);
        check(calls, 3);
        "#,
    ))
    .expect("recheck prototype and preserve receiver semantics");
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
            .get(boa_core::JsString::from(name), ctx)
            .expect("get fn");
        let obj = f.as_object().expect("fn obj");
        let of = obj
            .downcast_ref::<boa_core::builtins::function::OrdinaryFunction>()
            .expect("ordinary fn");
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
        assert!(of.codeblock().register_count > 0);
    }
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
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        assert_eq!(
            boa_core::vm::feedback::FeedbackVector::flags(fb)
                & boa_jit_abi::feedback_flags::T2_FAILED,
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o2 eval");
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
        .get(boa_core::JsString::from("__o18_tlab_arrays"), &mut def)
        .expect("get __o18_tlab_arrays")
        .as_object()
        .expect("fn object");
    let (cb, _, _) =
        boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("inline info");
    let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
    let mir = crate::opt::debug_optimized_mir(&mut def, &cb, fb)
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o18 eval");
    assert_eq!(got_stress, expected);
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[test]
fn t2_o20_fast_call_no_overflow_checked_store_and_poly_group() {
    use boa_core::vm::TierMode;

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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // O20-1: verify `Sub1.prototype.superStep` (uses `super` + global `gFactor`) has `OPT_FAST_OK`.
    for fn_name in ["__o20_sub1_step", "__o20_base_compute"] {
        let fobj = def
            .global_object()
            .get(boa_core::JsString::from(fn_name), &mut def)
            .expect(fn_name)
            .as_object()
            .expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        let opt_cell =
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).expect("opt_code");
        // SAFETY: `opt_cell` is a live `OptCode` cell rooted by `fb`.
        let flags = unsafe { crate::opt::code::OptCode::from_cell(opt_cell).fast.flags };
        assert_ne!(
            flags & crate::opt::code::OPT_FAST_OK,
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
        .get(boa_core::JsString::from("__o20_store_scalar"), &mut def)
        .expect("scalar fn")
        .as_object()
        .expect("fn obj");
    let (cb, _, _) =
        boa_core::object::cell::cell_function_inline_info(scalar_fobj.cell_ptr()).expect("cb");
    let fb = boa_core::object::cell::cell_function_feedback_cell(scalar_fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
    let scalar_mir =
        crate::opt::debug_optimized_mir_with_self(&mut def, &cb, fb, Some(scalar_fobj.cell_ptr()))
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o20 eval");
    assert_eq!(got_stress, expected);
    let got_stress_shadow = stress
        .eval(Source::from_bytes(shadow_script))
        .expect("stress o20 shadow");
    assert_eq!(got_stress_shadow, expected_shadow);
}
