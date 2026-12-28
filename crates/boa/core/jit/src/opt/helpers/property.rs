//! Property, array push/length, keyed store, and `Reflect.get` T2 runtime helpers.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::ptr;

use boa_heap::{CellPtr, RawValue, ValueTag};
use boa_jit_abi::{
    ELEMENTS_CAPACITY_OFFSET, ELEMENTS_DATA_OFFSET, ELEMENTS_FLAGS_OFFSET, ElementsKind,
    JitContext, ObjectFlags, UNDEFINED_BITS,
};
use boa_string::StaticJsStrings;

use boa_core::Context;
use boa_core::builtins::Array;
use boa_core::error::JsNativeError;
use boa_core::heap::TracedValue;
use boa_core::object::cell::{
    cell_array_length, cell_array_length_writable, cell_header, cell_is_array,
    cell_set_array_length, cell_set_inobject, cell_shape,
};
use boa_core::object::elements::elements_shape_word;
use boa_core::object::internal_methods::ORDINARY_INTERNAL_METHODS;
use boa_core::object::protectors::ProtectorKind;
use boa_core::object::shape::v2::ShapeCell;
use boa_core::object::{ErasedObjectData, cell_to_js_object};
use boa_core::value::JsValue;

use super::unpack_exec;
use crate::opt::code::OptCode;
use crate::opt::runtime::{
    ActiveT2Safepoint, T2BumpRefreshGuard, T2SafepointGuard, is_external_rc_bits, pin_rc_return,
    sync_jit_bump,
};

/// Returns `true` if `s` cannot possibly be an ECMA-262 array index (non-empty and first code unit
/// is not an ASCII digit `'0'..='9'`), allowing zero-allocation `ShapeCell::lookup_non_index_str`.
#[inline]
fn is_non_index_js_str(s: boa_string::JsStr<'_>) -> bool {
    match s.get(0) {
        Some(b) => !matches!(b, 0x30..=0x39),
        None => true,
    }
}

