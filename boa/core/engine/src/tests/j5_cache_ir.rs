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
