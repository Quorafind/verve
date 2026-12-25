//! Zero-GC snapshot capture and static shape-chain analysis for inlined constructors.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_ast::scope::BindingLocatorScope;
use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::call_state;
use rustc_hash::FxHashMap;

use crate::opt::graph::{
    DecodedInst, branch_target, compute_reg_liveness, is_supported_instr, scan_ctor_bytecode,
};
use crate::opt::snapshot::{BindingMeta, IcPlan, MonoIc, OptSnapshot};
use boa_core::Context;
use boa_core::object::cell::{
    cell_ctor_super_ptr, cell_function_ctor_info, cell_function_direct_info,
    cell_function_feedback_cell, cell_function_initial_shape, cell_header, cell_shape_ptr,
};
use boa_core::object::dictionary::NameDictionary;
use boa_core::object::prototype::existing_valid_cell;
use boa_core::object::shape::slot::SlotAttributes;
use boa_core::object::shape::v2::{PropertyKind, ShapeCell, SlotLocation};
use boa_core::object::slots::SlotArray;
use boa_core::property::PropertyKey;
use boa_core::vm::CodeBlock;
use boa_core::vm::feedback::FeedbackCell;
use boa_core::vm::opcode::{Instruction, RegisterOperand};

use super::{
    CtorSnap, CtorStage, InlineCtor, MAX_INLINE_BYTECODE_LEN, MAX_INLINE_DEPTH,
    MAX_INLINE_REGISTERS, MAX_TOTAL_INLINE_DEPTH, ProtoChainGuard, ProtoNodeGuard,
};

/// Maximum static class inheritance depth (`Derived -> ... -> Base`) inlined by T2.
const MAX_DERIVED_CTOR_CHAIN: usize = 4;

struct RawCtorStage {
    fn_cell: CellPtr,
    ctor_shape: CellPtr,
    code: boa_core::heap::HeapBox<CodeBlock>,
    is_derived: bool,
    env_cell: Option<CellPtr>,
    decoded: Vec<DecodedInst>,
    leaders: Vec<u32>,
    max_arg_count: u32,
}

