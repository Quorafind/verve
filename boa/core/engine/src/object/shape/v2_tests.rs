use core::cell::Cell;
use core::slice;

use boa_heap::{
    CellKind, CellPtr, CellRef, Heap, RawValue, SizeRule, Trace, Visitor, cell_ptr_from_raw_value,
    mark_dirty_cell, raw_value_slot_ref, untyped_cell_type_id,
};
use boa_jit_abi::{ElementsKind, INOBJECT_SLOTS_OFFSET, InstanceType, ObjectFlags};

use super::*;
use crate::heap::TracedValue;
use crate::object::header::ObjectHeader;
use crate::object::slots::SlotArray;
use crate::property::PropertyKey;
use crate::{Context, JsBigInt, JsString, js_string};

const INOBJ_START_WORDS: u16 = 4;
const INOBJ_SLOTS: u16 = 4;

fn ordinary_v2_size(cell: CellRef<'_>) -> usize {
    let shape = cell.heap_shape().expect("heap shape");
    // SAFETY: `shape` is a live (or evacuated) `ShapeCell`.
    unsafe { ShapeCell::from_cell(shape) }.instance_byte_size()
}

unsafe fn inobject_slots<'a>(cell: CellPtr, count: usize) -> &'a [TracedValue] {
    // SAFETY: `cell` holds `count` initialized `TracedValue` slots at 8-byte-aligned offset 32.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        slice::from_raw_parts(
            cell.as_ptr()
                .add(INOBJECT_SLOTS_OFFSET)
                .cast::<TracedValue>(),
            count,
        )
    }
}

fn ordinary_v2_trace(cell: CellRef<'_>, visitor: &mut Visitor) {
    let ptr = cell.cell_ptr();
    let shape = cell.heap_shape().expect("heap shape");
    // SAFETY: `ptr` and `shape` are live during STW GC trace.
    let cap = usize::from(
        unsafe { ShapeCell::from_cell(shape) }
            .inobject_capacity
            .get(),
    );
    // SAFETY: `ptr` begins with an initialized `ObjectHeader`.
    unsafe { ObjectHeader::from_cell(ptr) }.trace(visitor);
    // SAFETY: `ptr` holds `cap` initialized in-object slots at offset 32.
    for slot in unsafe { inobject_slots(ptr, cap) } {
        slot.trace(visitor);
    }
}

fn ordinary_v2_finalize(cell: CellRef<'_>) {
    let ptr = cell.cell_ptr();
    let shape = cell.heap_shape().expect("heap shape");
    // SAFETY: `shape` remains readable during finalization before sweep.
    let cap = usize::from(
        unsafe { ShapeCell::from_cell(shape) }
            .inobject_capacity
            .get(),
    );
    // SAFETY: Releases external RC leaves in `0..cap`.
    for slot in unsafe { inobject_slots(ptr, cap) } {
        slot.clear();
    }
}

static ORDINARY_V2_KIND: CellKind = CellKind {
    name: "TestOrdinaryObject64",
    size: SizeRule::Dynamic(ordinary_v2_size),
    trace: ordinary_v2_trace,
    finalize: Some(ordinary_v2_finalize),
    type_id: untyped_cell_type_id,
};

fn alloc_ordinary_64(shape: CellPtr, empty_slots: SlotArray, heap: &mut Heap) -> CellPtr {
    heap.alloc_heap_shaped_raw(shape, 64, |base| {
        // SAFETY: `base` is 8-byte aligned and writable for 64 bytes.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            ObjectHeader::init_fields_raw(
                base,
                empty_slots.to_raw_value(),
                RawValue::NULL,
                ObjectFlags::EMPTY,
            );
            let inobj = base.add(INOBJECT_SLOTS_OFFSET).cast::<TracedValue>();
            for i in 0..usize::from(INOBJ_SLOTS) {
                inobj.add(i).write(TracedValue::undefined());
            }
        }
    })
}