/// Calls `f` with a borrowed `JsStr` for either `HEAP_STRING_TAG` or `STRING_TAG` without cloning.
#[inline]
fn with_borrowed_raw_str<R>(
    raw: RawValue,
    f: impl FnOnce(boa_string::JsStr<'_>) -> R,
) -> Option<R> {
    if raw.tag() == ValueTag::HeapString {
        let cell = boa_heap::heap_string_ptr_from_raw_value(raw)?;
        // SAFETY: `cell` is a live `StringCell` under no-GC.
        let s = unsafe { boa_core::object::string_cell::string_cell_as_js_str(cell) };
        Some(f(s))
    } else if raw.tag() == ValueTag::String {
        boa_core::value::inner::with_string_leaf_str(raw, f)
    } else {
        None
    }
}

/// Reads an own data property slot value described by `details` on `obj_cell`.
#[inline]
fn read_ordinary_slot_raw(
    obj_cell: CellPtr,
    details: boa_core::object::shape::v2::PropertyDetails,
) -> Option<RawValue> {
    if details.attributes.is_accessor_descriptor() {
        return None;
    }
    let raw = match details.location {
        boa_core::object::shape::v2::SlotLocation::InObject(idx) => {
            boa_core::object::cell::cell_get_inobject_raw(obj_cell, idx as usize)?
        }
        boa_core::object::shape::v2::SlotLocation::OutOfObject(idx) => {
            let slots = boa_core::object::slots::SlotArray::from_raw_value(
                cell_header(obj_cell).slots_raw(),
            )?;
            if idx >= slots.capacity() {
                return None;
            }
            slots.get_raw(idx)
        }
    };
    (!raw.is_hole()).then_some(raw)
}

/// Zero-allocation lookup for `obj[str_key]` on small non-dictionary ordinary objects.
#[inline]
fn fast_ordinary_get_named_js_str(obj_cell: CellPtr, key_raw: RawValue) -> Option<RawValue> {
    if !boa_core::object::cell::cell_is_ordinary(obj_cell)
        || !ptr::eq(
            boa_core::object::cell::cell_vtable(obj_cell),
            &ORDINARY_INTERNAL_METHODS,
        )
    {
        return None;
    }
    let shape = cell_shape(obj_cell);
    if shape.is_dictionary() {
        return None;
    }
    with_borrowed_raw_str(key_raw, |s| {
        if !is_non_index_js_str(s) {
            return None;
        }
        let details_opt = shape.lookup_non_index_str(s)?;
        match details_opt {
            Some(details) => read_ordinary_slot_raw(obj_cell, details),
            None => {
                if let Some(proto) = shape.prototype_ptr() {
                    let parent = cell_shape(proto);
                    if !parent.is_ordinary_kind()
                        || parent.prototype_ptr().is_some()
                        || parent.lookup_non_index_str(s)?.is_some()
                    {
                        return None;
                    }
                }
                Some(RawValue::UNDEFINED)
            }
        }
    })?
}

/// Returns own named data or a proven missing value on a short ordinary prototype chain.
#[inline]
fn fast_ordinary_get_named_raw(
    obj_cell: CellPtr,
    pkey: &boa_core::property::PropertyKey,
) -> Option<RawValue> {
    if !matches!(pkey, boa_core::property::PropertyKey::String(_))
        || !boa_core::object::cell::cell_is_ordinary(obj_cell)
        || !ptr::eq(
            boa_core::object::cell::cell_vtable(obj_cell),
            &ORDINARY_INTERNAL_METHODS,
        )
    {
        return None;
    }
    let shape = cell_shape(obj_cell);
    if shape.is_dictionary() {
        return None;
    }
    let Some(details) = shape.lookup(pkey) else {
        // 每次读取都检查当前原型。lookup_slot 同时识别字典属性和访问器。
        if let Some(proto) = shape.prototype_ptr() {
            let parent = cell_shape(proto);
            if !parent.is_ordinary_kind()
                || parent.prototype_ptr().is_some()
                || parent.lookup_slot(pkey).is_some()
            {
                return None;
            }
        }
        return Some(RawValue::UNDEFINED);
    };
    read_ordinary_slot_raw(obj_cell, details)
}

/// Zero-GC, zero-`RefCell` keyed write (`obj[str_key] = val`) on a plain extensible ordinary object:
/// handles both overwriting an existing writable own data slot and adding a new property along an
/// already-cached `ShapeCell` transition into an available in-object or dynamic slot.
#[inline]
fn fast_ordinary_set_keyed_raw(
    obj_cell: CellPtr,
    key_raw: RawValue,
    val_raw: RawValue,
    context: &Context,
) -> bool {
    if !matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString)
        || !boa_core::object::cell::cell_is_ordinary(obj_cell)
    {
        return false;
    }
    let hdr = cell_header(obj_cell);
    let flags = hdr.flags.get();
    let blocked = ObjectFlags::NOT_EXTENSIBLE
        | ObjectFlags::SEALED
        | ObjectFlags::FROZEN
        | ObjectFlags::IS_PROTOTYPE
        | ObjectFlags::WATCHED;
    if !(flags & blocked).is_empty() {
        return false;
    }
    let shape = cell_shape(obj_cell);
    if shape.is_dictionary()
        || !ptr::eq(
            boa_core::object::cell::cell_vtable(obj_cell),
            &ORDINARY_INTERNAL_METHODS,
        )
    {
        return false;
    }
    // Zero-allocation fast path for overwriting an existing non-index string slot on small shapes.
    if let Some(Some(details)) = with_borrowed_raw_str(key_raw, |s| {
        is_non_index_js_str(s)
            .then(|| shape.lookup_non_index_str(s))
            .flatten()
            .flatten()
    }) {
        if details.attributes.is_accessor_descriptor()
            || !details
                .attributes
                .contains(boa_core::object::shape::slot::SlotAttributes::WRITABLE)
        {
            return false;
        }
        match details.location {
            boa_core::object::shape::v2::SlotLocation::InObject(idx) => {
                if (idx as usize) >= usize::from(shape.inobject_capacity.get()) {
                    return false;
                }
                cell_set_inobject(obj_cell, idx as usize, TracedValue::clone_from_raw(val_raw));
                return true;
            }
            boa_core::object::shape::v2::SlotLocation::OutOfObject(idx) => {
                let Some(slots) =
                    boa_core::object::slots::SlotArray::from_raw_value(hdr.slots_raw())
                else {
                    return false;
                };
                if idx >= slots.capacity() {
                    return false;
                }
                let tv = TracedValue::clone_from_raw(val_raw);
                if tv.needs_rc_finalizer() {
                    boa_heap::register_cell_finalizer(slots.cell_ptr());
                }
                slots.set(idx, tv);
                return true;
            }
        }
    }
    let Some(key_str) = TracedValue::clone_from_raw(key_raw)
        .into_js_value()
        .as_string()
    else {
        return false;
    };
    let pkey = boa_core::property::PropertyKey::from(key_str);
    if !matches!(pkey, boa_core::property::PropertyKey::String(_)) {
        return false;
    }

    // Case A: overwrite existing writable own data property in place.
    if let Some(details) = shape.lookup(&pkey) {
        if details.attributes.is_accessor_descriptor()
            || !details
                .attributes
                .contains(boa_core::object::shape::slot::SlotAttributes::WRITABLE)
        {
            return false;
        }
        match details.location {
            boa_core::object::shape::v2::SlotLocation::InObject(idx) => {
                if (idx as usize) >= usize::from(shape.inobject_capacity.get()) {
                    return false;
                }
                cell_set_inobject(obj_cell, idx as usize, TracedValue::clone_from_raw(val_raw));
                return true;
            }
            boa_core::object::shape::v2::SlotLocation::OutOfObject(idx) => {
                let Some(slots) =
                    boa_core::object::slots::SlotArray::from_raw_value(hdr.slots_raw())
                else {
                    return false;
                };
                if idx >= slots.capacity() {
                    return false;
                }
                let tv = TracedValue::clone_from_raw(val_raw);
                if tv.needs_rc_finalizer() {
                    boa_heap::register_cell_finalizer(slots.cell_ptr());
                }
                slots.set(idx, tv);
                return true;
            }
        }
    }

    // Case B: add a new enumerable/writable/configurable property via a cached shape transition.
    let obj_proto = context
        .intrinsics()
        .constructors()
        .object()
        .prototype()
        .cell_ptr();
    if shape.prototype_ptr() != Some(obj_proto) {
        return false;
    }
    let proto_shape = cell_shape(obj_proto);
    if proto_shape.prototype_ptr().is_some() || proto_shape.lookup_slot(&pkey).is_some() {
        return false;
    }
    let attrs = boa_core::object::shape::slot::SlotAttributes::WRITABLE
        | boa_core::object::shape::slot::SlotAttributes::ENUMERABLE
        | boa_core::object::shape::slot::SlotAttributes::CONFIGURABLE;
    let Some(next_shape_cell) = shape.lookup_add_property_transition(pkey.clone(), attrs) else {
        return false;
    };
    // SAFETY: `next_shape_cell` is a live `ShapeCell` reachable from `shape`'s transition table.
    let next_shape = unsafe { ShapeCell::from_cell(next_shape_cell) };
    if next_shape.is_dictionary() {
        return false;
    }
    let Some(details) = next_shape.lookup(&pkey) else {
        return false;
    };
    match details.location {
        boa_core::object::shape::v2::SlotLocation::InObject(idx) => {
            if (idx as usize) >= usize::from(next_shape.inobject_capacity.get()) {
                return false;
            }
            hdr.set_shape(obj_cell, next_shape_cell);
            cell_set_inobject(obj_cell, idx as usize, TracedValue::clone_from_raw(val_raw));
            true
        }
        boa_core::object::shape::v2::SlotLocation::OutOfObject(idx) => {
            let Some(slots) = boa_core::object::slots::SlotArray::from_raw_value(hdr.slots_raw())
            else {
                return false;
            };
            if idx >= slots.capacity() {
                return false;
            }
            hdr.set_shape(obj_cell, next_shape_cell);
            let tv = TracedValue::clone_from_raw(val_raw);
            if tv.needs_rc_finalizer() {
                boa_heap::register_cell_finalizer(slots.cell_ptr());
            }
            slots.set(idx, tv);
            true
        }
    }
}

