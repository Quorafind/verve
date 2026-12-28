//! Targeted unit tests for JIT v2 Phase J5-2:
//! - Typed `CacheIrWriter`, `CacheIrDecoder`, `verify_cache_ir`, and code-sharing `ops_hash`
//! - `FastStub` derivation and execution (own fixed/dynamic load & store, proto load + validity,
//!   array/string length, dense element load & store)
//! - Linear `run_stub_linear` (getters, setters, `AddSlotAndChangeShape`, typed arrays, protectors)
//! - Polymorphic IC chain state machine (`Uninitialized -> Monomorphic -> Polymorphic(4) -> Megamorphic`)
//! - Moving GC weak-field relocation, dead-shape/invalidated-validity pruning, and `MegamorphicCache`

use boa_jit_abi::{FeedbackIcState, FeedbackSlotKind};
use boa_parser::Source;

use crate::{
    Context, JsValue, js_string,
    object::{
        cell::cell_shape_ptr,
        prototype::{ensure_valid_cell, invalidate_prototype_chain},
        shape::v2::ShapeCell,
    },
    vm::{
        cache_ir::{
            CacheIrStub, CacheIrWriter, FastStub, IcKind, MegamorphicHit, MegamorphicKind,
            attach_stub_to_slot, run_ic_chain_get, run_ic_chain_set, verify_cache_ir,
        },
        feedback::{FeedbackMetadata, FeedbackVector},
    },
};

fn eval(context: &mut Context, code: &str) -> JsValue {
    context
        .eval(Source::from_bytes(code))
        .expect("script should succeed")
}

#[test]
fn cache_ir_verifier_rejects_malformed_and_valid_stubs_share_ops_hash() {
    let context = &mut Context::default();
    let o1 = eval(context, "({ a: 10, b: 20 })").as_object().expect("o1");
    let o2 = eval(context, "({ x: 30, y: 40 })").as_object().expect("o2");

    let mut w1 = CacheIrWriter::new(IcKind::GetNamed.input_count());
    let obj1 = w1.guard_to_object(w1.input(0));
    w1.guard_shape(obj1, cell_shape_ptr(o1.cell_ptr()));
    let v1 = w1.load_fixed_slot(obj1, 0);
    w1.return_value(v1);
    let (ops1, fields1) = w1.finish();
    let s1 = CacheIrStub::new(IcKind::GetNamed, ops1, fields1).expect("valid stub 1");

    let mut w2 = CacheIrWriter::new(IcKind::GetNamed.input_count());
    let obj2 = w2.guard_to_object(w2.input(0));
    w2.guard_shape(obj2, cell_shape_ptr(o2.cell_ptr()));
    let v2 = w2.load_fixed_slot(obj2, 1);
    w2.return_value(v2);
    let (ops2, fields2) = w2.finish();
    let s2 = CacheIrStub::new(IcKind::GetNamed, ops2, fields2).expect("valid stub 2");

    // Out-of-line fields let distinct sites share identical CacheIR ops and T1 machine code.
    assert_eq!(s1.ops, s2.ops);
    assert_eq!(s1.ops_hash, s2.ops_hash);
    assert!(matches!(
        s1.fast,
        FastStub::OwnFixedLoad { slot_index: 0, .. }
    ));
    assert!(matches!(
        s2.fast,
        FastStub::OwnFixedLoad { slot_index: 1, .. }
    ));

    // Verifier rejects unknown opcodes, missing terminator, trailing bytes, undefined operands, OOB fields.
    assert!(verify_cache_ir(&[255], 0, 1).is_err());
    assert!(verify_cache_ir(&[1, 0, 1], 0, 1).is_err());
    assert!(verify_cache_ir(&[34, 34], 0, 1).is_err());
    assert!(verify_cache_ir(&[33, 5], 0, 1).is_err());
    assert!(verify_cache_ir(&[5, 0, 0, 0, 34], 0, 1).is_err());
}