fn set_named_property(
    obj_root: &Cell<RawValue>,
    key: &PropertyKey,
    val: TracedValue,
    heap: &mut Heap,
) -> PropertyDetails {
    let obj = cell_ptr_from_raw_value(obj_root.get()).expect("live obj");
    // SAFETY: `obj` is a live 64B `TestOrdinaryObject`.
    let shape_ptr = unsafe { ObjectHeader::from_cell(obj) }.shape_ptr();
    let new_shape = ShapeCell::transition_add_property_in(
        shape_ptr,
        key.clone(),
        SlotAttributes::WRITABLE | SlotAttributes::ENUMERABLE | SlotAttributes::CONFIGURABLE,
        heap,
    );
    let obj = cell_ptr_from_raw_value(obj_root.get()).expect("live obj");
    // SAFETY: `new_shape` and `obj` are live.
    let details = unsafe { ShapeCell::from_cell(new_shape) }
        .lookup(key)
        .expect("newly added key");
    // SAFETY: `obj` is live; `set_shape` triggers write barrier.
    let hdr = unsafe { ObjectHeader::from_cell(obj) };
    hdr.set_shape(obj, new_shape);
    match details.location {
        SlotLocation::InObject(idx) => {
            let is_obj = val.is_object();
            // SAFETY: `idx < INOBJ_SLOTS`.
            let slots = unsafe { inobject_slots(obj, usize::from(INOBJ_SLOTS)) };
            drop(slots[usize::from(idx)].replace(val));
            if is_obj {
                mark_dirty_cell(obj);
            }
        }
        SlotLocation::OutOfObject(idx) => {
            let cur = SlotArray::from_raw_value(hdr.slots_raw()).expect("SlotArray");
            if idx >= cur.capacity() {
                let grown = SlotArray::grow_in(cur, idx + 1, heap);
                let live_obj = cell_ptr_from_raw_value(obj_root.get()).expect("obj");
                // SAFETY: `live_obj` is live; `set_slots` triggers write barrier.
                unsafe { ObjectHeader::from_cell(live_obj) }
                    .set_slots(live_obj, grown.to_raw_value());
                grown.set(idx, val);
            } else {
                cur.set(idx, val);
            }
        }
    }
    details
}

fn get_named_property(obj: CellPtr, key: &PropertyKey) -> Option<TracedValue> {
    // SAFETY: `obj` and its `ShapeCell` are live.
    let hdr = unsafe { ObjectHeader::from_cell(obj) };
    // SAFETY: `hdr.shape_ptr()` is a live `ShapeCell`.
    let details = unsafe { ShapeCell::from_cell(hdr.shape_ptr()) }.lookup(key)?;
    match details.location {
        SlotLocation::InObject(idx) => {
            // SAFETY: `idx < INOBJ_SLOTS`.
            let slots = unsafe { inobject_slots(obj, usize::from(INOBJ_SLOTS)) };
            Some(slots[usize::from(idx)].clone())
        }
        SlotLocation::OutOfObject(idx) => {
            Some(SlotArray::from_raw_value(hdr.slots_raw())?.get(idx))
        }
    }
}

fn run_moving_gc_rounds(
    context: &mut Context,
    obj1_slot: &Cell<RawValue>,
    obj2_slot: &Cell<RawValue>,
) {
    for round in 0..4u32 {
        let prev1 = cell_ptr_from_raw_value(obj1_slot.get()).expect("prev1");
        let prev2 = cell_ptr_from_raw_value(obj2_slot.get()).expect("prev2");
        // SAFETY: `prev1` is live before GC.
        let prev_shape = unsafe { ObjectHeader::from_cell(prev1) }.shape_ptr();
        let mut rv = Visitor::new();
        rv.visit_raw_value_slot(raw_value_slot_ref(obj1_slot));
        rv.visit_raw_value_slot(raw_value_slot_ref(obj2_slot));
        context.trace_heap_roots(&mut rv);
        if round % 2 == 0 {
            context.heap_mut().collect_minor_with_roots_visitor(&rv);
        } else {
            context.heap_mut().collect_with_roots_visitor(&rv);
            let now1 = cell_ptr_from_raw_value(obj1_slot.get()).expect("now1");
            let now2 = cell_ptr_from_raw_value(obj2_slot.get()).expect("now2");
            // SAFETY: `now1` is live right after full moving GC.
            let now_shape = unsafe { ObjectHeader::from_cell(now1) }.shape_ptr();
            assert_ne!(now1, prev1);
            assert_ne!(now2, prev2);
            assert_ne!(now_shape, prev_shape);
        }
        assert!(context.heap().verify_with_visitor(&rv).is_ok());
    }
}