/// Captures a zero-GC [`CtorSnap`] if `target_cell` is a small, same-realm, acyclic
/// base or derived class constructor chain whose `this.<prop> = ...` transition chain is warmed up.
pub(in crate::opt) fn snapshot_inline_ctor(
    context: &mut Context,
    target_cell: CellPtr,
    caller_global: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> CtorSnap {
    if depth >= MAX_TOTAL_INLINE_DEPTH {
        return CtorSnap::Unsupported;
    }

    // Step 1: Collect outer-to-inner static inheritance chain `Derived -> ... -> Base`.
    let mut raw_stages: Vec<RawCtorStage> = Vec::with_capacity(MAX_DERIVED_CTOR_CHAIN);
    let mut cur_cell = target_cell;
    loop {
        if raw_stages.len() >= MAX_DERIVED_CTOR_CHAIN
            || raw_stages.iter().any(|s| s.fn_cell == cur_cell)
        {
            return CtorSnap::Unsupported;
        }
        let Some((code, target_global, env_clean, is_derived)) = cell_function_ctor_info(cur_cell)
        else {
            return CtorSnap::Unsupported;
        };
        if target_global != caller_global || !env_clean || !code.handlers.is_empty() {
            return CtorSnap::Unsupported;
        }
        if cell_function_feedback_cell(cur_cell)
            .and_then(|fc| FeedbackCell::from_cell(fc).vector())
            .is_some_and(|fb| {
                (boa_core::vm::feedback::FeedbackVector::flags(fb)
                    & (boa_jit_abi::feedback_flags::NO_SPECULATION
                        | boa_jit_abi::feedback_flags::T2_FAILED))
                    != 0
            })
        {
            return CtorSnap::Unsupported;
        }
        let bytes = &code.bytecode.bytes;
        if bytes.is_empty()
            || bytes.len() > MAX_INLINE_BYTECODE_LEN
            || code.register_count > MAX_INLINE_REGISTERS
        {
            return CtorSnap::Unsupported;
        }
        let mut single_env_idx: Option<u32> = None;
        for b in &code.bindings {
            if let BindingLocatorScope::Stack(env_idx) = b.scope() {
                if let Some(prev) = single_env_idx
                    && prev != env_idx
                {
                    return CtorSnap::Unsupported;
                }
                single_env_idx = Some(env_idx);
            }
        }
        let env_cell = if let Some(idx) = single_env_idx {
            let Some((_, direct_clean, env_bits)) = cell_function_direct_info(cur_cell, Some(idx))
            else {
                return CtorSnap::Unsupported;
            };
            if !direct_clean {
                return CtorSnap::Unsupported;
            }
            let Some(addr) = RawValue::from_bits(env_bits).as_pointer_addr() else {
                return CtorSnap::Unsupported;
            };
            let Some(c) = CellPtr::from_addr(addr) else {
                return CtorSnap::Unsupported;
            };
            Some(c)
        } else {
            None
        };

        let Some((decoded, leaders, max_arg_count)) = scan_ctor_bytecode(bytes) else {
            return CtorSnap::Unsupported;
        };
        if decoded
            .iter()
            .any(|d| branch_target(&d.instr).is_some_and(|t| t <= d.pc))
        {
            return CtorSnap::Unsupported;
        }

        let (ctor_shape, next_super) = if is_derived {
            let Some((sh, sup)) = cell_ctor_super_ptr(cur_cell) else {
                return CtorSnap::Unsupported;
            };
            (sh, Some(sup))
        } else {
            (cell_shape_ptr(cur_cell), None)
        };

        raw_stages.push(RawCtorStage {
            fn_cell: cur_cell,
            ctor_shape,
            code,
            is_derived,
            env_cell,
            decoded,
            leaders,
            max_arg_count,
        });
        if let Some(sup) = next_super {
            cur_cell = sup;
        } else {
            break;
        }
    }

    // Step 2: Validate leaf constructor's warmed-up `initial_shape` and `prototype` slot.
    let Some(init_shape) = cell_function_initial_shape(target_cell) else {
        return CtorSnap::WarmingUp;
    };
    // SAFETY: `init_shape` is a live `ShapeCell` referenced by `target_cell` under no-GC.
    let init_sc = unsafe { ShapeCell::from_cell(init_shape) };
    if !init_sc.is_ordinary_kind()
        || init_sc.is_dictionary()
        || init_sc.is_exclusive()
        || init_sc.property_count.get() != 0
    {
        return CtorSnap::Unsupported;
    }
    if init_sc.construction_counter.get() > 0 {
        return CtorSnap::WarmingUp;
    }
    let Some(expected_proto) = init_sc.prototype_ptr() else {
        return CtorSnap::Unsupported;
    };

    let leaf_ctor_shape = raw_stages[0].ctor_shape;
    // SAFETY: `leaf_ctor_shape` is a live `ShapeCell` under no-GC.
    let ctor_sc = unsafe { ShapeCell::from_cell(leaf_ctor_shape) };
    if ctor_sc.is_dictionary() {
        return CtorSnap::Unsupported;
    }
    let proto_key = PropertyKey::String(boa_core::js_string!("prototype"));
    let Some(proto_details) = ctor_sc.lookup(&proto_key) else {
        return CtorSnap::Unsupported;
    };
    if proto_details.kind != PropertyKind::Data {
        return CtorSnap::Unsupported;
    }
    let SlotLocation::OutOfObject(proto_dyn_idx) = proto_details.location else {
        return CtorSnap::Unsupported;
    };
    let Some(slots_arr) = SlotArray::from_raw_value(cell_header(target_cell).slots.get()) else {
        return CtorSnap::Unsupported;
    };
    if proto_dyn_idx >= slots_arr.used()
        || RawValue::from_bits(slots_arr.get(proto_dyn_idx).to_bits()).as_pointer_addr()
            != Some(expected_proto.addr())
    {
        return CtorSnap::Unsupported;
    }

    // Step 3: Determine which stage (if any) may carry post-init tail method calls: only the
    // outermost non-default-derived stage so all `this.<prop> = ...` stores precede any call.
    let mut tail_eligible_idx: Option<usize> = None;
    for (idx, stage) in raw_stages.iter().enumerate() {
        if !is_default_derived_ctor(&stage.decoded) {
            tail_eligible_idx = Some(idx);
            break;
        }
    }

    // Step 4: Simulate `this.<prop> = ...` transitions inner-to-outer (`Base -> ... -> Derived`).
    let mut cur_shape = init_shape;
    let mut added_keys: Vec<PropertyKey> = Vec::new();
    let mut analyzed: Vec<(FxHashMap<u32, u32>, Option<u32>)> =
        vec![(FxHashMap::default(), None); raw_stages.len()];
    for idx in (0..raw_stages.len()).rev() {
        let stage = &raw_stages[idx];
        let allow_tail = depth < MAX_INLINE_DEPTH && tail_eligible_idx == Some(idx);
        match analyze_ctor_stage(
            &stage.code,
            &stage.decoded,
            stage.is_derived,
            allow_tail,
            cur_shape,
        ) {
            CtorBodyPlan::Ready(next_shape, store_slots, stage_keys, tail_call_pc) => {
                cur_shape = next_shape;
                added_keys.extend(stage_keys);
                analyzed[idx] = (store_slots, tail_call_pc);
            }
            CtorBodyPlan::WarmingUp => return CtorSnap::WarmingUp,
            CtorBodyPlan::Unsupported => return CtorSnap::Unsupported,
        }
    }

    // SAFETY: `cur_shape` is a live `ShapeCell` under no-GC.
    let final_words = unsafe { ShapeCell::from_cell(cur_shape) }
        .instance_words
        .get();
    if final_words < 4 {
        return CtorSnap::Unsupported;
    }
    let Some(proto_guard) = snapshot_proto_chain_guard(expected_proto, &added_keys) else {
        return CtorSnap::Unsupported;
    };

    // Step 5: Capture snapshots and validate readiness for every stage.
    let mut stages: Vec<CtorStage> = Vec::with_capacity(raw_stages.len());
    for (stage, (store_slots, tail_call_pc)) in raw_stages.into_iter().zip(analyzed) {
        let fb_cell = cell_function_feedback_cell(stage.fn_cell)
            .and_then(|fc| FeedbackCell::from_cell(fc).vector());
        let stage_warm = warm_for_cold_deopt
            || fb_cell.is_some_and(|fb| {
                boa_core::vm::feedback::FeedbackVector::invocation_count(fb) >= 16
            });
        let snap = OptSnapshot::capture_with_depth_and_env(
            context,
            &stage.code,
            fb_cell,
            depth + 1,
            stage_warm,
            stage.env_cell,
            Some(stage.fn_cell),
            false,
        );
        if !ctor_snapshot_ready(
            &stage.decoded,
            stage.code.register_count as usize,
            &snap,
            &store_slots,
            tail_call_pc,
        ) {
            return CtorSnap::Unsupported;
        }
        let live_in = if tail_call_pc.is_some() {
            compute_reg_liveness(
                &stage.decoded,
                &stage.leaders,
                stage.code.register_count as usize,
            )
        } else {
            FxHashMap::default()
        };
        stages.push(CtorStage {
            fn_cell: stage.fn_cell,
            ctor_shape: stage.ctor_shape,
            reg_count: stage.code.register_count as usize,
            max_arg_count: stage.max_arg_count,
            is_strict: stage.code.strict(),
            env_cell: stage.env_cell,
            store_slots,
            decoded: stage.decoded,
            leaders: stage.leaders,
            live_in,
            snap: Box::new(snap),
            tail_call_pc,
        });
    }

    CtorSnap::Ready(InlineCtor {
        proto_dyn_idx,
        expected_proto,
        proto_guard,
        final_shape: cur_shape,
        final_words,
        stages,
    })
}

fn is_default_derived_ctor(decoded: &[DecodedInst]) -> bool {
    decoded.len() >= 4
        && matches!(decoded[0].instr, Instruction::SuperCallDerived)
        && decoded.iter().all(|d| {
            matches!(
                d.instr,
                Instruction::SuperCallDerived
                    | Instruction::PopIntoRegister { .. }
                    | Instruction::BindThisValue { .. }
                    | Instruction::SetAccumulator { .. }
                    | Instruction::CheckReturn
                    | Instruction::Return
            )
        })
}

enum CtorBodyPlan {
    Ready(CellPtr, FxHashMap<u32, u32>, Vec<PropertyKey>, Option<u32>),
    WarmingUp,
    Unsupported,
}

#[allow(clippy::too_many_lines)]
fn analyze_ctor_stage(
    code: &CodeBlock,
    decoded: &[DecodedInst],
    is_derived: bool,
    allow_tail_calls: bool,
    init_shape: CellPtr,
) -> CtorBodyPlan {
    let reg_count = code.register_count as usize;
    let mut reg_is_this = vec![false; reg_count];
    let mut reg_is_undef = vec![false; reg_count];
    let mut reg_is_cur_fn = vec![false; reg_count];
    let mut reg_is_super_ctor = vec![false; reg_count];
    let mut vstack_flags: Vec<(bool, bool, bool)> = Vec::new();
    let mut cur_shape = init_shape;
    let mut store_slots: FxHashMap<u32, u32> = FxHashMap::default();
    let mut added_keys: Vec<PropertyKey> = Vec::new();
    let mut active_branch_end = 0u32;
    let mut seen_super_call = !is_derived;
    let mut pending_super_bind = false;
    let mut tail_call_pc: Option<u32> = None;
    let default_attrs =
        SlotAttributes::WRITABLE | SlotAttributes::ENUMERABLE | SlotAttributes::CONFIGURABLE;

    for item in decoded {
        // Once in Phase 3 (post-init tail method calls), disallow adding new properties or
        // returning a non-undefined/non-this value while allowing normal T2 method/property ops.
        if tail_call_pc.is_some() {
            if let Some(target) = branch_target(&item.instr) {
                if !vstack_flags.is_empty() || target <= item.pc {
                    return CtorBodyPlan::Unsupported;
                }
                active_branch_end = active_branch_end.max(target);
                continue;
            }
            match item.instr {
                Instruction::SuperCall { .. }
                | Instruction::SuperCallDerived
                | Instruction::BindThisValue { .. }
                | Instruction::GetFunctionObject { .. }
                | Instruction::GetPrototype { .. }
                | Instruction::SetPropertyByName { .. }
                | Instruction::SetPropertyByValue { .. }
                | Instruction::SetRegisterFromAccumulator { .. } => {
                    return CtorBodyPlan::Unsupported;
                }
                Instruction::StoreUndefined { dst } => {
                    let d = usize::from(dst);
                    reg_is_this[d] = false;
                    reg_is_undef[d] = true;
                }
                Instruction::This { dst } => {
                    let d = usize::from(dst);
                    reg_is_this[d] = true;
                    reg_is_undef[d] = false;
                }
                Instruction::Move { dst, src } => {
                    let (d, s) = (usize::from(dst), usize::from(src));
                    reg_is_this[d] = reg_is_this[s];
                    reg_is_undef[d] = reg_is_undef[s];
                }
                Instruction::SetAccumulator { src } => {
                    let s = usize::from(src);
                    if item.pc < active_branch_end || (!reg_is_undef[s] && !reg_is_this[s]) {
                        return CtorBodyPlan::Unsupported;
                    }
                }
                Instruction::CheckReturn | Instruction::Return => {
                    if item.pc < active_branch_end {
                        return CtorBodyPlan::Unsupported;
                    }
                }
                Instruction::CallReg { dst, .. }
                | Instruction::ConstructReg { dst, .. }
                | Instruction::GetPropertyByName { dst, .. }
                | Instruction::GetLengthProperty { dst, .. }
                | Instruction::GetPropertyByValue { dst, .. }
                | Instruction::GetPropertyByValuePush { dst, .. } => {
                    if !vstack_flags.is_empty() {
                        return CtorBodyPlan::Unsupported;
                    }
                    let d = usize::from(dst);
                    reg_is_this[d] = false;
                    reg_is_undef[d] = false;
                }
                _ => {
                    if !is_supported_instr(&item.instr) {
                        return CtorBodyPlan::Unsupported;
                    }
                }
            }
            continue;
        }

        if let Some(target) = branch_target(&item.instr) {
            if !vstack_flags.is_empty() || target <= item.pc || pending_super_bind {
                return CtorBodyPlan::Unsupported;
            }
            if !check_ctor_branch_operands(&item.instr, &reg_is_this) {
                return CtorBodyPlan::Unsupported;
            }
            active_branch_end = active_branch_end.max(target);
            continue;
        }
        match item.instr {
            Instruction::GetFunctionObject { function_object } => {
                if !is_derived
                    || seen_super_call
                    || pending_super_bind
                    || item.pc < active_branch_end
                {
                    return CtorBodyPlan::Unsupported;
                }
                let d = usize::from(function_object);
                reg_is_this[d] = false;
                reg_is_undef[d] = false;
                reg_is_cur_fn[d] = true;
                reg_is_super_ctor[d] = false;
            }
            Instruction::GetPrototype { object } => {
                let d = usize::from(object);
                if !is_derived
                    || seen_super_call
                    || pending_super_bind
                    || item.pc < active_branch_end
                    || !reg_is_cur_fn[d]
                {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = true;
            }
            Instruction::SuperCall { argument_count } => {
                if !is_derived
                    || seen_super_call
                    || pending_super_bind
                    || item.pc < active_branch_end
                {
                    return CtorBodyPlan::Unsupported;
                }
                let argc = usize::from(argument_count);
                if vstack_flags.len() < argc + 2 {
                    return CtorBodyPlan::Unsupported;
                }
                for _ in 0..argc {
                    let _ = vstack_flags.pop();
                }
                let Some((_, _, is_super)) = vstack_flags.pop() else {
                    return CtorBodyPlan::Unsupported;
                };
                if !is_super || vstack_flags.pop().is_none() {
                    return CtorBodyPlan::Unsupported;
                }
                // `SuperCall` pushes the initialized `this` onto `vstack`.
                vstack_flags.push((true, false, false));
                seen_super_call = true;
                pending_super_bind = true;
            }
            Instruction::SuperCallDerived => {
                if !is_derived
                    || seen_super_call
                    || pending_super_bind
                    || item.pc < active_branch_end
                    || !vstack_flags.is_empty()
                {
                    return CtorBodyPlan::Unsupported;
                }
                vstack_flags.push((true, false, false));
                seen_super_call = true;
                pending_super_bind = true;
            }
            Instruction::BindThisValue { value } => {
                if !pending_super_bind || !reg_is_this[usize::from(value)] {
                    return CtorBodyPlan::Unsupported;
                }
                pending_super_bind = false;
            }
            Instruction::This { dst } => {
                if !seen_super_call || pending_super_bind || item.pc < active_branch_end {
                    return CtorBodyPlan::Unsupported;
                }
                let d = usize::from(dst);
                reg_is_this[d] = true;
                reg_is_undef[d] = false;
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = false;
            }
            Instruction::StoreUndefined { dst } => {
                let d = usize::from(dst);
                reg_is_this[d] = false;
                reg_is_undef[d] = true;
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = false;
            }
            Instruction::Move { dst, src } => {
                let (d, s) = (usize::from(dst), usize::from(src));
                if item.pc < active_branch_end && (reg_is_this[d] || reg_is_this[s]) {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_this[d] = reg_is_this[s];
                reg_is_undef[d] = reg_is_undef[s];
                reg_is_cur_fn[d] = reg_is_cur_fn[s];
                reg_is_super_ctor[d] = reg_is_super_ctor[s];
            }
            Instruction::PushFromRegister { src } => {
                let s = usize::from(src);
                vstack_flags.push((reg_is_this[s], reg_is_undef[s], reg_is_super_ctor[s]));
            }
            Instruction::PopIntoRegister { dst } => {
                let Some((is_this, is_undef, is_super)) = vstack_flags.pop() else {
                    return CtorBodyPlan::Unsupported;
                };
                let d = usize::from(dst);
                if item.pc < active_branch_end && (reg_is_this[d] || is_this) {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_this[d] = is_this;
                reg_is_undef[d] = is_undef;
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = is_super;
            }
            Instruction::Pop => {
                if vstack_flags.pop().is_none() {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::SetPropertyByName {
                value,
                object,
                ic_index,
                ..
            } => {
                if !seen_super_call
                    || pending_super_bind
                    || !reg_is_this[usize::from(object)]
                    || reg_is_this[usize::from(value)]
                {
                    return CtorBodyPlan::Unsupported;
                }
                let Some(name) = code.ic.get(usize::from(ic_index)) else {
                    return CtorBodyPlan::Unsupported;
                };
                let key = PropertyKey::String(name.clone());
                // SAFETY: `cur_shape` is a live `ShapeCell` under no-GC.
                let sc = unsafe { ShapeCell::from_cell(cur_shape) };
                if let Some(existing) = sc.lookup(&key) {
                    if existing.kind != PropertyKind::Data || !existing.attributes.writable() {
                        return CtorBodyPlan::Unsupported;
                    }
                    let SlotLocation::InObject(slot_idx) = existing.location else {
                        return CtorBodyPlan::Unsupported;
                    };
                    store_slots.insert(item.pc, u32::from(slot_idx));
                } else {
                    if item.pc < active_branch_end {
                        return CtorBodyPlan::Unsupported;
                    }
                    let Some(next_shape) =
                        sc.lookup_add_property_transition(key.clone(), default_attrs)
                    else {
                        return CtorBodyPlan::WarmingUp;
                    };
                    // SAFETY: `next_shape` is a live `ShapeCell` under no-GC.
                    let next_sc = unsafe { ShapeCell::from_cell(next_shape) };
                    if !next_sc.is_ordinary_kind()
                        || next_sc.is_dictionary()
                        || next_sc.is_exclusive()
                    {
                        return CtorBodyPlan::Unsupported;
                    }
                    let Some(details) = next_sc.lookup(&key) else {
                        return CtorBodyPlan::Unsupported;
                    };
                    let SlotLocation::InObject(slot_idx) = details.location else {
                        return CtorBodyPlan::Unsupported;
                    };
                    store_slots.insert(item.pc, u32::from(slot_idx));
                    added_keys.push(key);
                    cur_shape = next_shape;
                }
            }
            Instruction::SetAccumulator { src } => {
                let s = usize::from(src);
                // Allow implicit `return undefined;` (explicit ctors) and `return this;` (default derived ctors).
                if item.pc < active_branch_end || (!reg_is_undef[s] && !reg_is_this[s]) {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::CheckReturn | Instruction::Return => {
                if item.pc < active_branch_end {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::StoreNewArray { dst } => {
                let d = usize::from(dst);
                if item.pc < active_branch_end && reg_is_this[d] {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_this[d] = false;
                reg_is_undef[d] = false;
                reg_is_cur_fn[d] = false;
                reg_is_super_ctor[d] = false;
            }
            Instruction::GetPropertyByName { dst, value, .. }
                if reg_is_this[usize::from(value)] =>
            {
                if allow_tail_calls
                    && seen_super_call
                    && !pending_super_bind
                    && item.pc >= active_branch_end
                    && vstack_flags.is_empty()
                {
                    tail_call_pc = Some(item.pc);
                    let d = usize::from(dst);
                    reg_is_this[d] = false;
                    reg_is_undef[d] = false;
                } else {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::CallReg { dst, .. } => {
                if allow_tail_calls
                    && seen_super_call
                    && !pending_super_bind
                    && item.pc >= active_branch_end
                    && vstack_flags.is_empty()
                {
                    tail_call_pc = Some(item.pc);
                    let d = usize::from(dst);
                    reg_is_this[d] = false;
                    reg_is_undef[d] = false;
                } else {
                    return CtorBodyPlan::Unsupported;
                }
            }
            Instruction::SetRegisterFromAccumulator { .. }
            | Instruction::SetPropertyByValue { .. }
            | Instruction::ConstructReg { .. }
            | Instruction::StoreEmptyObject { .. }
            | Instruction::StoreObjectLiteral { .. }
            | Instruction::InitInObjectSlot { .. }
            | Instruction::StoreArrayLiteral { .. }
            | Instruction::PushValueToArray { .. } => return CtorBodyPlan::Unsupported,
            ref other => {
                if !check_ctor_pure_op(
                    other,
                    item.pc < active_branch_end,
                    &mut reg_is_this,
                    &mut reg_is_undef,
                    &mut reg_is_cur_fn,
                    &mut reg_is_super_ctor,
                ) {
                    return CtorBodyPlan::Unsupported;
                }
            }
        }
    }
    if !seen_super_call || pending_super_bind || !vstack_flags.is_empty() {
        return CtorBodyPlan::Unsupported;
    }
    CtorBodyPlan::Ready(cur_shape, store_slots, added_keys, tail_call_pc)
}

fn check_ctor_branch_operands(instr: &Instruction, reg_is_this: &[bool]) -> bool {
    match *instr {
        Instruction::Jump { .. } => true,
        Instruction::JumpIfTrue { value, .. }
        | Instruction::JumpIfFalse { value, .. }
        | Instruction::JumpIfNotUndefined { value, .. }
        | Instruction::JumpIfNullOrUndefined { value, .. }
        | Instruction::LogicalAnd { value, .. }
        | Instruction::LogicalOr { value, .. }
        | Instruction::Coalesce { value, .. } => !reg_is_this[usize::from(value)],
        Instruction::JumpIfNotEqual { lhs, rhs, .. }
        | Instruction::Case {
            value: lhs,
            condition: rhs,
            ..
        }
        | Instruction::JumpIfNotLessThan { lhs, rhs, .. }
        | Instruction::JumpIfNotLessThanOrEqual { lhs, rhs, .. }
        | Instruction::JumpIfNotGreaterThan { lhs, rhs, .. }
        | Instruction::JumpIfNotGreaterThanOrEqual { lhs, rhs, .. } => {
            !reg_is_this[usize::from(lhs)] && !reg_is_this[usize::from(rhs)]
        }
        _ => false,
    }
}

fn check_ctor_pure_op(
    instr: &Instruction,
    in_branch: bool,
    reg_is_this: &mut [bool],
    reg_is_undef: &mut [bool],
    reg_is_cur_fn: &mut [bool],
    reg_is_super_ctor: &mut [bool],
) -> bool {
    let clear_dst = |r: RegisterOperand,
                     rt: &mut [bool],
                     ru: &mut [bool],
                     rcf: &mut [bool],
                     rsc: &mut [bool]|
     -> bool {
        let d = usize::from(r);
        if in_branch && rt[d] {
            return false;
        }
        rt[d] = false;
        ru[d] = false;
        rcf[d] = false;
        rsc[d] = false;
        true
    };
    match *instr {
        Instruction::StoreNull { dst }
        | Instruction::StoreTrue { dst }
        | Instruction::StoreFalse { dst }
        | Instruction::StoreZero { dst }
        | Instruction::StoreOne { dst }
        | Instruction::StoreInt8 { dst, .. }
        | Instruction::StoreInt16 { dst, .. }
        | Instruction::StoreInt32 { dst, .. }
        | Instruction::StoreFloat { dst, .. }
        | Instruction::StoreDouble { dst, .. }
        | Instruction::StoreLiteral { dst, .. }
        | Instruction::GetArgument { dst, .. }
        | Instruction::GetName { dst, .. }
        | Instruction::GetNameGlobal { dst, .. } => clear_dst(
            dst,
            reg_is_this,
            reg_is_undef,
            reg_is_cur_fn,
            reg_is_super_ctor,
        ),
        Instruction::GetPropertyByName { dst, value, .. }
        | Instruction::GetLengthProperty { dst, value, .. } => {
            !reg_is_this[usize::from(value)]
                && clear_dst(
                    dst,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        Instruction::GetPropertyByValue {
            dst,
            key,
            receiver,
            object,
            ..
        } => {
            !reg_is_this[usize::from(key)]
                && !reg_is_this[usize::from(receiver)]
                && !reg_is_this[usize::from(object)]
                && clear_dst(
                    dst,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        Instruction::Add { dst, lhs, rhs, .. }
        | Instruction::Sub { dst, lhs, rhs, .. }
        | Instruction::Mul { dst, lhs, rhs, .. }
        | Instruction::Div { dst, lhs, rhs, .. }
        | Instruction::Mod { dst, lhs, rhs, .. }
        | Instruction::BitAnd { dst, lhs, rhs, .. }
        | Instruction::BitOr { dst, lhs, rhs, .. }
        | Instruction::BitXor { dst, lhs, rhs, .. }
        | Instruction::ShiftLeft { dst, lhs, rhs, .. }
        | Instruction::ShiftRight { dst, lhs, rhs, .. }
        | Instruction::UnsignedShiftRight { dst, lhs, rhs, .. }
        | Instruction::LessThan { dst, lhs, rhs, .. }
        | Instruction::LessThanOrEq { dst, lhs, rhs, .. }
        | Instruction::GreaterThan { dst, lhs, rhs, .. }
        | Instruction::GreaterThanOrEq { dst, lhs, rhs, .. }
        | Instruction::StrictEq { dst, lhs, rhs, .. }
        | Instruction::StrictNotEq { dst, lhs, rhs, .. }
        | Instruction::Eq { dst, lhs, rhs, .. }
        | Instruction::NotEq { dst, lhs, rhs, .. } => {
            !reg_is_this[usize::from(lhs)]
                && !reg_is_this[usize::from(rhs)]
                && clear_dst(
                    dst,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        Instruction::Inc { dst, src } | Instruction::Dec { dst, src } => {
            !reg_is_this[usize::from(src)]
                && clear_dst(
                    dst,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        Instruction::Neg { value }
        | Instruction::BitNot { value }
        | Instruction::LogicalNot { value } => {
            !reg_is_this[usize::from(value)]
                && clear_dst(
                    value,
                    reg_is_this,
                    reg_is_undef,
                    reg_is_cur_fn,
                    reg_is_super_ctor,
                )
        }
        _ => false,
    }
}

/// Verifies that no prototype in `expected_proto`'s chain defines any key in `added_keys`
/// (preventing missed setters or non-writable inherited properties) and returns a runtime guard.
fn snapshot_proto_chain_guard(
    expected_proto: CellPtr,
    added_keys: &[PropertyKey],
) -> Option<ProtoChainGuard> {
    if added_keys.is_empty() {
        return Some(ProtoChainGuard::Chain(Vec::new()));
    }
    let existing_vc = existing_valid_cell(expected_proto);
    let mut nodes = Vec::new();
    let mut cur = Some(expected_proto);
    let mut hops = 0usize;
    while let Some(proto) = cur {
        hops += 1;
        if hops > 8 {
            return None;
        }
        let shape = cell_shape_ptr(proto);
        // SAFETY: `shape` is a live `ShapeCell` under no-GC.
        let sc = unsafe { ShapeCell::from_cell(shape) };
        if sc.is_dictionary() {
            for key in added_keys {
                if sc.lookup_slot(key).is_some() {
                    return None;
                }
            }
            if existing_vc.is_none() {
                let dict = cell_header(proto).slots_ptr()?;
                if sc.descriptors_ptr() != Some(dict) {
                    return None;
                }
                let version = NameDictionary::from_cell(dict).version();
                nodes.push(ProtoNodeGuard::Dict {
                    proto,
                    shape,
                    dict,
                    version,
                });
            }
        } else {
            for key in added_keys {
                if sc.lookup(key).is_some() {
                    return None;
                }
            }
            if existing_vc.is_none() {
                nodes.push(ProtoNodeGuard::Shape { proto, shape });
            }
        }
        cur = sc.prototype_ptr();
    }
    if let Some(vc) = existing_vc {
        Some(ProtoChainGuard::Validity(vc))
    } else {
        Some(ProtoChainGuard::Chain(nodes))
    }
}

fn ctor_snapshot_ready(
    decoded: &[DecodedInst],
    reg_count: usize,
    snap: &OptSnapshot,
    store_slots: &FxHashMap<u32, u32>,
    tail_call_pc: Option<u32>,
) -> bool {
    for item in decoded {
        let in_tail = tail_call_pc.is_some_and(|tpc| item.pc >= tpc);
        match item.instr {
            Instruction::StoreLiteral { index, .. }
                if snap
                    .string_literals
                    .get(usize::from(index))
                    .and_then(|o| o.as_ref())
                    .is_none() =>
            {
                return false;
            }
            Instruction::StoreNewArray { .. } if snap.empty_array_shape.is_none() => return false,
            Instruction::GetName { binding_index, .. } => {
                if matches!(
                    snap.bindings
                        .get(usize::from(binding_index))
                        .copied()
                        .unwrap_or(BindingMeta::Other),
                    BindingMeta::Other
                ) {
                    return false;
                }
            }
            Instruction::GetNameGlobal {
                binding_index,
                ic_index,
                slot,
                ..
            } => {
                let ic_ok = matches!(
                    snap.ic_entries.get(usize::from(slot)),
                    Some(
                        IcPlan::Mono(
                            MonoIc::OwnFixedLoad { .. }
                                | MonoIc::OwnDynamicLoad { .. }
                                | MonoIc::ProtoLoad { .. }
                        ) | IcPlan::Poly(_)
                            | IcPlan::MegaPoly(_)
                    )
                );
                if !ic_ok {
                    let has_dict = snap
                        .global_dict_slots
                        .get(usize::from(ic_index))
                        .copied()
                        .flatten()
                        .is_some()
                        && snap.global_env_len.is_some()
                        && matches!(
                            snap.bindings.get(usize::from(binding_index)),
                            Some(BindingMeta::Other)
                        );
                    if !has_dict {
                        return false;
                    }
                }
            }
            Instruction::CallReg {
                args_start,
                argument_count,
                slot,
                ..
            } => {
                if !in_tail || usize::from(args_start) + usize::from(argument_count) > reg_count {
                    return false;
                }
                let (cstate, _) = snap
                    .call_entries
                    .get(usize::from(slot))
                    .copied()
                    .unwrap_or((call_state::UNINITIALIZED, None));
                if cstate == call_state::UNINITIALIZED {
                    return false;
                }
            }
            Instruction::SetPropertyByName { .. } if store_slots.contains_key(&item.pc) => {}
            Instruction::GetPropertyByName { ic_index, slot, .. }
            | Instruction::GetLengthProperty { ic_index, slot, .. } => {
                let plan = snap.ic_entries.get(usize::from(slot));
                let ready = match plan {
                    Some(IcPlan::Poly(v) | IcPlan::MegaPoly(v)) => !v.is_empty(),
                    Some(IcPlan::Mono(MonoIc::Uninitialized)) => snap
                        .builtin_dict_slots
                        .get(usize::from(ic_index))
                        .is_some_and(|v| !v.is_empty()),
                    Some(IcPlan::Mono(MonoIc::Unsupported)) | None => false,
                    Some(IcPlan::Mono(_)) => true,
                };
                if !ready {
                    return false;
                }
            }
            Instruction::GetPropertyByValue { slot, .. }
            | Instruction::GetPropertyByValuePush { slot, .. } => {
                let ready = match snap.ic_entries.get(usize::from(slot)) {
                    Some(IcPlan::Poly(v) | IcPlan::MegaPoly(v)) => !v.is_empty(),
                    Some(IcPlan::Mono(MonoIc::Uninitialized | MonoIc::Unsupported)) | None => false,
                    Some(IcPlan::Mono(_)) => true,
                };
                if !ready {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}