#[test]
fn fast_stubs_execute_own_proto_length_and_dense_elements_with_validity_invalidation() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    let meta = FeedbackMetadata::from_slots(
        vec![
            FeedbackSlotKind::Ic,
            FeedbackSlotKind::Ic,
            FeedbackSlotKind::Ic,
            FeedbackSlotKind::Ic,
        ]
        .into_boxed_slice(),
    );
    let fb = FeedbackVector::alloc_in(None, &meta, 2048, context.heap_mut());
    context.push_vm_heap_root(fb);

    // Slot 0: own fixed load & store on `{ x: 42 }`.
    let obj_val = eval(context, "({ x: 42, y: 99 })");
    let obj = obj_val.as_object().expect("obj");
    let shape = cell_shape_ptr(obj.cell_ptr());

    let mut w_load = CacheIrWriter::new(IcKind::GetNamed.input_count());
    let o = w_load.guard_to_object(w_load.input(0));
    w_load.guard_shape(o, shape);
    let r = w_load.load_fixed_slot(o, 1);
    w_load.return_value(r);
    let (ops, fields) = w_load.finish();
    let stub = CacheIrStub::new(IcKind::GetNamed, ops, fields).expect("own load stub");
    assert_eq!(
        attach_stub_to_slot(context.vm_heap_roots()[0], 0, stub, context.heap_mut()),
        FeedbackIcState::Monomorphic
    );

    context.collect_heap();
    let fb_live = context.vm_heap_roots()[0];
    let hit = run_ic_chain_get(fb_live, 0, &obj_val, None, context).expect("get hit");
    assert_eq!(hit, Some(JsValue::new(99)));

    // Slot 1: prototype fixed load guarded by ValidityCell.
    eval(
        context,
        "const proto = { p: 777 }; const child = Object.create(proto);",
    );
    let proto_val = eval(context, "proto");
    let child_val = eval(context, "child");
    let proto_cell = proto_val.as_object().expect("proto").cell_ptr();
    let child_shape = cell_shape_ptr(child_val.as_object().expect("child").cell_ptr());
    let validity = ensure_valid_cell(proto_cell, context.heap_mut());

    let mut w_proto = CacheIrWriter::new(IcKind::GetNamed.input_count());
    let o = w_proto.guard_to_object(w_proto.input(0));
    w_proto.guard_shape(o, child_shape);
    w_proto.guard_validity(validity);
    let r = w_proto.load_proto_fixed_slot(proto_cell, 0);
    w_proto.return_value(r);
    let (ops, fields) = w_proto.finish();
    let stub = CacheIrStub::new(IcKind::GetNamed, ops, fields).expect("proto stub");
    assert!(matches!(
        stub.fast,
        FastStub::ProtoLoad {
            in_object: true,
            ..
        }
    ));
    attach_stub_to_slot(context.vm_heap_roots()[0], 1, stub, context.heap_mut());

    let fb_live = context.vm_heap_roots()[0];
    assert_eq!(
        run_ic_chain_get(fb_live, 1, &child_val, None, context).expect("proto hit"),
        Some(JsValue::new(777))
    );

    // Invalidating prototype chain marks stub stale, causes miss, and prunes it from the slot.
    invalidate_prototype_chain(proto_val.as_object().expect("proto").cell_ptr());
    assert_eq!(
        run_ic_chain_get(fb_live, 1, &child_val, None, context).expect("stale miss"),
        None
    );
    assert_eq!(FeedbackVector::ic_stub_head(fb_live, 1), None);

    // Slot 2 & 3: dense array load & store FastStubs.
    let arr_val = eval(context, "[10, 20, 30]");
    let mut w_el = CacheIrWriter::new(IcKind::GetKeyed.input_count());
    let ao = w_el.guard_to_object(w_el.input(0));
    w_el.guard_is_array(ao);
    let ai = w_el.guard_is_int32(w_el.input(1));
    let av = w_el.load_dense_element(ao, ai);
    w_el.return_value(av);
    let (ops, fields) = w_el.finish();
    let stub = CacheIrStub::new(IcKind::GetKeyed, ops, fields).expect("dense load stub");
    assert_eq!(stub.fast, FastStub::DenseElementLoad);
    attach_stub_to_slot(context.vm_heap_roots()[0], 2, stub, context.heap_mut());

    let mut w_es = CacheIrWriter::new(IcKind::SetKeyed.input_count());
    let ao = w_es.guard_to_object(w_es.input(0));
    w_es.guard_is_array(ao);
    let ai = w_es.guard_is_int32(w_es.input(1));
    w_es.store_dense_element(ao, ai, w_es.input(2));
    w_es.return_unit();
    let (ops, fields) = w_es.finish();
    let stub = CacheIrStub::new(IcKind::SetKeyed, ops, fields).expect("dense store stub");
    assert_eq!(stub.fast, FastStub::DenseElementStore);
    attach_stub_to_slot(context.vm_heap_roots()[0], 3, stub, context.heap_mut());

    let fb_live = context.vm_heap_roots()[0];
    assert!(
        run_ic_chain_set(
            fb_live,
            3,
            &arr_val,
            Some(&JsValue::new(1)),
            &JsValue::new(250),
            context
        )
        .expect("dense store hit")
    );
    assert_eq!(
        run_ic_chain_get(fb_live, 2, &arr_val, Some(&JsValue::new(1)), context)
            .expect("dense load hit"),
        Some(JsValue::new(250))
    );

    let _ = context.pop_vm_heap_root();
}

