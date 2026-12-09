//! T0 `CacheIR` stub interpreter and [`FastStub`] direct execution paths (J5-2).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![allow(clippy::inline_always)]

use boa_heap::CellPtr;

use crate::builtins::typed_array::object::{
    typed_array_element_get_shortcut, typed_array_element_set_shortcut, typed_array_length_read,
};
use crate::heap::TracedValue;
use crate::object::cell::{
    cell_array_length, cell_get_inobject, cell_header, cell_is_array, cell_set_inobject,
    cell_shape_ptr,
};
use crate::object::protectors::ProtectorKind;
use crate::object::prototype::ValidityCell;
use crate::object::shape::v2::ShapeCell;
use crate::object::slots::SlotArray;
use crate::object::{cell_to_js_object, cell_vtable};
use crate::vm::feedback::FeedbackVector;
use crate::{Context, JsError, JsResult, JsString, JsValue};

use super::megamorphic::MegamorphicKind;
use super::ops::{CacheIrDecoder, CacheIrInstr, MAX_STUB_OPERANDS};
use super::stub::{CacheIrStub, FastStub, StubFieldEntry, prune_stale_stubs};

/// Execution result of running a single [`CacheIrStub`].
#[derive(Debug)]
pub(crate) enum StubOutcome {
    Hit(JsValue),
    HitUnit,
    Miss,
    Stale,
    Err(JsError),
}

macro_rules! or_miss {
    ($expr:expr) => {
        match $expr {
            Some(v) => v,
            None => return Some(StubOutcome::Miss),
        }
    };
}

macro_rules! or_stale {
    ($expr:expr) => {
        match $expr {
            Some(v) => v,
            None => return Some(StubOutcome::Stale),
        }
    };
}

#[inline(always)]
fn field_cell(fields: &[StubFieldEntry], idx: u16) -> Option<CellPtr> {
    fields.get(idx as usize).and_then(StubFieldEntry::as_cell)
}

#[inline(always)]
fn field_off(fields: &[StubFieldEntry], idx: u16) -> Option<u32> {
    fields.get(idx as usize).and_then(StubFieldEntry::as_offset)
}

#[inline(always)]
fn field_int(fields: &[StubFieldEntry], idx: u16) -> Option<i32> {
    fields.get(idx as usize).and_then(StubFieldEntry::as_int)
}

#[inline(always)]
pub(crate) fn read_cell_slot(cell: CellPtr, index: u32, in_object: bool) -> Option<JsValue> {
    if in_object {
        Some(cell_get_inobject(cell, index as usize).to_js_value())
    } else {
        SlotArray::from_raw_value(cell_header(cell).slots_raw()).map(|s| s.get(index).to_js_value())
    }
}

#[inline(always)]
pub(crate) fn write_cell_slot(cell: CellPtr, index: u32, in_object: bool, val: &JsValue) -> bool {
    let raw = TracedValue::from_js_value(val.clone());
    if in_object {
        cell_set_inobject(cell, index as usize, raw);
        return true;
    }
    let Some(slots) = SlotArray::from_raw_value(cell_header(cell).slots_raw()) else {
        return false;
    };
    slots.set(index, raw);
    true
}

/// Evaluates the IC stub chain at `(fb_cell, slot)` for a load.
pub(crate) fn run_ic_chain_get(
    fb_cell: CellPtr,
    slot: u32,
    receiver: &JsValue,
    key: Option<&JsValue>,
    context: &mut Context,
) -> JsResult<Option<JsValue>> {
    let mut cursor = FeedbackVector::ic_stub_head(fb_cell, slot);
    let mut saw_stale = false;
    while let Some(stub_cell) = cursor {
        // SAFETY: `stub_cell` is live and reachable from `fb_cell`; GC-capable ops return at once.
        let (next, outcome) = unsafe {
            let stub = CacheIrStub::from_cell(stub_cell);
            let out = match stub.fast {
                FastStub::None => run_stub_linear(stub, receiver, key, None, context),
                fast => fast_run_get(fast, &stub.fields, receiver, key),
            };
            (stub.next.get(), out)
        };
        match outcome {
            StubOutcome::Hit(v) => return Ok(Some(v)),
            StubOutcome::HitUnit => return Ok(Some(JsValue::undefined())),
            StubOutcome::Miss => cursor = next,
            StubOutcome::Stale => {
                saw_stale = true;
                cursor = next;
            }
            StubOutcome::Err(e) => return Err(e),
        }
    }
    if saw_stale {
        let _ = prune_stale_stubs(fb_cell, slot);
    }
    Ok(None)
}

