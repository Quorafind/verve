//! T2 On-Stack Replacement (OSR) MIR graph builder for hot loops (JIT v2 J7-3).
//!
//! Compiles the loop subgraph reachable from `loop_header_pc` directly into SSA MIR, loading
//! live interpreter/T1 frame registers via `Op::LoadFrameReg`. Instructions before the loop
//! header are ignored, and unsupported tail operations after the loop exit gracefully via
//! `DeoptReason::Unreached` back to T1/T0 with exact register materialization.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::collections::{BTreeSet, VecDeque};

use boa_heap::CellPtr;
use boa_mir::{
    BlockId, ConstVal, DeoptReason, FrameState, FsValue, FuncBuilder, FunctionRef, Op, Reg, Repr,
    Terminator, TypeSet, ValueId,
};
use rustc_hash::FxHashMap;

use boa_core::Context;
use boa_core::vm::CodeBlock;
use boa_core::vm::opcode::{Bytecode, Instruction};

use super::for_of::{ForOfPlan, analyze_for_of_handlers};
use super::graph::{
    BuildFailure, BuiltMir, DecodedInst, GraphCtx, MAX_T2_ARGS, MAX_T2_BYTECODE_LEN,
    MAX_T2_REGISTERS, branch_target, compute_reg_liveness_with_for_of, is_supported_instr,
};
use super::snapshot::OptSnapshot;

/// Stack buffer capacity (`u64` words) passed via `args_ptr` into OSR `T2EntryFn`:
/// `120` registers + `1` accumulator + `1` `this` + `1` `env` + `14` arguments = `137 <= 160`.
pub(crate) const OSR_BUF_LEN: usize = 160;

/// Returns `true` when `target_pc` is the back-edge target of at least one `JumpLoop` in `code`.
pub(crate) fn is_loop_header(code: &CodeBlock, target_pc: u32) -> bool {
    let bytes = &code.bytecode.bytes;
    let mut pc = 0usize;
    while pc < bytes.len() {
        let (instr, next) = code.bytecode.next_instruction(pc);
        if matches!(instr, Instruction::JumpLoop { address } if u32::from(address) == target_pc) {
            return true;
        }
        pc = next;
    }
    false
}