#[test]
fn ic_chain_transitions_polymorphic_to_megamorphic_and_megamorphic_cache_clears_on_gc() {
    let context = &mut Context::default();
    let meta = FeedbackMetadata::from_slots(vec![FeedbackSlotKind::Ic].into_boxed_slice());
    let fb = FeedbackVector::alloc_in(None, &meta, 2048, context.heap_mut());
    context.push_vm_heap_root(fb);

    // Build 5 distinct shapes to force Uninitialized -> Monomorphic -> Polymorphic(4) -> Megamorphic.
    let exprs = [
        "({ k: 1, a1: 0 })",
        "({ k: 2, a2: 0 })",
        "({ k: 3, a3: 0 })",
        "({ k: 4, a4: 0 })",
        "({ k: 5, a5: 0 })",
    ];
    let mut vals = Vec::new();
    for (i, src) in exprs.iter().enumerate() {
        let v = eval(context, src);
        let shape = cell_shape_ptr(v.as_object().expect("obj").cell_ptr());
        let mut w = CacheIrWriter::new(IcKind::GetNamed.input_count());
        let o = w.guard_to_object(w.input(0));
        w.guard_shape(o, shape);
        let r = w.load_fixed_slot(o, 0);
        w.return_value(r);
        let (ops, fields) = w.finish();
        let stub = CacheIrStub::new(IcKind::GetNamed, ops, fields).expect("stub");
        let state = attach_stub_to_slot(context.vm_heap_roots()[0], 0, stub, context.heap_mut());
        let expected_state = match i {
            0 => FeedbackIcState::Monomorphic,
            1..=3 => FeedbackIcState::Polymorphic,
            _ => FeedbackIcState::Megamorphic,
        };
        assert_eq!(state, expected_state, "step {i}");
        vals.push(v);
    }

    // Verify MegamorphicCache lookup, hit accounting, and clearing on full GC.
    let target_obj = vals[4].as_object().expect("obj 5");
    let shape_cell = cell_shape_ptr(target_obj.cell_ptr());
    // SAFETY: `shape_cell` is a live `ShapeCell` before GC.
    let shape_id = unsafe { ShapeCell::from_cell(shape_cell) }.id;
    let key = js_string!("k");
    context.vm.megamorphic_cache.insert(
        shape_cell,
        shape_id,
        key.clone(),
        MegamorphicHit {
            kind: MegamorphicKind::OwnFixed,
            holder: None,
            slot_index: 0,
        },
        None,
    );
    let hit = context
        .vm
        .megamorphic_cache
        .lookup(shape_cell, shape_id, &key);
    assert!(hit.is_some());
    assert_eq!(context.vm.megamorphic_cache.stats(), (1, 0));

    context.collect_heap();
    let shape_after = cell_shape_ptr(target_obj.cell_ptr());
    let miss_after_gc = context
        .vm
        .megamorphic_cache
        .lookup(shape_after, shape_id, &key);
    assert!(
        miss_after_gc.is_none(),
        "MegamorphicCache must be cleared on full GC"
    );
    let _ = context.pop_vm_heap_root();
}