fn verify_eight_properties_after_gc(
    context: &Context,
    obj1: CellPtr,
    obj2: CellPtr,
    keys: &[PropertyKey],
    str_val: &JsString,
    big_val: &JsBigInt,
) {
    // SAFETY: Both objects are live and share the exact same relocated `ShapeCell`.
    assert_eq!(
        unsafe { ObjectHeader::from_cell(obj1) }.shape_ptr(),
        unsafe { ObjectHeader::from_cell(obj2) }.shape_ptr()
    );
    assert_eq!(
        get_named_property(obj1, &keys[0]).and_then(|v| v.as_i32()),
        Some(10)
    );
    assert_eq!(
        get_named_property(obj1, &keys[1]).and_then(|v| v.as_f64()),
        Some(2.5)
    );
    assert_eq!(
        get_named_property(obj1, &keys[2]).and_then(|v| v.as_string()),
        Some(str_val.clone())
    );
    let child_in = get_named_property(obj1, &keys[3])
        .and_then(|v| v.as_cell_ptr())
        .expect("in");
    assert!(context.heap().is_live(child_in));
    assert_eq!(
        get_named_property(obj1, &keys[4]).and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        get_named_property(obj1, &keys[5]).and_then(|v| v.as_bigint()),
        Some(big_val.clone())
    );
    let child_out = get_named_property(obj1, &keys[6])
        .and_then(|v| v.as_cell_ptr())
        .expect("out");
    assert!(context.heap().is_live(child_out));
    assert_eq!(
        get_named_property(obj1, &keys[7]).and_then(|v| v.as_i32()),
        Some(-77)
    );
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(
            get_named_property(obj2, key).and_then(|v| v.as_i32()),
            Some(i32::try_from(i).expect("i32"))
        );
    }
}

#[test]
fn ordinary_object_64b_eight_properties_and_moving_generational_gc() {
    let mut context = Context::default();
    context.heap_mut().set_generational(true);
    context.heap_mut().set_move_all(true);
    context.heap_mut().set_verify_on_gc(true);

    let empty_slots = context.empty_slot_array;
    let root_shape = ShapeCell::root_in(
        &ORDINARY_V2_KIND,
        InstanceType::Ordinary,
        ElementsKind::Empty,
        INOBJ_START_WORDS,
        INOBJ_SLOTS,
        None,
        context.heap_mut(),
    );
    let obj1_slot = Cell::new(
        alloc_ordinary_64(root_shape, empty_slots, context.heap_mut())
            .to_raw_value()
            .expect("obj1"),
    );
    let obj2_slot = Cell::new(
        alloc_ordinary_64(root_shape, empty_slots, context.heap_mut())
            .to_raw_value()
            .expect("obj2"),
    );
    let child_in = context.heap_mut().alloc_managed_raw(111u64);
    let child_out_slot = Cell::new(
        context
            .heap_mut()
            .alloc_managed_raw(222u64)
            .to_raw_value()
            .expect("child_out"),
    );
    let keys: Vec<PropertyKey> = (0..8)
        .map(|i| PropertyKey::from(JsString::from(format!("prop_{i}"))))
        .collect();
    let str_val = js_string!("v2_shape_string_leaf_value");
    let big_val = JsBigInt::from(987_654_321_i64);

    let in_vals = [
        TracedValue::from_i32(10),
        TracedValue::from_f64(2.5),
        TracedValue::from_string(str_val.clone()),
        TracedValue::from_cell_ptr(child_in),
    ];
    for (i, val) in in_vals.into_iter().enumerate() {
        let d = set_named_property(&obj1_slot, &keys[i], val, context.heap_mut());
        assert_eq!(
            d.location,
            SlotLocation::InObject(u16::try_from(i).expect("u16"))
        );
    }

    let mut rv = Visitor::new();
    for s in [&obj1_slot, &obj2_slot, &child_out_slot] {
        rv.visit_raw_value_slot(raw_value_slot_ref(s));
    }
    context.trace_heap_roots(&mut rv);
    context.heap_mut().collect_minor_with_roots_visitor(&rv);
    let obj1_old = cell_ptr_from_raw_value(obj1_slot.get()).expect("obj1 old");
    assert!(context.heap().is_old(obj1_old));
    // SAFETY: `obj1_old` is live.
    assert_eq!(
        unsafe { ObjectHeader::from_cell(obj1_old) }.slots_ptr(),
        Some(empty_slots.cell_ptr())
    );

    let live_out = cell_ptr_from_raw_value(child_out_slot.get()).expect("child_out");
    let out_vals = [
        TracedValue::from_bool(true),
        TracedValue::from_bigint(big_val.clone()),
        TracedValue::from_cell_ptr(live_out),
        TracedValue::from_i32(-77),
    ];
    for (i, val) in out_vals.into_iter().enumerate() {
        let d = set_named_property(&obj1_slot, &keys[4 + i], val, context.heap_mut());
        assert_eq!(
            d.location,
            SlotLocation::OutOfObject(u32::try_from(i).expect("u32"))
        );
    }
    for (i, key) in keys.iter().enumerate() {
        let v = TracedValue::from_i32(i32::try_from(i).expect("i32"));
        let _ = set_named_property(&obj2_slot, key, v, context.heap_mut());
    }

    run_moving_gc_rounds(&mut context, &obj1_slot, &obj2_slot);
    let obj1_after = cell_ptr_from_raw_value(obj1_slot.get()).expect("obj1");
    let obj2_after = cell_ptr_from_raw_value(obj2_slot.get()).expect("obj2");
    verify_eight_properties_after_gc(&context, obj1_after, obj2_after, &keys, &str_val, &big_val);
    context.collect_heap();
    assert!(context.verify_heap().is_ok());
}