/// Builds a verified OSR MIR [`boa_mir::Func`] entering at `loop_header_pc`.
pub(crate) fn build_osr_mir_from_bytecode(
    context: &mut Context,
    code: &CodeBlock,
    fb_cell: Option<CellPtr>,
    loop_header_pc: u32,
    warm_for_cold_deopt: bool,
) -> Result<BuiltMir, BuildFailure> {
    let bytes = &code.bytecode.bytes;
    if loop_header_pc == 0
        || bytes.is_empty()
        || bytes.len() > MAX_T2_BYTECODE_LEN
        || code.register_count > MAX_T2_REGISTERS
    {
        return Err(BuildFailure::Unsupported);
    }

    let (decoded, mut all_leaders) = decode_all_instructions(bytes);
    if !all_leaders.contains(&loop_header_pc) {
        return Err(BuildFailure::Unsupported);
    }
    let mut entry_for_of_loop: Option<usize> = None;
    let for_of = if code.is_generator() || code.is_async() || code.is_async_generator() {
        ForOfPlan::default()
    } else if let Some(plan) = analyze_for_of_handlers(&decoded, &code.handlers) {
        if plan.loops.is_empty() {
            plan
        } else {
            // OSR enters with empty virtual iterator slots unless entering directly at the single
            // active `for-of`/`for-in` loop's `IteratorNext` header while the VM frame already
            // holds its live iterator on top of `frame.iterators`.
            let mut mid_loops = plan
                .by_get_iter
                .iter()
                .chain(plan.by_create_for_in.iter())
                .filter_map(|(&create_pc, &loop_id)| {
                    let spec = plan.loops[loop_id];
                    (loop_header_pc > create_pc && loop_header_pc <= spec.continue_pc)
                        .then_some(loop_id)
                });
            let first_mid = mid_loops.next();
            let second_mid = mid_loops.next();
            let can_use_plan = match (first_mid, second_mid) {
                (None, _) => true,
                (Some(lid), None)
                    if plan.loops[lid].loop_pc == loop_header_pc
                        && !context.vm.frame().iterators.is_empty() =>
                {
                    entry_for_of_loop = Some(lid);
                    true
                }
                _ => false,
            };
            if !can_use_plan {
                ForOfPlan::default()
            } else {
                let mut leader_set: BTreeSet<u32> = all_leaders.into_iter().collect();
                for spec in &plan.loops {
                    leader_set.insert(spec.loop_pc);
                    if let Some(entry) = spec.entry {
                        leader_set.insert(entry.after_if_pc);
                    } else {
                        leader_set.insert(spec.iter_val_pc);
                    }
                    if (spec.after_exit_pc as usize) < bytes.len() {
                        leader_set.insert(spec.after_exit_pc);
                    }
                }
                all_leaders = leader_set.into_iter().collect();
                plan
            }
        }
    } else {
        ForOfPlan::default()
    };
    let max_backedge_pc = decoded
        .iter()
        .filter_map(|d| match d.instr {
            Instruction::JumpLoop { address } if u32::from(address) == loop_header_pc => Some(d.pc),
            _ => None,
        })
        .max()
        .filter(|&p| p >= loop_header_pc)
        .ok_or(BuildFailure::Unsupported)?;
    let enclosing_loop_pc = decoded
        .iter()
        .filter_map(|d| match d.instr {
            Instruction::JumpLoop { address }
                if d.pc > max_backedge_pc && u32::from(address) < loop_header_pc =>
            {
                Some(u32::from(address))
            }
            _ => None,
        })
        .max();
    let (reachable, max_arg_count) = collect_osr_region(
        &decoded,
        &all_leaders,
        loop_header_pc,
        max_backedge_pc,
        &for_of,
    )
    .ok_or(BuildFailure::Unsupported)?;
    let has_iter_loops = !for_of.loops.is_empty();
    let has_for_of = for_of.has_for_of();
    let iter_loop_count = for_of.loop_count();
    let for_in_mask = for_of.for_in_mask;
    if has_iter_loops {
        // Ensure every reached `for-of`/`for-in` loop is strictly nested within the OSR loop body,
        // except the single active entry loop whose `IteratorNext` is `loop_header_pc`.
        for (&create_pc, &loop_id) in for_of
            .by_get_iter
            .iter()
            .chain(for_of.by_create_for_in.iter())
        {
            if entry_for_of_loop == Some(loop_id) {
                continue;
            }
            let spec = for_of.loops[loop_id];
            let loop_reached = reachable.contains(&spec.loop_pc);
            if loop_reached && (create_pc < loop_header_pc || spec.continue_pc > max_backedge_pc) {
                return Err(BuildFailure::Unsupported);
            }
        }
    } else if !code.handlers.is_empty()
        && code.handlers.iter().any(|h| {
            let h_start = u32::from(h.start);
            let h_end = u32::from(h.end);
            reachable.iter().any(|&leader| {
                let (blk, _) = block_slice(&decoded, &all_leaders, leader);
                blk.iter().any(|d| d.pc >= h_start && d.pc < h_end)
            })
        })
    {
        return Err(BuildFailure::Unsupported);
    }

    let live_in = compute_reg_liveness_with_for_of(
        &decoded,
        &all_leaders,
        code.register_count as usize,
        &for_of,
    );
    let snap = OptSnapshot::capture(context, code, fb_cell, warm_for_cold_deopt);
    let mut ctx = build_osr_ctx(
        code.register_count as usize,
        max_arg_count,
        code.strict(),
        snap,
        &reachable,
        loop_header_pc,
        warm_for_cold_deopt,
        live_in,
        for_of,
        entry_for_of_loop,
    );
    ctx.caller_has_loop = true;
    ctx.outer_bytecode_len = bytes.len();
    if bytes.len() <= super::inline::MEDIUM_CALLER_BYTECODE_LEN {
        ctx.inline_budget = super::inline::MAX_MEDIUM_CALLER_INLINE_BYTECODE;
    }
    ctx.owned_str_append_pcs = super::graph::find_owned_string_append_pcs(
        &decoded,
        &all_leaders,
        code.register_count as usize,
        &ctx.frame.snap,
        &ctx.frame.live_in,
    );
    ctx.latin1_char_reg_in = super::graph::compute_latin1_char_regs(
        &decoded,
        &all_leaders,
        code.register_count as usize,
        &ctx.frame.snap,
        loop_header_pc,
    );
    ctx.no_group0_exec_pcs = super::graph::find_no_group0_exec_pcs(
        &decoded,
        &ctx.frame.snap,
        code.register_count as usize,
    );
    emit_osr_blocks(
        &mut ctx,
        &decoded,
        &all_leaders,
        &reachable,
        loop_header_pc,
        max_backedge_pc,
    )?;
    Ok(BuiltMir {
        func: ctx.b.finish(),
        meta: super::OptCompileMeta {
            max_arg_count,
            flags: super::OptMetaFlags::default()
                .with(super::OptMetaFlags::USES_THIS, ctx.uses_this)
                .with(super::OptMetaFlags::USES_ENV_CHAIN, ctx.uses_env_chain)
                .with(
                    super::OptMetaFlags::USES_NON_STACK_ENV,
                    ctx.uses_non_stack_env,
                )
                .with(super::OptMetaFlags::USES_PARENT_ENV, ctx.uses_parent_env)
                .with(super::OptMetaFlags::PURE_READ_ONLY, ctx.is_pure_read_only)
                .with(super::OptMetaFlags::FOR_OF_HANDLERS, has_for_of),
            env_stack_idx: ctx.frame.env_stack_idx,
            global_env_len: ctx.global_env_len,
            string_consts: ctx.string_consts,
            osr_end_pc: max_backedge_pc,
            osr_enclosing_pc: enclosing_loop_pc,
            osr_entry_for_of: entry_for_of_loop.is_some(),
            iter_loop_count,
            for_in_mask,
            virtual_args: None,
        },
        expected_fn: ctx.expected_fn,
        consts: ctx.consts,
    })
}

