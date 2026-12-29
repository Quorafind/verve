//! T2 optimizing JIT tests: deoptimization guards, stress checks, exceptions, and proxy/reflect fallbacks.

use boa_parser::Source;

use super::t2_eager_context;
use boa_core::{Context, JsValue, vm::TierMode};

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
        JsValue::from(boa_core::js_string!("50|5000000000|6|12|true|0xx"))
    );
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
        boa_core::vm::DeoptStress::First,
        boa_core::vm::DeoptStress::Random {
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    for (name, want_osr) in [
        ("__o9_rngNext", false),
        ("__o9_removeItem", false),
        ("__o9_osrBeforeForOf", true),
    ] {
        let f = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let flags = boa_core::vm::feedback::FeedbackVector::flags(fb);
        assert_eq!(
            flags & boa_jit_abi::feedback_flags::NO_SPECULATION,
            0,
            "{name} must not bail out to NO_SPECULATION (flags={flags:#x})"
        );
        if want_osr {
            assert!(
                boa_core::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
                "{name} must compile pre-for-of loop to OSR T2"
            );
        } else {
            assert!(
                boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o9 eval");
    assert_eq!(got_stress, expected);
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    // Run another batch after background install so T2 executes and must not deopt-loop.
    let got2 = def
        .eval(Source::from_bytes(
            "let s2 = 0; for (let i = 0; i < 200; i++) { const o = objs[i % 5]; s2 += readVal(o) + writeVal(o, i & 7); } s2",
        ))
        .expect("def o26 post");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    let exp2 = t0
        .eval(Source::from_bytes(
            "let s2 = 0; for (let i = 0; i < 200; i++) { const o = objs[i % 5]; s2 += readVal(o) + writeVal(o, i & 7); } s2",
        ))
        .expect("t0 o26 post");
    assert_eq!(got, expected);
    assert_eq!(got2, exp2);
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);

    for name in ["__o26_read", "__o26_write"] {
        let f = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        let flags = boa_core::vm::feedback::FeedbackVector::flags(fb);
        assert_eq!(
            flags & boa_jit_abi::feedback_flags::NO_SPECULATION,
            0,
            "{name} must not bail out to NO_SPECULATION on Proxy/accessor/missing IC (flags={flags:#x})"
        );
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must remain compiled in T2 (flags={flags:#x})"
        );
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_post, exp_post);

    // Verify all four hot functions compiled to T2 and remained valid (not invalidated by try throws).
    for name in ["__o28_run", "__o28_tc", "__o28_track", "__o28_mod_run"] {
        let f = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install and retain live T2 OptCode (flags={:#x}, diag={:?})",
            boa_core::vm::feedback::FeedbackVector::flags(fb),
            boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr())
                .map(|(cb, _, _)| crate::opt::diagnose_code_block(&mut def, &cb, Some(fb)))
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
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
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install live T2 OptCode (flags={:#x}, diag={:?})",
            boa_core::vm::feedback::FeedbackVector::flags(fb),
            boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr())
                .map(|(cb, _, _)| crate::opt::diagnose_code_block(&mut def, &cb, Some(fb)))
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
fn o30_t2_for_in_virtual_args_and_has_own_property() {
    let script = r#"
        "use strict";
        const hasOwn = Object.prototype.hasOwnProperty;
        const RESERVED = { key: true, ref: true, __self: true, __source: true };

        // 1. React.createElement-shaped: top-level `arguments.length` + `arguments[i + 2]`
        //    + two `for...in` loops + `hasOwn.call(b, d)` + `!RESERVED.hasOwnProperty(d)`.
        function createEl(type, config, children) {
            let propName;
            const props = {};
            let key = null;
            if (config != null) {
                if (config.key !== undefined) key = "" + config.key;
                for (propName in config) {
                    if (hasOwn.call(config, propName) && !RESERVED.hasOwnProperty(propName)) {
                        props[propName] = config[propName];
                    }
                }
            }
            const childrenLength = arguments.length - 2;
            if (childrenLength === 1) {
                props.children = children;
            } else if (childrenLength > 1) {
                const childArray = Array(childrenLength);
                for (let i = 0; i < childrenLength; i++) {
                    childArray[i] = arguments[i + 2];
                }
                props.children = childArray;
            }
            if (type && type.defaultProps) {
                const def = type.defaultProps;
                for (propName in def) {
                    if (props[propName] === undefined) {
                        props[propName] = def[propName];
                    }
                }
            }
            return { type, key, props };
        }

        // 2. React diffProperties-shaped: 5 `for...in` loops (2 outer + 3 nested) + `continue`.
        function diffProps(lastProps, nextProps) {
            let updatePayload = 0;
            for (const propKey in lastProps) {
                if (nextProps.hasOwnProperty(propKey) || !lastProps.hasOwnProperty(propKey) || lastProps[propKey] == null) {
                    continue;
                }
                if (propKey === "style") {
                    const lastStyle = lastProps[propKey];
                    for (const styleName in lastStyle) {
                        if (lastStyle.hasOwnProperty(styleName)) {
                            updatePayload += styleName.length;
                        }
                    }
                } else {
                    updatePayload += propKey.length;
                }
            }
            for (const propKey in nextProps) {
                const nextProp = nextProps[propKey];
                const lastProp = lastProps != null ? lastProps[propKey] : undefined;
                if (!nextProps.hasOwnProperty(propKey) || nextProp === lastProp || (nextProp == null && lastProp == null)) {
                    continue;
                }
                if (propKey === "style") {
                    if (lastProp) {
                        for (const styleName in lastProp) {
                            if (lastProp.hasOwnProperty(styleName) && (!nextProp || !nextProp.hasOwnProperty(styleName))) {
                                updatePayload += 10;
                            }
                        }
                        for (const styleName in nextProp) {
                            if (nextProp.hasOwnProperty(styleName) && lastProp[styleName] !== nextProp[styleName]) {
                                updatePayload += 20;
                            }
                        }
                    } else {
                        updatePayload += 30;
                    }
                } else {
                    updatePayload += 1;
                }
            }
            return updatePayload;
        }

        // 3. Property-copy hot loop (`for...in` + `hasOwnProperty` + `Object.hasOwn`).
        function copyProps(src) {
            const dst = {};
            for (const k in src) {
                if (src.hasOwnProperty(k) && Object.hasOwn(src, k)) {
                    dst[k] = src[k];
                }
            }
            return dst;
        }

        // 4. Native T2-to-T2 caller invoking `createEl` with varying arg counts (0, 1, 3 children).
        function renderTree(n) {
            let acc = 0;
            const Comp = { defaultProps: { role: "item", tabIndex: 0 } };
            for (let i = 0; i < n; i++) {
                const e0 = createEl("span", { id: i, key: i, cls: "a" });
                const e1 = createEl("div", { id: i, cls: "b", ref: null }, e0);
                const e3 = createEl(Comp, { id: i, title: "t" + i }, e0, e1, i);
                acc += e3.props.children.length + e3.props.tabIndex + e3.props.role.length;
                const d = diffProps(
                    { a: 1, b: i, style: { color: "red", margin: 1 } },
                    { b: i + 1, c: 3, style: { color: "blue", padding: 2 } }
                );
                const cp = copyProps({ x: i, y: i + 1, z: i + 2, w: "ok" });
                acc += d + cp.x + cp.z;
            }
            return acc;
        }

        // 5. Mid-loop mutation / delete / prototype modification / Proxy / Array edge cases.
        function forInMutate(obj, mode) {
            const seen = [];
            for (const k in obj) {
                seen.push(k);
                if (mode === 1 && k === "a") {
                    delete obj.b;
                } else if (mode === 2 && k === "a") {
                    Object.setPrototypeOf(obj, { p: 99 });
                } else if (mode === 3 && k === "a") {
                    obj[0] = "idx";
                }
            }
            return seen.join(",");
        }

        // 6. Cold escape of top-level virtual `arguments` and non-integer index deopt.
        function sumOrEscape(idx, escape) {
            let s = arguments.length;
            if (escape) {
                return Array.prototype.slice.call(arguments).join(":");
            }
            return s + ":" + String(arguments[idx]);
        }

        // 7. Test262 evaluation order: Object.hasOwn(O, P) evaluates ToObject(O) before ToPropertyKey(P),
        //    whereas Object.prototype.hasOwnProperty(V) evaluates ToPropertyKey(V) before ToObject(this).
        function testEvalOrder() {
            const log = [];
            const badKey = { toString() { log.push("key"); return "a"; } };
            try { Object.hasOwn(null, badKey); } catch (e) { log.push("ho:" + e.name); }
            try { hasOwn.call(null, badKey); } catch (e) { log.push("hop:" + e.name); }
            return log.join("|");
        }

        // 8. React Fiber-loop shaped outer-closure assignments (`GetLocator`, `GetNameAndLocator`,
        //    `SetNameByLocator`): `Y = b`, `dh = !1`, `rh |= node.lanes`, including mid-expression deopt.
        const fiberHarness = (function () {
            var __wip = null;
            var __lanes = 0;
            var __dirty = false;
            function fiberStep(node) {
                if (node !== null) {
                    __dirty = true;
                    __lanes |= node.lanes;
                    __wip = node;
                } else {
                    __dirty = false;
                    __wip = null;
                }
                return __lanes;
            }
            return {
                fiberStep,
                summary() { return __lanes + "|" + __dirty + "|" + (__wip ? __wip.lanes : -1); },
            };
        })();
        const fiberStep = fiberHarness.fiberStep;
        globalThis.__o30_fiberStep = fiberStep;
        let fiberAcc = 0;
        for (let i = 0; i < 80; i++) {
            fiberAcc += fiberStep({ lanes: (i & 7) + 1 });
            fiberAcc += fiberStep(null);
        }
        // Trigger mid-expression shape deopt inside `__lanes |= node.lanes` (between GetNameAndLocator & SetNameByLocator).
        fiberAcc += fiberStep({ extra: 1, lanes: 16 });

        globalThis.__o30_createEl = createEl;
        globalThis.__o30_diffProps = diffProps;
        globalThis.__o30_copyProps = copyProps;
        globalThis.__o30_renderTree = renderTree;

        let out = renderTree(120);
        for (let k = 0; k < 60; k++) {
            out += renderTree(2);
        }
        // Warm up forInMutate & sumOrEscape on fast path, then trigger deopt paths.
        let mutRes = "";
        for (let i = 0; i < 80; i++) {
            mutRes = forInMutate({ a: 1, b: 2, c: 3 }, 0);
        }
        const m1 = forInMutate({ a: 1, b: 2, c: 3 }, 1);
        const m2 = forInMutate({ a: 1, b: 2, c: 3 }, 2);
        const m3 = forInMutate({ a: 1, b: 2, c: 3 }, 3);
        const mArr = forInMutate(["u", "v"], 0);
        const mProxy = forInMutate(new Proxy({ k1: 1, k2: 2 }, {}), 0);

        let argRes = "";
        for (let i = 0; i < 80; i++) {
            argRes = sumOrEscape(i & 1, false, "X", "Y");
        }
        const argEsc = sumOrEscape(0, true, "P", "Q");
        const argNonInt = sumOrEscape("length", false, "P", "Q");
        const argOob = sumOrEscape(9, false, "P", "Q");
        const orderRes = testEvalOrder();

        out + "|" + mutRes + "|" + m1 + "|" + m2 + "|" + m3 + "|" + mArr + "|" + mProxy
            + "|" + argRes + "|" + argEsc + "|" + argNonInt + "|" + argOob + "|" + orderRes
            + "|" + fiberAcc + "|" + fiberHarness.summary()
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0 o30");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    let got = def.eval(Source::from_bytes(script)).expect("def o30");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got, expected);

    // Run a second hot batch after background T2 install to verify T2 execution & zero deopt loop.
    let post = "{ let s = renderTree(160); for (let i = 0; i < 120; i++) s += __o30_fiberStep({ lanes: i & 31 }); s }";
    let exp_post = t0.eval(Source::from_bytes(post)).expect("t0 o30 post");
    let got_post = def.eval(Source::from_bytes(post)).expect("def o30 post");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_post, exp_post);
    let post2 = "{ let s = renderTree(160); for (let i = 0; i < 120; i++) s += __o30_fiberStep({ lanes: i & 31 }); s }";
    let exp_post2 = t0.eval(Source::from_bytes(post2)).expect("t0 o30 post2");
    let got_post2 = def.eval(Source::from_bytes(post2)).expect("def o30 post2");
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_post2, exp_post2);

    for name in [
        "__o30_createEl",
        "__o30_diffProps",
        "__o30_copyProps",
        "__o30_renderTree",
        "__o30_fiberStep",
    ] {
        let f = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install live T2 OptCode (flags={:#x}, diag={:?})",
            boa_core::vm::feedback::FeedbackVector::flags(fb),
            boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr())
                .map(|(cb, _, _)| crate::opt::diagnose_code_block(&mut def, &cb, Some(fb)))
        );
    }

    // Stress Moving GC (`move_all = true; verify = true`) under eager T2 compilation.
    let mut eager = Context::default();
    eager.jit_options_mut().apply_tier(TierMode::T2Eager);
    {
        let mut heap_opts = eager.heap_options_mut();
        heap_opts.move_all = true;
        heap_opts.verify = true;
    }
    let got_eager = eager.eval(Source::from_bytes(script)).expect("eager o30");
    assert_eq!(got_eager, expected);
    let got_eager_post = eager
        .eval(Source::from_bytes(post))
        .expect("eager o30 post");
    assert_eq!(got_eager_post, exp_post);
}

#[test]
fn o30_for_in_direct_callback_slow_deopt() {
    let script = r#"
        "use strict";
        // Regression: a pure `for...in` function (`iter_loop_count > 0`, `has_for_of_handlers == false`)
        // invoked through `Array.prototype.forEach` / `Function.prototype.call` / T2-to-T2 must not
        // lose its active `ForInIterator` when a `ShapeMismatch` deopt fires inside the loop body.
        function sumForIn(entry) {
            let acc = 0;
            const obj = entry.obj;
            for (const k in obj) {
                if (Object.prototype.hasOwnProperty.call(obj, k)) {
                    // Monomorphic property access on `entry.meta` that will ShapeMismatch-deopt.
                    acc += entry.meta.weight + k.length;
                }
            }
            return acc;
        }
        const proto = { inherited: 1 };
        const slowObj = Object.create(proto);
        slowObj.a = 1;
        slowObj.bb = 2;
        slowObj.ccc = 3;

        const fastObj = { x: 1, yy: 2, zzz: 3 };
        const warmMeta = { weight: 10 };
        const deoptMeta = { extra: 0, weight: 7 };

        const batch = [];
        for (let i = 0; i < 80; i++) {
            batch.push({ obj: fastObj, meta: warmMeta });
        }
        // Trigger slow-path `ForInIterator` + mid-loop `ShapeMismatch` via `Array.prototype.forEach`.
        let total = 0;
        batch.forEach(function(item) {
            total += sumForIn(item);
        });
        const mixed = [
            { obj: fastObj, meta: warmMeta },
            { obj: slowObj, meta: deoptMeta },
            { obj: ["u", "vv"], meta: deoptMeta },
            { obj: fastObj, meta: deoptMeta },
        ];
        mixed.forEach(sumForIn);
        for (let i = 0; i < mixed.length; i++) {
            total += sumForIn.call(null, mixed[i]);
        }
        // Also test throwing inside slow `for...in` invoked via `forEach` leaves no leaked iterator.
        function throwInForIn(obj) {
            for (const k in obj) {
                if (k === "bb") throw new Error("stop");
            }
        }
        for (let i = 0; i < 80; i++) {
            throwInForIn({ a: 1 });
        }
        let caught = 0;
        try {
            [slowObj].forEach(throwInForIn);
        } catch (e) {
            caught += 1;
        }
        total + ":" + caught
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0");

    for tier in [TierMode::Default, TierMode::T2Eager] {
        let mut ctx = Context::default();
        ctx.jit_options_mut().apply_tier(tier);
        let got = ctx.eval(Source::from_bytes(script)).expect("jit");
        crate::opt::bg::wait_bg_compiles_for_test(&mut ctx);
        assert_eq!(got, expected, "mismatch in {tier:?}");
    }
}

#[test]
fn o31_osr_for_in_and_for_of_entry_type_mismatch_preserves_iterator() {
    let script = r#"
        "use strict";
        // Regression: hoisting an OSR-entry `GuardInt32` into the entry block of an active
        // `for...in` or `for...of` loop must preserve the live virtual iterator slot in
        // `osr_entry_fs` instead of overwriting it with `this`/`env`/`args` from `osr_buf`.
        function scanForIn(obj, initAcc) {
            let acc = initAcc;
            let n = 0;
            for (const k in obj) {
                n = (n + 1) | 0;
                acc = acc + 1;
                if (k === "trigger") {
                    acc = acc + 0.5;
                }
            }
            return acc + ":" + n;
        }
        function scanForOf(iter, initAcc) {
            let acc = initAcc;
            let n = 0;
            for (const v of iter) {
                n = (n + 1) | 0;
                acc = acc + v;
            }
            return acc + ":" + n;
        }

        const bigObj = {};
        for (let i = 0; i < 60; i++) {
            bigObj["k" + i] = i;
        }
        // Warm OSR with integer `acc` so `repr` hoists `GuardInt32(acc)` into OSR entry.
        const r1 = scanForIn.call({ marker: true }, bigObj, 0);
        // Re-enter OSR with non-Int32 `acc` (`0.25`) so the hoisted entry guard fails with
        // `TypeMismatch` directly at the `IteratorNext` header.
        const r2 = scanForIn.call({ marker: true }, bigObj, 0.25);

        const set = new Set();
        for (let i = 0; i < 60; i++) {
            set.add(i);
        }
        const r3 = scanForOf.call({ marker: true }, set, 0);
        const r4 = scanForOf.call({ marker: true }, set, 0.25);
        r1 + "|" + r2 + "|" + r3 + "|" + r4
    "#;

    let mut t0 = Context::default();
    t0.jit_options_mut().apply_tier(TierMode::T0);
    let expected = t0.eval(Source::from_bytes(script)).expect("t0");

    for tier in [TierMode::Default, TierMode::T2Eager] {
        let mut ctx = Context::default();
        ctx.jit_options_mut().apply_tier(tier);
        let got = ctx.eval(Source::from_bytes(script)).expect("jit");
        crate::opt::bg::wait_bg_compiles_for_test(&mut ctx);
        assert_eq!(got, expected, "mismatch in {tier:?}");
    }
}