#[test]
fn end_to_end_named_proto_accessor_add_and_megamorphic_ics() {
    let context = &mut Context::default();
    let res = eval(
        context,
        r#"
        // 1. Own fixed & dynamic slots + polymorphism + megamorphic cache
        function readX(o) { return o.x; }
        function writeX(o, v) { o.x = v; }
        const objs = [
            { x: 1, a1: 0 },
            { x: 2, a2: 0 },
            { x: 3, a3: 0 },
            { x: 4, a4: 0 },
            { x: 5, a5: 0 },
            { x: 6, a6: 0 },
        ];
        let sum = 0;
        for (let r = 0; r < 2; r++) {
            for (let i = 0; i < 6; i++) {
                writeX(objs[i], i + 10);
                sum += readX(objs[i]);
                sum += readX(objs[i]);
            }
        }

        // 2. Prototype chain load + invalidation + prototype getter/setter
        const base = { p: 100, _v: 1, get v() { return this._v * 2; }, set v(x) { this._v = x + 1; } };
        const mid = Object.create(base);
        const leaf = Object.create(mid);
        function getP(o) { return o.p; }
        function getV(o) { return o.v; }
        function setV(o, x) { o.v = x; }
        const p1 = getP(leaf) + getP(leaf);
        mid.p = 200;
        const p2 = getP(leaf) + getP(leaf);
        setV(leaf, 5);
        setV(leaf, 7);
        const v1 = getV(leaf) + getV(leaf);

        // 3. Constructor add-property transitions
        function Point(a, b, c) { this.a = a; this.b = b; this.c = c; }
        let psum = 0;
        for (let i = 0; i < 8; i++) {
            const pt = new Point(i, i + 1, i + 2);
            psum += pt.a + pt.b + pt.c;
        }

        // 4. Own accessor must not leak across same-shape instances
        const g1 = { get k() { return 11; } };
        const g2 = { get k() { return 22; } };
        function getK(o) { return o.k; }
        const gk = getK(g1) + getK(g2) + getK(g1);

        [sum, p1, p2, v1, psum, gk].join(",")
        "#,
    );
    assert_eq!(
        res.as_string().expect("string").to_std_string_escaped(),
        "300,200,400,32,108,44"
    );
    assert!(
        context.vm.megamorphic_cache.stats().0 > 0,
        "megamorphic site should record cache hits"
    );
}

#[test]
fn end_to_end_keyed_length_global_ics_and_code_cache_v9_roundtrip() {
    let source = r#"
        globalThis.gVal = 40;
        function run(arr, ta, str) {
            let s = gVal + arr.length + ta.length + str.length;
            for (let i = 0; i < arr.length; i++) {
                arr[i] += 1;
                ta[i] = ta[i] + 2;
                s += arr[i] + ta[i] + str[i % str.length].charCodeAt(0);
            }
            return s;
        }
        const a = [1, 2, 3, 4];
        const t = new Int32Array([10, 20, 30, 40]);
        run(a, t, "AB") + run(a, t, "AB")
    "#;
    let ctx1 = &mut Context::default();
    let script1 = crate::Script::parse(Source::from_bytes(source), None, ctx1).expect("parse");
    let bytes = script1
        .code_cache(ctx1)
        .expect("code_cache ok")
        .expect("code_cache bytes");
    let expected = script1.evaluate(ctx1).expect("eval1");

    let ctx2 = &mut Context::default();
    let script2 = crate::Script::from_code_cache(&bytes, source, None, None, ctx2)
        .expect("decode code_cache v9");
    let actual = script2.evaluate(ctx2).expect("eval2");
    assert_eq!(actual, expected);
    assert_eq!(actual.to_number(ctx2).expect("num"), 880.0);
}