/// Zero-safepoint, zero-`RefCell` TLAB fast path for `Array.prototype.push(val)` (`mode == 0`)
/// and literal `PushValueToArray` (`mode == 1`) when growing a dense non-RC/non-COW backing store
/// (`cap <= 256`) or transitioning `ElementsKind` (`Empty`/`PackedInt32`/`PackedNumber` -> `Packed*`).
#[inline]
fn try_tlab_dense_array_push_grow(
    exec: &mut crate::opt::runtime::T2ExecCtx,
    context: &Context,
    arr_bits: u64,
    val_bits: u64,
    is_literal_push: bool,
) -> Option<u64> {
    if is_external_rc_bits(val_bits) || !context.protectors().is_intact(ProtectorKind::NoElements) {
        return None;
    }
    let arr_cell = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(arr_bits))?;
    if !cell_is_array(arr_cell) || !cell_array_length_writable(arr_cell) {
        return None;
    }
    let hdr = cell_header(arr_cell);
    let forbidden = ObjectFlags::NOT_EXTENSIBLE | ObjectFlags::IS_PROTOTYPE | ObjectFlags::WATCHED;
    if !(hdr.flags() & forbidden).is_empty() {
        return None;
    }
    let shape = cell_shape(arr_cell);
    let array_proto = context
        .intrinsics()
        .constructors()
        .array()
        .prototype()
        .cell_ptr();
    if shape.prototype_ptr() != Some(array_proto) {
        return None;
    }
    let kind = shape.elements_kind;
    if kind != ElementsKind::Empty && !kind.is_packed() {
        return None;
    }
    let val_raw = RawValue::from_bits(val_bits);
    let val_kind = match val_raw.tag() {
        ValueTag::Int32 => ElementsKind::PackedInt32,
        ValueTag::Float64 => ElementsKind::PackedNumber,
        _ => ElementsKind::PackedAny,
    };
    let target_kind = match kind {
        ElementsKind::Empty | ElementsKind::PackedInt32 => val_kind,
        ElementsKind::PackedNumber => {
            if val_kind == ElementsKind::PackedAny {
                ElementsKind::PackedAny
            } else {
                ElementsKind::PackedNumber
            }
        }
        ElementsKind::PackedAny => ElementsKind::PackedAny,
        _ => return None,
    };
    let next_shape = if target_kind != kind {
        Some(shape.lookup_elements_kind_transition(target_kind)?)
    } else {
        None
    };

    let len = cell_array_length(arr_cell);
    let new_len = len.checked_add(1)?;
    let new_len_i32 = i32::try_from(new_len).ok()?;
    let old_elems_raw = hdr.elements_raw();

    if old_elems_raw != RawValue::NULL {
        let old_cell = boa_heap::cell_ptr_from_raw_value(old_elems_raw)?;
        let old_base = old_cell.as_ptr();
        #[allow(clippy::cast_ptr_alignment)]
        // SAFETY: `old_cell` is a live `ElementsCell` under no-GC with `capacity` at +8 and `flags` at +12.
        let (old_cap, old_flags) = unsafe {
            (
                old_base.add(ELEMENTS_CAPACITY_OFFSET).cast::<u32>().read(),
                old_base.add(ELEMENTS_FLAGS_OFFSET).cast::<u32>().read(),
            )
        };
        // Reject COW (`bit 0`) and HAS_RC (`bit 1`) backing stores.
        if (old_flags & 3) != 0 || len > old_cap || old_cap > 1024 {
            return None;
        }
        if len < old_cap {
            // In-place `ElementsKind` widening with spare capacity: zero allocation.
            #[allow(clippy::cast_ptr_alignment)]
            // SAFETY: `len < old_cap` and `old_cell` is non-COW, non-RC live backing store.
            unsafe {
                old_base
                    .add(ELEMENTS_DATA_OFFSET)
                    .cast::<RawValue>()
                    .add(len as usize)
                    .write(val_raw);
            }
            if val_raw.is_gc_cell() {
                boa_heap::mark_dirty_edge(old_cell, val_raw);
            }
            if let Some(ns) = next_shape {
                hdr.set_shape(arr_cell, ns);
            }
            cell_set_array_length(arr_cell, new_len);
            return Some(if is_literal_push {
                UNDEFINED_BITS
            } else {
                RawValue::from_i32(new_len_i32).to_bits()
            });
        }

        let bump = &mut exec.jcx.bump;
        if bump.cursor == 0 {
            return None;
        }
        let new_cap = (old_cap.checked_mul(2)?).max(4);
        let total_bytes = ELEMENTS_DATA_OFFSET + (new_cap as usize) * size_of::<RawValue>();
        let needed_end = bump.cursor.checked_add(total_bytes)?;
        if needed_end > bump.limit {
            return None;
        }
        let new_addr = bump.cursor;
        bump.cursor = needed_end;
        let new_base = ptr::with_exposed_provenance_mut::<u8>(new_addr);
        #[allow(clippy::cast_ptr_alignment)]
        // SAFETY: `[new_addr, needed_end)` is fresh 8B-aligned young nursery memory; `old_cell`
        // holds `len` non-RC values that can be bitwise copied into the young `ElementsCell`.
        unsafe {
            new_base.cast::<u64>().write(elements_shape_word());
            new_base
                .add(ELEMENTS_CAPACITY_OFFSET)
                .cast::<u32>()
                .write(new_cap);
            new_base.add(ELEMENTS_FLAGS_OFFSET).cast::<u32>().write(0);
            let src = old_base.add(ELEMENTS_DATA_OFFSET).cast::<RawValue>();
            let dst = new_base.add(ELEMENTS_DATA_OFFSET).cast::<RawValue>();
            ptr::copy_nonoverlapping(src, dst, len as usize);
            dst.add(len as usize).write(val_raw);
            for i in (len as usize + 1)..(new_cap as usize) {
                dst.add(i).write(RawValue::HOLE);
            }
        }
        let new_raw = CellPtr::from_addr(new_addr)?.to_raw_value()?;
        hdr.set_elements(arr_cell, new_raw);
        if let Some(ns) = next_shape {
            hdr.set_shape(arr_cell, ns);
        }
        cell_set_array_length(arr_cell, new_len);
        return Some(if is_literal_push {
            UNDEFINED_BITS
        } else {
            RawValue::from_i32(new_len_i32).to_bits()
        });
    }

    // Empty backing store (`elements == NULL`): only handle `len == 0`.
    if len != 0 {
        return None;
    }
    let bump = &mut exec.jcx.bump;
    if bump.cursor == 0 {
        return None;
    }
    let new_cap = 8u32;
    let total_bytes = ELEMENTS_DATA_OFFSET + (new_cap as usize) * size_of::<RawValue>();
    let needed_end = bump.cursor.checked_add(total_bytes)?;
    if needed_end > bump.limit {
        return None;
    }
    let new_addr = bump.cursor;
    bump.cursor = needed_end;
    let new_base = ptr::with_exposed_provenance_mut::<u8>(new_addr);
    #[allow(clippy::cast_ptr_alignment)]
    // SAFETY: `[new_addr, needed_end)` is fresh 8B-aligned young nursery memory.
    unsafe {
        new_base.cast::<u64>().write(elements_shape_word());
        new_base
            .add(ELEMENTS_CAPACITY_OFFSET)
            .cast::<u32>()
            .write(new_cap);
        new_base.add(ELEMENTS_FLAGS_OFFSET).cast::<u32>().write(0);
        let dst = new_base.add(ELEMENTS_DATA_OFFSET).cast::<RawValue>();
        dst.add(0).write(val_raw);
        for i in 1..(new_cap as usize) {
            dst.add(i).write(RawValue::HOLE);
        }
    }
    let new_raw = CellPtr::from_addr(new_addr)?.to_raw_value()?;
    hdr.set_elements(arr_cell, new_raw);
    if let Some(ns) = next_shape {
        hdr.set_shape(arr_cell, ns);
    }
    cell_set_array_length(arr_cell, new_len);
    Some(if is_literal_push {
        UNDEFINED_BITS
    } else {
        RawValue::from_i32(new_len_i32).to_bits()
    })
}

