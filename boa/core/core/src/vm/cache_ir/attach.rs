//! `CacheIR` stub generators (`attach_*`) and megamorphic fast lookups (J5-3).
//!
//! Every `attach_*` runs **after** the spec-compliant slow path succeeds: it re-checks live
//! object/shape/prototype invariants with zero GC between verification and emission, roots every
//! live cell across `ValidityCell` or `CacheIrStub` allocation, and inserts into the per-context
//! [`MegamorphicCache`] once a slot transitions to `Megamorphic`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::CellPtr;
use boa_jit_abi::{FeedbackIcState, InstanceType};

use crate::builtins::typed_array::object::{
    TypedArrayLengthGuard, typed_array_length_guard_kind, typed_array_length_read,
};
use crate::object::cell::{
    cell_is_array, cell_is_typed_array, cell_shape_ptr, cell_typed_array_ref, cell_vtable,
};
use crate::object::internal_methods::{InternalObjectMethods, ORDINARY_INTERNAL_METHODS};
use crate::object::protectors::ProtectorKind;
use crate::object::prototype::ensure_valid_cell;
use crate::object::shape::slot::{Slot, SlotAttributes};
use crate::object::shape::v2::{ShapeCell, TempRoot};
use crate::object::shape::{Shape, ShapeView};
use crate::object::{ErasedObjectData, JsObject, cell_try_borrow};
use crate::property::PropertyKey;
use crate::vm::feedback::FeedbackVector;
use crate::{Context, JsString, JsValue};

use super::interp::{read_cell_slot, write_cell_slot};
use super::megamorphic::{MegamorphicHit, MegamorphicKind};
use super::ops::CacheIrWriter;
use super::stub::{CacheIrStub, IcKind, attach_stub_to_slot};

const MAX_PROTO_CHAIN_DEPTH: usize = 1024;

/// Compiles (or reuses) the shared T1 native machine-code stub when JIT is enabled, then attaches
/// `stub` to `(fb_cell, fb_slot)`.
fn attach_compiled_stub(
    fb_cell: CellPtr,
    fb_slot: u32,
    stub: CacheIrStub,
    context: &mut Context,
) -> FeedbackIcState {
    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    if context.vm.jit_options.enabled {
        let char_table = matches!(stub.fast, super::stub::FastStub::StringChar)
            .then(|| context.perm_latin1_char_table() as usize)
            .unwrap_or(0);
        let entry = context.vm.jit_state.compile_ic_stub(&stub, char_table);
        stub.jit_entry.set(entry);
    }
    attach_stub_to_slot(fb_cell, fb_slot, stub, &mut context.heap)
}

/// Whether `vtable` runs the ordinary object's property internal methods.
#[inline]
#[must_use]
pub fn has_ordinary_property_methods(vtable: &InternalObjectMethods) -> bool {
    std::ptr::fn_addr_eq(
        vtable.__get_own_property__,
        ORDINARY_INTERNAL_METHODS.__get_own_property__,
    ) && std::ptr::fn_addr_eq(
        vtable.__get_prototype_of__,
        ORDINARY_INTERNAL_METHODS.__get_prototype_of__,
    ) && std::ptr::fn_addr_eq(
        vtable.__define_own_property__,
        ORDINARY_INTERNAL_METHODS.__define_own_property__,
    ) && std::ptr::fn_addr_eq(vtable.__set__, ORDINARY_INTERNAL_METHODS.__set__)
}

#[inline]
fn slot_descriptor_attrs(slot: Slot) -> SlotAttributes {
    slot.attributes & !SlotAttributes::INLINE_CACHE_BITS
}

fn prototype_chain_is_ordinary(direct_proto: CellPtr) -> bool {
    let mut current = Some(direct_proto);
    for _ in 0..MAX_PROTO_CHAIN_DEPTH {
        let Some(proto_cell) = current else {
            return true;
        };
        if !has_ordinary_property_methods(cell_vtable(proto_cell)) {
            return false;
        }
        let Ok(object) = cell_try_borrow::<ErasedObjectData>(proto_cell) else {
            return false;
        };
        current = object.shape().prototype_ptr();
    }
    false
}

