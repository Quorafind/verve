//! Monomorphic and 1–4 target polymorphic JS function & constructor inlining for T2 SSA MIR
//! (JIT v2 O3 + O6).
//!
//! General JS callees are inlined with exact multi-frame `FrameState.outer` chains so arbitrary
//! heap stores, nested `CallJs` calls, and cold deopt exits reconstruct both the caller and
//! every inlined callee frame seamlessly on deoptimization.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_ast::scope::BindingLocatorScope;
use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET, OBJECT_SLOTS_OFFSET, call_state};
use boa_mir::{
    BitOp, BlockId, CallTarget, ConstVal, DeoptReason, FieldKind, FsId, HeapRef, IntCmp, Op, Repr,
    Terminator, TypeSet, ValueId,
};
use rustc_hash::FxHashMap;

use crate::Context;
use crate::builtins::function::ThisMode;
use crate::object::cell::{
    cell_function_ctor_info, cell_function_direct_info, cell_function_feedback_cell,
    cell_function_initial_shape, cell_function_inline_info, cell_header, cell_shape_ptr,
};
use crate::object::dictionary::{NAME_DICT_VERSION_OFFSET, NameDictionary};
use crate::object::prototype::existing_valid_cell;
use crate::object::shape::slot::SlotAttributes;
use crate::object::shape::v2::{PropertyKind, ShapeCell, SlotLocation};
use crate::object::slots::SlotArray;
use crate::property::PropertyKey;
use crate::vm::CodeBlock;
use crate::vm::feedback::FeedbackCell;
use crate::vm::opcode::{Instruction, RegisterOperand};

use super::graph::{
    BuildFailure, DecodedInst, GraphCtx, InlineFrame, ScannedT2, branch_target,
    compute_reg_liveness, scan_and_validate, scan_for_t2,
};
use super::snapshot::{BindingMeta, IcPlan, MonoIc, OptSnapshot};

/// Maximum nested inlining depth for general callees.
pub(super) const MAX_INLINE_DEPTH: u8 = 4;
/// Extra nested inlining depth granted to small loop-free leaf callees (`<= SMALL_LEAF_MAX_LEN`).
const SMALL_LEAF_EXTRA_DEPTH: u8 = 2;
/// Hard ceiling on nested inlining depth including small-leaf depth extension.
pub(super) const MAX_TOTAL_INLINE_DEPTH: u8 = MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH;
/// Maximum bytecode length for small leaf callees eligible for extra depth and half budget cost.
const SMALL_LEAF_MAX_LEN: usize = 80;
/// Maximum callee bytecode size in bytes eligible for inlining.
const MAX_INLINE_BYTECODE_LEN: usize = 480;
/// Maximum callee virtual registers eligible for inlining.
const MAX_INLINE_REGISTERS: u32 = 32;
/// Total bytecode-byte budget inlined into a single top-level T2 function.
pub(super) const MAX_TOTAL_INLINE_BYTECODE: usize = 2500;

/// Outcome of attempting to inline a call or constructor at the current MIR site.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InlineOutcome {
    /// Target was not eligible for inlining; emit general fallback or decline.
    NotInlined,
    /// Target was inlined and control continues in the current MIR block.
    Continued,
    /// Target was inlined in-place and terminated the current block via `Deopt`.
    Terminated,
}

/// Single prototype-chain node guard used when no shared `ValidityCell` exists yet.
#[derive(Clone, Copy)]
pub(super) enum ProtoNodeGuard {
    Shape {
        proto: CellPtr,
        shape: CellPtr,
    },
    Dict {
        proto: CellPtr,
        shape: CellPtr,
        dict: CellPtr,
        version: u32,
    },
}

/// Runtime guard validating that no prototype in the constructor's chain gained a conflicting setter.
#[derive(Clone)]
pub(super) enum ProtoChainGuard {
    Validity(CellPtr),
    Chain(Vec<ProtoNodeGuard>),
}

/// Zero-GC snapshot of a verified monomorphic base constructor eligible for T2 inlining.
pub(super) struct InlineCtor {
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) env_cell: Option<CellPtr>,
    pub(super) ctor_shape: CellPtr,
    pub(super) proto_dyn_idx: u32,
    pub(super) expected_proto: CellPtr,
    pub(super) proto_guard: ProtoChainGuard,
    pub(super) final_shape: CellPtr,
    pub(super) final_words: u16,
    pub(super) store_slots: FxHashMap<u32, u32>,
    pub(super) decoded: Vec<DecodedInst>,
    pub(super) leaders: Vec<u32>,
    pub(super) snap: Box<OptSnapshot>,
}

/// Snapshot classification for a monomorphic constructor target.
pub(super) enum CtorSnap {
    Ready(InlineCtor),
    WarmingUp,
    Unsupported,
}

const CALLEE_FLAG_STRICT: u8 = 1 << 0;
const CALLEE_FLAG_USES_THIS: u8 = 1 << 1;
const CALLEE_FLAG_HAS_LOOP: u8 = 1 << 2;
const CALLEE_FLAG_SMALL_LEAF: u8 = 1 << 3;
const CALLEE_FLAG_WARM_DEOPT: u8 = 1 << 4;

/// Zero-GC snapshot of a verified ordinary JS callee eligible for T2 multi-frame inlining.
pub(super) struct InlineCallee {
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) bytecode_len: usize,
    flags: u8,
    pub(super) env_cell: Option<CellPtr>,
    pub(super) decoded: Vec<DecodedInst>,
    pub(super) all_leaders: Vec<u32>,
    pub(super) reachable: Vec<u32>,
    pub(super) live_in: FxHashMap<u32, u128>,
    pub(super) snap: Box<OptSnapshot>,
}

impl InlineCallee {
    #[inline]
    const fn strict(&self) -> bool {
        (self.flags & CALLEE_FLAG_STRICT) != 0
    }
    #[inline]
    const fn uses_this(&self) -> bool {
        (self.flags & CALLEE_FLAG_USES_THIS) != 0
    }
    #[inline]
    const fn has_loop(&self) -> bool {
        (self.flags & CALLEE_FLAG_HAS_LOOP) != 0
    }
    #[inline]
    const fn is_small_leaf(&self) -> bool {
        (self.flags & CALLEE_FLAG_SMALL_LEAF) != 0
    }
    #[inline]
    const fn warm_for_cold_deopt(&self) -> bool {
        (self.flags & CALLEE_FLAG_WARM_DEOPT) != 0
    }
}