/// Evaluates the IC stub chain at `(fb_cell, slot)` for a store.
pub(crate) fn run_ic_chain_set(
    fb_cell: CellPtr,
    slot: u32,
    receiver: &JsValue,
    key: Option<&JsValue>,
    value: &JsValue,
    context: &mut Context,
) -> JsResult<bool> {
    let mut cursor = FeedbackVector::ic_stub_head(fb_cell, slot);
    let mut saw_stale = false;
    while let Some(stub_cell) = cursor {
        // SAFETY: `stub_cell` is live and reachable from `fb_cell`; GC-capable ops return at once.
        let (next, outcome) = unsafe {
            let stub = CacheIrStub::from_cell(stub_cell);
            let out = match stub.fast {
                FastStub::None => run_stub_linear(stub, receiver, key, Some(value), context),
                fast => fast_run_set(fast, &stub.fields, receiver, key, value, context),
            };
            (stub.next.get(), out)
        };
        match outcome {
            StubOutcome::HitUnit | StubOutcome::Hit(_) => return Ok(true),
            StubOutcome::Miss => cursor = next,
            StubOutcome::Stale => {
                saw_stale = true;
                cursor = next;
            }
            StubOutcome::Err(e) => return Err(e),
        }
    }
    if saw_stale {
        let _ = prune_stale_stubs(fb_cell, slot);
    }
    Ok(false)
}

#[inline(always)]
fn fast_run_get(
    fast: FastStub,
    fields: &[StubFieldEntry],
    receiver: &JsValue,
    key: Option<&JsValue>,
) -> StubOutcome {
    match fast {
        FastStub::OwnFixedLoad {
            shape_field,
            slot_index,
        } => fast_own_load(fields, shape_field, slot_index, true, receiver),
        FastStub::OwnDynamicLoad {
            shape_field,
            dynamic_index,
        } => fast_own_load(fields, shape_field, dynamic_index, false, receiver),
        FastStub::ProtoLoad {
            shape_field,
            validity_field,
            holder_field,
            slot_index,
            in_object,
        } => {
            let Some(obj) = receiver.as_object() else {
                return StubOutcome::Miss;
            };
            let Some(expected) = field_cell(fields, shape_field) else {
                return StubOutcome::Stale;
            };
            if cell_shape_ptr(obj.cell_ptr()) != expected {
                return StubOutcome::Miss;
            }
            let Some(validity) = field_cell(fields, validity_field) else {
                return StubOutcome::Stale;
            };
            if !ValidityCell::is_valid_cell(validity) {
                return StubOutcome::Stale;
            }
            let Some(holder) = field_cell(fields, holder_field) else {
                return StubOutcome::Stale;
            };
            read_cell_slot(holder, slot_index, in_object)
                .map_or(StubOutcome::Miss, StubOutcome::Hit)
        }
        FastStub::ArrayLength => receiver
            .as_object()
            .filter(|o| cell_is_array(o.cell_ptr()))
            .map_or(StubOutcome::Miss, |o| {
                StubOutcome::Hit(JsValue::new(cell_array_length(o.cell_ptr())))
            }),
        FastStub::StringLength => receiver.as_string().map_or(StubOutcome::Miss, |s| {
            StubOutcome::Hit(JsValue::new(s.len() as u32))
        }),
        FastStub::StringChar => {
            let (Some(s), Some(idx)) = (
                receiver.as_string(),
                key.and_then(JsValue::as_i32)
                    .and_then(|i| usize::try_from(i).ok()),
            ) else {
                return StubOutcome::Miss;
            };
            s.code_unit_at(idx).map_or(StubOutcome::Miss, |ch| {
                StubOutcome::Hit(JsString::from_code_unit(ch).into())
            })
        }
        FastStub::DenseElementLoad => {
            let (Some(o), Some(idx)) = (
                receiver.as_object().filter(|o| cell_is_array(o.cell_ptr())),
                key.and_then(JsValue::as_i32)
                    .and_then(|i| u32::try_from(i).ok()),
            ) else {
                return StubOutcome::Miss;
            };
            o.borrow()
                .properties()
                .get_dense_property(idx)
                .map_or(StubOutcome::Miss, StubOutcome::Hit)
        }
        FastStub::TypedElementLoad => {
            let (Some(o), Some(idx)) = (
                receiver.as_object(),
                key.and_then(JsValue::as_i32)
                    .and_then(|i| u32::try_from(i).ok()),
            ) else {
                return StubOutcome::Miss;
            };
            typed_array_element_get_shortcut(&o, idx).map_or(StubOutcome::Miss, StubOutcome::Hit)
        }
        _ => StubOutcome::Miss,
    }
}