/// Safepoint-protected slow path for `Array.prototype.push(v)` (`mode = 0`) and
/// `PushValueToArray` (`mode = 1`, `CreateDataPropertyOrThrow` semantics).
pub(in crate::opt) extern "C" fn rt_t2_array_push_slow(
    jcx: *mut JitContext,
    arr_bits: u64,
    val_bits: u64,
    mode_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    let mode = RawValue::from_bits(mode_bits).as_i32().unwrap_or(0);
    if (mode == 0 || mode == 1)
        && let Some(res_bits) =
            try_tlab_dense_array_push_grow(exec, context, arr_bits, val_bits, mode == 1)
    {
        return res_bits;
    }
    if mode == 3 {
        // Zero-GC fast path for generic keyed property read `obj[key]` on ordinary objects with
        // string or non-negative int32 keys (avoids TLAB bump sync and safepoint push).
        let key_raw = RawValue::from_bits(val_bits);
        if let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(arr_bits))
            && boa_core::object::cell::cell_is_ordinary(obj_cell)
        {
            // Fast path A: zero-allocation string key lookup on dictionary-mode ordinary objects
            // (e.g. `Object.create(null)`, `EventEmitter._events`).
            let shape = cell_shape(obj_cell);
            if shape.is_dictionary()
                && matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString)
            {
                let mut dict_lookup = |s: boa_string::JsStr<'_>| -> Option<u64> {
                    let first_is_digit = match s.variant() {
                        boa_string::JsStrVariant::Latin1(b) => {
                            b.first().is_some_and(u8::is_ascii_digit)
                        }
                        boa_string::JsStrVariant::Utf16(u) => u
                            .first()
                            .is_some_and(|&c| c < 128 && (c as u8).is_ascii_digit()),
                    };
                    if first_is_digit {
                        return None;
                    }
                    let dict = cell_header(obj_cell).slots_ptr();
                    let found = match dict {
                        Some(d) => boa_core::object::dictionary::NameDictionary::from_cell(d)
                            .lookup_raw_str_data_raw(key_raw, s)?,
                        None => None,
                    };
                    match found {
                        Some(raw) => {
                            let bits = raw.to_bits();
                            if is_external_rc_bits(bits) {
                                pin_rc_return(exec, context, TracedValue::clone_from_raw(raw));
                            }
                            Some(bits)
                        }
                        None if shape.prototype_ptr().is_none() => Some(UNDEFINED_BITS),
                        None => None,
                    }
                };
                let fast_hit = if key_raw.tag() == ValueTag::HeapString {
                    boa_heap::heap_string_ptr_from_raw_value(key_raw).and_then(|cell| {
                        // SAFETY: `cell` is a live `StringCell` under no-GC.
                        let s =
                            unsafe { boa_core::object::string_cell::string_cell_as_js_str(cell) };
                        dict_lookup(s)
                    })
                } else {
                    boa_core::value::inner::with_string_leaf_str(key_raw, dict_lookup).flatten()
                };
                if let Some(bits) = fast_hit {
                    return bits;
                }
            }

            if matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString)
                && let Some(raw) = fast_ordinary_get_named_js_str(obj_cell, key_raw)
            {
                let bits = raw.to_bits();
                if is_external_rc_bits(bits) {
                    pin_rc_return(exec, context, TracedValue::clone_from_raw(raw));
                }
                return bits;
            }

            let fast_key = if let Some(idx_i32) = key_raw.as_i32()
                && let Ok(idx) = u32::try_from(idx_i32)
            {
                Some(boa_core::property::PropertyKey::from(idx))
            } else if matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString) {
                TracedValue::clone_from_raw(key_raw)
                    .into_js_value()
                    .as_string()
                    .map(boa_core::property::PropertyKey::from)
            } else if key_raw.tag() == ValueTag::Symbol {
                TracedValue::clone_from_raw(key_raw)
                    .into_js_value()
                    .as_symbol()
                    .map(boa_core::property::PropertyKey::from)
            } else {
                None
            };
            if let Some(pkey) = fast_key {
                if let Some(raw) = fast_ordinary_get_named_raw(obj_cell, &pkey) {
                    let bits = raw.to_bits();
                    if is_external_rc_bits(bits) {
                        pin_rc_return(exec, context, TracedValue::clone_from_raw(raw));
                    }
                    return bits;
                }
                let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
                if ptr::eq(obj.vtable(), &ORDINARY_INTERNAL_METHODS) {
                    let fast_val = {
                        let guard = obj.borrow();
                        guard
                            .properties()
                            .get(&pkey)
                            .and_then(|desc| desc.value().cloned())
                    };
                    if let Some(val) = fast_val {
                        let traced = TracedValue::from_js_value(val);
                        let bits = traced.to_bits();
                        if is_external_rc_bits(bits) {
                            pin_rc_return(exec, context, traced);
                        }
                        return bits;
                    }
                }
            }
        }
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: arr_bits,
            this_bits: val_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );
    if mode == 3 {
        // Generic keyed property read `obj[key]` slow path (missing property, prototype chain,
        // getters, proxies, or non-string/int32 keys).
        let key_raw = RawValue::from_bits(val_bits);
        let obj_val = TracedValue::clone_from_raw(RawValue::from_bits(arr_bits)).into_js_value();
        let key_val = TracedValue::clone_from_raw(key_raw).into_js_value();
        if context.heap.should_collect() {
            let _ = context.collect_heap_auto();
        }
        let res = (|| -> boa_core::JsResult<JsValue> {
            let key = key_val.to_property_key(context)?;
            let obj = obj_val.to_object(context)?;
            obj.get(key, context)
        })();
        return match res {
            Ok(val) => {
                let traced = TracedValue::from_js_value(val);
                let bits = traced.to_bits();
                if is_external_rc_bits(bits) {
                    pin_rc_return(exec, context, traced);
                }
                bits
            }
            Err(err) => {
                context.vm.pending_exception = Some(err);
                exec.jcx.pending_exception = 1;
                UNDEFINED_BITS
            }
        };
    }
    if mode == 2 {
        // `StoreRegexp` literal construction: extract immutable `JsString` handles before any GC.
        let pat_js = TracedValue::clone_from_raw(RawValue::from_bits(arr_bits)).into_js_value();
        let flg_js = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
        if context.heap.should_collect() {
            let _ = context.collect_heap_auto();
        }
        let (Some(pat), Some(flg)) = (pat_js.as_string(), flg_js.as_string()) else {
            return UNDEFINED_BITS;
        };
        return match boa_core::object::JsRegExp::new(pat.clone(), flg.clone(), context) {
            Ok(re) => {
                let obj: boa_core::JsObject = re.into();
                obj.cell_ptr()
                    .to_raw_value()
                    .map_or(UNDEFINED_BITS, RawValue::to_bits)
            }
            Err(err) => {
                context.vm.pending_exception = Some(err);
                exec.jcx.pending_exception = 1;
                UNDEFINED_BITS
            }
        };
    }
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    context.enforce_heap_limit_at_gc_safepoint();

    let is_literal_push = mode == 1;
    let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
    if is_literal_push {
        if let Some(arr_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(arr_bits)) {
            let arr_obj = cell_to_js_object::<ErasedObjectData>(arr_cell);
            let pushed = arr_obj
                .borrow_mut()
                .properties_mut()
                .push_dense_array_in(&val, &mut context.heap);
            if !pushed {
                let len = u64::from(arr_obj.array_length());
                if let Err(err) = arr_obj.create_data_property_or_throw(len, val, context) {
                    context.vm.pending_exception = Some(err);
                    exec.jcx.pending_exception = 1;
                }
            }
        }
        return UNDEFINED_BITS;
    }

    // `Array.prototype.push(val)` slow path.
    if let Some(arr_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(arr_bits))
        && cell_is_array(arr_cell)
    {
        let arr_obj = cell_to_js_object::<ErasedObjectData>(arr_cell);
        if let Some((mut guard, len)) = Array::plain_dense_array(&arr_obj, context) {
            let kind = guard.properties().elements_kind();
            if (kind == ElementsKind::Empty || kind.is_packed())
                && len < u32::MAX - 1
                && guard
                    .properties_mut()
                    .push_dense_array_in(&val, &mut context.heap)
            {
                let new_len = len + 1;
                return i32::try_from(new_len)
                    .map_or_else(
                        |_| RawValue::from_f64(f64::from(new_len)),
                        RawValue::from_i32,
                    )
                    .to_bits();
            }
        }
    }

    let arr_val = TracedValue::clone_from_raw(RawValue::from_bits(arr_bits)).into_js_value();
    match (boa_core::builtins::hooks::hooks().call_array_method)(
        boa_core::builtins::hooks::ArrayOp::Push,
        &arr_val,
        &[val],
        context,
    ) {
        Ok(res) => {
            let traced = TracedValue::from_js_value(res);
            let bits = traced.to_bits();
            if is_external_rc_bits(bits) {
                pin_rc_return(exec, context, traced);
            }
            bits
        }
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Safepoint-protected cold path for keyed element stores (`obj[key] = val`): handles dense
/// `Holey` fill, backing growth, COW cloning, `ElementsKind` widening, and RC stores without
/// triggering deoptimization.
pub(in crate::opt) extern "C" fn rt_t2_set_keyed_generic(
    jcx: *mut JitContext,
    obj_bits: u64,
    key_bits: u64,
    val_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    // Zero-GC fast path for ordinary object named property store / cached shape transition.
    if let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && fast_ordinary_set_keyed_raw(
            obj_cell,
            RawValue::from_bits(key_bits),
            RawValue::from_bits(val_bits),
            context,
        )
    {
        return UNDEFINED_BITS;
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let extra_arg = [val_bits];
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: obj_bits,
            this_bits: key_bits,
            args_ptr: extra_arg.as_ptr(),
            argc: 1,
        },
    );
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    context.enforce_heap_limit_at_gc_safepoint();

    // SAFETY: `opt_cell` is pinned by `_sp_guard`.
    let is_strict = unsafe { OptCode::from_cell(opt_cell).is_strict };
    let key_raw = RawValue::from_bits(key_bits);
    if let Some(idx_i32) = key_raw.as_i32()
        && let Ok(idx) = u32::try_from(idx_i32)
        && let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && cell_is_array(obj_cell)
    {
        let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
        let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
        let default_proto_clean = context.protectors().is_intact(ProtectorKind::NoElements)
            && !obj.is_prototype_or_watched()
            && obj.array_length_writable()
            && {
                let expected_proto = context.intrinsics().constructors().array().prototype();
                let guard = obj.borrow();
                guard.extensible()
                    && guard.shape().prototype_ptr() == Some(expected_proto.cell_ptr())
            };
        let wrote = if default_proto_clean {
            let len = obj.array_length();
            let mut guard = obj.borrow_mut();
            match idx.cmp(&len) {
                std::cmp::Ordering::Less => guard.properties_mut().set_dense_array_element_in(
                    idx,
                    &val,
                    true,
                    &mut context.heap,
                ),
                std::cmp::Ordering::Equal => guard
                    .properties_mut()
                    .push_dense_array_in(&val, &mut context.heap),
                std::cmp::Ordering::Greater => false,
            }
        } else {
            false
        };
        if wrote {
            return UNDEFINED_BITS;
        }
        if let Err(err) = obj.set(idx, val, is_strict, context) {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
        }
        return UNDEFINED_BITS;
    }

    if let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString)
        && let Some(key_str) = TracedValue::clone_from_raw(key_raw)
            .into_js_value()
            .as_string()
    {
        let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
        let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
        let pkey = boa_core::property::PropertyKey::from(key_str);
        if let Err(err) = obj.set(pkey, val, is_strict, context) {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
        }
        return UNDEFINED_BITS;
    }

    let obj_val = TracedValue::clone_from_raw(RawValue::from_bits(obj_bits)).into_js_value();
    let key_val = TracedValue::clone_from_raw(key_raw).into_js_value();
    let val = TracedValue::clone_from_raw(RawValue::from_bits(val_bits)).into_js_value();
    let res = (|| -> boa_core::JsResult<()> {
        let key = key_val.to_property_key(context)?;
        let obj = obj_val.to_object(context)?;
        obj.set(key, val, is_strict, context)?;
        Ok(())
    })();
    if let Err(err) = res {
        context.vm.pending_exception = Some(err);
        exec.jcx.pending_exception = 1;
    }
    UNDEFINED_BITS
}