fn decode_all_instructions(bytes: &[u8]) -> (Vec<DecodedInst>, Vec<u32>) {
    let mut decoded = Vec::new();
    let mut leader_set = BTreeSet::new();
    leader_set.insert(0u32);
    let mut pc = 0usize;
    while pc < bytes.len() {
        let (instr, next) = Bytecode::next_instruction_in(bytes, pc);
        #[allow(clippy::cast_possible_truncation)]
        let (pc_u32, next_u32) = (pc as u32, next as u32);
        if let Some(target) = branch_target(&instr) {
            leader_set.insert(target);
            if next < bytes.len() {
                leader_set.insert(next_u32);
            }
        }
        decoded.push(DecodedInst {
            pc: pc_u32,
            next_pc: next_u32,
            instr,
        });
        pc = next;
    }
    (decoded, leader_set.into_iter().collect())
}

fn block_slice<'a>(
    decoded: &'a [DecodedInst],
    all_leaders: &[u32],
    leader_pc: u32,
) -> (&'a [DecodedInst], Option<u32>) {
    let pos = all_leaders.binary_search(&leader_pc).unwrap_or(0);
    let next_leader = all_leaders.get(pos + 1).copied();
    let start = decoded.partition_point(|d| d.pc < leader_pc);
    let end = next_leader.map_or(decoded.len(), |nl| decoded.partition_point(|d| d.pc < nl));
    (&decoded[start..end], next_leader)
}