/// Captures a zero-GC [`InlineCallee`] snapshot if `target_cell` is a small, same-realm,
/// ordinary JS function safe to inline with multi-frame `FrameState.outer` materialization.
pub(super) fn snapshot_inline_callee(
    context: &Context,
    target_cell: CellPtr,
    caller_global: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> Option<InlineCallee> {
    if depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH {
        return None;
    }
    let (code, target_global, env_clean) = cell_function_inline_info(target_cell)?;
    if target_global != caller_global || !env_clean {
        return None;
    }
    if !code.is_ordinary()
        || code.is_class_constructor()
        || code.is_derived_constructor()
        || code.in_class_field_initializer()
        || code.has_binding_identifier()
        || code.has_function_scope()
        || !code.handlers.is_empty()
    {
        return None;
    }
    let bytes = &code.bytecode.bytes;
    if bytes.is_empty()
        || bytes.len() > MAX_INLINE_BYTECODE_LEN
        || code.register_count > MAX_INLINE_REGISTERS
    {
        return None;
    }

    // Support up to one captured lexical/module `ContextCell` (e.g. CJS/ESM top-level constants).
    let mut single_env_idx: Option<u32> = None;
    for b in &code.bindings {
        if let BindingLocatorScope::Stack(env_idx) = b.scope() {
            if let Some(prev) = single_env_idx
                && prev != env_idx
            {
                return None;
            }
            single_env_idx = Some(env_idx);
        }
    }
    let env_cell = if let Some(idx) = single_env_idx {
        let (_, direct_clean, env_bits) = cell_function_direct_info(target_cell, Some(idx))?;
        if !direct_clean {
            return None;
        }
        let addr = RawValue::from_bits(env_bits).as_pointer_addr()?;
        Some(CellPtr::from_addr(addr)?)
    } else {
        None
    };

    let scanned = scan_for_t2(bytes, &[])?;
    let back_edges = scanned
        .decoded
        .iter()
        .filter(|d| branch_target(&d.instr).is_some_and(|t| t <= d.pc))
        .count();
    // Never inline multi-loop compute kernels (e.g. 3-nested `linSolve`); let them compile and
    // OSR/T2 once on their own instead of duplicating giant CFGs into wrapper callers.
    if back_edges >= 2 {
        return None;
    }
    let has_loop = back_edges > 0;
    let has_call = scanned.decoded.iter().any(|d| {
        matches!(
            d.instr,
            Instruction::CallReg { .. } | Instruction::ConstructReg { .. }
        )
    });
    let is_small_leaf = !has_loop && !has_call && bytes.len() <= SMALL_LEAF_MAX_LEN;
    if !is_small_leaf && depth >= MAX_INLINE_DEPTH {
        return None;
    }
    let uses_this = scanned
        .decoded
        .iter()
        .any(|d| matches!(d.instr, Instruction::This { .. }));
    if uses_this && code.this_mode == ThisMode::Lexical {
        return None;
    }
    if !check_vstack_balanced(&scanned) {
        return None;
    }

    let fb_cell = cell_function_feedback_cell(target_cell)
        .and_then(|fc| FeedbackCell::from_cell(fc).vector());
    if fb_cell.is_some_and(|fb| {
        (crate::vm::feedback::FeedbackVector::flags(fb)
            & (boa_jit_abi::feedback_flags::NO_SPECULATION
                | boa_jit_abi::feedback_flags::T2_FAILED))
            != 0
    }) {
        return None;
    }
    let callee_warm = warm_for_cold_deopt
        || fb_cell
            .is_some_and(|fb| crate::vm::feedback::FeedbackVector::invocation_count(fb) >= 16);
    let snap = OptSnapshot::capture_with_depth_and_env(
        context,
        &code,
        fb_cell,
        depth + 1,
        callee_warm,
        env_cell,
        Some(target_cell),
    );
    if !callee_snapshot_ready(&scanned, code.register_count as usize, &snap, callee_warm) {
        return None;
    }
    let live_in = compute_reg_liveness(
        &scanned.decoded,
        &scanned.all_leaders,
        code.register_count as usize,
    );
    let flags = (u8::from(code.strict()) * CALLEE_FLAG_STRICT)
        | (u8::from(uses_this) * CALLEE_FLAG_USES_THIS)
        | (u8::from(has_loop) * CALLEE_FLAG_HAS_LOOP)
        | (u8::from(is_small_leaf) * CALLEE_FLAG_SMALL_LEAF)
        | (u8::from(callee_warm) * CALLEE_FLAG_WARM_DEOPT);
    Some(InlineCallee {
        reg_count: code.register_count as usize,
        max_arg_count: scanned.max_arg_count,
        bytecode_len: bytes.len(),
        flags,
        env_cell,
        decoded: scanned.decoded,
        all_leaders: scanned.all_leaders,
        reachable: scanned.reachable,
        live_in,
        snap: Box::new(snap),
    })
}

/// Captures a zero-GC [`CtorSnap`] if `target_cell` is a small, same-realm, acyclic
/// ordinary/base-class constructor whose `this.<prop> = ...` transition chain is warmed up.
pub(super) fn snapshot_inline_ctor(
    context: &Context,
    target_cell: CellPtr,
    caller_global: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> CtorSnap {
    if depth >= MAX_INLINE_DEPTH {
        return CtorSnap::Unsupported;
    }
    let Some((code, target_global, env_clean)) = cell_function_ctor_info(target_cell) else {
        return CtorSnap::Unsupported;
    };
    if target_global != caller_global || !env_clean || !code.handlers.is_empty() {
        return CtorSnap::Unsupported;
    }
    if cell_function_feedback_cell(target_cell)
        .and_then(|fc| FeedbackCell::from_cell(fc).vector())
        .is_some_and(|fb| {
            (crate::vm::feedback::FeedbackVector::flags(fb)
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
        let Some((_, direct_clean, env_bits)) = cell_function_direct_info(target_cell, Some(idx))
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

    let Some((decoded, leaders, max_arg_count, _)) = scan_and_validate(bytes) else {
        return CtorSnap::Unsupported;
    };
    if decoded
        .iter()
        .any(|d| branch_target(&d.instr).is_some_and(|t| t <= d.pc))
    {
        return CtorSnap::Unsupported;
    }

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

    // Locate `target_cell.prototype` in out-of-object `SlotArray` and verify it still equals `expected_proto`.
    let ctor_shape = cell_shape_ptr(target_cell);
    // SAFETY: `ctor_shape` is a live `ShapeCell` under no-GC.
    let ctor_sc = unsafe { ShapeCell::from_cell(ctor_shape) };
    if ctor_sc.is_dictionary() {
        return CtorSnap::Unsupported;
    }
    let proto_key = PropertyKey::String(crate::js_string!("prototype"));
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

    let (final_shape, final_words, store_slots, added_keys) =
        match analyze_ctor_body(&code, &decoded, init_shape) {
            CtorBodyPlan::Ready(plan) => plan,
            CtorBodyPlan::WarmingUp => return CtorSnap::WarmingUp,
            CtorBodyPlan::Unsupported => return CtorSnap::Unsupported,
        };

    let Some(proto_guard) = snapshot_proto_chain_guard(expected_proto, &added_keys) else {
        return CtorSnap::Unsupported;
    };

    let fb_cell = cell_function_feedback_cell(target_cell)
        .and_then(|fc| FeedbackCell::from_cell(fc).vector());
    let snap = OptSnapshot::capture_with_depth_and_env(
        context,
        &code,
        fb_cell,
        depth + 1,
        warm_for_cold_deopt,
        env_cell,
        Some(target_cell),
    );
    if !ctor_snapshot_ready(&decoded, &snap, &store_slots) {
        return CtorSnap::Unsupported;
    }

    CtorSnap::Ready(InlineCtor {
        reg_count: code.register_count as usize,
        max_arg_count,
        env_cell,
        ctor_shape,
        proto_dyn_idx,
        expected_proto,
        proto_guard,
        final_shape,
        final_words,
        store_slots,
        decoded,
        leaders,
        snap: Box::new(snap),
    })
}

enum CtorBodyPlan {
    Ready((CellPtr, u16, FxHashMap<u32, u32>, Vec<PropertyKey>)),
    WarmingUp,
    Unsupported,
}

fn analyze_ctor_body(
    code: &CodeBlock,
    decoded: &[DecodedInst],
    init_shape: CellPtr,
) -> CtorBodyPlan {
    let reg_count = code.register_count as usize;
    let mut reg_is_this = vec![false; reg_count];
    let mut reg_is_undef = vec![false; reg_count];
    let mut vstack_flags: Vec<(bool, bool)> = Vec::new();
    let mut cur_shape = init_shape;
    let mut store_slots: FxHashMap<u32, u32> = FxHashMap::default();
    let mut added_keys: Vec<PropertyKey> = Vec::new();
    let mut active_branch_end = 0u32;
    let default_attrs =
        SlotAttributes::WRITABLE | SlotAttributes::ENUMERABLE | SlotAttributes::CONFIGURABLE;

    for item in decoded {
        if let Some(target) = branch_target(&item.instr) {
            if !vstack_flags.is_empty() || target <= item.pc {
                return CtorBodyPlan::Unsupported;
            }
            if !check_ctor_branch_operands(&item.instr, &reg_is_this) {
                return CtorBodyPlan::Unsupported;
            }
            active_branch_end = active_branch_end.max(target);
            continue;
        }
        match item.instr {
            Instruction::This { dst } => {
                if item.pc < active_branch_end {
                    return CtorBodyPlan::Unsupported;
                }
                let d = usize::from(dst);
                reg_is_this[d] = true;
                reg_is_undef[d] = false;
            }
            Instruction::StoreUndefined { dst } => {
                let d = usize::from(dst);
                reg_is_this[d] = false;
                reg_is_undef[d] = true;
            }
            Instruction::Move { dst, src } => {
                let (d, s) = (usize::from(dst), usize::from(src));
                if item.pc < active_branch_end && (reg_is_this[d] || reg_is_this[s]) {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_this[d] = reg_is_this[s];
                reg_is_undef[d] = reg_is_undef[s];
            }
            Instruction::PushFromRegister { src } => {
                let s = usize::from(src);
                vstack_flags.push((reg_is_this[s], reg_is_undef[s]));
            }
            Instruction::PopIntoRegister { dst } => {
                let Some((is_this, is_undef)) = vstack_flags.pop() else {
                    return CtorBodyPlan::Unsupported;
                };
                let d = usize::from(dst);
                if item.pc < active_branch_end && (reg_is_this[d] || is_this) {
                    return CtorBodyPlan::Unsupported;
                }
                reg_is_this[d] = is_this;
                reg_is_undef[d] = is_undef;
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
                if !reg_is_this[usize::from(object)] || reg_is_this[usize::from(value)] {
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
                // Allow implicit `return undefined;` emitted at every constructor tail;
                // decline explicit `return expr;` which might return an arbitrary object.
                if item.pc < active_branch_end || !reg_is_undef[usize::from(src)] {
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
            }
            Instruction::SetRegisterFromAccumulator { .. }
            | Instruction::SetPropertyByValue { .. }
            | Instruction::CallReg { .. }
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
                ) {
                    return CtorBodyPlan::Unsupported;
                }
            }
        }
    }
    if !vstack_flags.is_empty() {
        return CtorBodyPlan::Unsupported;
    }
    // SAFETY: `cur_shape` is a live `ShapeCell` under no-GC.
    let final_words = unsafe { ShapeCell::from_cell(cur_shape) }
        .instance_words
        .get();
    if final_words < 4 {
        return CtorBodyPlan::Unsupported;
    }
    CtorBodyPlan::Ready((cur_shape, final_words, store_slots, added_keys))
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
) -> bool {
    let clear_dst = |r: RegisterOperand, rt: &mut [bool], ru: &mut [bool]| -> bool {
        let d = usize::from(r);
        if in_branch && rt[d] {
            return false;
        }
        rt[d] = false;
        ru[d] = false;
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
        | Instruction::GetNameGlobal { dst, .. } => clear_dst(dst, reg_is_this, reg_is_undef),
        Instruction::GetPropertyByName { dst, value, .. }
        | Instruction::GetLengthProperty { dst, value, .. } => {
            !reg_is_this[usize::from(value)] && clear_dst(dst, reg_is_this, reg_is_undef)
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
                && clear_dst(dst, reg_is_this, reg_is_undef)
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
                && clear_dst(dst, reg_is_this, reg_is_undef)
        }
        Instruction::Inc { dst, src } | Instruction::Dec { dst, src } => {
            !reg_is_this[usize::from(src)] && clear_dst(dst, reg_is_this, reg_is_undef)
        }
        Instruction::Neg { value }
        | Instruction::BitNot { value }
        | Instruction::LogicalNot { value } => {
            !reg_is_this[usize::from(value)] && clear_dst(value, reg_is_this, reg_is_undef)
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
    snap: &OptSnapshot,
    store_slots: &FxHashMap<u32, u32>,
) -> bool {
    for item in decoded {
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
            Instruction::SetPropertyByName { .. } if store_slots.contains_key(&item.pc) => {}
            Instruction::GetPropertyByName { ic_index, slot, .. }
            | Instruction::GetLengthProperty { ic_index, slot, .. } => {
                let plan = snap.ic_entries.get(usize::from(slot));
                let ready = match plan {
                    Some(IcPlan::Poly(v)) => !v.is_empty(),
                    Some(IcPlan::Mono(MonoIc::Uninitialized)) => snap
                        .math_dict_slots
                        .get(usize::from(ic_index))
                        .copied()
                        .flatten()
                        .is_some(),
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
                    Some(IcPlan::Poly(v)) => !v.is_empty(),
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

/// Verifies every reachable basic block starts and ends with an empty virtual operand stack and
/// never runs a frame-state-capturing opcode while `vstack` is non-empty.
fn check_vstack_balanced(scanned: &ScannedT2) -> bool {
    for &leader_pc in &scanned.reachable {
        let pos = scanned.all_leaders.binary_search(&leader_pc).unwrap_or(0);
        let next_bound = scanned
            .all_leaders
            .get(pos + 1)
            .copied()
            .unwrap_or(u32::MAX);
        let start = scanned.decoded.partition_point(|d| d.pc < leader_pc);
        let mut depth = 0usize;
        for item in &scanned.decoded[start..] {
            if item.pc >= next_bound {
                break;
            }
            if !super::graph::is_supported_instr(&item.instr) {
                if leader_pc == 0 || depth != 0 {
                    return false;
                }
                break;
            }
            match item.instr {
                Instruction::PushFromRegister { .. } => depth += 1,
                Instruction::PopIntoRegister { .. } | Instruction::Pop => {
                    let Some(next) = depth.checked_sub(1) else {
                        return false;
                    };
                    depth = next;
                }
                Instruction::Move { .. }
                | Instruction::StoreUndefined { .. }
                | Instruction::StoreNull { .. }
                | Instruction::StoreTrue { .. }
                | Instruction::StoreFalse { .. }
                | Instruction::StoreZero { .. }
                | Instruction::StoreOne { .. }
                | Instruction::StoreInt8 { .. }
                | Instruction::StoreInt16 { .. }
                | Instruction::StoreInt32 { .. }
                | Instruction::StoreFloat { .. }
                | Instruction::StoreDouble { .. }
                | Instruction::GetArgument { .. }
                | Instruction::This { .. }
                | Instruction::SetAccumulator { .. }
                | Instruction::SetRegisterFromAccumulator { .. }
                | Instruction::CheckReturn => {}
                _ => {
                    if depth != 0 {
                        return false;
                    }
                    if branch_target(&item.instr).is_some()
                        || matches!(item.instr, Instruction::Return)
                    {
                        break;
                    }
                }
            }
        }
        if depth != 0 {
            return false;
        }
    }
    true
}

/// Pre-checks that every reachable IC, binding, call, constructor, and literal inside a candidate
/// inline callee can be lowered without returning `Err` mid-CFG.
fn callee_snapshot_ready(
    scanned: &ScannedT2,
    reg_count: usize,
    snap: &OptSnapshot,
    warm_for_cold_deopt: bool,
) -> bool {
    for &leader_pc in &scanned.reachable {
        let pos = scanned.all_leaders.binary_search(&leader_pc).unwrap_or(0);
        let next_bound = scanned
            .all_leaders
            .get(pos + 1)
            .copied()
            .unwrap_or(u32::MAX);
        let start = scanned.decoded.partition_point(|d| d.pc < leader_pc);
        let allow_cold_deopt = warm_for_cold_deopt && leader_pc != 0;
        for item in &scanned.decoded[start..] {
            if item.pc >= next_bound {
                break;
            }
            if !super::graph::is_supported_instr(&item.instr) {
                if leader_pc == 0 {
                    return false;
                }
                break;
            }
            match item.instr {
                Instruction::GetFunctionObject { .. }
                | Instruction::GetHomeObject { .. }
                | Instruction::GetPrototype { .. }
                    if snap.super_meta.is_none() =>
                {
                    return false;
                }
                Instruction::GetPropertyByNameWithThis { ic_index, .. }
                    if snap
                        .super_meta
                        .as_ref()
                        .and_then(|m| m.slots.get(usize::from(ic_index)))
                        .and_then(Option::as_ref)
                        .is_none() =>
                {
                    return false;
                }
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
                        )
                    );
                    if !ic_ok {
                        let has_dict = snap
                            .global_dict_slots
                            .get(usize::from(ic_index))
                            .copied()
                            .flatten()
                            .is_some()
                            && snap.global_env_len.is_some();
                        if has_dict {
                            if !matches!(
                                snap.bindings.get(usize::from(binding_index)),
                                Some(BindingMeta::Other)
                            ) {
                                return false;
                            }
                        } else if !allow_cold_deopt {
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
                    if usize::from(args_start) + usize::from(argument_count) > reg_count {
                        return false;
                    }
                    let (cstate, _) = snap
                        .call_entries
                        .get(usize::from(slot))
                        .copied()
                        .unwrap_or((call_state::UNINITIALIZED, None));
                    if cstate == call_state::UNINITIALIZED && !allow_cold_deopt {
                        return false;
                    }
                }
                Instruction::ConstructReg {
                    args_start,
                    argument_count,
                    slot,
                    ..
                } => {
                    if usize::from(args_start) + usize::from(argument_count) > reg_count {
                        return false;
                    }
                    let (cstate, target) = snap
                        .call_entries
                        .get(usize::from(slot))
                        .copied()
                        .unwrap_or((call_state::UNINITIALIZED, None));
                    if cstate == call_state::UNINITIALIZED && !allow_cold_deopt {
                        return false;
                    }
                    if cstate == call_state::MONOMORPHIC_FN
                        && let Some(t) = target
                        && matches!(snap.inline_ctors.get(&t.addr()), Some(CtorSnap::WarmingUp))
                        && !warm_for_cold_deopt
                    {
                        return false;
                    }
                }
                Instruction::StoreEmptyObject { .. } if snap.empty_obj_shape.is_none() => {
                    return false;
                }
                Instruction::StoreObjectLiteral { index, .. }
                    if snap
                        .object_literal_shapes
                        .get(usize::from(index))
                        .copied()
                        .flatten()
                        .is_none()
                        && !allow_cold_deopt =>
                {
                    return false;
                }
                Instruction::StoreLiteral { index, .. }
                    if snap
                        .string_literals
                        .get(usize::from(index))
                        .and_then(|o| o.as_ref())
                        .is_none() =>
                {
                    return false;
                }
                Instruction::StoreNewArray { .. } if snap.empty_array_shape.is_none() => {
                    return false;
                }
                Instruction::StoreArrayLiteral { index, .. }
                    if snap
                        .array_literals
                        .get(usize::from(index))
                        .copied()
                        .flatten()
                        .is_none()
                        && !allow_cold_deopt =>
                {
                    return false;
                }
                Instruction::GetPropertyByName { ic_index, slot, .. }
                | Instruction::GetLengthProperty { ic_index, slot, .. } => {
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Poly(v)) => !v.is_empty(),
                        Some(IcPlan::Mono(MonoIc::Uninitialized)) => {
                            snap.math_dict_slots
                                .get(usize::from(ic_index))
                                .copied()
                                .flatten()
                                .is_some()
                                || snap
                                    .proto_dict_slots
                                    .get(usize::from(ic_index))
                                    .is_some_and(|v| !v.is_empty())
                                || (!snap.array_shapes.is_empty()
                                    && snap
                                        .array_proto_dict_slots
                                        .get(usize::from(ic_index))
                                        .copied()
                                        .flatten()
                                        .is_some())
                                || allow_cold_deopt
                        }
                        Some(IcPlan::Mono(
                            MonoIc::OwnFixedLoad { .. }
                            | MonoIc::OwnDynamicLoad { .. }
                            | MonoIc::ProtoLoad { .. }
                            | MonoIc::ArrayLength
                            | MonoIc::StringLength
                            | MonoIc::TypedArrayLength(_),
                        )) => true,
                        _ => false,
                    };
                    if !ready {
                        return false;
                    }
                }
                Instruction::SetPropertyByName { ic_index, slot, .. } => {
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Poly(v)) => !v.is_empty(),
                        Some(IcPlan::Mono(MonoIc::Uninitialized)) => {
                            snap.is_length_ic(ic_index) || allow_cold_deopt
                        }
                        Some(IcPlan::Mono(
                            MonoIc::OwnFixedStore { .. } | MonoIc::OwnDynamicStore { .. },
                        )) => true,
                        _ => false,
                    };
                    if !ready {
                        return false;
                    }
                }
                Instruction::GetPropertyByValue {
                    receiver,
                    object,
                    slot,
                    ..
                }
                | Instruction::GetPropertyByValuePush {
                    receiver,
                    object,
                    slot,
                    ..
                } => {
                    if u32::from(receiver) != u32::from(object) {
                        return false;
                    }
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Mono(MonoIc::Uninitialized)) => allow_cold_deopt,
                        Some(IcPlan::Mono(
                            MonoIc::DenseElementLoad | MonoIc::TypedElementLoad(_),
                        )) => true,
                        _ => false,
                    };
                    if !ready {
                        return false;
                    }
                }
                Instruction::SetPropertyByValue {
                    receiver,
                    object,
                    slot,
                    ..
                } => {
                    if u32::from(receiver) != u32::from(object) {
                        return false;
                    }
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Mono(MonoIc::Uninitialized)) => allow_cold_deopt,
                        Some(IcPlan::Mono(
                            MonoIc::DenseElementStore | MonoIc::TypedElementStore(_),
                        )) => true,
                        _ => false,
                    };
                    if !ready {
                        return false;
                    }
                }
                _ => {}
            }
            if branch_target(&item.instr).is_some() || matches!(item.instr, Instruction::Return) {
                break;
            }
        }
    }
    true
}

struct CalleeCfg {
    params: Vec<ValueId>,
    param_tys: Vec<TypeSet>,
    init_state: Vec<ValueId>,
    pc_map: FxHashMap<u32, BlockId>,
    bp_map: FxHashMap<BlockId, Vec<ValueId>>,
}

#[allow(clippy::struct_excessive_bools)]
struct SavedCallerFrame {
    reg_count: usize,
    max_arg_count: u32,
    pure_for_self_call: bool,
    cur_strict: bool,
    warm_for_cold_deopt: bool,
    cur_block_is_header: bool,
    pc_to_block: FxHashMap<u32, BlockId>,
    block_params: FxHashMap<BlockId, Vec<ValueId>>,
    state: Vec<ValueId>,
    state_ty: Vec<TypeSet>,
    reg_known_fns: Vec<Option<Vec<CellPtr>>>,
    params: Vec<ValueId>,
    param_tys: Vec<TypeSet>,
    this_param: ValueId,
    env_param: ValueId,
    env_stack_idx: Option<u32>,
    vstack: Vec<(ValueId, TypeSet)>,
    snap: OptSnapshot,
    live_in: FxHashMap<u32, u128>,
    inline_depth: u8,
    inline_frame: Option<InlineFrame>,
    inline_return_bb: Option<BlockId>,
    inline_in_place: bool,
    inline_ret_val: Option<ValueId>,
    inline_ret_ty: TypeSet,
    inline_is_ctor: bool,
    ctor_store_slots: Option<FxHashMap<u32, u32>>,
}

impl GraphCtx {
    /// Attempts to inline a monomorphic JS call directly into the current MIR CFG with exact
    /// multi-frame `FrameState.outer` chains.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_emit_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        if self.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.vstack.is_empty()
            || matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
            || self.inline_stack.contains(&target_cell.addr())
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some((bc_len, has_loop, is_small_leaf)) = self
            .snap
            .inline_callees
            .get(&target_cell.addr())
            .map(|c| (c.bytecode_len, c.has_loop(), c.is_small_leaf()))
        else {
            return Ok(InlineOutcome::NotInlined);
        };
        if (!is_small_leaf && self.inline_depth >= MAX_INLINE_DEPTH)
            || (!self.caller_has_loop && has_loop && bc_len > 100)
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let cost = if is_small_leaf { bc_len / 2 } else { bc_len };
        if cost > self.inline_budget {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };
        let Some(callee) = self.snap.inline_callees.remove(&target_cell.addr()) else {
            return Ok(InlineOutcome::NotInlined);
        };

        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let raw_args: Vec<ValueId> = (0..argc).map(|i| self.state[args_start + i]).collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc).map(|i| self.state_ty[args_start + i]).collect();
        let fref = self.consts.intern(target_cell);
        self.b
            .emit_void(Op::GuardFunction(callee_val, fref), Some(call_fs));

        let ret_opt = self.emit_inlined_callee_body(
            callee,
            target_cell,
            fref,
            this_val,
            &raw_args,
            &raw_arg_tys,
            call_fs,
            outer_fs,
        )?;
        let Some((ret_val, ret_ty)) = ret_opt else {
            return Ok(InlineOutcome::Terminated);
        };
        self.set_reg(dst, ret_val, ret_ty);
        Ok(InlineOutcome::Continued)
    }

    /// Attempts to devirtualize and inline a 1–4 target polymorphic method call loaded from a
    /// `ProtoLoad` IC via `CmpTaggedIdentity` dispatch chain with a zero-deopt `Op::CallJs` miss.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_emit_poly_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        candidates: &[CellPtr],
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        if self.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.vstack.is_empty()
            || matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let mut eligible: Vec<CellPtr> = Vec::new();
        let mut needed_budget = 0usize;
        let mut all_candidates_covered = true;
        for &cand in candidates {
            if eligible.contains(&cand) {
                continue;
            }
            if self.inline_stack.contains(&cand.addr()) || self.snap.self_fn == Some(cand) {
                all_candidates_covered = false;
                continue;
            }
            if let Some(callee) = self.snap.inline_callees.get(&cand.addr()) {
                if (!callee.is_small_leaf() && self.inline_depth >= MAX_INLINE_DEPTH)
                    || (!self.caller_has_loop && callee.has_loop() && callee.bytecode_len > 100)
                {
                    all_candidates_covered = false;
                    continue;
                }
                let cost = if callee.is_small_leaf() {
                    callee.bytecode_len / 2
                } else {
                    callee.bytecode_len
                };
                if needed_budget + cost <= self.inline_budget {
                    needed_budget += cost;
                    eligible.push(cand);
                } else {
                    all_candidates_covered = false;
                }
            } else {
                all_candidates_covered = false;
            }
        }
        if eligible.is_empty() {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };

        self.is_pure_read_only = false;
        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let raw_args: Vec<ValueId> = (0..argc).map(|i| self.state[args_start + i]).collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc).map(|i| self.state_ty[args_start + i]).collect();

        let merge_bb = self.b.create_block();
        let merged_res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let mut merged_ty = TypeSet::empty();

        for cand in eligible {
            let Some(callee) = self.snap.inline_callees.remove(&cand.addr()) else {
                continue;
            };
            let fref = self.consts.intern(cand);
            let exp = self.c_val(ConstVal::Heap(fref));
            let cond = self
                .b
                .emit_val(Op::CmpTaggedIdentity(callee_val, exp), None);
            let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
            self.b.terminate(Terminator::Branch {
                cond,
                then_target: hit_bb,
                then_args: Vec::new(),
                else_target: miss_bb,
                else_args: Vec::new(),
            });
            self.b.switch_to_block(hit_bb);
            if let Some((ret_val, ret_ty)) = self.emit_inlined_callee_body(
                callee,
                cand,
                fref,
                this_val,
                &raw_args,
                &raw_arg_tys,
                call_fs,
                outer_fs,
            )? {
                merged_ty = merged_ty.union(ret_ty);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![ret_val],
                });
            }
            self.b.switch_to_block(miss_bb);
        }

        if all_candidates_covered {
            // Every shape permitted by the preceding polymorphic IC was inlined; an unseen callee
            // means a prototype slot was mutated, so deoptimize instead of polluting LICM/GVN/SRA
            // with an unreachable `Op::CallJs` merge edge.
            self.b.terminate(Terminator::Deopt {
                fs: call_fs,
                reason: DeoptReason::GuardFail,
            });
        } else {
            merged_ty = TypeSet::ANY_JS;
            let fallback_ret = self.b.emit_val(
                Op::CallJs(CallTarget::Dynamic(callee_val), this_val, raw_args),
                Some(outer_fs),
            );
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![fallback_ret],
            });
        }
        self.b.switch_to_block(merge_bb);
        let final_ty = if merged_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            merged_ty
        };
        self.set_reg(dst, merged_res, final_ty);
        Ok(InlineOutcome::Continued)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inlined_callee_body(
        &mut self,
        callee: InlineCallee,
        target_cell: CellPtr,
        fref: HeapRef,
        this_val: ValueId,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
        call_fs: FsId,
        outer_fs: FsId,
    ) -> Result<Option<(ValueId, TypeSet)>, BuildFailure> {
        let budget_cost = if callee.is_small_leaf() {
            callee.bytecode_len / 2
        } else {
            callee.bytecode_len
        };
        self.inline_budget = self.inline_budget.saturating_sub(budget_cost);
        if callee.uses_this() && !callee.strict() {
            self.b.emit_void(Op::GuardObject(this_val), Some(call_fs));
        }
        let callee_env_val = self.emit_inline_env_guard(callee.env_cell, call_fs);

        let is_in_place = callee.reachable.len() == 1
            && !callee
                .decoded
                .iter()
                .any(|d| branch_target(&d.instr).is_some());
        let (reg_count, max_arg_count, callee_strict, callee_warm) = (
            callee.reg_count,
            callee.max_arg_count,
            callee.strict(),
            callee.warm_for_cold_deopt(),
        );
        let inline_frame = InlineFrame::Call {
            outer_fs,
            fn_href: fref,
            raw_args: raw_args.to_vec(),
        };

        self.inline_stack.push(target_cell.addr());
        if is_in_place {
            let (params, param_tys, init_state) = self.prepare_in_place_args_from_vals(
                reg_count,
                max_arg_count,
                raw_args,
                raw_arg_tys,
            );
            let saved = self.enter_inline_in_place(
                (reg_count, max_arg_count),
                *callee.snap,
                callee.live_in,
                (params, param_tys, init_state),
                (this_val, callee_env_val, inline_frame, false, None),
            );
            self.cur_strict = callee_strict;
            self.warm_for_cold_deopt |= callee_warm;
            let res = self.emit_in_place_body(&callee.decoded);
            let ret_opt = self.inline_ret_val;
            let ret_ty = if self.inline_ret_ty.is_empty() {
                TypeSet::ANY_JS
            } else {
                self.inline_ret_ty
            };
            let (callee_snap, callee_live) = self.exit_inline_frame(saved);
            self.inline_stack.pop();
            self.snap.inline_callees.insert(
                target_cell.addr(),
                InlineCallee {
                    live_in: callee_live,
                    snap: Box::new(callee_snap),
                    ..callee
                },
            );
            res?;
            return Ok(ret_opt.map(|v| (v, ret_ty)));
        }

        let ret_bb = self.b.create_block();
        let ret_val = self
            .b
            .add_block_param(ret_bb, Repr::Tagged, TypeSet::ANY_JS);
        let cfg = self.prepare_cfg_from_vals(
            reg_count,
            max_arg_count,
            &callee.reachable,
            raw_args,
            raw_arg_tys,
        );
        self.b.terminate(Terminator::Jump {
            target: cfg.pc_map[&0],
            args: cfg.init_state.clone(),
        });

        let saved = self.enter_inline_frame(
            (reg_count, max_arg_count),
            *callee.snap,
            callee.live_in,
            cfg,
            (this_val, callee_env_val, inline_frame, ret_bb, false, None),
        );
        self.cur_strict = callee_strict;
        self.warm_for_cold_deopt |= callee_warm;
        let res = self.emit_blocks_in(&callee.decoded, &callee.all_leaders, &callee.reachable);
        let ret_ty = if self.inline_ret_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            self.inline_ret_ty
        };
        let (callee_snap, callee_live) = self.exit_inline_frame(saved);
        self.inline_stack.pop();
        self.snap.inline_callees.insert(
            target_cell.addr(),
            InlineCallee {
                live_in: callee_live,
                snap: Box::new(callee_snap),
                ..callee
            },
        );
        res?;
        self.b.switch_to_block(ret_bb);
        Ok(Some((ret_val, ret_ty)))
    }

    /// Attempts to inline a monomorphic base constructor (`new Ctor(...)`) directly into the
    /// current MIR block, emitting `Op::Allocate(final_shape, final_words)` plus unchecked
    /// fixed-slot stores so escape analysis (SRA) can scalarize non-escaping instances.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_emit_inlined_construct(
        &mut self,
        dst: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        if self.inline_depth >= MAX_INLINE_DEPTH || !self.vstack.is_empty() {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(CtorSnap::Ready(ctor)) = self.snap.inline_ctors.remove(&target_cell.addr()) else {
            return Ok(InlineOutcome::NotInlined);
        };

        let (args_start, argc) = arg_span;
        let callee_val = self.reg_val(func);
        let fref = self.consts.intern(target_cell);
        self.b
            .emit_void(Op::GuardFunction(callee_val, fref), Some(fs));

        // Guard `Ctor.prototype === expected_proto` (handles `Foo.prototype = ...` mutations).
        let ctor_sref = self.consts.intern(ctor.ctor_shape);
        self.b
            .emit_void(Op::GuardShape(callee_val, ctor_sref), Some(fs));
        let proto_val = self.emit_load_dynamic_slot(callee_val, ctor.proto_dyn_idx, fs)?;
        let exp_proto_ref = self.consts.intern(ctor.expected_proto);
        let exp_proto_val = self.c_val(ConstVal::Heap(exp_proto_ref));
        let same_proto = self
            .b
            .emit_val(Op::CmpTaggedIdentity(proto_val, exp_proto_val), None);
        self.emit_deopt_if_false(same_proto, fs, DeoptReason::ShapeMismatch);

        // Guard that no prototype in the chain gained a conflicting setter or readonly property.
        match &ctor.proto_guard {
            ProtoChainGuard::Validity(vc) => {
                let vref = self.consts.intern(*vc);
                self.b.emit_void(Op::GuardValidity(vref), Some(fs));
            }
            ProtoChainGuard::Chain(nodes) => {
                for &node in nodes {
                    match node {
                        ProtoNodeGuard::Shape { proto, shape } => {
                            let pref = self.consts.intern(proto);
                            let sref = self.consts.intern(shape);
                            let pval = self.c_val(ConstVal::Heap(pref));
                            self.b.emit_void(Op::GuardShape(pval, sref), Some(fs));
                        }
                        ProtoNodeGuard::Dict {
                            proto,
                            shape,
                            dict,
                            version,
                        } => {
                            let pref = self.consts.intern(proto);
                            let sref = self.consts.intern(shape);
                            let dref = self.consts.intern(dict);
                            let pval = self.c_val(ConstVal::Heap(pref));
                            self.b.emit_void(Op::GuardShape(pval, sref), Some(fs));
                            #[allow(clippy::cast_possible_truncation)]
                            let actual_dict = self.b.emit_val(
                                Op::LoadField(
                                    pval,
                                    FieldKind::Fixed,
                                    OBJECT_SLOTS_OFFSET as u32,
                                    Repr::Tagged,
                                ),
                                None,
                            );
                            let exp_dict = self.c_val(ConstVal::Heap(dref));
                            let same_dict = self
                                .b
                                .emit_val(Op::CmpTaggedIdentity(actual_dict, exp_dict), None);
                            self.emit_deopt_if_false(same_dict, fs, DeoptReason::ShapeMismatch);
                            #[allow(clippy::cast_possible_truncation)]
                            let cur_ver = self.b.emit_val(
                                Op::LoadField(
                                    actual_dict,
                                    FieldKind::Fixed,
                                    NAME_DICT_VERSION_OFFSET as u32,
                                    Repr::Int32,
                                ),
                                None,
                            );
                            let exp_ver = self.c_i32(version.cast_signed());
                            let ver_ok = self
                                .b
                                .emit_val(Op::CmpI32(IntCmp::Eq, cur_ver, exp_ver), None);
                            self.emit_deopt_if_false(ver_ok, fs, DeoptReason::ShapeMismatch);
                        }
                    }
                }
            }
        }

        let callee_env_val = self.emit_inline_env_guard(ctor.env_cell, fs);

        // Allocate the new instance at its warmed-up `final_shape` in the nursery TLAB.
        let final_sref = self.consts.intern(ctor.final_shape);
        let new_obj = self
            .b
            .emit_val(Op::Allocate(final_sref, ctor.final_words), Some(fs));

        let (reg_count, max_arg_count) = (ctor.reg_count, ctor.max_arg_count);
        let raw_args: Vec<ValueId> = (0..argc).map(|i| self.state[args_start + i]).collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc).map(|i| self.state_ty[args_start + i]).collect();
        let store_slots = ctor.store_slots;
        let is_in_place = ctor.leaders.len() == 1;

        if is_in_place {
            let (params, param_tys, init_state) = self.prepare_in_place_args_from_vals(
                reg_count,
                max_arg_count,
                &raw_args,
                &raw_arg_tys,
            );
            let saved = self.enter_inline_in_place(
                (reg_count, max_arg_count),
                *ctor.snap,
                FxHashMap::default(),
                (params, param_tys, init_state),
                (
                    new_obj,
                    callee_env_val,
                    InlineFrame::Ctor { caller_fs: fs },
                    true,
                    Some(store_slots),
                ),
            );
            let res = self.emit_in_place_body(&ctor.decoded);
            let ret_opt = self.inline_ret_val;
            let recovered_slots = self.ctor_store_slots.take().unwrap_or_default();
            let (ctor_snap, _) = self.exit_inline_frame(saved);

            self.snap.inline_ctors.insert(
                target_cell.addr(),
                CtorSnap::Ready(InlineCtor {
                    store_slots: recovered_slots,
                    snap: Box::new(ctor_snap),
                    ..ctor
                }),
            );
            res?;
            let Some(ret_val) = ret_opt else {
                return Ok(InlineOutcome::Terminated);
            };
            self.set_reg(dst, ret_val, TypeSet::OBJECT);
            return Ok(InlineOutcome::Continued);
        }

        let ret_bb = self.b.create_block();
        let ret_val = self
            .b
            .add_block_param(ret_bb, Repr::Tagged, TypeSet::OBJECT);
        let cfg = self.prepare_cfg_from_vals(
            reg_count,
            max_arg_count,
            &ctor.leaders,
            &raw_args,
            &raw_arg_tys,
        );
        self.b.terminate(Terminator::Jump {
            target: cfg.pc_map[&0],
            args: cfg.init_state.clone(),
        });
        let saved = self.enter_inline_frame(
            (reg_count, max_arg_count),
            *ctor.snap,
            FxHashMap::default(),
            cfg,
            (
                new_obj,
                callee_env_val,
                InlineFrame::Ctor { caller_fs: fs },
                ret_bb,
                true,
                Some(store_slots),
            ),
        );
        let res = self.emit_blocks(&ctor.decoded, &ctor.leaders);
        let recovered_slots = self.ctor_store_slots.take().unwrap_or_default();
        let (ctor_snap, _) = self.exit_inline_frame(saved);
        self.snap.inline_ctors.insert(
            target_cell.addr(),
            CtorSnap::Ready(InlineCtor {
                store_slots: recovered_slots,
                snap: Box::new(ctor_snap),
                ..ctor
            }),
        );
        res?;
        self.b.switch_to_block(ret_bb);
        self.set_reg(dst, ret_val, TypeSet::OBJECT);
        Ok(InlineOutcome::Continued)
    }

    fn emit_inline_env_guard(&mut self, env_cell: Option<CellPtr>, fs: FsId) -> ValueId {
        if let Some(cell) = env_cell {
            let eref = self.consts.intern(cell);
            let ev = self.c_val(ConstVal::Heap(eref));
            #[allow(clippy::cast_possible_truncation)]
            let flags = self.b.emit_val(
                Op::LoadField(
                    ev,
                    FieldKind::Context,
                    CONTEXT_FLAGS_OFFSET as u32,
                    Repr::Int32,
                ),
                None,
            );
            let mask = self.c_i32(CONTEXT_FLAG_POISONED.cast_signed());
            let masked = self.b.emit_val(Op::BitOpI32(BitOp::And, flags, mask), None);
            let zero = self.c_i32(0);
            let clean = self.b.emit_val(Op::CmpI32(IntCmp::Eq, masked, zero), None);
            self.emit_deopt_if_false(clean, fs, DeoptReason::Invalidated);
            ev
        } else {
            self.c_val(ConstVal::Undefined)
        }
    }

    fn prepare_in_place_args_from_vals(
        &mut self,
        reg_count: usize,
        max_arg_count: u32,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
    ) -> (Vec<ValueId>, Vec<TypeSet>, Vec<ValueId>) {
        let undef = self.c_val(ConstVal::Undefined);
        let mut params = Vec::with_capacity(max_arg_count as usize);
        let mut param_tys = Vec::with_capacity(max_arg_count as usize);
        for i in 0..max_arg_count as usize {
            params.push(raw_args.get(i).copied().unwrap_or(undef));
            param_tys.push(raw_arg_tys.get(i).copied().unwrap_or(TypeSet::UNDEFINED));
        }
        (params, param_tys, vec![undef; reg_count + 1])
    }

    fn emit_in_place_body(&mut self, decoded: &[DecodedInst]) -> Result<(), BuildFailure> {
        let mut terminated = false;
        for (idx, item) in decoded.iter().enumerate() {
            if terminated {
                break;
            }
            terminated =
                self.emit_instr(&item.instr, item.pc, item.next_pc, &decoded[idx + 1..])?;
        }
        if !self.vstack.is_empty() {
            return Err(BuildFailure::Unsupported);
        }
        if !terminated {
            self.terminate_return();
        }
        Ok(())
    }

    fn enter_inline_in_place(
        &mut self,
        counts: (usize, u32),
        callee_snap: OptSnapshot,
        callee_live: FxHashMap<u32, u128>,
        args: (Vec<ValueId>, Vec<TypeSet>, Vec<ValueId>),
        ctx: (
            ValueId,
            ValueId,
            InlineFrame,
            bool,
            Option<FxHashMap<u32, u32>>,
        ),
    ) -> SavedCallerFrame {
        let (reg_count, max_arg_count) = counts;
        let (params, param_tys, init_state) = args;
        let (this_val, env_val, frame, is_ctor, store_slots) = ctx;
        let slot_count = reg_count + 1;
        let saved = SavedCallerFrame {
            reg_count: core::mem::replace(&mut self.reg_count, reg_count),
            max_arg_count: core::mem::replace(&mut self.max_arg_count, max_arg_count),
            pure_for_self_call: core::mem::replace(&mut self.pure_for_self_call, false),
            cur_strict: self.cur_strict,
            warm_for_cold_deopt: self.warm_for_cold_deopt,
            cur_block_is_header: core::mem::replace(&mut self.cur_block_is_header, true),
            pc_to_block: core::mem::take(&mut self.pc_to_block),
            block_params: core::mem::take(&mut self.block_params),
            state: core::mem::replace(&mut self.state, init_state),
            state_ty: core::mem::replace(&mut self.state_ty, vec![TypeSet::ANY_JS; slot_count]),
            reg_known_fns: core::mem::replace(&mut self.reg_known_fns, vec![None; slot_count]),
            params: core::mem::replace(&mut self.params, params),
            param_tys: core::mem::replace(&mut self.param_tys, param_tys),
            this_param: core::mem::replace(&mut self.this_param, this_val),
            env_param: core::mem::replace(&mut self.env_param, env_val),
            env_stack_idx: self.env_stack_idx,
            vstack: core::mem::take(&mut self.vstack),
            snap: core::mem::replace(&mut self.snap, callee_snap),
            live_in: core::mem::replace(&mut self.live_in, callee_live),
            inline_depth: self.inline_depth,
            inline_frame: self.inline_frame.replace(frame),
            inline_return_bb: self.inline_return_bb.take(),
            inline_in_place: core::mem::replace(&mut self.inline_in_place, true),
            inline_ret_val: self.inline_ret_val.take(),
            inline_ret_ty: core::mem::replace(&mut self.inline_ret_ty, TypeSet::empty()),
            inline_is_ctor: core::mem::replace(&mut self.inline_is_ctor, is_ctor),
            ctor_store_slots: core::mem::replace(&mut self.ctor_store_slots, store_slots),
        };
        self.inline_depth = saved.inline_depth + 1;
        saved
    }

    fn prepare_cfg_from_vals(
        &mut self,
        reg_count: usize,
        max_arg_count: u32,
        leaders: &[u32],
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
    ) -> CalleeCfg {
        let slot_count = reg_count + 1;
        let mut pc_map = FxHashMap::default();
        let mut bp_map = FxHashMap::default();
        for &lpc in leaders {
            let bb = self.b.create_block();
            let mut ps = Vec::with_capacity(slot_count);
            for _ in 0..slot_count {
                ps.push(self.b.add_block_param(bb, Repr::Tagged, TypeSet::ANY_JS));
            }
            pc_map.insert(lpc, bb);
            bp_map.insert(bb, ps);
        }
        let undef = self.c_val(ConstVal::Undefined);
        let mut params = Vec::with_capacity(max_arg_count as usize);
        let mut param_tys = Vec::with_capacity(max_arg_count as usize);
        for i in 0..max_arg_count as usize {
            params.push(raw_args.get(i).copied().unwrap_or(undef));
            param_tys.push(raw_arg_tys.get(i).copied().unwrap_or(TypeSet::UNDEFINED));
        }
        CalleeCfg {
            params,
            param_tys,
            init_state: vec![undef; slot_count],
            pc_map,
            bp_map,
        }
    }

    fn enter_inline_frame(
        &mut self,
        counts: (usize, u32),
        callee_snap: OptSnapshot,
        callee_live: FxHashMap<u32, u128>,
        cfg: CalleeCfg,
        ctx: (
            ValueId,
            ValueId,
            InlineFrame,
            BlockId,
            bool,
            Option<FxHashMap<u32, u32>>,
        ),
    ) -> SavedCallerFrame {
        let (reg_count, max_arg_count) = counts;
        let (this_val, env_val, frame, ret_bb, is_ctor, store_slots) = ctx;
        let slot_count = reg_count + 1;
        let saved = SavedCallerFrame {
            reg_count: core::mem::replace(&mut self.reg_count, reg_count),
            max_arg_count: core::mem::replace(&mut self.max_arg_count, max_arg_count),
            pure_for_self_call: core::mem::replace(&mut self.pure_for_self_call, false),
            cur_strict: self.cur_strict,
            warm_for_cold_deopt: self.warm_for_cold_deopt,
            cur_block_is_header: core::mem::replace(&mut self.cur_block_is_header, true),
            pc_to_block: core::mem::replace(&mut self.pc_to_block, cfg.pc_map),
            block_params: core::mem::replace(&mut self.block_params, cfg.bp_map),
            state: core::mem::replace(&mut self.state, cfg.init_state),
            state_ty: core::mem::replace(&mut self.state_ty, vec![TypeSet::ANY_JS; slot_count]),
            reg_known_fns: core::mem::replace(&mut self.reg_known_fns, vec![None; slot_count]),
            params: core::mem::replace(&mut self.params, cfg.params),
            param_tys: core::mem::replace(&mut self.param_tys, cfg.param_tys),
            this_param: core::mem::replace(&mut self.this_param, this_val),
            env_param: core::mem::replace(&mut self.env_param, env_val),
            env_stack_idx: self.env_stack_idx,
            vstack: core::mem::take(&mut self.vstack),
            snap: core::mem::replace(&mut self.snap, callee_snap),
            live_in: core::mem::replace(&mut self.live_in, callee_live),
            inline_depth: self.inline_depth,
            inline_frame: self.inline_frame.replace(frame),
            inline_return_bb: self.inline_return_bb.replace(ret_bb),
            inline_in_place: core::mem::replace(&mut self.inline_in_place, false),
            inline_ret_val: self.inline_ret_val.take(),
            inline_ret_ty: core::mem::replace(&mut self.inline_ret_ty, TypeSet::empty()),
            inline_is_ctor: core::mem::replace(&mut self.inline_is_ctor, is_ctor),
            ctor_store_slots: core::mem::replace(&mut self.ctor_store_slots, store_slots),
        };
        self.inline_depth = saved.inline_depth + 1;
        saved
    }

    fn exit_inline_frame(
        &mut self,
        saved: SavedCallerFrame,
    ) -> (OptSnapshot, FxHashMap<u32, u128>) {
        let callee_snap = core::mem::replace(&mut self.snap, saved.snap);
        let callee_live = core::mem::replace(&mut self.live_in, saved.live_in);
        self.ctor_store_slots = saved.ctor_store_slots;
        self.inline_is_ctor = saved.inline_is_ctor;
        self.inline_ret_ty = saved.inline_ret_ty;
        self.inline_ret_val = saved.inline_ret_val;
        self.inline_in_place = saved.inline_in_place;
        self.inline_return_bb = saved.inline_return_bb;
        self.inline_frame = saved.inline_frame;
        self.inline_depth = saved.inline_depth;
        self.vstack = saved.vstack;
        self.env_stack_idx = saved.env_stack_idx;
        self.env_param = saved.env_param;
        self.this_param = saved.this_param;
        self.param_tys = saved.param_tys;
        self.params = saved.params;
        self.reg_known_fns = saved.reg_known_fns;
        self.state_ty = saved.state_ty;
        self.state = saved.state;
        self.block_params = saved.block_params;
        self.pc_to_block = saved.pc_to_block;
        self.cur_block_is_header = saved.cur_block_is_header;
        self.warm_for_cold_deopt = saved.warm_for_cold_deopt;
        self.cur_strict = saved.cur_strict;
        self.pure_for_self_call = saved.pure_for_self_call;
        self.max_arg_count = saved.max_arg_count;
        self.reg_count = saved.reg_count;
        (callee_snap, callee_live)
    }
}