/// Safepoint-protected `array.length = val` helper with zero-GC dense truncation fast path.
pub(in crate::opt) extern "C" fn rt_t2_set_array_length(
    jcx: *mut JitContext,
    obj_bits: u64,
    val_bits: u64,
) -> u64 {
    // Zero-GC fast path: dense, extensible, non-prototype array with writable length truncated in place.
    let val_raw = RawValue::from_bits(val_bits);
    if let Some(new_len_i32) = val_raw.as_i32()
        && let Ok(new_len) = u32::try_from(new_len_i32)
        && let Some(obj_cell) = boa_heap::cell_ptr_from_raw_value(RawValue::from_bits(obj_bits))
        && cell_is_array(obj_cell)
    {
        let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
        if !obj.is_prototype_or_watched() && obj.array_length_writable() {
            let old_len = obj.array_length();
            if new_len == old_len {
                return UNDEFINED_BITS;
            }
            if new_len < old_len {
                let fast_done = {
                    let guard = obj.borrow();
                    if guard.extensible() && !guard.properties().is_dictionary_elements() {
                        match guard.properties().dense_elements() {
                            None => true,
                            Some(handle) if !handle.is_cow() => {
                                handle.truncate(new_len);
                                true
                            }
                            Some(_) => false,
                        }
                    } else {
                        false
                    }
                };
                if fast_done {
                    obj.set_array_length(new_len);
                    return UNDEFINED_BITS;
                }
            }
        }
    }

    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };

    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: obj_bits,
            this_bits: val_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    context.enforce_heap_limit_at_gc_safepoint();

    // SAFETY: `opt_cell` is pinned by `_sp_guard`.
    let is_strict = unsafe { OptCode::from_cell(opt_cell).is_strict };
    let obj_val = TracedValue::clone_from_raw(RawValue::from_bits(obj_bits)).into_js_value();
    let val = TracedValue::clone_from_raw(val_raw).into_js_value();
    let res = (|| -> boa_core::JsResult<()> {
        let obj = obj_val.to_object(context)?;
        obj.set(StaticJsStrings::LENGTH, val, is_strict, context)?;
        Ok(())
    })();
    if let Err(err) = res {
        context.vm.pending_exception = Some(err);
        exec.jcx.pending_exception = 1;
    }
    UNDEFINED_BITS
}