fn collect_osr_region(
    decoded: &[DecodedInst],
    all_leaders: &[u32],
    loop_header_pc: u32,
    max_backedge_pc: u32,
    for_of: &ForOfPlan,
) -> Option<(Vec<u32>, u32)> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    visited.insert(loop_header_pc);
    queue.push_back(loop_header_pc);
    let mut max_args = 0u32;

    while let Some(lpc) = queue.pop_front() {
        let (insts, next_leader) = block_slice(decoded, all_leaders, lpc);
        let mut terminated = false;
        for item in insts {
            let in_tail = item.pc > max_backedge_pc;
            if !in_tail && let Some(&loop_id) = for_of.by_loop_pc.get(&item.pc) {
                let spec = for_of.loops[loop_id];
                let body_target = spec.entry.map_or(spec.iter_val_pc, |e| e.after_if_pc);
                if visited.insert(body_target) {
                    queue.push_back(body_target);
                }
                if all_leaders.binary_search(&spec.after_exit_pc).is_ok()
                    && visited.insert(spec.after_exit_pc)
                {
                    queue.push_back(spec.after_exit_pc);
                }
                terminated = true;
                break;
            }
            if !(is_supported_instr(&item.instr) || (!in_tail && for_of.is_managed_pc(item.pc)))
                || matches!(item.instr, Instruction::JumpTable { .. })
                || (in_tail
                    && matches!(
                        item.instr,
                        Instruction::CallReg { .. } | Instruction::ConstructReg { .. }
                    ))
            {
                terminated = true;
                break;
            }
            if let Instruction::GetArgument { index, .. } = item.instr {
                let idx = u32::from(index);
                if idx >= MAX_T2_ARGS {
                    return None;
                }
                max_args = max_args.max(idx + 1);
            }
            if let Instruction::JumpLoop { address } = item.instr
                && in_tail
                && u32::from(address) < loop_header_pc
            {
                terminated = true;
                break;
            }
            if let Some(target) = branch_target(&item.instr) {
                if visited.insert(target) {
                    queue.push_back(target);
                }
                if !matches!(
                    item.instr,
                    Instruction::Jump { .. } | Instruction::JumpLoop { .. }
                ) && let Some(nl) = next_leader
                    && visited.insert(nl)
                {
                    queue.push_back(nl);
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
        }
        if !terminated
            && let Some(nl) = next_leader
            && visited.insert(nl)
        {
            queue.push_back(nl);
        }
    }

    Some((visited.into_iter().collect(), max_args))
}

#[allow(clippy::too_many_arguments)]
fn build_osr_ctx(
    reg_count: usize,
    max_arg_count: u32,
    is_strict: bool,
    snap: OptSnapshot,
    reachable_leaders: &[u32],
    loop_header_pc: u32,
    warm_for_cold_deopt: bool,
    live_in: FxHashMap<u32, u128>,
    for_of: ForOfPlan,
    entry_for_of_loop: Option<usize>,
) -> GraphCtx {
    let mut b = FuncBuilder::new();
    let entry_block = b.entry_block();
    let mut pc_to_block = FxHashMap::default();
    let mut block_params = FxHashMap::default();
    let base_slots = reg_count + 1;
    let extra_slots = for_of.extra_slots();
    let slot_count = base_slots + extra_slots;

    for &pc in reachable_leaders {
        let bb = b.create_block();
        let mut ps = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            ps.push(b.add_block_param(bb, Repr::Tagged, TypeSet::ANY_JS));
        }
        pc_to_block.insert(pc, bb);
        block_params.insert(bb, ps);
    }

    b.switch_to_block(entry_block);
    let mut loaded_state = Vec::with_capacity(slot_count);
    for i in 0..base_slots {
        #[allow(clippy::cast_possible_truncation)]
        loaded_state.push(b.emit_val(Op::LoadFrameReg(Reg::new(i as u16)), None));
    }
    if extra_slots > 0 {
        let undef = b.emit_val(Op::Const(ConstVal::Undefined), None);
        for _ in 0..extra_slots {
            loaded_state.push(undef);
        }
    }
    #[allow(clippy::cast_possible_truncation)]
    let this_param = b.emit_val(Op::LoadFrameReg(Reg::new(base_slots as u16)), None);
    #[allow(clippy::cast_possible_truncation)]
    let env_param = b.emit_val(Op::LoadFrameReg(Reg::new((base_slots + 1) as u16)), None);
    let mut params = Vec::with_capacity(max_arg_count as usize);
    for i in 0..max_arg_count as usize {
        #[allow(clippy::cast_possible_truncation)]
        let r = Reg::new((base_slots + 2 + i) as u16);
        params.push(b.emit_val(Op::LoadFrameReg(r), None));
    }
    let mut entry_iter_idx_slot: Option<usize> = None;
    if let Some(entry_lid) = entry_for_of_loop {
        #[allow(clippy::cast_possible_truncation)]
        let r = Reg::new((base_slots + 2 + max_arg_count as usize) as u16);
        let neg_slot = b.emit_val(Op::LoadFrameReg(r), None);
        let spec = for_of.loops[entry_lid];
        let idx_slot = base_slots + spec.slot_offset + if spec.is_for_in { 2 } else { 1 };
        if idx_slot < loaded_state.len() {
            loaded_state[idx_slot] = neg_slot;
            entry_iter_idx_slot = Some(idx_slot);
        }
    }

    let live_at_header = live_in.get(&loop_header_pc).copied().unwrap_or(u128::MAX);
    let entry_registers = loaded_state
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            if i < base_slots {
                if i < 128 && ((live_at_header >> i) & 1) != 0 {
                    FsValue::Value(v)
                } else {
                    FsValue::OptimizedOut
                }
            } else if entry_iter_idx_slot == Some(i) {
                FsValue::Value(v)
            } else {
                FsValue::OptimizedOut
            }
        })
        .collect();
    let entry_fs = b.create_frame_state(FrameState {
        function: FunctionRef::new(0),
        bytecode_offset: loop_header_pc,
        outer: None,
        this: FsValue::Undefined,
        args: Vec::new(),
        registers: entry_registers,
        context: FsValue::Undefined,
        after_call: None,
    });

    let header_bb = pc_to_block[&loop_header_pc];
    b.set_osr_entry(header_bb, loop_header_pc);
    b.set_osr_entry_fs(entry_fs);
    b.terminate(Terminator::Jump {
        target: header_bb,
        args: loaded_state.clone(),
    });

    GraphCtx::from_osr_parts(
        b,
        reg_count,
        max_arg_count,
        is_strict,
        snap,
        pc_to_block,
        block_params,
        loaded_state,
        params,
        this_param,
        env_param,
        warm_for_cold_deopt,
        live_in,
        for_of,
    )
}