#[test]
fn shape_prefix_sharing_lazy_hash_transitions_and_weak_gc() {
    let mut heap = Heap::new();
    heap.set_generational(true);
    heap.set_move_all(true);
    heap.set_verify_on_gc(true);

    let root = ShapeCell::root_in(
        &ORDINARY_V2_KIND,
        InstanceType::Ordinary,
        ElementsKind::Empty,
        INOBJ_START_WORDS,
        INOBJ_SLOTS,
        None,
        &mut heap,
    );
    let keys: Vec<PropertyKey> = (0..12)
        .map(|i| PropertyKey::from(JsString::from(format!("k_{i}"))))
        .collect();
    let all = SlotAttributes::WRITABLE | SlotAttributes::ENUMERABLE | SlotAttributes::CONFIGURABLE;
    let mut chain = vec![root];
    for key in &keys {
        let prev = *chain.last().expect("non-empty");
        chain.push(ShapeCell::transition_add_property_in(
            prev,
            key.clone(),
            all,
            &mut heap,
        ));
    }

    let (mid, tip) = (chain[4], chain[12]);
    // SAFETY: All shapes are live; linear chain shares one DescriptorArrayCell by prefix.
    let mid_desc = unsafe {
        let (m, t) = (ShapeCell::from_cell(mid), ShapeCell::from_cell(tip));
        assert_eq!(m.descriptors_ptr(), t.descriptors_ptr());
        for (i, key) in keys.iter().enumerate() {
            assert!(t.lookup(key).is_some());
            assert_eq!(m.lookup(key).is_some(), i < 4);
        }
        m.descriptors_ptr()
    };

    let branch_key = PropertyKey::from(js_string!("branch_only"));
    let branch = ShapeCell::transition_add_property_in(mid, branch_key.clone(), all, &mut heap);
    // SAFETY: `branch` cloned the 4-entry prefix into a fresh DescriptorArrayCell.
    unsafe {
        let b = ShapeCell::from_cell(branch);
        assert_ne!(b.descriptors_ptr(), mid_desc);
        assert!(b.lookup(&branch_key).is_some() && b.lookup(&keys[4]).is_none());
    }

    let ro_k0 = ShapeCell::transition_change_attributes_in(
        mid,
        &keys[0],
        SlotAttributes::ENUMERABLE,
        &mut heap,
    );
    assert_eq!(
        ShapeCell::transition_change_attributes_in(
            mid,
            &keys[0],
            SlotAttributes::ENUMERABLE,
            &mut heap,
        ),
        ro_k0
    );
    // SAFETY: `mid` retains WRITABLE while `ro_k0` is read-only.
    unsafe {
        assert!(
            ShapeCell::from_cell(mid)
                .lookup(&keys[0])
                .expect("k0")
                .attributes
                .writable()
        );
        assert!(
            !ShapeCell::from_cell(ro_k0)
                .lookup(&keys[0])
                .expect("k0")
                .attributes
                .writable()
        );
    }

    let packed = ShapeCell::transition_elements_kind_in(mid, ElementsKind::PackedInt32, &mut heap);
    assert_eq!(
        ShapeCell::transition_elements_kind_in(mid, ElementsKind::PackedInt32, &mut heap),
        packed
    );

    let mid_root = Cell::new(mid.to_raw_value().expect("mid raw"));
    let mut rv = Visitor::new();
    rv.visit_raw_value_slot(raw_value_slot_ref(&mid_root));
    heap.collect_with_roots_visitor(&rv);

    assert!(!heap.is_live(branch) && !heap.is_live(ro_k0));
    let relocated_mid = cell_ptr_from_raw_value(mid_root.get()).expect("relocated mid");
    assert_ne!(relocated_mid, mid);
    let recreated =
        ShapeCell::transition_add_property_in(relocated_mid, branch_key, all, &mut heap);
    assert!(heap.is_live(recreated) && heap.verify_with_visitor(&rv).is_ok());
}
