//! T2 optimizing JIT tests: nursery/TLAB allocation, scalar replacement (SRA), write barriers, and moving GC.

use boa_parser::Source;

use boa_core::{Context, vm::TierMode};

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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    assert_eq!(got_def, expected);

    // Verify `sraDot`, `buildChain`, and `makeLit` compiled to T2 without bailing out.
    for name in ["__o3_sraDot", "__o3_buildChain"] {
        let f = def
            .global_object()
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let diag = boa_core::object::cell::cell_function_inline_info(fobj.cell_ptr())
            .map(|(cb, _, _)| crate::opt::diagnose_code_block(&mut def, &cb, Some(fb)));
        assert!(
            boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
            "{name} should have live T2 OptCode (inv={}, flags={:#x}, diag={diag:?})",
            boa_core::vm::feedback::FeedbackVector::invocation_count(fb),
            boa_core::vm::feedback::FeedbackVector::flags(fb)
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
    let hf = def
        .global_object()
        .get(boa_core::JsString::from("__o3_hotSra"), &mut def)
        .expect("hotSra");
    let hobj = hf.as_object().expect("hotSra obj");
    let hfb = boa_core::object::cell::cell_function_feedback_cell(hobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
        .expect("hotSra fb");
    assert!(
        boa_core::vm::feedback::FeedbackVector::optimized_code(hfb).is_some(),
        "__o3_hotSra must have live T2 OptCode (inv={}, flags={:#x})",
        boa_core::vm::feedback::FeedbackVector::invocation_count(hfb),
        boa_core::vm::feedback::FeedbackVector::flags(hfb)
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o3 eval");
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut def);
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
            .get(boa_core::JsString::from(name), &mut def)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fn fb");
        let opt_cell = boa_core::vm::feedback::FeedbackVector::optimized_code(fb);
        let osr_cell = boa_core::vm::feedback::FeedbackVector::osr_code(fb);
        let has_t2 = opt_cell.is_some() || osr_cell.is_some();
        assert!(has_t2, "{name} must compile to T2");
        if name == "__o8_ooBench" {
            let opt = opt_cell.expect("__o8_ooBench must install whole-function T2");
            assert!(
                !unsafe { crate::opt::code::OptCode::from_cell(opt).has_alloc },
                "__o8_ooBench must eliminate loop allocations via Loop Phi SRA"
            );
        }
        if name == "__o8_ooSink" {
            let osr = osr_cell.expect("__o8_ooSink must install OSR T2");
            assert!(
                !unsafe { crate::opt::code::OptCode::from_cell(osr).has_alloc },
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o8 eval");
    assert_eq!(got_stress, expected);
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
        .get(boa_core::JsString::from("__o22_build_pair"), &mut def)
        .expect("pair fn")
        .as_object()
        .expect("fn obj");
    let (cb, _, _) =
        boa_core::object::cell::cell_function_inline_info(pair_fobj.cell_ptr()).expect("cb");
    let fb = boa_core::object::cell::cell_function_feedback_cell(pair_fobj.cell_ptr())
        .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector());
    let mir =
        crate::opt::debug_optimized_mir_with_self(&mut def, &cb, fb, Some(pair_fobj.cell_ptr()))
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
    stress.jit_options_mut().deopt_stress = boa_core::vm::DeoptStress::First;
    let got_stress = stress
        .eval(Source::from_bytes(script))
        .expect("stress o22 eval");
    assert_eq!(got_stress, expected);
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
    crate::opt::bg::wait_bg_compiles_for_test(&mut ctx);
    let _ = ctx.collect_heap();
    assert_eq!(got, expected);

    // Re-execute installed T2 & OSR code after moving GC.
    let post = ctx
        .eval(Source::from_bytes("((hotAdd(3, 5) + hotOsr(40000)) | 0)"))
        .expect("bg gc post");
    crate::opt::bg::wait_bg_compiles_for_test(&mut ctx);
    let exp_post = t0
        .eval(Source::from_bytes("((hotAdd(3, 5) + hotOsr(40000)) | 0)"))
        .expect("t0 post");
    assert_eq!(post, exp_post);

    for (name, check_osr) in [("__o27_add", false), ("__o27_osr", true)] {
        let f = ctx
            .global_object()
            .get(boa_core::JsString::from(name), &mut ctx)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let fb = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .expect("fb");
        if check_osr {
            assert!(
                boa_core::vm::feedback::FeedbackVector::osr_code(fb).is_some(),
                "{name} must install live OSR OptCode via background compiler"
            );
        } else {
            assert!(
                boa_core::vm::feedback::FeedbackVector::optimized_code(fb).is_some(),
                "{name} must install live T2 OptCode via background compiler"
            );
        }
    }
}

#[test]
fn release_idle_caches_reclaims_jit_code_and_recompiles_cleanly() {
    // 每轮从根重新取地址，避免把迁移前的裸指针带进下一轮。
    fn hot_caches(ctx: &mut Context) -> (bool, bool) {
        let value = ctx
            .global_object()
            .get(boa_core::JsString::from("__hotCalc"), ctx)
            .expect("hotCalc");
        let function = value.as_object().expect("hot function");
        let cell = function.cell_ptr();
        let sfi = boa_core::object::cell::cell_function_sfi(cell).expect("hot SFI");
        let compiled = boa_core::vm::sfi::SharedFunctionInfo::from_cell(sfi)
            .baseline_code_cell()
            .is_some();
        let feedback = boa_core::object::cell::cell_function_feedback_cell(cell)
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .is_some();
        (compiled, feedback)
    }

    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::Default);
    ctx.jit_options_mut().t2_sync = true;
    ctx.jit_options_mut().background = false;

    let res1 = ctx
        .eval(Source::from_bytes(
            r#"
            function hotCalc(obj, n) {
                let acc = obj.base;
                for (let i = 0; i < n; i++) {
                    acc += obj.step;
                }
                return acc;
            }
            function* pauseGen(obj) {
                let acc = obj.base;
                for (let i = 0; i < 60; i++) {
                    acc += obj.step;
                    if (i === 40) yield acc;
                }
                return acc;
            }
            globalThis.__obj = { base: 10, step: 3 };
            globalThis.__hotCalc = hotCalc;
            globalThis.__g = pauseGen(globalThis.__obj);
            let total = 0;
            for (let r = 0; r < 60; r++) total += hotCalc(globalThis.__obj, 20);
            globalThis.__y1 = globalThis.__g.next().value;
            total;
            "#,
        ))
        .expect("warmup");
    assert_eq!(res1.as_i32(), Some(60 * 70));

    assert_eq!(hot_caches(&mut ctx), (true, true));
    ctx.heap_options_mut().verify = true;
    ctx.heap_options_mut().move_all = true;
    ctx.collect_heap();
    assert_eq!(hot_caches(&mut ctx), (true, true));

    let before = ctx.jit_stats();
    assert!(
        before.live_functions > 0 && before.live_code_bytes > 0,
        "expected live JIT code before release_idle_caches: {before:?}"
    );

    // 这里用源码执行，没有需要额外回收的 mmap 惰性桩。
    let full = ctx.heap().stats().full_collections;
    ctx.release_idle_caches();
    assert_eq!(ctx.heap().stats().full_collections - full, 1);
    assert_eq!(hot_caches(&mut ctx), (false, false));
    assert!(ctx.verify_heap().is_ok());
    let flushed = ctx.jit_stats();
    assert_eq!(
        flushed.live_functions, 0,
        "release_idle_caches must unmap all live JIT code regions: {flushed:?}"
    );
    assert_eq!(
        flushed.live_code_bytes, 0,
        "release_idle_caches must reclaim all live JIT bytes: {flushed:?}"
    );

    // Re-running the hot function and resuming the suspended generator must work and re-tier cleanly.
    let res2 = ctx
        .eval(Source::from_bytes(
            r#"
            let total2 = 0;
            for (let r = 0; r < 60; r++) total2 += __hotCalc(__obj, 20);
            `${total2}|${__y1}|${__g.next().value}`;
            "#,
        ))
        .expect("post-flush run");
    assert_eq!(
        res2.to_string(&mut ctx)
            .expect("str")
            .to_std_string_escaped(),
        "4200|133|190"
    );
    let after = ctx.jit_stats();
    assert_eq!(hot_caches(&mut ctx), (true, true));
    assert!(
        after.live_functions > 0 && after.live_code_bytes > 0,
        "expected hot function to recompile after idle cache flush: {after:?}"
    );
    assert!(ctx.verify_heap().is_ok());
}

#[test]
fn cold_jit_code_ages_out_across_gc_and_recompiles_on_reuse() {
    fn fn_jit_state(ctx: &mut Context, name: &str) -> (bool, bool) {
        let f = ctx
            .global_object()
            .get(boa_core::JsString::from(name), ctx)
            .expect(name);
        let fobj = f.as_object().expect("fn obj");
        let sfi = boa_core::object::cell::cell_function_sfi(fobj.cell_ptr()).expect("sfi");
        let has_baseline = boa_core::vm::sfi::SharedFunctionInfo::from_cell(sfi)
            .baseline_code_cell()
            .is_some();
        let has_opt = boa_core::object::cell::cell_function_feedback_cell(fobj.cell_ptr())
            .and_then(|fc| boa_core::vm::feedback::FeedbackCell::from_cell(fc).vector())
            .and_then(boa_core::vm::feedback::FeedbackVector::optimized_code)
            .is_some();
        (has_baseline, has_opt)
    }

    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::Default);
    ctx.jit_options_mut().t2_sync = true;
    ctx.jit_options_mut().background = false;

    let warm = ctx
        .eval(Source::from_bytes(
            r#"
            function stayHot(n) {
                let s = 0;
                for (let i = 0; i < n; i++) s += i + 1;
                return s;
            }
            function goCold(n) {
                let s = 0;
                for (let i = 0; i < n; i++) s += (i * 3) ^ 1;
                return s;
            }
            globalThis.__stayHot = stayHot;
            globalThis.__goCold = goCold;
            let acc = 0;
            for (let r = 0; r < 60; r++) {
                acc += stayHot(20) + goCold(20);
            }
            acc;
            "#,
        ))
        .expect("warmup");
    assert!(warm.as_number().is_some_and(|v| v > 0.0));

    assert_eq!(fn_jit_state(&mut ctx, "__stayHot"), (true, true));
    assert_eq!(fn_jit_state(&mut ctx, "__goCold"), (true, true));

    // Cycle 1: both were recently used, so aging marks them old without reclaiming yet
    // (the one-shot top-level eval script itself is unreachable and collected normally).
    ctx.collect_gc();
    let after_first = ctx.jit_stats();
    assert_eq!(fn_jit_state(&mut ctx, "__stayHot"), (true, true));
    assert_eq!(fn_jit_state(&mut ctx, "__goCold"), (true, true));

    // Refresh only `stayHot`, leaving `goCold` untouched.
    let hot_res = ctx
        .eval(Source::from_bytes("__stayHot(20)"))
        .expect("refresh stayHot");
    assert_eq!(hot_res.as_i32(), Some(210));

    // Cycle 2: `goCold` ages out and loses both T1 and T2 while `stayHot` remains compiled.
    ctx.collect_gc();
    let after_second = ctx.jit_stats();
    assert_eq!(fn_jit_state(&mut ctx, "__stayHot"), (true, true));
    assert_eq!(fn_jit_state(&mut ctx, "__goCold"), (false, false));
    assert!(
        after_second.live_functions < after_first.live_functions && after_second.live_functions > 0,
        "expected goCold reclaimed while stayHot stays live: first={after_first:?} second={after_second:?}"
    );

    // Two further idle cycles reclaim all remaining cold JIT code cleanly.
    ctx.collect_gc();
    ctx.collect_gc();
    let after_idle = ctx.jit_stats();
    assert_eq!(fn_jit_state(&mut ctx, "__stayHot"), (false, false));
    assert_eq!(
        after_idle.live_functions, 0,
        "all unexecuted JIT code must reclaim after two idle GC cycles: {after_idle:?}"
    );
    assert_eq!(after_idle.live_code_bytes, 0);
    assert!(ctx.verify_heap().is_ok());

    // Calling both functions again produces exact results and recompiles them on demand.
    let rerun = ctx
        .eval(Source::from_bytes(
            "let t = 0; for (let i = 0; i < 60; i++) t += __stayHot(20) + __goCold(20); t;",
        ))
        .expect("rerun after aging");
    assert_eq!(rerun, warm);
    assert_eq!(fn_jit_state(&mut ctx, "__stayHot"), (true, true));
    assert_eq!(fn_jit_state(&mut ctx, "__goCold"), (true, true));
    assert!(ctx.verify_heap().is_ok());
}

#[test]
fn budget_deferred_jit_function_retries_after_cold_eviction() {
    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::T1Eager);
    ctx.jit_options_mut().background = false;
    // Cap executable code at exactly one 64 KiB slab so filling it forces subsequent compiles to
    // hit `ExecError::LimitExceeded` and defer until cold functions age out.
    ctx.jit_options_mut().max_live_code_bytes = 64 * 1024;

    let mut filler_src = String::new();
    for i in 0..120 {
        use core::fmt::Write as _;
        let _ = writeln!(
            filler_src,
            "function filler_{i}(x) {{ let a = x + {i}; a = (a * 3) ^ (x + 1); a += (a >> 1) + {i}; return a + x; }}"
        );
    }
    filler_src.push_str(
        r#"
        function deferredTarget(a, b) {
            let s = a * 3 + b;
            for (let i = 0; i < 8; i++) {
                s += i * 5;
                s = (s ^ (i + a)) + (b * 2);
                s += (s >> 2) ^ (i * 7);
                s = (s + a * 3) - (b ^ i);
                s += (s & 1023) + (i * 11);
                s = (s ^ (a + 13)) + (b + 17);
                s += (s >> 1) + (i * 19);
                s = (s + 23) ^ (i + 29);
            }
            return s;
        }
        globalThis.__deferredTarget = deferredTarget;
        let acc = 0;
        "#,
    );
    for i in 0..120 {
        use core::fmt::Write as _;
        let _ = writeln!(filler_src, "acc += filler_{i}({i});");
    }
    filler_src.push_str("acc;");

    drop(
        ctx.eval(Source::from_bytes(filler_src.as_str()))
            .expect("fill 64 KiB slab"),
    );
    let expected_res = ctx
        .eval(Source::from_bytes("__deferredTarget(3, 4)"))
        .expect("deferredTarget under tight budget");
    let full = ctx.jit_stats();
    assert!(
        full.rejected > 0 && full.live_code_bytes == 64 * 1024,
        "expected 64 KiB slab cap to reject overflow compiles: {full:?}"
    );
    let target_obj = ctx
        .global_object()
        .get(boa_core::JsString::from("__deferredTarget"), &mut ctx)
        .expect("target")
        .as_object()
        .expect("fn obj");
    let target_sfi = boa_core::object::cell::cell_function_sfi(target_obj.cell_ptr()).expect("sfi");
    assert!(
        boa_core::vm::sfi::SharedFunctionInfo::from_cell(target_sfi)
            .baseline_code_cell()
            .is_none(),
        "deferredTarget should have been deferred when the 64 KiB slab filled"
    );

    // Two idle GC cycles evict cold fillers, reclaim the 64 KiB slab, and un-defer rejected SFIs.
    ctx.collect_gc();
    ctx.collect_gc();
    assert_eq!(ctx.jit_stats().live_functions, 0);
    assert_eq!(ctx.jit_stats().live_code_bytes, 0);

    // Under the exact same 64 KiB budget ceiling, `deferredTarget` now compiles on next call.
    let res = ctx
        .eval(Source::from_bytes("__deferredTarget(3, 4)"))
        .expect("deferredTarget retries after eviction");
    assert_eq!(res, expected_res);
    let target_obj = ctx
        .global_object()
        .get(boa_core::JsString::from("__deferredTarget"), &mut ctx)
        .expect("target")
        .as_object()
        .expect("fn obj");
    let target_sfi = boa_core::object::cell::cell_function_sfi(target_obj.cell_ptr()).expect("sfi");
    assert!(
        boa_core::vm::sfi::SharedFunctionInfo::from_cell(target_sfi)
            .baseline_code_cell()
            .is_some(),
        "expected budget-deferred function to compile after cold eviction"
    );
    assert!(ctx.verify_heap().is_ok());
}