fn emit_osr_blocks(
    ctx: &mut GraphCtx,
    decoded: &[DecodedInst],
    all_leaders: &[u32],
    reachable_leaders: &[u32],
    loop_header_pc: u32,
    max_backedge_pc: u32,
) -> Result<(), BuildFailure> {
    for &leader_pc in reachable_leaders {
        let bb: BlockId = ctx.frame.pc_to_block[&leader_pc];
        ctx.b.switch_to_block(bb);
        ctx.frame.cur_block_is_header = leader_pc == loop_header_pc;
        ctx.frame.state = ctx.frame.block_params[&bb].clone();
        ctx.frame.state_ty.fill(TypeSet::ANY_JS);
        ctx.seed_block_latin1_chars(leader_pc);
        for slot in &mut ctx.frame.reg_known_fns {
            *slot = None;
        }
        ctx.frame.pending_poly_method = None;
        ctx.in_osr_tail = false;
        ctx.frame.vstack.clear();
        ctx.frame.binding_stack.clear();
        ctx.deferred_typeof = None;
        ctx.recent_typeof_fs = None;
        ctx.fresh_nursery_objs.clear();

        let (insts, next_leader) = block_slice(decoded, all_leaders, leader_pc);
        let mut terminated = false;
        for (idx, item) in insts.iter().enumerate() {
            if terminated {
                break;
            }
            let in_tail = item.pc > max_backedge_pc;
            let unfollowed_tail_loop = in_tail
                && matches!(
                    item.instr,
                    Instruction::JumpLoop { address }
                        if !ctx.frame.pc_to_block.contains_key(&u32::from(address))
                );
            let force_tail_deopt = !(is_supported_instr(&item.instr)
                || (!in_tail && ctx.for_of.is_managed_pc(item.pc)))
                || matches!(item.instr, Instruction::JumpTable { .. })
                || (in_tail
                    && matches!(
                        item.instr,
                        Instruction::CallReg { .. } | Instruction::ConstructReg { .. }
                    ))
                || unfollowed_tail_loop;
            if force_tail_deopt {
                if ctx.deferred_typeof.is_some() {
                    ctx.flush_deferred_typeof();
                }
                if !in_tail || ctx.frame.pending_poly_method.is_some() {
                    return Err(BuildFailure::Unsupported);
                }
                let fs = ctx.frame_state(item.pc).ok_or(BuildFailure::Unsupported)?;
                ctx.b.terminate(Terminator::Deopt {
                    fs,
                    reason: DeoptReason::Unreached,
                });
                terminated = true;
                break;
            }
            if ctx.deferred_typeof.is_some() && !ctx.can_keep_deferred_typeof(&item.instr) {
                ctx.flush_deferred_typeof();
            }
            if !ctx.fresh_nursery_objs.is_empty()
                && !matches!(
                    item.instr,
                    Instruction::InitInObjectSlot { .. }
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
                )
            {
                ctx.fresh_nursery_objs.clear();
            }
            let saved_warm = ctx.frame.warm_for_cold_deopt;
            let (prev_insts, prev_blocks) = (ctx.b.inst_count(), ctx.b.block_count());
            ctx.in_osr_tail = in_tail;
            if in_tail {
                // Force uninitialized tail ICs to return `NeedsFeedback` so they emit
                // `DeoptReason::Unreached` instead of `GuardFail` (preserving `osr_code` on exit).
                ctx.frame.warm_for_cold_deopt = false;
            }
            let emit_res = ctx.emit_instr(&item.instr, item.pc, item.next_pc, &insts[idx + 1..]);
            ctx.frame.warm_for_cold_deopt = saved_warm;
            ctx.in_osr_tail = false;
            match emit_res {
                Ok(done) => terminated = done,
                Err(BuildFailure::Unsupported | BuildFailure::NeedsFeedback)
                    if in_tail
                        && ctx.b.inst_count() == prev_insts
                        && ctx.b.block_count() == prev_blocks
                        && ctx.frame.vstack.is_empty()
                        && ctx.frame.pending_poly_method.is_none() =>
                {
                    let fs = ctx.frame_state(item.pc).ok_or(BuildFailure::Unsupported)?;
                    ctx.b.terminate(Terminator::Deopt {
                        fs,
                        reason: DeoptReason::Unreached,
                    });
                    terminated = true;
                    break;
                }
                Err(err) => return Err(err),
            }
        }

        if !ctx.frame.vstack.is_empty()
            || !ctx.frame.binding_stack.is_empty()
            || ctx.frame.pending_poly_method.is_some()
        {
            return Err(BuildFailure::Unsupported);
        }
        if !terminated {
            if let Some(nl) = next_leader
                && let Some(&target) = ctx.frame.pc_to_block.get(&nl)
            {
                ctx.b.terminate(Terminator::Jump {
                    target,
                    args: ctx.frame.state.clone(),
                });
            } else {
                let accum: ValueId = ctx.frame.state[ctx.frame.reg_count];
                ctx.b.terminate(Terminator::Return(accum));
            }
        }
    }
    Ok(())
}
