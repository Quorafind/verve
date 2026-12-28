//! Zero-GC snapshot capture and readiness validation for inlined JS function callees.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_ast::scope::BindingLocatorScope;
use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::call_state;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::opt::graph::{
    ScannedT2, branch_target, compute_reg_liveness, instr_reg_rw, is_supported_instr,
    scan_for_inline_callee,
};
use crate::opt::snapshot::{BindingMeta, IcPlan, MonoIc, OptSnapshot};
use boa_core::Context;
use boa_core::builtins::function::ThisMode;
use boa_core::object::cell::{
    cell_function_context, cell_function_direct_info, cell_function_feedback_cell,
    cell_function_inline_info, cell_function_sfi, cell_shape_ptr,
};
use boa_core::object::shape::ShapeView;
use boa_core::vm::feedback::{FeedbackCell, FeedbackMetadata, FeedbackVector};
use boa_core::vm::opcode::Instruction;
use boa_core::vm::sfi::SharedFunctionInfo;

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
    let (env_cell, snap_env_cell, dynamic_top_env) = if let Some(idx) = single_env_idx {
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
            (None, Some(cell), true)
        } else {
            (Some(cell), Some(cell), false)
        }
    } else {
        (None, None, false)
    };

    let scanned = scan_for_inline_callee(bytes, code.strict())?;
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
    let mut fb_cell = cell_function_feedback_cell(target_cell)
        .and_then(|fc| FeedbackCell::from_cell(fc).vector());
    let has_virtual_args_cand = code.strict()
        && scanned
            .decoded
            .iter()
            .any(|d| matches!(d.instr, Instruction::CreateUnmappedArgumentsObject { .. }));
    let blocked_flags = if has_virtual_args_cand {
        // Strict functions with `arguments` fail top-level T2 (`T2_FAILED`) solely because
        // top-level compilation does not virtualize `arguments`; allow inlining unless deopt-banned.
        boa_jit_abi::feedback_flags::NO_SPECULATION
    } else {
        boa_jit_abi::feedback_flags::NO_SPECULATION | boa_jit_abi::feedback_flags::T2_FAILED
    };
    if fb_cell.is_some_and(|fb| (FeedbackVector::flags(fb) & blocked_flags) != 0) {
        return None;
    }
    if sfi_mode && let Some((_, sfi)) = sfi_guard {
        let own_invocs = fb_cell.map_or(0, FeedbackVector::invocation_count);
        if own_invocs < 8
            && let Some(rep_fb) = SharedFunctionInfo::from_cell(sfi)
                .feedback_metadata_cell()
                .and_then(FeedbackMetadata::cell_representative_fv)
            && (FeedbackVector::flags(rep_fb) & blocked_flags) == 0
            && FeedbackVector::invocation_count(rep_fb) > own_invocs
        {
            fb_cell = Some(rep_fb);
        }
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
    let live_in = compute_reg_liveness(
        &scanned.decoded,
        &scanned.all_leaders,
        code.register_count as usize,
    );
    let virtual_args = validate_virtual_args(&code, &scanned, &live_in)?;
    if !check_vstack_balanced(&scanned, virtual_args.as_ref()) {
        return None;
    }

    let invocation_count = fb_cell.map_or(0, FeedbackVector::invocation_count);
    let callee_warm =
        warm_for_cold_deopt || invocation_count >= 16 || (sfi_mode && invocation_count >= 2);
    let snap = OptSnapshot::capture_with_depth_and_env(
        context,
        &code,
        fb_cell,
        depth + 1,
        callee_warm,
        snap_env_cell,
        Some(target_cell),
        sfi_mode,
    );
    if !callee_snapshot_ready(
        &scanned,
        code.register_count as usize,
        &snap,
        callee_warm,
        virtual_args.as_ref(),
    ) {
        return None;
    }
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
        virtual_args,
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
    let builtins: [Option<NativeFunctionPointer>; 16] = [
        fast_fns.array_push,
        fast_fns.array_pop,
        fast_fns.array_is_array,
        fast_fns.regexp_test,
        fast_fns.string_starts_with,
        fast_fns.map_get,
        fast_fns.map_set,
        fast_fns.map_has,
        fast_fns.map_delete,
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

/// Validates that a strict-mode inline callee's `CreateUnmappedArgumentsObject` (if present) is
/// only read via `.length` on hot paths and escaped exclusively inside pure-prologue cold blocks,
/// returning `Some(Some((args_reg, len_read_pcs, cold_escape_blocks)))` when eligible or `None`.
fn validate_virtual_args(
    code: &boa_core::vm::CodeBlock,
    scanned: &ScannedT2,
    live_in: &FxHashMap<u32, u128>,
) -> Option<Option<(u32, FxHashSet<u32>, FxHashSet<u32>)>> {
    let mut create_info: Option<(usize, u32, u32)> = None;
    let first_end = scanned.all_leaders.get(1).copied().unwrap_or(u32::MAX);
    for (idx, d) in scanned.decoded.iter().enumerate() {
        if let Instruction::CreateUnmappedArgumentsObject { dst } = d.instr {
            if !code.strict() || d.pc >= first_end || create_info.is_some() {
                return None;
            }
            create_info = Some((idx, d.pc, u32::from(dst)));
        }
    }
    let Some((create_idx, create_pc, tmp_reg)) = create_info else {
        return Some(None);
    };
    // Boa's bytecompiler emits `CreateUnmappedArgumentsObject { dst: tmp }` immediately followed by
    // `Move { dst: local, src: tmp }` (initializing the local `"arguments"` slot and recycling `tmp`).
    let (args_reg, init_move_pc) = match scanned.decoded.get(create_idx + 1) {
        Some(next)
            if next.pc < first_end
                && matches!(
                    next.instr,
                    Instruction::Move { dst, src }
                        if u32::from(src) == tmp_reg && u32::from(dst) != tmp_reg
                ) =>
        {
            let Instruction::Move { dst, .. } = next.instr else {
                unreachable!()
            };
            (u32::from(dst), Some(next.pc))
        }
        _ => (tmp_reg, None),
    };
    let reg_count = code.register_count as usize;
    if (args_reg as usize) >= reg_count || args_reg >= 128 {
        return None;
    }
    let args_bit = 1u128 << args_reg;
    let all_live: u128 = if reg_count + 1 >= 128 {
        u128::MAX
    } else {
        (1u128 << (reg_count + 1)) - 1
    };

    let is_len_read_of = |instr: &Instruction, reg: u32| -> bool {
        match *instr {
            Instruction::GetLengthProperty { value, .. } => u32::from(value) == reg,
            Instruction::GetPropertyByName {
                value, ic_index, ..
            } => {
                u32::from(value) == reg
                    && code
                        .ic
                        .get(usize::from(ic_index))
                        .is_some_and(|s| s.as_str() == "length")
            }
            _ => false,
        }
    };
    let is_pure_prologue = |instr: &Instruction, len_pcs: &FxHashSet<u32>, pc: u32| -> bool {
        len_pcs.contains(&pc)
            || matches!(
                instr,
                Instruction::CreateUnmappedArgumentsObject { .. }
                    | Instruction::Move { .. }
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
                    | Instruction::StoreLiteral { .. }
                    | Instruction::GetArgument { .. }
                    | Instruction::This { .. }
                    | Instruction::StrictEq { .. }
                    | Instruction::StrictNotEq { .. }
                    | Instruction::GreaterThan { .. }
                    | Instruction::GreaterThanOrEq { .. }
                    | Instruction::LessThan { .. }
                    | Instruction::LessThanOrEq { .. }
                    | Instruction::Jump { .. }
                    | Instruction::JumpIfTrue { .. }
                    | Instruction::JumpIfFalse { .. }
                    | Instruction::JumpIfNotUndefined { .. }
                    | Instruction::JumpIfNullOrUndefined { .. }
                    | Instruction::JumpIfNotEqual { .. }
                    | Instruction::JumpIfNotLessThan { .. }
                    | Instruction::JumpIfNotLessThanOrEqual { .. }
                    | Instruction::JumpIfNotGreaterThan { .. }
                    | Instruction::JumpIfNotGreaterThanOrEqual { .. }
                    | Instruction::LogicalAnd { .. }
                    | Instruction::LogicalOr { .. }
                    | Instruction::LogicalNot { .. }
                    | Instruction::Coalesce { .. }
                    | Instruction::SetAccumulator { .. }
                    | Instruction::SetRegisterFromAccumulator { .. }
                    | Instruction::Return
            )
    };

    let mut len_read_pcs: FxHashSet<u32> = FxHashSet::default();
    let mut blk_preds: FxHashMap<u32, Vec<u32>> = FxHashMap::default();
    let mut blk_is_pure: FxHashMap<u32, bool> = FxHashMap::default();
    let mut blk_escapes_args: FxHashMap<u32, bool> = FxHashMap::default();
    let mut blk_uses_args_any: FxHashMap<u32, bool> = FxHashMap::default();
    for &lpc in &scanned.reachable {
        let pos = scanned.all_leaders.binary_search(&lpc).unwrap_or(0);
        let next_leader = scanned.all_leaders.get(pos + 1).copied();
        let next_bound = next_leader.unwrap_or(u32::MAX);
        let start = scanned.decoded.partition_point(|d| d.pc < lpc);
        let end = next_leader.map_or(scanned.decoded.len(), |nl| {
            scanned.decoded.partition_point(|d| d.pc < nl)
        });
        let slice = &scanned.decoded[start..end];
        let mut pure = true;
        let mut escapes = false;
        let mut uses_any = false;
        let mut succs = Vec::new();
        let mut terminated = false;
        let mut idx = 0usize;
        while idx < slice.len() {
            let item = &slice[idx];
            if item.pc >= next_bound {
                break;
            }
            let is_init_instr = item.pc == create_pc || Some(item.pc) == init_move_pc;
            if !is_init_instr {
                // Recognize `Move { dst: tmp, src: args_reg }; GetLengthProperty { value: tmp }`
                // (emitted by Boa for every `arguments.length` local binding load) when `tmp` is
                // immediately overwritten or dead after the `.length` load.
                if let Instruction::Move { dst: tmp, src } = item.instr
                    && u32::from(src) == args_reg
                    && u32::from(tmp) != args_reg
                    && let Some(next) = slice.get(idx + 1)
                    && is_len_read_of(&next.instr, u32::from(tmp))
                {
                    let tmp_bit = if (u32::from(tmp) as usize) < reg_count && u32::from(tmp) < 128 {
                        1u128 << u32::from(tmp)
                    } else {
                        0
                    };
                    let tmp_live_after = slice.get(idx + 2).is_some_and(|after| {
                        (live_in.get(&after.pc).copied().unwrap_or(u128::MAX) & tmp_bit) != 0
                    });
                    if !tmp_live_after {
                        uses_any = true;
                        len_read_pcs.insert(next.pc);
                        idx += 2;
                        continue;
                    }
                }
                let (reads, writes) = instr_reg_rw(&item.instr, reg_count, all_live);
                if (writes & args_bit) != 0 {
                    return None;
                }
                if (reads & args_bit) != 0 {
                    uses_any = true;
                    if is_len_read_of(&item.instr, args_reg) {
                        len_read_pcs.insert(item.pc);
                    } else {
                        escapes = true;
                    }
                }
            }
            if !is_pure_prologue(&item.instr, &len_read_pcs, item.pc) {
                pure = false;
            }
            if let Some(target) = branch_target(&item.instr) {
                succs.push(target);
                if !matches!(
                    item.instr,
                    Instruction::Jump { .. } | Instruction::JumpLoop { .. }
                ) && let Some(nl) = next_leader
                {
                    succs.push(nl);
                }
                terminated = true;
                break;
            }
            if matches!(
                item.instr,
                Instruction::Return
                    | Instruction::Throw { .. }
                    | Instruction::ThrowNewTypeError { .. }
            ) {
                terminated = true;
                break;
            }
            idx += 1;
        }
        if !terminated && let Some(nl) = next_leader {
            succs.push(nl);
        }
        for s in succs {
            blk_preds.entry(s).or_default().push(lpc);
        }
        blk_is_pure.insert(lpc, pure);
        blk_escapes_args.insert(lpc, escapes);
        blk_uses_args_any.insert(lpc, uses_any);
    }
    if *blk_escapes_args.get(&0).unwrap_or(&true) {
        return None;
    }

    let mut dirty: FxHashSet<u32> = FxHashSet::default();
    loop {
        let mut changed = false;
        for &lpc in &scanned.reachable {
            if dirty.contains(&lpc) {
                continue;
            }
            let pred_dirty = blk_preds
                .get(&lpc)
                .is_some_and(|ps| ps.iter().any(|p| dirty.contains(p) || !blk_is_pure[p]));
            if pred_dirty {
                dirty.insert(lpc);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut cold_escape: FxHashSet<u32> = FxHashSet::default();
    for &lpc in &scanned.reachable {
        if lpc != 0 && !dirty.contains(&lpc) && blk_escapes_args[&lpc] {
            cold_escape.insert(lpc);
        }
    }

    for &lpc in &scanned.reachable {
        if cold_escape.contains(&lpc) {
            continue;
        }
        if blk_escapes_args[&lpc] {
            return None;
        }
        if dirty.contains(&lpc) {
            if (live_in.get(&lpc).copied().unwrap_or(u128::MAX) & args_bit) != 0
                || blk_uses_args_any[&lpc]
            {
                return None;
            }
        } else if !blk_is_pure[&lpc] {
            let pos = scanned.all_leaders.binary_search(&lpc).unwrap_or(0);
            let next_bound = scanned
                .all_leaders
                .get(pos + 1)
                .copied()
                .unwrap_or(u32::MAX);
            let start = scanned.decoded.partition_point(|d| d.pc < lpc);
            let mut seen_impure = false;
            for item in &scanned.decoded[start..] {
                if item.pc >= next_bound {
                    break;
                }
                if !seen_impure && !is_pure_prologue(&item.instr, &len_read_pcs, item.pc) {
                    seen_impure = true;
                }
                if seen_impure {
                    if (live_in.get(&item.pc).copied().unwrap_or(u128::MAX) & args_bit) != 0 {
                        return None;
                    }
                    let (reads, _) = instr_reg_rw(&item.instr, reg_count, all_live);
                    if (reads & args_bit) != 0 {
                        return None;
                    }
                }
            }
        }
    }
    Some(Some((args_reg, len_read_pcs, cold_escape)))
}

/// Verifies every reachable basic block starts and ends with an empty virtual operand stack and
/// never runs a frame-state-capturing opcode while `vstack` is non-empty.
fn check_vstack_balanced(
    scanned: &ScannedT2,
    virtual_args: Option<&(u32, FxHashSet<u32>, FxHashSet<u32>)>,
) -> bool {
    for &leader_pc in &scanned.reachable {
        if virtual_args.is_some_and(|(_, _, cold)| cold.contains(&leader_pc)) {
            continue;
        }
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
            let virtual_args_ok = virtual_args.is_some()
                && leader_pc == 0
                && matches!(
                    item.instr,
                    Instruction::CreateUnmappedArgumentsObject { .. }
                );
            if !is_supported_instr(&item.instr) && !virtual_args_ok {
                if leader_pc == 0 || depth != 0 {
                    return false;
                }
                break;
            }
            match item.instr {
                Instruction::GetLocator { .. }
                | Instruction::GetNameAndLocator { .. }
                | Instruction::SetNameByLocator { .. } => return false,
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
    virtual_args: Option<&(u32, FxHashSet<u32>, FxHashSet<u32>)>,
) -> bool {
    for &leader_pc in &scanned.reachable {
        if virtual_args.is_some_and(|(_, _, cold)| cold.contains(&leader_pc)) {
            continue;
        }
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
            let virtual_args_ok = virtual_args.is_some()
                && leader_pc == 0
                && matches!(
                    item.instr,
                    Instruction::CreateUnmappedArgumentsObject { .. }
                );
            if !is_supported_instr(&item.instr) && !virtual_args_ok {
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
                Instruction::SetName { binding_index, .. } => {
                    let ok = match snap.bindings.get(usize::from(binding_index)) {
                        Some(BindingMeta::GlobalDeclarative(_)) => true,
                        Some(BindingMeta::StackDeclarative {
                            can_store: true,
                            is_lexical,
                            mutated_ctx,
                            ..
                        }) => *is_lexical || mutated_ctx.is_some(),
                        _ => false,
                    };
                    if !ok {
                        return false;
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
                    if virtual_args.is_some_and(|(_, len_pcs, _)| len_pcs.contains(&item.pc)) {
                        continue;
                    }
                    let ready = match snap.ic_entries.get(usize::from(slot)) {
                        Some(IcPlan::Poly(v) | IcPlan::MegaPoly(v)) => !v.is_empty(),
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
                        Some(IcPlan::Poly(v) | IcPlan::MegaPoly(v)) => !v.is_empty(),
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
                            MonoIc::DenseElementLoad
                            | MonoIc::TypedElementLoad(_)
                            | MonoIc::StringChar
                            | MonoIc::Unsupported,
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
