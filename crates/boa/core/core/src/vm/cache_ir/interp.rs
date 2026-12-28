//! T0 `CacheIR` stub interpreter and [`FastStub`] direct execution paths (J5-2).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![allow(clippy::inline_always)]

use boa_heap::CellPtr;
use boa_jit_abi::FeedbackIcState;

use crate::builtins::typed_array::object::{
    typed_array_element_get_shortcut, typed_array_element_set_shortcut, typed_array_length_read,
};
use crate::heap::TracedValue;
use crate::object::cell::{
    cell_array_length, cell_get_inobject, cell_header, cell_is_array, cell_set_inobject,
    cell_shape, cell_shape_ptr,
};
use crate::object::protectors::ProtectorKind;
use crate::object::prototype::ValidityCell;
use crate::object::shape::v2::{ShapeCell, TempRoot};
use crate::object::slots::SlotArray;
use crate::object::{cell_to_js_object, cell_vtable};
use crate::vm::feedback::FeedbackVector;
use crate::{Context, JsError, JsResult, JsString, JsValue};

use super::megamorphic::MegamorphicKind;
use super::ops::{CacheIrDecoder, CacheIrInstr, MAX_STUB_OPERANDS};
use super::stub::{CacheIrStub, FastStub, StubFieldEntry, prune_stale_stubs};