/// Resolves the shared-shape holder along an ordinary prototype chain and verifies `slot`.
fn resolve_prototype_holder(
    direct_proto: CellPtr,
    key: &PropertyKey,
    slot: Slot,
) -> Option<CellPtr> {
    let mut current = Some(direct_proto);
    for _ in 0..MAX_PROTO_CHAIN_DEPTH {
        let proto_cell = current?;
        if !has_ordinary_property_methods(cell_vtable(proto_cell)) {
            return None;
        }
        let proto = cell_try_borrow::<ErasedObjectData>(proto_cell).ok()?;
        let proto_shape = proto.shape();
        if let Some(found) = proto_shape.lookup(key) {
            let matches = !proto_shape.is_unique()
                && found.index == slot.index
                && slot_descriptor_attrs(found) == slot_descriptor_attrs(slot);
            return matches.then_some(proto_cell);
        }
        current = proto_shape.prototype_ptr();
    }
    None
}

/// Splits a shared-shape logical slot index into `(in_object, physical_index)`.
#[inline]
fn split_shared_slot(shape: ShapeView<'_>, logical_idx: u32) -> (bool, u32) {
    let inobj_cap = u32::from(shape.inobject_capacity());
    if logical_idx < inobj_cap {
        (true, logical_idx)
    } else {
        (false, logical_idx - inobj_cap)
    }
}

/// Attempts an O(1) lookup in `Context::vm::megamorphic_cache` for a named load.
#[inline]
pub fn try_megamorphic_get(
    receiver: &JsValue,
    name: &JsString,
    context: &mut Context,
) -> Option<JsValue> {
    let obj = receiver.as_object()?;
    let cell = obj.cell_ptr();
    let shape_cell = cell_shape_ptr(cell);
    // SAFETY: `shape_cell` is a live `ShapeCell` and no GC occurs in this lookup.
    let shape_id = unsafe { ShapeCell::from_cell(shape_cell) }.id;
    let hit = context
        .vm
        .megamorphic_cache
        .lookup(shape_cell, shape_id, name)?;
    let target = hit.holder.unwrap_or(cell);
    let in_obj = matches!(
        hit.kind,
        MegamorphicKind::OwnFixed | MegamorphicKind::ProtoFixed
    );
    read_cell_slot(target, hit.slot_index, in_obj)
}

/// Attempts an O(1) lookup in `Context::vm::megamorphic_cache` for a named store.
#[inline]
pub fn try_megamorphic_set(
    receiver: &JsValue,
    name: &JsString,
    value: &JsValue,
    context: &mut Context,
) -> bool {
    let Some(obj) = receiver.as_object() else {
        return false;
    };
    if obj.is_prototype_or_watched() {
        return false;
    }
    let cell = obj.cell_ptr();
    let shape_cell = cell_shape_ptr(cell);
    // SAFETY: `shape_cell` is a live `ShapeCell` and no GC occurs in this lookup.
    let shape_id = unsafe { ShapeCell::from_cell(shape_cell) }.id;
    let Some(hit) = context
        .vm
        .megamorphic_cache
        .lookup(shape_cell, shape_id, name)
    else {
        return false;
    };
    let in_obj = match hit.kind {
        MegamorphicKind::OwnFixed => true,
        MegamorphicKind::OwnDynamic => false,
        MegamorphicKind::ProtoFixed | MegamorphicKind::ProtoDynamic => return false,
    };
    write_cell_slot(cell, hit.slot_index, in_obj, value)
}