#[test]
fn named_loads_preserve_values_and_fallbacks_across_moving_gc() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    eval(
        context,
        r#"
        const token = {};
        const record = { first: token };
        for (let i = 0; i < 40; ++i) record["padding" + i] = i;
        record.last = "payload-" + record.padding39;
        function first(o) { return o.first; }
        function last(o) { return o.last; }
        for (let i = 0; i < 12; ++i) {
            if (first(record) !== token || last(record) !== "payload-39") throw Error("warmup");
        }
        record.first = "changed";
        record.last = token;
        "#,
    );
    context.collect_heap();
    let result = eval(
        context,
        r#"
        if (first(record) !== "changed" || last(record) !== token) throw Error("relocation");
        let calls = 0;
        Object.defineProperty(record, "first", {
            get() { ++calls; return this.last; }, configurable: true
        });
        if (first(record) !== token || calls !== 1) throw Error("getter");
        const proxy = new Proxy(record, { get(o, k) { ++calls; return k; } });
        if (last(proxy) !== "last" || calls !== 2) throw Error("proxy");
        delete record.last;
        Object.setPrototypeOf(record, { last: 73 });
        if (last(record) !== 73 || first(record) !== 73 || calls !== 3) throw Error("inherited");
        const child = { __proto__: record, last: 91, read() { return super.first; } };
        if (child.read() !== 91 || calls !== 4) throw Error("receiver");
        const sparse = new Array(1000);
        Object.setPrototypeOf(sparse, { 7: token });
        function size(o) { return o.length; }
        if (size(sparse) !== 1000 || sparse[7] !== token) throw Error("hole");
        sparse.length = 2;
        size(sparse) === 2 && size("abc") === 3
        "#,
    );
    assert_eq!(result.as_boolean(), Some(true));
}

#[test]
fn literal_fields_survive_moving_gc_during_and_after_initialization() {
    let context = &mut Context::default();
    context.heap_mut().set_generational(true);
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    let gc = crate::NativeFunction::from_fn_ptr(|_, _, ctx| {
        ctx.collect_heap();
        Ok(JsValue::undefined())
    });
    context
        .register_global_builtin_callable(js_string!("__move"), 0, gc)
        .expect("register __move");
    let minor = crate::NativeFunction::from_fn_ptr(|_, _, ctx| {
        ctx.collect_heap_minor();
        Ok(JsValue::undefined())
    });
    context
        .register_global_builtin_callable(js_string!("__minor"), 0, minor)
        .expect("register __minor");
    // 16 项及以下会先求值后分配。用 17 项确保 __move 位于两次字段写入之间。
    let result = eval(
        context,
        r#"
        function make(value, token, n, move) {
            return {
                value, token, text: "row-" + n, before: { n },
                selected: true, parent: null, key: n, children: [n],
                middle: move ? __move() : 42,
                after: { n: n + 1 }, alias: value,
                enabled: false, label: "item-" + n, flags: n & 1,
                count: 12345678901234567890n, negative: -0, empty: null
            };
        }
        function run() {
            const token = Symbol("row");
            for (let n = 0; n < 48; n++) {
                const row = make({ n }, token, n, n === 46);
                if (n === 46) __minor();
                if (n === 47) __move();
                if (row.alias !== row.value || row.value.n !== n || row.token !== token ||
                    row.children[0] !== n || row.label !== "item-" + n || row.flags !== (n & 1) ||
                    row.text !== "row-" + n || row.before.n !== n || row.after.n !== n + 1 ||
                    row.middle !== (n === 46 ? undefined : 42) || row.empty !== null ||
                    row.count !== 12345678901234567890n || !Object.is(row.negative, -0))
                    return false;
            }
            return true;
        }
        run()
        "#,
    );
    assert_eq!(result.as_boolean(), Some(true));
}