#[inline(always)]
fn fast_own_load(
    fields: &[StubFieldEntry],
    shape_field: u16,
    index: u32,
    in_object: bool,
    receiver: &JsValue,
) -> StubOutcome {
    let Some(obj) = receiver.as_object() else {
        return StubOutcome::Miss;
    };
    let Some(expected) = field_cell(fields, shape_field) else {
        return StubOutcome::Stale;
    };
    let cell = obj.cell_ptr();
    if cell_shape_ptr(cell) != expected {
        return StubOutcome::Miss;
    }
    read_cell_slot(cell, index, in_object).map_or(StubOutcome::Miss, StubOutcome::Hit)
}

#[inline(always)]
fn fast_run_set(
    fast: FastStub,
    fields: &[StubFieldEntry],
    receiver: &JsValue,
    key: Option<&JsValue>,
    value: &JsValue,
    context: &mut Context,
) -> StubOutcome {
    match fast {
        FastStub::OwnFixedStore {
            shape_field,
            slot_index,
        } => fast_own_store(fields, shape_field, slot_index, true, receiver, value),
        FastStub::OwnDynamicStore {
            shape_field,
            dynamic_index,
        } => fast_own_store(fields, shape_field, dynamic_index, false, receiver, value),
        FastStub::DenseElementStore => {
            let (Some(o), Some(idx)) = (
                receiver.as_object().filter(|o| cell_is_array(o.cell_ptr())),
                key.and_then(JsValue::as_i32)
                    .and_then(|i| u32::try_from(i).ok()),
            ) else {
                return StubOutcome::Miss;
            };
            if o.is_prototype_or_watched() {
                return StubOutcome::Miss;
            }
            let array_proto = context
                .protectors()
                .is_intact(ProtectorKind::NoElements)
                .then(|| {
                    context
                        .intrinsics()
                        .constructors()
                        .array()
                        .prototype()
                        .cell_ptr()
                });
            let Ok(mut borrowed) = o.try_borrow_mut() else {
                return StubOutcome::Miss;
            };
            let default_proto_clean =
                array_proto.is_some() && borrowed.shape().prototype_ptr() == array_proto;
            if borrowed.extensible()
                && borrowed.properties_mut().set_dense_array_element_in(
                    idx,
                    value,
                    default_proto_clean,
                    &mut context.heap,
                )
            {
                StubOutcome::HitUnit
            } else {
                StubOutcome::Miss
            }
        }
        FastStub::TypedElementStore => {
            let (Some(o), Some(idx)) = (
                receiver.as_object(),
                key.and_then(JsValue::as_i32)
                    .and_then(|i| u32::try_from(i).ok()),
            ) else {
                return StubOutcome::Miss;
            };
            match typed_array_element_set_shortcut(&o, idx, value, context) {
                Some(Ok(())) => StubOutcome::HitUnit,
                Some(Err(e)) => StubOutcome::Err(e),
                None => StubOutcome::Miss,
            }
        }
        _ => StubOutcome::Miss,
    }
}