/// Attaches a `GetLengthProperty` fast stub for Array, String, or `TypedArray` `.length`.
pub fn attach_get_length(
    mut fb_cell: CellPtr,
    fb_slot: u32,
    receiver: &JsValue,
    context: &mut Context,
) {
    if FeedbackVector::ic_state(fb_cell, fb_slot) == FeedbackIcState::Megamorphic {
        return;
    }
    let mut w = CacheIrWriter::new(IcKind::GetNamed.input_count());
    let inp = w.input(0);
    let mut typed_kind = u8::MAX;
    if let Some(obj) = receiver.as_object() {
        if cell_is_array(obj.cell_ptr()) {
            let o = w.guard_to_object(inp);
            w.guard_is_array(o);
            let len = w.load_array_length(o);
            w.return_value(len);
        } else if let Some(guard_kind) = typed_array_length_guard_kind(&obj, context)
            && typed_array_length_read(&obj).is_some()
        {
            if cell_is_typed_array(obj.cell_ptr()) {
                typed_kind = cell_typed_array_ref(obj.cell_ptr()).kind as u8;
            }
            match guard_kind {
                TypedArrayLengthGuard::Direct => {
                    let o = w.guard_to_object(inp);
                    w.guard_instance_type(o, InstanceType::TypedArray);
                    w.guard_protector(ProtectorKind::TypedArrayLength);
                    w.guard_not_detached(o);
                    let len = w.load_typed_length(o);
                    w.return_value(len);
                }
                TypedArrayLengthGuard::Subclass(direct_proto) => {
                    let shape_cell = cell_shape_ptr(obj.cell_ptr());
                    let fb_root = TempRoot::new(fb_cell);
                    let shape_root = TempRoot::new(shape_cell);
                    let proto_root = TempRoot::new(direct_proto);
                    let validity_cell = ensure_valid_cell(proto_root.cell_ptr(), &mut context.heap);
                    fb_cell = fb_root.cell_ptr();
                    let live_shape = shape_root.cell_ptr();
                    let o = w.guard_to_object(inp);
                    w.guard_shape(o, live_shape);
                    w.guard_validity(validity_cell);
                    w.guard_instance_type(o, InstanceType::TypedArray);
                    w.guard_protector(ProtectorKind::TypedArrayLength);
                    w.guard_not_detached(o);
                    let len = w.load_typed_length(o);
                    w.return_value(len);
                }
            }
        } else {
            return;
        }
    } else if receiver.is_string() {
        let s = w.guard_is_string(inp);
        let len = w.load_string_length(s);
        w.return_value(len);
    } else {
        return;
    }
    let (ops, fields) = w.finish();
    if let Ok(mut stub) = CacheIrStub::new(IcKind::GetNamed, ops, fields) {
        stub.typed_kind = typed_kind;
        let _ = attach_compiled_stub(fb_cell, fb_slot, stub, context);
    }
}

/// Attaches a `GetNamed` / `GetGlobal` stub after the spec slow path produced `slot`.
///
/// Returns `true` if a stub was attached or the slot is already `Megamorphic`, or `false` when
/// the receiver/holder cannot be represented by a shared-shape IC stub (e.g. unique/dictionary
/// shape, own accessor, or non-ordinary prototype chain).
pub fn attach_get_named(
    fb_cell: CellPtr,
    fb_slot: u32,
    kind: IcKind,
    name: &JsString,
    object: &JsObject,
    slot: Slot,
    context: &mut Context,
) -> bool {
    if !slot.is_cacheable() {
        return false;
    }
    let shape_cell = cell_shape_ptr(object.cell_ptr());
    let shape = ShapeView::from_cell(shape_cell);
    if shape.is_unique() {
        return false;
    }
    let key = PropertyKey::from(name.clone());
    let in_proto = slot.attributes.contains(SlotAttributes::PROTOTYPE);
    let accessor = slot.attributes.is_accessor_descriptor();

    if !in_proto {
        // Own accessors share a shape across instances with distinct getter functions; skip.
        if accessor {
            return false;
        }
        let Some(current) = shape.lookup(&key) else {
            return false;
        };
        if current.index != slot.index
            || slot_descriptor_attrs(current) != slot_descriptor_attrs(slot)
        {
            return false;
        }
        return attach_own_get_data(
            fb_cell, fb_slot, kind, name, shape_cell, shape, slot, context,
        );
    }

    attach_proto_get(
        fb_cell, fb_slot, kind, name, shape_cell, shape, &key, slot, context,
    )
}