/// Execution result of running a single [`CacheIrStub`].
#[derive(Debug)]
pub enum StubOutcome {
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
pub fn read_cell_slot(cell: CellPtr, index: u32, in_object: bool) -> Option<JsValue> {
    read_slot_value(cell, index, in_object).map(TracedValue::into_js_value)
}

#[inline(always)]
fn read_slot_value(cell: CellPtr, index: u32, in_object: bool) -> Option<TracedValue> {
    if in_object {
        if index >= u32::from(cell_shape(cell).inobject_capacity.get()) {
            return None;
        }
        return Some(cell_get_inobject(cell, index as usize));
    }
    let slots = SlotArray::from_raw_value(cell_header(cell).slots_raw())?;
    if index >= slots.used() {
        return None;
    }
    Some(slots.get(index))
}

/// 只处理直接命名读取。源寄存器和反馈向量均由当前帧持有，直到写回不得执行 JS 或触发 GC。
#[inline]
pub(in crate::vm) fn try_load_own_register(
    context: &Context,
    source: usize,
    slot: u32,
) -> Option<TracedValue> {
    let cell = context.vm.get_register_slot(source).as_cell_ptr()?;
    let fb = context.vm.frame().feedback.get()?;
    if FeedbackVector::ic_state(fb, slot) != FeedbackIcState::Monomorphic {
        return None;
    }
    let head = FeedbackVector::ic_stub_head(fb, slot)?;
    if !head.is_managed::<CacheIrStub>() {
        return None;
    }
    // SAFETY: The current frame strongly roots this type-checked stub via its IC slot.
    // No allocation or GC occurs while borrowing its fields.
    let stub = unsafe { CacheIrStub::from_cell(head) };
    let (shape_field, index, in_object) = match stub.fast {
        FastStub::OwnFixedLoad {
            shape_field,
            slot_index,
        } => (shape_field, slot_index, true),
        FastStub::OwnDynamicLoad {
            shape_field,
            dynamic_index,
        } => (shape_field, dynamic_index, false),
        _ => return None,
    };
    if cell_shape_ptr(cell) != field_cell(&stub.fields, shape_field)?
        || !cell_shape(cell).is_ordinary_kind()
    {
        return None;
    }
    // 空洞必须由原路径转换为 undefined，不能把内部标记写到 JS 寄存器。
    read_slot_value(cell, index, in_object).filter(|value| !value.is_hole())
}

#[inline(always)]
pub fn write_cell_slot(cell: CellPtr, index: u32, in_object: bool, val: &JsValue) -> bool {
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
pub fn run_ic_chain_get(
    mut fb_cell: CellPtr,
    slot: u32,
    receiver: &JsValue,
    key: Option<&JsValue>,
    context: &mut Context,
) -> JsResult<Option<JsValue>> {
    let mut cursor = FeedbackVector::ic_stub_head(fb_cell, slot);
    let mut saw_stale = false;
    while let Some(stub_cell) = cursor {
        // SAFETY: `stub_cell` is live and reachable from `fb_cell` while no GC has run yet.
        let fast = unsafe { CacheIrStub::from_cell(stub_cell).fast };
        let (outcome, next) = match fast {
            FastStub::None
            | FastStub::ProtoGetter { .. }
            | FastStub::TypedArrayLengthSub { .. } => {
                // Linear stubs may invoke JS (`CallGetter`), which can trigger moving GC and
                // decommit the stub's previous Immix block. Root both cells across the call so
                // `fb_cell` and `stub.next` stay valid if execution continues along the chain.
                let fb_root = TempRoot::new(fb_cell);
                let stub_root = TempRoot::new(stub_cell);
                let outcome = run_stub_linear_cell(stub_cell, receiver, key, None, context);
                fb_cell = fb_root.cell_ptr();
                // SAFETY: `stub_root` kept the stub live and holds its relocated address.
                let next = unsafe { CacheIrStub::from_cell(stub_root.cell_ptr()).next.get() };
                (outcome, next)
            }
            // SAFETY: `fast_run_get` never executes JS or triggers GC.
            fast => unsafe {
                let stub = CacheIrStub::from_cell(stub_cell);
                (
                    fast_run_get(fast, &stub.fields, receiver, key),
                    stub.next.get(),
                )
            },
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
pub fn run_ic_chain_set(
    mut fb_cell: CellPtr,
    slot: u32,
    receiver: &JsValue,
    key: Option<&JsValue>,
    value: &JsValue,
    context: &mut Context,
) -> JsResult<bool> {
    let mut cursor = FeedbackVector::ic_stub_head(fb_cell, slot);
    let mut saw_stale = false;
    while let Some(stub_cell) = cursor {
        // SAFETY: `stub_cell` is live and reachable from `fb_cell` while no GC has run yet.
        let fast = unsafe { CacheIrStub::from_cell(stub_cell).fast };
        let (outcome, next) = match fast {
            FastStub::None => {
                // Linear store stubs may allocate (`AddSlotAndChangeShape`, `StoreDenseElement`)
                // or invoke JS (`CallSetter`, `StoreTypedElement`), so root across the call.
                let fb_root = TempRoot::new(fb_cell);
                let stub_root = TempRoot::new(stub_cell);
                let outcome = run_stub_linear_cell(stub_cell, receiver, key, Some(value), context);
                fb_cell = fb_root.cell_ptr();
                // SAFETY: `stub_root` kept the stub live and holds its relocated address.
                let next = unsafe { CacheIrStub::from_cell(stub_root.cell_ptr()).next.get() };
                (outcome, next)
            }
            FastStub::DenseElementStore | FastStub::TypedElementStore => {
                // Element stores may allocate or invoke user coercion (`valueOf`); avoid holding
                // any `&CacheIrStub` reference across them and refresh cell pointers afterwards.
                let fb_root = TempRoot::new(fb_cell);
                let stub_root = TempRoot::new(stub_cell);
                let outcome = fast_run_set(fast, &[], receiver, key, value, context);
                fb_cell = fb_root.cell_ptr();
                // SAFETY: `stub_root` kept the stub live and holds its relocated address.
                let next = unsafe { CacheIrStub::from_cell(stub_root.cell_ptr()).next.get() };
                (outcome, next)
            }
            // SAFETY: `OwnFixedStore` and `OwnDynamicStore` never allocate or invoke JS.
            fast => unsafe {
                let stub = CacheIrStub::from_cell(stub_cell);
                (
                    fast_run_set(fast, &stub.fields, receiver, key, value, context),
                    stub.next.get(),
                )
            },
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
    let Some(cell) = receiver.with_object(|obj| obj.cell_ptr()) else {
        return StubOutcome::Miss;
    };
    let Some(expected) = field_cell(fields, shape_field) else {
        return StubOutcome::Stale;
    };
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

/// Moving-GC-safe linear `CacheIR` interpreter operating on an in-heap [`CacheIrStub`] cell.
///
/// Drops all raw `&CacheIrStub` borrows before invoking arbitrary JS (`CallGetter`/`CallSetter`),
/// rooting `stub_cell` with [`TempRoot`] if additional instructions follow the call.
fn run_stub_linear_cell(
    mut stub_cell: CellPtr,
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

    let mut pos = 0usize;
    loop {
        enum Step {
            Done(StubOutcome),
            CallGetter {
                callee: crate::JsObject,
                recv: JsValue,
                dst: u8,
                next_pos: usize,
                returns_dst: bool,
            },
            CallSetter {
                callee: crate::JsObject,
                recv: JsValue,
                val: JsValue,
                next_pos: usize,
                returns_unit: bool,
            },
            AddSlot {
                obj: crate::JsObject,
                new_shape: CellPtr,
                expected: u32,
                val: JsValue,
                next_pos: usize,
                returns_unit: bool,
            },
            StoreDense {
                obj: crate::JsObject,
                idx: u32,
                val: JsValue,
                next_pos: usize,
                returns_unit: bool,
            },
            StoreTyped {
                obj: crate::JsObject,
                idx: u32,
                val: JsValue,
                next_pos: usize,
                returns_unit: bool,
            },
        }

        let step = {
            // SAFETY: `stub_cell` is live and no GC executes inside this block.
            let stub = unsafe { CacheIrStub::from_cell(stub_cell) };
            let mut dec = CacheIrDecoder::new_at(&stub.ops, pos);
            loop {
                let Ok(Some(instr)) = dec.next_instr() else {
                    break Step::Done(StubOutcome::Miss);
                };
                match instr {
                    CacheIrInstr::ReturnValue { val } => {
                        break Step::Done(StubOutcome::Hit(regs[val as usize].clone()));
                    }
                    CacheIrInstr::ReturnUndefined {} => {
                        break Step::Done(StubOutcome::Hit(JsValue::undefined()));
                    }
                    CacheIrInstr::ReturnUnit {} => break Step::Done(StubOutcome::HitUnit),
                    CacheIrInstr::CallGetter {
                        receiver,
                        getter_field,
                        dst,
                    } => {
                        let Some(cell) = field_cell(&stub.fields, getter_field) else {
                            break Step::Done(StubOutcome::Stale);
                        };
                        let next_pos = dec.position();
                        let returns_dst = matches!(
                            dec.next_instr(),
                            Ok(Some(CacheIrInstr::ReturnValue { val })) if val == dst
                        );
                        break Step::CallGetter {
                            callee: cell_to_js_object(cell),
                            recv: regs[receiver as usize].clone(),
                            dst,
                            next_pos,
                            returns_dst,
                        };
                    }
                    CacheIrInstr::CallSetter {
                        receiver,
                        setter_field,
                        val,
                    } => {
                        let Some(cell) = field_cell(&stub.fields, setter_field) else {
                            break Step::Done(StubOutcome::Stale);
                        };
                        let next_pos = dec.position();
                        let returns_unit =
                            matches!(dec.next_instr(), Ok(Some(CacheIrInstr::ReturnUnit {})));
                        break Step::CallSetter {
                            callee: cell_to_js_object(cell),
                            recv: regs[receiver as usize].clone(),
                            val: regs[val as usize].clone(),
                            next_pos,
                            returns_unit,
                        };
                    }
                    CacheIrInstr::AddSlotAndChangeShape {
                        obj,
                        new_shape_field,
                        slot_field,
                        val,
                    } => {
                        let Some(o) = regs[obj as usize].as_object() else {
                            break Step::Done(StubOutcome::Miss);
                        };
                        let Some(new_shape) = field_cell(&stub.fields, new_shape_field) else {
                            break Step::Done(StubOutcome::Stale);
                        };
                        let Some(expected) = field_off(&stub.fields, slot_field) else {
                            break Step::Done(StubOutcome::Miss);
                        };
                        let next_pos = dec.position();
                        let returns_unit =
                            matches!(dec.next_instr(), Ok(Some(CacheIrInstr::ReturnUnit {})));
                        break Step::AddSlot {
                            obj: o,
                            new_shape,
                            expected,
                            val: regs[val as usize].clone(),
                            next_pos,
                            returns_unit,
                        };
                    }
                    CacheIrInstr::StoreDenseElement { obj, index, val } => {
                        let Some(o) = regs[obj as usize].as_object() else {
                            break Step::Done(StubOutcome::Miss);
                        };
                        let Some(idx) = regs[index as usize]
                            .as_i32()
                            .and_then(|i| u32::try_from(i).ok())
                        else {
                            break Step::Done(StubOutcome::Miss);
                        };
                        let next_pos = dec.position();
                        let returns_unit =
                            matches!(dec.next_instr(), Ok(Some(CacheIrInstr::ReturnUnit {})));
                        break Step::StoreDense {
                            obj: o,
                            idx,
                            val: regs[val as usize].clone(),
                            next_pos,
                            returns_unit,
                        };
                    }
                    CacheIrInstr::StoreTypedElement { obj, index, val } => {
                        let Some(o) = regs[obj as usize].as_object() else {
                            break Step::Done(StubOutcome::Miss);
                        };
                        let Some(idx) = regs[index as usize]
                            .as_i32()
                            .and_then(|i| u32::try_from(i).ok())
                        else {
                            break Step::Done(StubOutcome::Miss);
                        };
                        let next_pos = dec.position();
                        let returns_unit =
                            matches!(dec.next_instr(), Ok(Some(CacheIrInstr::ReturnUnit {})));
                        break Step::StoreTyped {
                            obj: o,
                            idx,
                            val: regs[val as usize].clone(),
                            next_pos,
                            returns_unit,
                        };
                    }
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
                        if let Some(out) = exec_guard(instr, &stub.fields, &mut regs, context) {
                            break Step::Done(out);
                        }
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
                        if let Some(out) = exec_load(instr, &stub.fields, &mut regs, context) {
                            break Step::Done(out);
                        }
                    }
                    other => {
                        if let Some(out) =
                            exec_store_or_call(other, &stub.fields, &mut regs, context)
                        {
                            break Step::Done(out);
                        }
                    }
                }
            }
        };

        match step {
            Step::Done(out) => return out,
            Step::CallGetter {
                callee,
                recv,
                dst,
                next_pos,
                returns_dst,
            } => {
                if returns_dst {
                    return match callee.call(&recv, &[], context) {
                        Ok(v) => StubOutcome::Hit(v),
                        Err(e) => StubOutcome::Err(e),
                    };
                }
                let root = TempRoot::new(stub_cell);
                match callee.call(&recv, &[], context) {
                    Ok(v) => regs[dst as usize] = v,
                    Err(e) => return StubOutcome::Err(e),
                }
                stub_cell = root.cell_ptr();
                pos = next_pos;
            }
            Step::CallSetter {
                callee,
                recv,
                val,
                next_pos,
                returns_unit,
            } => {
                if returns_unit {
                    return match callee.call(&recv, std::slice::from_ref(&val), context) {
                        Ok(_) => StubOutcome::HitUnit,
                        Err(e) => StubOutcome::Err(e),
                    };
                }
                let root = TempRoot::new(stub_cell);
                if let Err(e) = callee.call(&recv, std::slice::from_ref(&val), context) {
                    return StubOutcome::Err(e);
                }
                stub_cell = root.cell_ptr();
                pos = next_pos;
            }
            Step::AddSlot {
                obj,
                new_shape,
                expected,
                val,
                next_pos,
                returns_unit,
            } => {
                if !super::attach::has_ordinary_property_methods(cell_vtable(obj.cell_ptr())) {
                    return StubOutcome::Miss;
                }
                let Ok(mut b) = obj.try_borrow_mut() else {
                    return StubOutcome::Miss;
                };
                if !b.extensible() || b.properties().slot_count() != expected as usize {
                    return StubOutcome::Miss;
                }
                if returns_unit {
                    b.properties_mut()
                        .push_shared_slot_in(new_shape, val, &mut context.heap);
                    return StubOutcome::HitUnit;
                }
                let root = TempRoot::new(stub_cell);
                b.properties_mut()
                    .push_shared_slot_in(new_shape, val, &mut context.heap);
                stub_cell = root.cell_ptr();
                pos = next_pos;
            }
            Step::StoreDense {
                obj,
                idx,
                val,
                next_pos,
                returns_unit,
            } => {
                if obj.is_prototype_or_watched() {
                    return StubOutcome::Miss;
                }
                let Ok(mut b) = obj.try_borrow_mut() else {
                    return StubOutcome::Miss;
                };
                if returns_unit {
                    return if b.extensible()
                        && b.properties_mut()
                            .set_dense_existing_in(idx, &val, &mut context.heap)
                    {
                        StubOutcome::HitUnit
                    } else {
                        StubOutcome::Miss
                    };
                }
                let root = TempRoot::new(stub_cell);
                if !b.extensible()
                    || !b
                        .properties_mut()
                        .set_dense_existing_in(idx, &val, &mut context.heap)
                {
                    return StubOutcome::Miss;
                }
                stub_cell = root.cell_ptr();
                pos = next_pos;
            }
            Step::StoreTyped {
                obj,
                idx,
                val,
                next_pos,
                returns_unit,
            } => {
                if returns_unit {
                    return match typed_array_element_set_shortcut(&obj, idx, &val, context) {
                        Some(Ok(())) => StubOutcome::HitUnit,
                        Some(Err(e)) => StubOutcome::Err(e),
                        None => StubOutcome::Miss,
                    };
                }
                let root = TempRoot::new(stub_cell);
                match typed_array_element_set_shortcut(&obj, idx, &val, context) {
                    Some(Ok(())) => {}
                    Some(Err(e)) => return StubOutcome::Err(e),
                    None => return StubOutcome::Miss,
                }
                stub_cell = root.cell_ptr();
                pos = next_pos;
            }
        }
    }
}

/// Generic linear `CacheIR` bytecode interpreter executed for stubs without a [`FastStub`] shortcut.
pub fn run_stub_linear(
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
