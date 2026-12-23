//! Zero-GC snapshot capture and readiness validation for inlined JS function callees.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_ast::scope::BindingLocatorScope;
use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::call_state;

use crate::opt::graph::{
    ScannedT2, branch_target, compute_reg_liveness, is_supported_instr, scan_for_t2,
};
use crate::opt::snapshot::{BindingMeta, IcPlan, MonoIc, OptSnapshot};
use boa_core::Context;
use boa_core::builtins::function::ThisMode;
use boa_core::object::cell::{
    cell_function_context, cell_function_direct_info, cell_function_feedback_cell,
    cell_function_inline_info, cell_function_sfi, cell_shape_ptr,
};
use boa_core::object::shape::ShapeView;
use boa_core::vm::feedback::FeedbackCell;
use boa_core::vm::opcode::Instruction;

use super::{
    CALLEE_FLAG_DYNAMIC_TOP_ENV, CALLEE_FLAG_HAS_LOOP, CALLEE_FLAG_MULTI_LOOP,
    CALLEE_FLAG_SMALL_LEAF, CALLEE_FLAG_STRICT, CALLEE_FLAG_USES_THIS, CALLEE_FLAG_WARM_DEOPT,
    CtorSnap, InlineCallee, MAX_INLINE_BYTECODE_LEN, MAX_INLINE_DEPTH, MAX_INLINE_REGISTERS,
    SMALL_LEAF_EXTRA_DEPTH, SMALL_LEAF_MAX_LEN,
};