/// Safepoint-backed `Reflect.get(target, key, receiver)` fast path.
///
/// Fast-paths own data properties on ordinary objects (the dominant case inside Vue 3 Proxy
/// `get` traps) without constructing a `JsValue` argument slice or `InternalMethodPropertyContext`.
pub(in crate::opt) extern "C" fn rt_t2_reflect_get(
    jcx: *mut JitContext,
    target_bits: u64,
    key_bits: u64,
    receiver_bits: u64,
) -> u64 {
    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };

    let target_raw = RawValue::from_bits(target_bits);
    let key_raw = RawValue::from_bits(key_bits);

    // Fast path: own data property on an ordinary object with string or non-negative int32 key.
    if let Some(target_cell) = boa_heap::cell_ptr_from_raw_value(target_raw)
        && boa_core::object::cell::cell_is_ordinary(target_cell)
    {
        let obj = cell_to_js_object::<ErasedObjectData>(target_cell);
        if ptr::eq(obj.vtable(), &ORDINARY_INTERNAL_METHODS) {
            if matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString)
                && let Some(raw) = fast_ordinary_get_named_js_str(target_cell, key_raw)
            {
                let bits = raw.to_bits();
                if is_external_rc_bits(bits) {
                    pin_rc_return(exec, context, TracedValue::clone_from_raw(raw));
                }
                return bits;
            }

            let fast_key = if let Some(idx_i32) = key_raw.as_i32()
                && let Ok(idx) = u32::try_from(idx_i32)
            {
                Some(boa_core::property::PropertyKey::from(idx))
            } else if matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString) {
                TracedValue::clone_from_raw(key_raw)
                    .into_js_value()
                    .as_string()
                    .map(boa_core::property::PropertyKey::from)
            } else if key_raw.tag() == ValueTag::Symbol {
                TracedValue::clone_from_raw(key_raw)
                    .into_js_value()
                    .as_symbol()
                    .map(boa_core::property::PropertyKey::from)
            } else {
                None
            };
            if let Some(pkey) = fast_key {
                if let Some(raw) = fast_ordinary_get_named_raw(target_cell, &pkey) {
                    let bits = raw.to_bits();
                    if is_external_rc_bits(bits) {
                        pin_rc_return(exec, context, TracedValue::clone_from_raw(raw));
                    }
                    return bits;
                }
                let fast_val = {
                    let guard = obj.borrow();
                    guard
                        .properties()
                        .get(&pkey)
                        .and_then(|desc| desc.value().cloned())
                };
                if let Some(val) = fast_val {
                    let traced = TracedValue::from_js_value(val);
                    let bits = traced.to_bits();
                    if is_external_rc_bits(bits) {
                        pin_rc_return(exec, context, traced);
                    }
                    return bits;
                }
            }
        }
    }

    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: target_bits,
            this_bits: receiver_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );

    let target_val = TracedValue::clone_from_raw(target_raw).into_js_value();
    let key_val = TracedValue::clone_from_raw(key_raw).into_js_value();
    let receiver_val =
        TracedValue::clone_from_raw(RawValue::from_bits(receiver_bits)).into_js_value();
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    context.enforce_heap_limit_at_gc_safepoint();
    let res = (|| -> boa_core::JsResult<JsValue> {
        let target = target_val
            .as_object()
            .ok_or_else(|| JsNativeError::typ().with_message("target must be an object"))?;
        let key = key_val.to_property_key(context)?;
        target.__get__(
            &key,
            receiver_val,
            &mut boa_core::object::internal_methods::InternalMethodPropertyContext::new(context),
        )
    })();
    match res {
        Ok(val) => {
            let traced = TracedValue::from_js_value(val);
            let bits = traced.to_bits();
            if is_external_rc_bits(bits) {
                pin_rc_return(exec, context, traced);
            }
            bits
        }
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}