#[test]
fn direct_named_loads_keep_register_results_live_after_source_is_cleared() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);
    let gc = crate::NativeFunction::from_fn_ptr(|_, _, ctx| {
        ctx.collect_heap();
        Ok(JsValue::undefined())
    });
    context
        .register_global_builtin_callable(js_string!("__move"), 0, gc)
        .expect("register __move");
    let result = eval(
        context,
        r#"
        const item = { value: null, length: 0 };
        for (let i = 0; i < 12; ++i) item["extra" + i] = i;
        item.tail = null;
        function capture(row, move) {
            const a = row.value, b = row.tail, len = row.length;
            row.value = row.tail = null;
            row.length = 0;
            if (move) __move();
            return a === b && a.n === len;
        }
        for (let i = 1; i <= 12; ++i) {
            item.value = item.tail = { n: i };
            item.length = i;
            if (!capture(item, i >= 11)) throw Error("live result");
        }
        function read(o) { return o.value; }
        for (const v of [1, "text", Symbol("s"), 12345678901234567890n, null, undefined]) {
            item.value = v;
            if (read(item) !== v || read(item) !== v) throw Error("value tag");
        }
        let hits = 0;
        const other = { get value() { ++hits; __move(); return 42; } };
        if (read(other) !== 42 || hits !== 1 || read(0) !== undefined) throw Error("fallback");
        try { read(null); } catch (e) { hits += e instanceof TypeError; }
        hits === 2
        "#,
    );
    assert_eq!(result.as_boolean(), Some(true));
}

#[test]
fn cache_ir_getter_setter_and_add_slot_survive_moving_gc_relocation() {
    let context = &mut Context::default();
    context.heap_mut().set_verify_on_gc(true);
    context.heap_mut().set_move_all(true);

    // Expose a host callback that forces a full moving GC (relocating live CacheIrStub cells
    // and decommitting vacated Immix blocks) right inside CacheIR CallGetter / CallSetter.
    let gc_fn = crate::NativeFunction::from_fn_ptr(|_, _, ctx| {
        ctx.collect_heap();
        Ok(JsValue::undefined())
    });
    context
        .register_global_builtin_callable(js_string!("__forceGc"), 0, gc_fn)
        .expect("register __forceGc");

    let res = eval(
        context,
        r#"
        const proto = {
            _n: 0,
            get val() {
                // Allocate garbage then force moving GC while run_ic_chain_get is on the stack.
                let tmp = [];
                for (let i = 0; i < 64; i++) tmp.push({ k: i, s: "x" + i });
                __forceGc();
                return this._n + tmp.length;
            },
            set val(v) {
                let tmp = [];
                for (let i = 0; i < 64; i++) tmp.push({ k: i });
                __forceGc();
                this._n = v + tmp.length;
            },
        };
        const a = Object.create(proto);
        a.tagA = 1;
        const b = Object.create(proto);
        b.tagB = 2;

        function readVal(o) { return o.val; }
        function writeVal(o, v) { o.val = v; }
        function addExtra(o, v) { o.extra = v; }

        let total = 0;
        for (let i = 0; i < 12; i++) {
            const target = (i & 1) === 0 ? a : b;
            writeVal(target, i);
            total += readVal(target);
        }

        // Exercise AddSlotAndChangeShape under move-all GC as well.
        let extraSum = 0;
        for (let i = 0; i < 32; i++) {
            const obj = { base: i };
            addExtra(obj, i * 2);
            if ((i & 3) === 0) __forceGc();
            extraSum += obj.extra;
        }
        total + extraSum
        "#,
    );
    // For i in 0..12: target._n = i + 64, readVal = (i + 64) + 64 = i + 128.
    // sum(0..12) = 66, 12 * 128 = 1536 => total = 1602.
    // extraSum = sum(0..32) * 2 = 496 * 2 = 992 => total + extraSum = 2594.
    assert_eq!(res.to_number(context).expect("num"), 2594.0);
}