#[inline(always)]
fn fast_own_store(
    fields: &[StubFieldEntry],
    shape_field: u16,
    index: u32,
    in_object: bool,
    receiver: &JsValue,
    value: &JsValue,
) -> StubOutcome {
    let Some(obj) = receiver.as_object() else {
        return StubOutcome::Miss;
    };
    let Some(expected) = field_cell(fields, shape_field) else {
        return StubOutcome::Stale;
    };
    let cell = obj.cell_ptr();
    if cell_shape_ptr(cell) != expected || obj.is_prototype_or_watched() {
        return StubOutcome::Miss;
    }
    if write_cell_slot(cell, index, in_object, value) {
        StubOutcome::HitUnit
    } else {
        StubOutcome::Miss
    }
}

/// Generic linear `CacheIR` bytecode interpreter executed for stubs without a [`FastStub`] shortcut.
pub(crate) fn run_stub_linear(
    stub: &CacheIrStub,
    receiver: &JsValue,
    key: Option<&JsValue>,
    value: Option<&JsValue>,
    context: &mut Context,
) -> StubOutcome {
    let mut regs: [JsValue; MAX_STUB_OPERANDS] = std::array::from_fn(|_| JsValue::undefined());
    regs[0] = receiver.clone();
    match (key, value) {
        (Some(k), Some(v)) => {
            regs[1] = k.clone();
            regs[2] = v.clone();
        }
        (Some(k), None) => regs[1] = k.clone(),
        (None, Some(v)) => regs[1] = v.clone(),
        (None, None) => {}
    }

    let mut dec = CacheIrDecoder::new(&stub.ops);
    while let Ok(Some(instr)) = dec.next_instr() {
        let done = match instr {
            CacheIrInstr::ReturnValue { val } => Some(StubOutcome::Hit(regs[val as usize].clone())),
            CacheIrInstr::ReturnUndefined {} => Some(StubOutcome::Hit(JsValue::undefined())),
            CacheIrInstr::ReturnUnit {} => Some(StubOutcome::HitUnit),
            CacheIrInstr::GuardToObject { .. }
            | CacheIrInstr::GuardIsInt32 { .. }
            | CacheIrInstr::GuardIsString { .. }
            | CacheIrInstr::GuardIsNullOrUndefined { .. }
            | CacheIrInstr::GuardShape { .. }
            | CacheIrInstr::GuardInstanceType { .. }
            | CacheIrInstr::GuardIsArray { .. }
            | CacheIrInstr::GuardValidity { .. }
            | CacheIrInstr::GuardProtector { .. }
            | CacheIrInstr::GuardElementsKind { .. }
            | CacheIrInstr::GuardNotDetached { .. }
            | CacheIrInstr::GuardNotPrototypeOrWatched { .. } => {
                exec_guard(instr, &stub.fields, &mut regs, context)
            }
            CacheIrInstr::LoadFixedSlot { .. }
            | CacheIrInstr::LoadDynamicSlot { .. }
            | CacheIrInstr::LoadProtoFixedSlot { .. }
            | CacheIrInstr::LoadProtoDynamicSlot { .. }
            | CacheIrInstr::LoadDenseElement { .. }
            | CacheIrInstr::LoadTypedElement { .. }
            | CacheIrInstr::LoadArrayLength { .. }
            | CacheIrInstr::LoadTypedLength { .. }
            | CacheIrInstr::LoadStringLength { .. }
            | CacheIrInstr::LoadStringChar { .. }
            | CacheIrInstr::LoadUndefined { .. }
            | CacheIrInstr::MegamorphicLoad { .. } => {
                exec_load(instr, &stub.fields, &mut regs, context)
            }
            _ => exec_store_or_call(instr, &stub.fields, &mut regs, context),
        };
        if let Some(outcome) = done {
            return outcome;
        }
    }
    StubOutcome::Miss
}