/// Zero-GC, zero-allocation fast path for `Object.prototype.hasOwnProperty(key)` and
/// `Object.hasOwn(obj, key)` on ordinary objects with string, non-negative int32, or symbol keys.
#[inline]
pub(in crate::opt) fn try_has_own_property_fast(
    obj_raw: RawValue,
    key_raw: RawValue,
) -> Option<bool> {
    let obj_cell = boa_heap::cell_ptr_from_raw_value(obj_raw)?;
    if !boa_core::object::cell::cell_is_ordinary(obj_cell)
        || !ptr::eq(
            boa_core::object::cell::cell_vtable(obj_cell),
            &ORDINARY_INTERNAL_METHODS,
        )
    {
        return None;
    }
    let shape = cell_shape(obj_cell);
    if matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString)
        && let Some(Some(found)) = with_borrowed_raw_str(key_raw, |s| {
            is_non_index_js_str(s)
                .then(|| shape.lookup_non_index_str(s).map(|d| d.is_some()))
                .flatten()
        })
    {
        return Some(found);
    }
    let fast_key = if matches!(key_raw.tag(), ValueTag::String | ValueTag::HeapString) {
        TracedValue::clone_from_raw(key_raw)
            .into_js_value()
            .as_string()
            .map(boa_core::property::PropertyKey::from)
    } else if let Some(idx_i32) = key_raw.as_i32()
        && let Ok(idx) = u32::try_from(idx_i32)
    {
        Some(boa_core::property::PropertyKey::from(idx))
    } else if key_raw.tag() == ValueTag::Symbol {
        TracedValue::clone_from_raw(key_raw)
            .into_js_value()
            .as_symbol()
            .map(boa_core::property::PropertyKey::from)
    } else {
        None
    }?;
    if matches!(fast_key, boa_core::property::PropertyKey::String(_)) && !shape.is_dictionary() {
        return Some(shape.lookup(&fast_key).is_some());
    }
    let obj = cell_to_js_object::<ErasedObjectData>(obj_cell);
    Some(obj.borrow().properties().contains_key(&fast_key))
}

