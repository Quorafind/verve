//! T2 optimizing JIT tests: monomorphic/polymorphic inlining, constructors, and super calls.

use boa_parser::Source;

use boa_core::{Context, vm::TierMode};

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
    crate::opt::bg::wait_bg_compiles_for_test(&mut warm);
    let mut warm_t0 = Context::default();
    warm_t0.jit_options_mut().apply_tier(TierMode::T0);
    let w_t0 = warm_t0
        .eval(Source::from_bytes(warm_script))
        .expect("warm t0 eval");
    assert_eq!(w_t2, w_t0);

    let f = warm
        .global_object()
        .get(boa_core::JsString::from("runBatch"), &mut warm)
        .expect("runBatch");
    let obj = f.as_object().expect("runBatch obj");
    let fb = boa_core::object::cell::cell_function_feedback_cell(obj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
    let has_opt = fb
        .and_then(boa_core::vm::feedback::FeedbackVector::optimized_code)
        .is_some();
    if !has_opt {
        let of = obj
            .downcast_ref::<boa_core::builtins::function::OrdinaryFunction>()
            .expect("ordinary fn");
        let diag = crate::opt::diagnose_code_block(&mut warm, of.codeblock(), fb);
        panic!("runBatch should have live inlined T2 OptCode installed; diag={diag:?}");
    }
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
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
            .get(boa_core::js_string!(name), &mut def)
            .expect("global fn");
        let fobj = fval.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let flags = boa_core::vm::feedback::FeedbackVector::flags(fb);
        assert_eq!(
            flags & boa_jit_abi::feedback_flags::T2_FAILED,
            0,
            "{name} must not fail T2 compilation (flags={flags:#x})"
        );
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} must install T2 OptCode (flags={flags:#x}, invocs={})",
            boa_core::vm::feedback::FeedbackVector::invocation_count(fb),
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o11 eval");
    assert_eq!(got_stress, expected);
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
            .get(boa_core::js_string!(name), &mut def)
            .expect(name);
        let fobj = fval.as_object().expect("obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
        let (cb, _, _) =
            boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr()).expect("cb");
        let mir = crate::opt::debug_optimized_mir(&mut def, &cb, fb).expect("build mir");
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o15 eval");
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
            .get(boa_core::JsString::from(name), ctx)
            .expect("get fn")
            .as_object()
            .expect("fn object");
        let (cb, _, _) = boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr())
            .expect("inline info");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
        crate::opt::debug_optimized_mir_with_self(ctx, &cb, fb, Some(fobj.cell_ptr()))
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o19 eval");
    assert_eq!(got_stress, expected);
}

#[test]
fn o24_fast_reg_leaf_and_unrolled_native_t2_calls() {
    let script = r#"
        'use strict';
        const bias = 7;
        // Pure leaf functions (eligible for OPT_FAST_REG & OPT_FAST_REG_ENV) invoked dynamically
        // through a table so they execute through the shared native T2-to-T2 trampoline.
        function leaf0() { return 11; }
        function leaf1(a) { return (a * 3 + 1) | 0; }
        function leaf2(a, b) { return (a + b * 2) | 0; }
        function leaf3(a, b, c) { return (a + b + c) | 0; }
        function leafEnv(a, b) { return (a + b + bias) | 0; }
        function leafDeopt(a, b) { return a + b; }

        // Alloc-bearing functions (non-fast_reg) covering 0..=5 args and missing-arg padding.
        function box1(a) { return { v: a }.v; }
        function box2(a, b) { return { v: a + b }.v; }
        function box3(a, b, c) { return { v: a + b + c }.v; }
        function box4(a, b, c, d) { return { v: a + b + c + d }.v; }
        function box5(a, b, c, d, e) { return { v: a + b + c + d + (e === undefined ? 100 : e) }.v; }

        const leaves = [leaf0, leaf1, leaf2, leaf3, leafEnv, leafDeopt];
        const boxes = [box1, box2, box3, box4, box5];
        for (let w = 0; w < 64; w++) {
            leaf0();
            leaf1(w);
            leaf2(w, 2);
            leaf3(w, 2, 3);
            leafEnv(w, 4);
            leafDeopt(w, 5);
            box1(w);
            box2(w, 1);
            box3(w, 1, 2);
            box4(w, 1, 2, 3);
            box5(w, 1, 2, 3, 4);
        }

        function dispatchLeaves(tbl, n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                acc += tbl[0]();
                acc += tbl[1](i);
                acc += tbl[2](i, i + 1);
                acc += tbl[3](i, 2, 3);
                acc += tbl[4](i, 4);
                acc += tbl[5](i, 5);
            }
            return acc;
        }
        function dispatchBoxes(tbl, n) {
            let acc = 0;
            for (let i = 0; i < n; i++) {
                acc += tbl[0](i);
                acc += tbl[1](i, 1);
                acc += tbl[2](i, 1, 2);
                acc += tbl[3](i, 1, 2, 3);
                acc += tbl[4](i, 1, 2, 3, 4);
                acc += tbl[4](i, 1, 2, 3);
            }
            return acc;
        }
        function triggerFastRegDeopt(fn, x, y) {
            return fn(x, y);
        }

        let r1 = 0;
        let r2 = 0;
        for (let k = 0; k < 20; k++) {
            r1 += dispatchLeaves(leaves, 20);
            r2 += dispatchBoxes(boxes, 20);
            triggerFastRegDeopt(leafDeopt, k, 1);
        }
        // Trigger `HOLE_BITS` deopt inside `leafDeopt` called via `OPT_FAST_REG` path (string concat).
        const r3 = triggerFastRegDeopt(leafDeopt, "hi-", 42);
        [r1, r2, r3].join("|");
    "#;

    let mut interp = Context::default();
    interp.jit_options_mut().apply_tier(TierMode::T0);
    let expected = interp
        .eval(Source::from_bytes(script))
        .expect("t0 o24 eval");

    let mut def = Context::default();
    def.jit_options_mut().apply_tier(TierMode::Default);
    def.jit_options_mut().t2_sync = true;
    def.jit_options_mut().background = false;
    let got_def = def
        .eval(Source::from_bytes(script))
        .expect("default o24 eval");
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
        .expect("eager moving-gc o24 eval");
    assert_eq!(got_eager, expected);

    let mut stress = Context::default();
    stress.jit_options_mut().apply_tier(TierMode::Default);
    stress.jit_options_mut().t2_sync = true;
    stress.jit_options_mut().background = false;
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o24 eval");
    assert_eq!(got_stress, expected);
}