fn exec_guard(
    instr: CacheIrInstr,
    fields: &[StubFieldEntry],
    regs: &mut [JsValue; MAX_STUB_OPERANDS],
    context: &Context,
) -> Option<StubOutcome> {
    match instr {
        CacheIrInstr::GuardToObject { src, dst } => {
            if !regs[src as usize].is_object() {
                return Some(StubOutcome::Miss);
            }
            regs[dst as usize] = regs[src as usize].clone();
        }
        CacheIrInstr::GuardIsInt32 { src, dst } => {
            let _ = or_miss!(regs[src as usize].as_i32());
            regs[dst as usize] = regs[src as usize].clone();
        }
        CacheIrInstr::GuardIsString { src, dst } => {
            if regs[src as usize].as_string().is_none() {
                return Some(StubOutcome::Miss);
            }
            regs[dst as usize] = regs[src as usize].clone();
        }
        CacheIrInstr::GuardIsNullOrUndefined { src } => {
            if !regs[src as usize].is_null_or_undefined() {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::GuardShape { obj, shape_field } => {
            let o = or_miss!(regs[obj as usize].as_object());
            let expected = or_stale!(field_cell(fields, shape_field));
            if cell_shape_ptr(o.cell_ptr()) != expected {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::GuardInstanceType { obj, kind_field } => {
            let o = or_miss!(regs[obj as usize].as_object());
            let expected = or_miss!(field_int(fields, kind_field));
            // SAFETY: `cell_shape_ptr` returns a live `ShapeCell` while no GC runs.
            let actual =
                unsafe { ShapeCell::from_cell(cell_shape_ptr(o.cell_ptr())) }.instance_type;
            if i32::from(actual as u8) != expected {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::GuardIsArray { obj } => {
            let o = or_miss!(regs[obj as usize].as_object());
            if !cell_is_array(o.cell_ptr()) {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::GuardValidity { validity_field } => {
            let cell = or_stale!(field_cell(fields, validity_field));
            if !ValidityCell::is_valid_cell(cell) {
                return Some(StubOutcome::Stale);
            }
        }
        CacheIrInstr::GuardProtector { protector_field } => {
            let kind = or_miss!(field_int(fields, protector_field).and_then(protector_from_i32));
            if !context.protectors().is_intact(kind) {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::GuardElementsKind { obj, kind_field } => {
            let o = or_miss!(regs[obj as usize].as_object());
            let expected = or_miss!(field_int(fields, kind_field));
            if i32::from(o.borrow().properties().elements_kind() as u8) != expected {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::GuardNotDetached { obj } => {
            let o = or_miss!(regs[obj as usize].as_object());
            if typed_array_length_read(&o).is_none() {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::GuardNotPrototypeOrWatched { obj } => {
            let o = or_miss!(regs[obj as usize].as_object());
            if o.is_prototype_or_watched() {
                return Some(StubOutcome::Miss);
            }
        }
        _ => return Some(StubOutcome::Miss),
    }
    None
}

fn exec_load(
    instr: CacheIrInstr,
    fields: &[StubFieldEntry],
    regs: &mut [JsValue; MAX_STUB_OPERANDS],
    context: &mut Context,
) -> Option<StubOutcome> {
    match instr {
        CacheIrInstr::LoadFixedSlot {
            obj,
            slot_field,
            dst,
        }
        | CacheIrInstr::LoadDynamicSlot {
            obj,
            slot_field,
            dst,
        } => {
            let in_obj = matches!(instr, CacheIrInstr::LoadFixedSlot { .. });
            let o = or_miss!(regs[obj as usize].as_object());
            let idx = or_miss!(field_off(fields, slot_field));
            regs[dst as usize] = or_miss!(read_cell_slot(o.cell_ptr(), idx, in_obj));
        }
        CacheIrInstr::LoadProtoFixedSlot {
            holder_field,
            slot_field,
            dst,
        }
        | CacheIrInstr::LoadProtoDynamicSlot {
            holder_field,
            slot_field,
            dst,
        } => {
            let in_obj = matches!(instr, CacheIrInstr::LoadProtoFixedSlot { .. });
            let h = or_stale!(field_cell(fields, holder_field));
            let idx = or_miss!(field_off(fields, slot_field));
            regs[dst as usize] = or_miss!(read_cell_slot(h, idx, in_obj));
        }
        CacheIrInstr::LoadDenseElement { obj, index, dst } => {
            let o = or_miss!(regs[obj as usize].as_object());
            let idx = or_miss!(
                regs[index as usize]
                    .as_i32()
                    .and_then(|i| u32::try_from(i).ok())
            );
            regs[dst as usize] = or_miss!(o.borrow().properties().get_dense_property(idx));
        }
        CacheIrInstr::LoadTypedElement { obj, index, dst } => {
            let o = or_miss!(regs[obj as usize].as_object());
            let idx = or_miss!(
                regs[index as usize]
                    .as_i32()
                    .and_then(|i| u32::try_from(i).ok())
            );
            regs[dst as usize] = or_miss!(typed_array_element_get_shortcut(&o, idx));
        }
        CacheIrInstr::LoadArrayLength { obj, dst } => {
            let o = or_miss!(regs[obj as usize].as_object());
            regs[dst as usize] = JsValue::new(cell_array_length(o.cell_ptr()));
        }
        CacheIrInstr::LoadTypedLength { obj, dst } => {
            let o = or_miss!(regs[obj as usize].as_object());
            regs[dst as usize] = or_miss!(typed_array_length_read(&o));
        }
        CacheIrInstr::LoadStringLength { str_id, dst } => {
            let s = or_miss!(regs[str_id as usize].as_string());
            regs[dst as usize] = JsValue::new(s.len() as u32);
        }
        CacheIrInstr::LoadStringChar { str_id, index, dst } => {
            let s = or_miss!(regs[str_id as usize].as_string());
            let idx = or_miss!(
                regs[index as usize]
                    .as_i32()
                    .and_then(|i| usize::try_from(i).ok())
            );
            let ch = or_miss!(s.code_unit_at(idx));
            regs[dst as usize] = JsString::from_code_unit(ch).into();
        }
        CacheIrInstr::LoadUndefined { dst } => regs[dst as usize] = JsValue::undefined(),
        CacheIrInstr::MegamorphicLoad {
            obj,
            key_field,
            dst,
        } => {
            let o = or_miss!(regs[obj as usize].as_object());
            let key = or_miss!(
                fields
                    .get(key_field as usize)
                    .and_then(StubFieldEntry::as_key)
            );
            let shape_cell = cell_shape_ptr(o.cell_ptr());
            // SAFETY: `shape_cell` is a live `ShapeCell` and no GC runs before reading `id`.
            let shape_id = unsafe { ShapeCell::from_cell(shape_cell) }.id;
            let hit = or_miss!(
                context
                    .vm
                    .megamorphic_cache
                    .lookup(shape_cell, shape_id, key)
            );
            let target = hit.holder.unwrap_or_else(|| o.cell_ptr());
            let in_obj = matches!(
                hit.kind,
                MegamorphicKind::OwnFixed | MegamorphicKind::ProtoFixed
            );
            regs[dst as usize] = or_miss!(read_cell_slot(target, hit.slot_index, in_obj));
        }
        _ => return Some(StubOutcome::Miss),
    }
    None
}

fn exec_store_or_call(
    instr: CacheIrInstr,
    fields: &[StubFieldEntry],
    regs: &mut [JsValue; MAX_STUB_OPERANDS],
    context: &mut Context,
) -> Option<StubOutcome> {
    match instr {
        CacheIrInstr::StoreFixedSlot {
            obj,
            slot_field,
            val,
        }
        | CacheIrInstr::StoreDynamicSlot {
            obj,
            slot_field,
            val,
        } => {
            let in_obj = matches!(instr, CacheIrInstr::StoreFixedSlot { .. });
            let o = or_miss!(regs[obj as usize].as_object());
            let idx = or_miss!(field_off(fields, slot_field));
            if !write_cell_slot(o.cell_ptr(), idx, in_obj, &regs[val as usize]) {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::AddSlotAndChangeShape {
            obj,
            new_shape_field,
            slot_field,
            val,
        } => {
            let o = or_miss!(regs[obj as usize].as_object());
            let new_shape = or_stale!(field_cell(fields, new_shape_field));
            let expected = or_miss!(field_off(fields, slot_field));
            if !super::attach::has_ordinary_property_methods(cell_vtable(o.cell_ptr())) {
                return Some(StubOutcome::Miss);
            }
            let Ok(mut b) = o.try_borrow_mut() else {
                return Some(StubOutcome::Miss);
            };
            if !b.extensible() || b.properties().slot_count() != expected as usize {
                return Some(StubOutcome::Miss);
            }
            b.properties_mut().push_shared_slot_in(
                new_shape,
                regs[val as usize].clone(),
                &mut context.heap,
            );
        }
        CacheIrInstr::StoreDenseElement { obj, index, val } => {
            let o = or_miss!(regs[obj as usize].as_object());
            if o.is_prototype_or_watched() {
                return Some(StubOutcome::Miss);
            }
            let idx = or_miss!(
                regs[index as usize]
                    .as_i32()
                    .and_then(|i| u32::try_from(i).ok())
            );
            let Ok(mut b) = o.try_borrow_mut() else {
                return Some(StubOutcome::Miss);
            };
            if !b.extensible()
                || !b.properties_mut().set_dense_existing_in(
                    idx,
                    &regs[val as usize],
                    &mut context.heap,
                )
            {
                return Some(StubOutcome::Miss);
            }
        }
        CacheIrInstr::StoreTypedElement { obj, index, val } => {
            let o = or_miss!(regs[obj as usize].as_object());
            let idx = or_miss!(
                regs[index as usize]
                    .as_i32()
                    .and_then(|i| u32::try_from(i).ok())
            );
            match typed_array_element_set_shortcut(&o, idx, &regs[val as usize], context) {
                Some(Ok(())) => {}
                Some(Err(e)) => return Some(StubOutcome::Err(e)),
                None => return Some(StubOutcome::Miss),
            }
        }
        CacheIrInstr::CallGetter {
            receiver,
            getter_field,
            dst,
        } => {
            let cell = or_stale!(field_cell(fields, getter_field));
            match cell_to_js_object(cell).call(&regs[receiver as usize], &[], context) {
                Ok(v) => regs[dst as usize] = v,
                Err(e) => return Some(StubOutcome::Err(e)),
            }
        }
        CacheIrInstr::CallSetter {
            receiver,
            setter_field,
            val,
        } => {
            let cell = or_stale!(field_cell(fields, setter_field));
            if let Err(e) = cell_to_js_object(cell).call(
                &regs[receiver as usize],
                std::slice::from_ref(&regs[val as usize]),
                context,
            ) {
                return Some(StubOutcome::Err(e));
            }
        }
        CacheIrInstr::MegamorphicStore {
            obj,
            key_field,
            val,
        } => {
            let o = or_miss!(regs[obj as usize].as_object());
            if o.is_prototype_or_watched() {
                return Some(StubOutcome::Miss);
            }
            let key = or_miss!(
                fields
                    .get(key_field as usize)
                    .and_then(StubFieldEntry::as_key)
            );
            let shape_cell = cell_shape_ptr(o.cell_ptr());
            // SAFETY: `shape_cell` is a live `ShapeCell` and no GC runs before reading `id`.
            let shape_id = unsafe { ShapeCell::from_cell(shape_cell) }.id;
            let hit = or_miss!(
                context
                    .vm
                    .megamorphic_cache
                    .lookup(shape_cell, shape_id, key)
            );
            let in_obj = match hit.kind {
                MegamorphicKind::OwnFixed => true,
                MegamorphicKind::OwnDynamic => false,
                MegamorphicKind::ProtoFixed | MegamorphicKind::ProtoDynamic => {
                    return Some(StubOutcome::Miss);
                }
            };
            if !write_cell_slot(o.cell_ptr(), hit.slot_index, in_obj, &regs[val as usize]) {
                return Some(StubOutcome::Miss);
            }
        }
        _ => return Some(StubOutcome::Miss),
    }
    None
}

fn protector_from_i32(raw: i32) -> Option<ProtectorKind> {
    match raw {
        0 => Some(ProtectorKind::NoElements),
        1 => Some(ProtectorKind::ArraySpecies),
        2 => Some(ProtectorKind::ArrayIterator),
        3 => Some(ProtectorKind::TypedArrayLength),
        4 => Some(ProtectorKind::RegExpExec),
        5 => Some(ProtectorKind::StringIterator),
        6 => Some(ProtectorKind::MapIterator),
        7 => Some(ProtectorKind::SetIterator),
        8 => Some(ProtectorKind::PromiseThen),
        9 => Some(ProtectorKind::PromiseResolve),
        _ => None,
    }
}