/// Safepoint-backed `Object.prototype.hasOwnProperty(key)` / `Object.hasOwn(obj, key)` fast path.
///
/// Handles ordinary objects with string, non-negative int32, or symbol keys without allocating a
/// `CallFrame`, `JsValue` argument slice, or entering a safepoint/bump-sync wrapper.
pub(in crate::opt) extern "C" fn rt_t2_has_own_property(
    jcx: *mut JitContext,
    obj_bits: u64,
    key_bits: u64,
    obj_first_bits: u64,
) -> u64 {
    let obj_raw = RawValue::from_bits(obj_bits);
    let key_raw = RawValue::from_bits(key_bits);

    // Zero-GC fast path for ordinary objects with string/int32/symbol keys.
    if let Some(has) = try_has_own_property_fast(obj_raw, key_raw) {
        return RawValue::from_bool(has).to_bits();
    }

    // SAFETY: `jcx` points to offset `0` of the live `T2ExecCtx` with active `Context`.
    let (exec, context) = unsafe { unpack_exec(jcx) };
    let had_bump = exec.bump_start != 0;
    let _bump_guard = if had_bump {
        sync_jit_bump(exec, &mut context.heap);
        Some(T2BumpRefreshGuard::new(exec))
    } else {
        None
    };
    let Some(opt_cell) = CellPtr::from_addr(exec.opt_cell) else {
        return UNDEFINED_BITS;
    };
    let _sp_guard = T2SafepointGuard::push(
        context,
        ActiveT2Safepoint {
            opt_cell,
            ret_pc: exec.safepoint_ret_pc,
            caller_sp: exec.safepoint_caller_sp,
            callee_bits: obj_bits,
            this_bits: key_bits,
            args_ptr: ptr::null(),
            argc: 0,
        },
    );
    if context.heap.should_collect() {
        let _ = context.collect_heap_auto();
    }
    context.enforce_heap_limit_at_gc_safepoint();

    let obj_val = TracedValue::clone_from_raw(obj_raw).into_js_value();
    let key_val = TracedValue::clone_from_raw(key_raw).into_js_value();
    let obj_first = RawValue::from_bits(obj_first_bits).as_i32().unwrap_or(0) != 0;
    let res = (|| -> boa_core::JsResult<bool> {
        let (obj, key) = if obj_first {
            // `Object.hasOwn(O, P)`: ToObject(O) before ToPropertyKey(P).
            let obj = obj_val.to_object(context)?;
            let key = key_val.to_property_key(context)?;
            (obj, key)
        } else {
            // `Object.prototype.hasOwnProperty(V)`: ToPropertyKey(V) before ToObject(this).
            let key = key_val.to_property_key(context)?;
            let obj = obj_val.to_object(context)?;
            (obj, key)
        };
        obj.has_own_property(key, context)
    })();
    match res {
        Ok(b) => RawValue::from_bool(b).to_bits(),
        Err(err) => {
            context.vm.pending_exception = Some(err);
            exec.jcx.pending_exception = 1;
            UNDEFINED_BITS
        }
    }
}