/// Captures a zero-GC [`InlineCallee`] snapshot if `target_cell` is a small, same-realm,
/// ordinary JS function safe to inline with multi-frame `FrameState.outer` materialization.
pub(in crate::opt) fn snapshot_inline_callee(
    context: &mut Context,
    target_cell: CellPtr,
    caller_global: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> Option<InlineCallee> {
    snapshot_inline_callee_inner(
        context,
        target_cell,
        caller_global,
        depth,
        warm_for_cold_deopt,
        false,
    )
}

/// Captures a zero-GC [`InlineCallee`] snapshot for a `MONOMORPHIC_SFI` multi-closure call site
/// from a live example closure, verifying every captured binding resolves through the closure's
/// own top `ContextCell` (`FUNCTION_CONTEXT_OFFSET`) without folding single-closure constants.
pub(in crate::opt) fn snapshot_inline_callee_sfi(
    context: &mut Context,
    example_fn: CellPtr,
    caller_global: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
) -> Option<InlineCallee> {
    snapshot_inline_callee_inner(
        context,
        example_fn,
        caller_global,
        depth,
        warm_for_cold_deopt,
        true,
    )
}

fn snapshot_inline_callee_inner(
    context: &mut Context,
    target_cell: CellPtr,
    caller_global: CellPtr,
    depth: u8,
    warm_for_cold_deopt: bool,
    sfi_mode: bool,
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
    let sfi_guard = if sfi_mode {
        let sfi = cell_function_sfi(target_cell)?;
        let fn_shape = cell_shape_ptr(target_cell);
        if ShapeView::from_cell(fn_shape).is_unique() {
            return None;
        }
        Some((fn_shape, sfi))
    } else {
        None
    };
    let (env_cell, dynamic_top_env) = if let Some(idx) = single_env_idx {
        let (_, direct_clean, env_bits) = cell_function_direct_info(target_cell, Some(idx))?;
        if !direct_clean {
            return None;
        }
        let addr = RawValue::from_bits(env_bits).as_pointer_addr()?;
        let cell = CellPtr::from_addr(addr)?;
        if sfi_mode {
            // In multi-closure SFI mode, the captured scope must be each closure's own top
            // `ContextCell` (`FUNCTION_CONTEXT_OFFSET`) so each closure reads its own bindings.
            let top_ctx = cell_function_context(target_cell)?;
            if top_ctx.addr() != cell.addr() {
                return None;
            }
            (None, true)
        } else {
            (Some(cell), false)
        }
    } else {
        (None, false)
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
    let fb_cell = cell_function_feedback_cell(target_cell)
        .and_then(|fc| FeedbackCell::from_cell(fc).vector());
    if fb_cell.is_some_and(|fb| {
        (boa_core::vm::feedback::FeedbackVector::flags(fb)
            & (boa_jit_abi::feedback_flags::NO_SPECULATION
                | boa_jit_abi::feedback_flags::T2_FAILED))
            != 0
    }) {
        return None;
    }
    let has_loop = back_edges > 0;
    let has_call = scanned.decoded.iter().any(|d| match d.instr {
        Instruction::CallReg { slot, .. } => !is_fast_builtin_call_site(fb_cell, u32::from(slot)),
        _ => false,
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

    let invocation_count =
        fb_cell.map_or(0, boa_core::vm::feedback::FeedbackVector::invocation_count);
    let callee_warm = warm_for_cold_deopt || invocation_count >= 16;
    let snap = OptSnapshot::capture_with_depth_and_env(
        context,
        &code,
        fb_cell,
        depth + 1,
        callee_warm,
        env_cell,
        (!sfi_mode).then_some(target_cell),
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
        | (u8::from(callee_warm) * CALLEE_FLAG_WARM_DEOPT)
        | (u8::from(back_edges >= 2) * CALLEE_FLAG_MULTI_LOOP)
        | (u8::from(dynamic_top_env) * CALLEE_FLAG_DYNAMIC_TOP_ENV);
    Some(InlineCallee {
        reg_count: code.register_count as usize,
        max_arg_count: scanned.max_arg_count,
        bytecode_len: bytes.len(),
        invocation_count,
        flags,
        env_cell,
        sfi_guard,
        decoded: scanned.decoded,
        all_leaders: scanned.all_leaders,
        reachable: scanned.reachable,
        live_in,
        snap: Box::new(snap),
    })
}

/// Returns `true` when a `CallReg` feedback slot is monomorphically bound to a zero-overhead
/// T2-lowered builtin (`Array.prototype.push`/`pop` or `Math.*`), preserving `is_small_leaf`.
pub(super) fn is_fast_builtin_call_site(fb_cell: Option<CellPtr>, slot: u32) -> bool {
    use boa_core::native_function::{NativeFunctionObject, NativeFunctionPointer};
    use boa_core::object::cell::cell_try_downcast_ref;
    use boa_core::vm::feedback::FeedbackVector;

    let Some(fb) = fb_cell else {
        return false;
    };
    let (state, target_opt, _) = FeedbackVector::call_feedback(fb, slot);
    if state != call_state::MONOMORPHIC_FN {
        return false;
    }
    let Some(target) = target_opt else {
        return false;
    };
    let Some(fp) =
        cell_try_downcast_ref::<NativeFunctionObject>(target).and_then(|nf| nf.f.as_fn_ptr())
    else {
        return false;
    };
    let fast_fns = boa_core::builtins::hooks::hooks().fast_builtin_fns;
    let builtins: [Option<NativeFunctionPointer>; 9] = [
        fast_fns.array_push,
        fast_fns.array_pop,
        fast_fns.math_abs,
        fast_fns.math_sqrt,
        fast_fns.math_floor,
        fast_fns.math_ceil,
        fast_fns.math_trunc,
        fast_fns.math_imul,
        fast_fns.math_clz32,
    ];
    builtins
        .iter()
        .flatten()
        .any(|&b| core::ptr::fn_addr_eq(fp, b))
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
            if !is_supported_instr(&item.instr) {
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
            if !is_supported_instr(&item.instr) {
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
                            snap.builtin_dict_slots
                                .get(usize::from(ic_index))
                                .is_some_and(|v| !v.is_empty())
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
                            | MonoIc::TypedArrayLength { .. },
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