#[allow(clippy::too_many_arguments)]
fn attach_own_get_data(
    fb_cell: CellPtr,
    fb_slot: u32,
    kind: IcKind,
    name: &JsString,
    shape_cell: CellPtr,
    shape: ShapeView<'_>,
    slot: Slot,
    context: &mut Context,
) -> bool {
    let (in_obj, phys) = split_shared_slot(shape, slot.index);
    if FeedbackVector::ic_state(fb_cell, fb_slot) == FeedbackIcState::Megamorphic {
        insert_megamorphic(shape_cell, name, in_obj, None, phys, None, context);
        return true;
    }
    let mut w = CacheIrWriter::new(kind.input_count());
    let o = w.guard_to_object(w.input(0));
    w.guard_shape(o, shape_cell);
    let val = if in_obj {
        w.load_fixed_slot(o, phys)
    } else {
        w.load_dynamic_slot(o, phys)
    };
    w.return_value(val);
    let (ops, fields) = w.finish();
    let Ok(stub) = CacheIrStub::new(kind, ops, fields) else {
        return false;
    };
    let shape_root = TempRoot::new(shape_cell);
    let state = attach_compiled_stub(fb_cell, fb_slot, stub, context);
    if state == FeedbackIcState::Megamorphic {
        insert_megamorphic(
            shape_root.cell_ptr(),
            name,
            in_obj,
            None,
            phys,
            None,
            context,
        );
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn attach_proto_get(
    fb_cell: CellPtr,
    fb_slot: u32,
    kind: IcKind,
    name: &JsString,
    shape_cell: CellPtr,
    shape: ShapeView<'_>,
    key: &PropertyKey,
    slot: Slot,
    context: &mut Context,
) -> bool {
    let Some(direct_proto) = shape.prototype_ptr() else {
        return false;
    };
    let Some(holder_cell) = resolve_prototype_holder(direct_proto, key, slot) else {
        return false;
    };
    let accessor = slot.attributes.is_accessor_descriptor();
    let getter_cell = if accessor {
        if !slot.attributes.has_get() {
            return false;
        }
        let Ok(holder_ref) = cell_try_borrow::<ErasedObjectData>(holder_cell) else {
            return false;
        };
        let getter = holder_ref.properties().get_slot_accessor(slot.index, false);
        let Some(g_obj) = getter.as_object() else {
            return false;
        };
        Some(g_obj.cell_ptr())
    } else {
        None
    };

    let fb_root = TempRoot::new(fb_cell);
    let shape_root = TempRoot::new(shape_cell);
    let proto_root = TempRoot::new(direct_proto);
    let holder_root = TempRoot::new(holder_cell);
    let getter_root = getter_cell.map(TempRoot::new);

    let validity_cell = ensure_valid_cell(proto_root.cell_ptr(), &mut context.heap);
    let validity_root = TempRoot::new(validity_cell);

    let live_fb = fb_root.cell_ptr();
    let live_shape = shape_root.cell_ptr();
    let live_holder = holder_root.cell_ptr();
    let live_validity = validity_root.cell_ptr();
    let holder_shape = ShapeView::from_cell(cell_shape_ptr(live_holder));
    if holder_shape.is_unique() {
        return false;
    }
    let (in_obj, phys) = split_shared_slot(holder_shape, slot.index);

    if FeedbackVector::ic_state(live_fb, fb_slot) == FeedbackIcState::Megamorphic {
        if !accessor {
            insert_megamorphic(
                live_shape,
                name,
                in_obj,
                Some(live_holder),
                phys,
                Some(live_validity),
                context,
            );
        }
        return true;
    }

    let mut w = CacheIrWriter::new(kind.input_count());
    let inp = w.input(0);
    let o = w.guard_to_object(inp);
    w.guard_shape(o, live_shape);
    w.guard_validity(live_validity);
    let val = if let Some(ref g_root) = getter_root {
        w.call_getter(inp, g_root.cell_ptr())
    } else if in_obj {
        w.load_proto_fixed_slot(live_holder, phys)
    } else {
        w.load_proto_dynamic_slot(live_holder, phys)
    };
    w.return_value(val);
    let (ops, fields) = w.finish();
    let Ok(stub) = CacheIrStub::new(kind, ops, fields) else {
        return false;
    };
    let state = attach_compiled_stub(live_fb, fb_slot, stub, context);
    if state == FeedbackIcState::Megamorphic && !accessor {
        insert_megamorphic(
            shape_root.cell_ptr(),
            name,
            in_obj,
            Some(holder_root.cell_ptr()),
            phys,
            Some(validity_root.cell_ptr()),
            context,
        );
    }
    true
}

/// Attaches a `SetNamed` stub for an own writable data slot or a prototype setter.
///
/// Returns `true` if a stub was attached or the slot is already `Megamorphic`, or `false` when
/// the receiver/property cannot be cached by a shared-shape IC stub.
pub fn attach_set_named(
    fb_cell: CellPtr,
    fb_slot: u32,
    name: &JsString,
    object: &JsObject,
    slot: Slot,
    context: &mut Context,
) -> bool {
    if !slot.is_cacheable() {
        return false;
    }
    let shape_cell = cell_shape_ptr(object.cell_ptr());
    let shape = ShapeView::from_cell(shape_cell);
    if shape.is_unique() {
        return false;
    }
    let key = PropertyKey::from(name.clone());
    let in_proto = slot.attributes.contains(SlotAttributes::PROTOTYPE);
    let accessor = slot.attributes.is_accessor_descriptor();

    if !in_proto {
        if accessor || shape.is_prototype_or_watched() || object.is_prototype_or_watched() {
            return false;
        }
        let Some(current) = shape.lookup(&key) else {
            return false;
        };
        if current.index != slot.index
            || slot_descriptor_attrs(current) != slot_descriptor_attrs(slot)
        {
            return false;
        }
        let (in_obj, phys) = split_shared_slot(shape, slot.index);
        if FeedbackVector::ic_state(fb_cell, fb_slot) == FeedbackIcState::Megamorphic {
            insert_megamorphic(shape_cell, name, in_obj, None, phys, None, context);
            return true;
        }
        let mut w = CacheIrWriter::new(IcKind::SetNamed.input_count());
        let (recv, val) = (w.input(0), w.input(1));
        let o = w.guard_to_object(recv);
        w.guard_shape(o, shape_cell);
        w.guard_not_prototype_or_watched(o);
        if in_obj {
            w.store_fixed_slot(o, phys, val);
        } else {
            w.store_dynamic_slot(o, phys, val);
        }
        w.return_unit();
        let (ops, fields) = w.finish();
        if let Ok(stub) = CacheIrStub::new(IcKind::SetNamed, ops, fields) {
            let shape_root = TempRoot::new(shape_cell);
            let state = attach_compiled_stub(fb_cell, fb_slot, stub, context);
            if state == FeedbackIcState::Megamorphic {
                insert_megamorphic(
                    shape_root.cell_ptr(),
                    name,
                    in_obj,
                    None,
                    phys,
                    None,
                    context,
                );
            }
            return true;
        }
        return false;
    }

    if !accessor || !slot.attributes.has_set() {
        return false;
    }
    attach_proto_setter(fb_cell, fb_slot, shape_cell, shape, &key, slot, context)
}

fn attach_proto_setter(
    fb_cell: CellPtr,
    fb_slot: u32,
    shape_cell: CellPtr,
    shape: ShapeView<'_>,
    key: &PropertyKey,
    slot: Slot,
    context: &mut Context,
) -> bool {
    if FeedbackVector::ic_state(fb_cell, fb_slot) == FeedbackIcState::Megamorphic {
        return true;
    }
    let Some(direct_proto) = shape.prototype_ptr() else {
        return false;
    };
    let Some(holder_cell) = resolve_prototype_holder(direct_proto, key, slot) else {
        return false;
    };
    let setter_cell = {
        let Ok(holder_ref) = cell_try_borrow::<ErasedObjectData>(holder_cell) else {
            return false;
        };
        let setter = holder_ref.properties().get_slot_accessor(slot.index, true);
        let Some(s_obj) = setter.as_object() else {
            return false;
        };
        s_obj.cell_ptr()
    };

    let fb_root = TempRoot::new(fb_cell);
    let shape_root = TempRoot::new(shape_cell);
    let proto_root = TempRoot::new(direct_proto);
    let setter_root = TempRoot::new(setter_cell);
    let validity_cell = ensure_valid_cell(proto_root.cell_ptr(), &mut context.heap);

    let mut w = CacheIrWriter::new(IcKind::SetNamed.input_count());
    let (recv, val) = (w.input(0), w.input(1));
    let o = w.guard_to_object(recv);
    w.guard_shape(o, shape_root.cell_ptr());
    w.guard_validity(validity_cell);
    w.call_setter(recv, setter_root.cell_ptr(), val);
    w.return_unit();
    let (ops, fields) = w.finish();
    if let Ok(stub) = CacheIrStub::new(IcKind::SetNamed, ops, fields) {
        let _ = attach_compiled_stub(fb_root.cell_ptr(), fb_slot, stub, context);
        return true;
    }
    false
}

/// Attaches an `AddSlotAndChangeShape` stub after creating a new own property on `object`.
///
/// Returns `true` if a stub was attached or the slot is already `Megamorphic`, or `false` when
/// the transition cannot be cached.
pub fn attach_add_named(
    fb_cell: CellPtr,
    fb_slot: u32,
    from: &Shape,
    key: &PropertyKey,
    object: &JsObject,
    context: &mut Context,
) -> bool {
    if FeedbackVector::ic_state(fb_cell, fb_slot) == FeedbackIcState::Megamorphic {
        return true;
    }
    let from_view = from.as_view();
    if !from_view.is_shared()
        || from_view.is_prototype_or_watched()
        || object.is_prototype_or_watched()
    {
        return false;
    }
    let (to_cell, index, direct_proto) = {
        let Ok(borrowed) = object.try_borrow() else {
            return false;
        };
        let to = borrowed.shape();
        if !to.is_shared() || to.is_prototype_or_watched() {
            return false;
        }
        let Some(Slot { index, attributes }) = to.lookup(key) else {
            return false;
        };
        if attributes.is_accessor_descriptor()
            || index as usize + 1 != borrowed.properties().slot_count()
        {
            return false;
        }
        let direct_proto = to.prototype_ptr();
        if let Some(proto_cell) = direct_proto
            && !prototype_chain_is_ordinary(proto_cell)
        {
            return false;
        }
        (to.cell_ptr(), index, direct_proto)
    };

    let fb_root = TempRoot::new(fb_cell);
    let from_root = TempRoot::new(from_view.cell_ptr());
    let to_root = TempRoot::new(to_cell);
    let validity_cell = direct_proto.map(|p| {
        let proto_root = TempRoot::new(p);
        ensure_valid_cell(proto_root.cell_ptr(), &mut context.heap)
    });

    let mut w = CacheIrWriter::new(IcKind::SetNamed.input_count());
    let (recv, val) = (w.input(0), w.input(1));
    let o = w.guard_to_object(recv);
    w.guard_shape(o, from_root.cell_ptr());
    w.guard_not_prototype_or_watched(o);
    if let Some(v) = validity_cell {
        w.guard_validity(v);
    }
    w.add_slot_and_change_shape(o, to_root.cell_ptr(), index, val);
    w.return_unit();
    let (ops, fields) = w.finish();
    if let Ok(stub) = CacheIrStub::new(IcKind::SetNamed, ops, fields) {
        let _ = attach_compiled_stub(fb_root.cell_ptr(), fb_slot, stub, context);
        return true;
    }
    false
}

/// Attaches a `GetKeyed` stub for dense Array, `TypedArray`, or String indexing.
pub fn attach_get_keyed(
    fb_cell: CellPtr,
    fb_slot: u32,
    base: &JsValue,
    is_array: bool,
    is_typed_array: bool,
    context: &mut Context,
) {
    if FeedbackVector::ic_state(fb_cell, fb_slot) == FeedbackIcState::Megamorphic {
        return;
    }
    let mut w = CacheIrWriter::new(IcKind::GetKeyed.input_count());
    let (recv, key) = (w.input(0), w.input(1));
    let mut typed_kind = u8::MAX;
    if is_array {
        let o = w.guard_to_object(recv);
        w.guard_is_array(o);
        let idx = w.guard_is_int32(key);
        let val = w.load_dense_element(o, idx);
        w.return_value(val);
    } else if is_typed_array {
        let o = w.guard_to_object(recv);
        w.guard_instance_type(o, InstanceType::TypedArray);
        w.guard_not_detached(o);
        let idx = w.guard_is_int32(key);
        let val = w.load_typed_element(o, idx);
        w.return_value(val);
        if let Some(obj) = base.as_object()
            && cell_is_typed_array(obj.cell_ptr())
        {
            typed_kind = cell_typed_array_ref(obj.cell_ptr()).kind as u8;
        }
    } else if base.is_string() {
        let s = w.guard_is_string(recv);
        let idx = w.guard_is_int32(key);
        let ch = w.load_string_char(s, idx);
        w.return_value(ch);
    } else {
        return;
    }
    let (ops, fields) = w.finish();
    if let Ok(mut stub) = CacheIrStub::new(IcKind::GetKeyed, ops, fields) {
        stub.typed_kind = typed_kind;
        let _ = attach_compiled_stub(fb_cell, fb_slot, stub, context);
    }
}

/// Attaches a `SetKeyed` stub for dense Array or `TypedArray` indexed stores.
pub fn attach_set_keyed(
    fb_cell: CellPtr,
    fb_slot: u32,
    base: &JsObject,
    is_array: bool,
    is_typed_array: bool,
    context: &mut Context,
) {
    if FeedbackVector::ic_state(fb_cell, fb_slot) == FeedbackIcState::Megamorphic {
        return;
    }
    let mut w = CacheIrWriter::new(IcKind::SetKeyed.input_count());
    let (recv, key, val) = (w.input(0), w.input(1), w.input(2));
    let mut typed_kind = u8::MAX;
    if is_array {
        let o = w.guard_to_object(recv);
        w.guard_is_array(o);
        let idx = w.guard_is_int32(key);
        w.store_dense_element(o, idx, val);
        w.return_unit();
    } else if is_typed_array {
        let o = w.guard_to_object(recv);
        w.guard_instance_type(o, InstanceType::TypedArray);
        w.guard_not_detached(o);
        let idx = w.guard_is_int32(key);
        w.store_typed_element(o, idx, val);
        w.return_unit();
        if cell_is_typed_array(base.cell_ptr()) {
            typed_kind = cell_typed_array_ref(base.cell_ptr()).kind as u8;
        }
    } else {
        return;
    }
    let (ops, fields) = w.finish();
    if let Ok(mut stub) = CacheIrStub::new(IcKind::SetKeyed, ops, fields) {
        stub.typed_kind = typed_kind;
        let _ = attach_compiled_stub(fb_cell, fb_slot, stub, context);
    }
}

fn insert_megamorphic(
    shape_cell: CellPtr,
    name: &JsString,
    in_obj: bool,
    holder: Option<CellPtr>,
    slot_index: u32,
    validity: Option<CellPtr>,
    context: &mut Context,
) {
    // SAFETY: `shape_cell` is a live `ShapeCell` and no GC occurs in this insert.
    let shape_id = unsafe { ShapeCell::from_cell(shape_cell) }.id;
    let kind = match (holder.is_some(), in_obj) {
        (false, true) => MegamorphicKind::OwnFixed,
        (false, false) => MegamorphicKind::OwnDynamic,
        (true, true) => MegamorphicKind::ProtoFixed,
        (true, false) => MegamorphicKind::ProtoDynamic,
    };
    let hit = MegamorphicHit {
        kind,
        holder,
        slot_index,
    };
    context
        .vm
        .megamorphic_cache
        .insert(shape_cell, shape_id, name.clone(), hit, validity);
}
