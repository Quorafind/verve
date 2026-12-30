//! Backward register liveness, owned string-append, and Latin-1 char dataflow analyses.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::collections::VecDeque;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::opt::for_of::ForOfPlan;
use crate::opt::snapshot::{IcPlan, MonoIc, OptSnapshot};
use boa_core::vm::opcode::{Instruction, RegisterOperand};

use super::{
    DecodedInst, NumBin, as_bit_op, as_cmp_op, as_fused_jump, as_num_bin, branch_target,
    is_supported_instr,
};

/// Computes conservative backward virtual-register liveness (`live_in[pc]`) across all basic
/// blocks so `FrameState`s mark dead slots `FsValue::OptimizedOut`, unlocking loop-local SRA and
/// reducing loop block-parameter pressure.
pub(in crate::opt) fn compute_reg_liveness(
    decoded: &[DecodedInst],
    all_leaders: &[u32],
    reg_count: usize,
) -> FxHashMap<u32, u128> {
    compute_reg_liveness_with_for_of(decoded, all_leaders, reg_count, &ForOfPlan::default())
}

pub(in crate::opt) fn compute_reg_liveness_with_for_of(
    decoded: &[DecodedInst],
    all_leaders: &[u32],
    reg_count: usize,
    for_of: &ForOfPlan,
) -> FxHashMap<u32, u128> {
    let slot_count = reg_count + 1;
    let all_live: u128 = if slot_count >= 128 {
        u128::MAX
    } else {
        (1u128 << slot_count) - 1
    };
    let n_blocks = all_leaders.len();
    let mut leader_idx: FxHashMap<u32, usize> = FxHashMap::default();
    for (i, &lpc) in all_leaders.iter().enumerate() {
        leader_idx.insert(lpc, i);
    }

    // Precompute per-block instruction ranges, (gen, kill) summaries, and `(succ, edge_kill)` edges.
    let mut block_ranges = Vec::with_capacity(n_blocks);
    let mut block_succs: Vec<Vec<(usize, u128)>> = Vec::with_capacity(n_blocks);
    let mut block_gen = vec![0u128; n_blocks];
    let mut block_kill = vec![0u128; n_blocks];

    for (bi, &lpc) in all_leaders.iter().enumerate() {
        let next_leader = all_leaders.get(bi + 1).copied();
        let start = decoded.partition_point(|d| d.pc < lpc);
        let end = next_leader.map_or(decoded.len(), |nl| decoded.partition_point(|d| d.pc < nl));
        block_ranges.push((start, end));

        let mut succs: Vec<(usize, u128)> = Vec::new();
        let mut use_mask = 0u128;
        let mut kill = 0u128;
        let mut terminated = false;
        let mut truncated = false;
        for item in &decoded[start..end] {
            if let Some(&loop_id) = for_of.by_loop_pc.get(&item.pc) {
                let spec = for_of.loops[loop_id];
                let (body_target, body_edge_kill) = match spec.entry {
                    Some(e) => (
                        e.after_if_pc,
                        reg_bit(e.key_local, reg_count) | reg_bit(e.val_local, reg_count),
                    ),
                    None => (spec.iter_val_pc, reg_bit(spec.val_reg, reg_count)),
                };
                if let Some(&ti) = leader_idx.get(&body_target) {
                    succs.push((ti, body_edge_kill));
                } else {
                    use_mask |= all_live & !kill;
                }
                if let Some(&ei) = leader_idx.get(&spec.after_exit_pc) {
                    succs.push((ei, 0));
                } else {
                    let acc = 1u128 << reg_count;
                    use_mask |= acc & !kill;
                }
                terminated = true;
                break;
            }
            if !is_liveness_transparent(&item.instr) {
                // Cold truncation to `Deopt(Unreached)` conservatively preserves all slots.
                use_mask |= all_live & !kill;
                truncated = true;
                terminated = true;
                break;
            }
            let (r, w) = instr_reg_rw(&item.instr, reg_count, all_live);
            use_mask |= r & !kill;
            kill |= w;
            if let Instruction::JumpTable { ref addresses, .. } = item.instr {
                for &addr in addresses {
                    let target = u32::from(addr);
                    if let Some(&ti) = leader_idx.get(&target) {
                        succs.push((ti, 0));
                    } else {
                        use_mask |= all_live & !kill;
                    }
                }
                if let Some(nl) = next_leader
                    && let Some(&ni) = leader_idx.get(&nl)
                {
                    succs.push((ni, 0));
                } else {
                    let acc = 1u128 << reg_count;
                    use_mask |= acc & !kill;
                }
                terminated = true;
                break;
            }
            if let Some(target) = branch_target(&item.instr) {
                if let Some(&ti) = leader_idx.get(&target) {
                    succs.push((ti, 0));
                } else {
                    use_mask |= all_live & !kill;
                }
                if !matches!(
                    item.instr,
                    Instruction::Jump { .. } | Instruction::JumpLoop { .. }
                ) && let Some(nl) = next_leader
                    && let Some(&ni) = leader_idx.get(&nl)
                {
                    succs.push((ni, 0));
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
        if !terminated && !truncated {
            if let Some(nl) = next_leader
                && let Some(&ni) = leader_idx.get(&nl)
            {
                succs.push((ni, 0));
            } else {
                // Implicit function exit reads accumulator.
                let acc = 1u128 << reg_count;
                use_mask |= acc & !kill;
            }
        }
        block_succs.push(succs);
        block_gen[bi] = use_mask;
        block_kill[bi] = kill;
    }

    let mut block_live_in = vec![0u128; n_blocks];
    let mut block_live_out = vec![0u128; n_blocks];
    loop {
        let mut changed = false;
        for bi in (0..n_blocks).rev() {
            let mut out = 0u128;
            for &(si, edge_kill) in &block_succs[bi] {
                out |= block_live_in[si] & !edge_kill;
            }
            let new_in = block_gen[bi] | (out & !block_kill[bi]);
            if new_in != block_live_in[bi] || out != block_live_out[bi] {
                block_live_in[bi] = new_in;
                block_live_out[bi] = out;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut live_in: FxHashMap<u32, u128> = FxHashMap::default();
    for bi in 0..n_blocks {
        let (start, end) = block_ranges[bi];
        let mut eff_end = end;
        let mut live = block_live_out[bi];
        let mut for_of_done_pc = None;
        for (offset, item) in decoded[start..end].iter().enumerate() {
            if let Some(&loop_id) = for_of.by_loop_pc.get(&item.pc) {
                let spec = for_of.loops[loop_id];
                for_of_done_pc = Some(spec.done_pc);
                eff_end = start + offset + 1;
                break;
            }
            if !is_liveness_transparent(&item.instr) {
                live_in.insert(item.pc, all_live);
                live = all_live;
                eff_end = start + offset;
                break;
            }
            if branch_target(&item.instr).is_some()
                || matches!(
                    item.instr,
                    Instruction::Return
                        | Instruction::Throw { .. }
                        | Instruction::ThrowNewTypeError { .. }
                        | Instruction::JumpTable { .. }
                )
            {
                eff_end = start + offset + 1;
                break;
            }
        }
        if let Some(dpc) = for_of_done_pc {
            live_in.insert(dpc, live);
        }
        for item in decoded[start..eff_end].iter().rev() {
            let (r, w) = instr_reg_rw(&item.instr, reg_count, all_live);
            live = (live & !w) | r;
            live_in.insert(item.pc, live);
        }
    }
    live_in
}

/// Conservatively identifies local virtual registers (`0..reg_count.min(128)`) that are
/// initialized exclusively from a string literal and accumulated via `r = r + rhs` (`rhs != r`)
/// with zero reads or aliases anywhere before the end of every loop containing that accumulation.
///
/// Such registers are provably unaliased inside the T2 frame when executing `r = r + rhs`, so
/// `rt_t2_string_append_owned` can safely mutate a `refcount == 1` `RopeString` buffer in place.
/// Identifies `Add` instruction PCs whose left-hand accumulator is proven to be a uniquely-owned
/// local string (`let s = <str_lit>; loop { s += rhs; }`) that is never aliased before its
/// accumulation loop ends.
///
/// Recognizes both direct self-adds (`Add(acc, acc, rhs)`) and Boa's standard local compound
/// assignment sequence (`Move(tmp, acc); <rhs>; Add(tmp, tmp, rhs); Move(acc, tmp)` with `tmp`
/// dead immediately after the write-back).
pub(in crate::opt) fn find_owned_string_append_pcs(
    decoded: &[DecodedInst],
    all_leaders: &[u32],
    reg_count: usize,
    snap: &OptSnapshot,
    live_in: &FxHashMap<u32, u128>,
) -> FxHashSet<u32> {
    let n = reg_count.min(128);
    let all_live = if n >= 127 {
        u128::MAX
    } else {
        (1u128 << (n + 1)) - 1
    };
    let leader_set: FxHashSet<u32> = all_leaders.iter().copied().collect();

    // Map instruction index -> (acc_reg, add_pc, is_pattern_b_load_idx, pattern_b_store_idx).
    let mut acc_add_pcs: Vec<Vec<u32>> = vec![Vec::new(); n];
    let mut allowed_acc_write_idx = FxHashSet::default();
    let mut allowed_acc_read_idx = FxHashSet::default();
    let mut self_add_min_pc = [u32::MAX; 128];
    let mut self_add_max_pc = [0u32; 128];

    let is_reg_dead_from = |start_idx: usize, rbit: u128| -> bool {
        for cur in &decoded[start_idx..] {
            if leader_set.contains(&cur.pc) {
                let live = live_in.get(&cur.pc).copied().unwrap_or(all_live);
                return (live & rbit) == 0;
            }
            let (r, w) = instr_reg_rw(&cur.instr, reg_count, all_live);
            if (r & rbit) != 0 {
                return false;
            }
            if (w & rbit) != 0 {
                return true;
            }
            if matches!(
                cur.instr,
                Instruction::Return | Instruction::Throw { .. } | Instruction::ReThrow
            ) {
                return true;
            }
            if let Some(target) = branch_target(&cur.instr) {
                let t_live = live_in.get(&target).copied().unwrap_or(all_live);
                if (t_live & rbit) != 0 {
                    return false;
                }
                if matches!(
                    cur.instr,
                    Instruction::Jump { .. } | Instruction::JumpLoop { .. }
                ) {
                    return true;
                }
            }
        }
        true
    };

    for (i, item) in decoded.iter().enumerate() {
        let Some((NumBin::Add, (dst, lhs, rhs, _))) = as_num_bin(&item.instr) else {
            continue;
        };
        let (dst_i, lhs_i, rhs_i) = (usize::from(dst), usize::from(lhs), usize::from(rhs));
        if dst_i != lhs_i || rhs_i == lhs_i || dst_i >= n {
            continue;
        }
        // Pattern B: `Move(tmp, acc); <rhs>; Add(tmp, tmp, rhs); Move(acc, tmp)`.
        if let Some(next) = decoded.get(i + 1)
            && !leader_set.contains(&item.pc)
            && !leader_set.contains(&next.pc)
            && let Instruction::Move {
                dst: wb_dst,
                src: wb_src,
            } = next.instr
            && usize::from(wb_src) == dst_i
            && usize::from(wb_dst) != dst_i
            && usize::from(wb_dst) < n
        {
            let acc_i = usize::from(wb_dst);
            let tmp_bit = 1u128 << dst_i;
            let acc_bit = 1u128 << acc_i;
            let tmp_dead_after = is_reg_dead_from(i + 2, tmp_bit);
            if tmp_dead_after && rhs_i != acc_i {
                let mut found_load = None;
                let mut k = i;
                while k > 0 {
                    k -= 1;
                    let prev = &decoded[k];
                    if let Instruction::Move {
                        dst: ld_dst,
                        src: ld_src,
                    } = prev.instr
                        && usize::from(ld_dst) == dst_i
                        && usize::from(ld_src) == acc_i
                    {
                        found_load = Some(k);
                        break;
                    }
                    if leader_set.contains(&prev.pc)
                        || branch_target(&prev.instr).is_some()
                        || matches!(
                            prev.instr,
                            Instruction::Call { .. }
                                | Instruction::CallSpread
                                | Instruction::CallEval { .. }
                                | Instruction::CallEvalSpread { .. }
                                | Instruction::New { .. }
                                | Instruction::NewSpread
                                | Instruction::Return
                                | Instruction::Throw { .. }
                                | Instruction::ReThrow
                        )
                    {
                        break;
                    }
                    let (r, w) = instr_reg_rw(&prev.instr, reg_count, all_live);
                    if ((r | w) & (tmp_bit | acc_bit)) != 0 {
                        break;
                    }
                }
                if let Some(ld_idx) = found_load {
                    acc_add_pcs[acc_i].push(item.pc);
                    allowed_acc_read_idx.insert((acc_i, ld_idx));
                    allowed_acc_write_idx.insert((acc_i, i + 1));
                    self_add_min_pc[acc_i] = self_add_min_pc[acc_i].min(decoded[ld_idx].pc);
                    self_add_max_pc[acc_i] = self_add_max_pc[acc_i].max(next.pc);
                    continue;
                }
            }
        }
        // Pattern A: direct `Add(acc, acc, rhs)`.
        acc_add_pcs[dst_i].push(item.pc);
        allowed_acc_read_idx.insert((dst_i, i));
        allowed_acc_write_idx.insert((dst_i, i));
        self_add_min_pc[dst_i] = self_add_min_pc[dst_i].min(item.pc);
        self_add_max_pc[dst_i] = self_add_max_pc[dst_i].max(item.pc);
    }

    let is_str_lit_store = |instr: &Instruction, reg: RegisterOperand| -> bool {
        matches!(
            *instr,
            Instruction::StoreLiteral { dst, index }
                if usize::from(dst) == usize::from(reg)
                    && snap
                        .string_literals
                        .get(usize::from(index))
                        .and_then(Option::as_ref)
                        .is_some()
        )
    };

    // Straight-line entry prologue end: instructions strictly before the first branch or
    // non-zero basic-block leader execute unconditionally once before any loop or merge.
    let mut entry_end_pc = u32::MAX;
    for item in decoded {
        if item.pc > 0 && leader_set.contains(&item.pc) {
            entry_end_pc = item.pc;
            break;
        }
        if branch_target(&item.instr).is_some()
            || matches!(
                item.instr,
                Instruction::Return | Instruction::Throw { .. } | Instruction::ReThrow
            )
        {
            entry_end_pc = item.next_pc;
            break;
        }
    }

    let mut str_lit_init = 0u128;
    let mut init_pc = [0u32; 128];
    let mut bad_def = 0u128;
    for (i, item) in decoded.iter().enumerate() {
        if let Instruction::StoreLiteral { dst, index } = item.instr {
            let dst_i = usize::from(dst);
            let b = reg_bit(dst, reg_count);
            if snap
                .string_literals
                .get(usize::from(index))
                .and_then(Option::as_ref)
                .is_some()
            {
                if dst_i < n && item.pc < entry_end_pc {
                    // Entry-prologue literal initialization kills any earlier prologue temp reuse
                    // (e.g. `GetArgument` borrowing the same register before `let out = ""`).
                    bad_def &= !b;
                    init_pc[dst_i] = item.pc;
                }
                str_lit_init |= b;
            } else {
                bad_def |= b;
            }
            continue;
        }
        if let Instruction::Move { dst, src } = item.instr {
            let dst_i = usize::from(dst);
            if dst_i < n {
                if allowed_acc_write_idx.contains(&(dst_i, i)) {
                    continue;
                }
                if i > 0
                    && !leader_set.contains(&item.pc)
                    && is_str_lit_store(&decoded[i - 1].instr, src)
                {
                    let b = 1u128 << dst_i;
                    if item.pc < entry_end_pc {
                        bad_def &= !b;
                        init_pc[dst_i] = item.pc;
                    }
                    str_lit_init |= b;
                    continue;
                }
            }
        }
        let (_, writes) = instr_reg_rw(&item.instr, reg_count, all_live);
        for acc_i in 0..n {
            let bit = 1u128 << acc_i;
            if (writes & bit) != 0 && !allowed_acc_write_idx.contains(&(acc_i, i)) {
                bad_def |= bit;
            }
        }
    }

    let candidates = str_lit_init & !bad_def;
    if candidates == 0 {
        return FxHashSet::default();
    }

    let mut win_end = self_add_max_pc;
    for item in decoded {
        if let Some(target) = branch_target(&item.instr)
            && target <= item.pc
        {
            for idx in 0..n {
                if ((candidates >> idx) & 1) != 0
                    && self_add_min_pc[idx] != u32::MAX
                    && target <= self_add_max_pc[idx]
                    && item.pc >= self_add_min_pc[idx]
                {
                    win_end[idx] = win_end[idx].max(item.pc);
                }
            }
        }
    }

    let mut out = FxHashSet::default();
    for idx in 0..n {
        if ((candidates >> idx) & 1) == 0 || acc_add_pcs[idx].is_empty() {
            continue;
        }
        let bit = 1u128 << idx;
        let start_pc = init_pc[idx];
        let end_pc = win_end[idx];
        let mut aliased = false;
        for (i, item) in decoded.iter().enumerate() {
            if item.pc < start_pc {
                continue;
            }
            if item.pc > end_pc {
                break;
            }
            if allowed_acc_read_idx.contains(&(idx, i)) {
                continue;
            }
            let (reads, _) = instr_reg_rw(&item.instr, reg_count, all_live);
            if (reads & bit) != 0 {
                aliased = true;
                break;
            }
        }
        if !aliased {
            out.extend(acc_add_pcs[idx].iter().copied());
        }
    }
    out
}

pub(in crate::opt) fn reg_bit(r: RegisterOperand, reg_count: usize) -> u128 {
    let idx = usize::from(r);
    if idx < reg_count && idx < 128 {
        1u128 << idx
    } else {
        0
    }
}

pub(in crate::opt) fn instr_reg_rw(
    instr: &Instruction,
    reg_count: usize,
    all_live: u128,
) -> (u128, u128) {
    let rb = |r: RegisterOperand| reg_bit(r, reg_count);
    let acc = 1u128 << reg_count;
    if let Some((_, (dst, lhs, rhs, _))) = as_num_bin(instr) {
        return (rb(lhs) | rb(rhs), rb(dst));
    }
    if let Some((_, (dst, lhs, rhs, _))) = as_bit_op(instr) {
        return (rb(lhs) | rb(rhs), rb(dst));
    }
    if let Some((_, (dst, lhs, rhs, _))) = as_cmp_op(instr) {
        return (rb(lhs) | rb(rhs), rb(dst));
    }
    if let Some((_, _, lhs, rhs, _)) = as_fused_jump(instr) {
        return (rb(lhs) | rb(rhs), 0);
    }
    match *instr {
        Instruction::Move { dst, src }
        | Instruction::Inc { dst, src }
        | Instruction::Dec { dst, src } => (rb(src), rb(dst)),
        Instruction::StoreUndefined { dst }
        | Instruction::StoreNull { dst }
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
        | Instruction::StoreRegexp { dst, .. }
        | Instruction::GetArgument { dst, .. }
        | Instruction::This { dst }
        | Instruction::GetFunctionObject {
            function_object: dst,
        }
        | Instruction::GetName { dst, .. }
        | Instruction::GetNameAndLocator { dst, .. }
        | Instruction::GetNameGlobal { dst, .. }
        | Instruction::StoreEmptyObject { dst }
        | Instruction::StoreObjectLiteral { dst, .. }
        | Instruction::StoreNewArray { dst }
        | Instruction::StoreArrayLiteral { dst, .. }
        | Instruction::CreateUnmappedArgumentsObject { dst }
        | Instruction::PopIntoRegister { dst }
        | Instruction::IteratorDone { dst }
        | Instruction::IteratorValue { dst } => (0, rb(dst)),
        Instruction::IteratorEntry { key, value, fast } => (0, rb(key) | rb(value) | rb(fast)),
        Instruction::IteratorReturn { value, called } => (0, rb(value) | rb(called)),
        Instruction::PushValueToArray { value, array } => (rb(value) | rb(array), 0),
        Instruction::SetAccumulator { src } => (rb(src), acc),
        Instruction::SetRegisterFromAccumulator { dst } => (acc, rb(dst)),
        Instruction::PushFromRegister { src }
        | Instruction::ValueNotNullOrUndefined { src }
        | Instruction::SetName { src, .. }
        | Instruction::SetNameByLocator { src }
        | Instruction::PutLexicalValue { src, .. }
        | Instruction::GetIterator { src }
        | Instruction::CreateForInIterator { src }
        | Instruction::Throw { src } => (rb(src), 0),
        Instruction::Pop
        | Instruction::GetLocator { .. }
        | Instruction::Jump { .. }
        | Instruction::JumpLoop { .. }
        | Instruction::IteratorNext
        | Instruction::DefVar { .. }
        | Instruction::ThrowNewTypeError { .. } => (0, 0),
        Instruction::CheckReturn | Instruction::Return => (acc, 0),
        Instruction::GetPropertyByName { dst, value, .. }
        | Instruction::GetLengthProperty { dst, value, .. } => (rb(value), rb(dst)),
        Instruction::GetPropertyByNameWithThis {
            dst,
            receiver,
            value,
            ..
        } => (rb(receiver) | rb(value), rb(dst)),
        Instruction::SetPropertyByName { value, object, .. }
        | Instruction::InitInObjectSlot { object, value, .. } => (rb(value) | rb(object), 0),
        Instruction::GetPropertyByValue {
            dst,
            key,
            receiver,
            object,
            ..
        }
        | Instruction::GetPropertyByValuePush {
            dst,
            key,
            receiver,
            object,
            ..
        } => (rb(key) | rb(receiver) | rb(object), rb(dst)),
        Instruction::SetPropertyByValue {
            value,
            key,
            receiver,
            object,
            ..
        } => (rb(value) | rb(key) | rb(receiver) | rb(object), 0),
        Instruction::CallReg {
            dst,
            this,
            func,
            args_start,
            argument_count,
            ..
        } => {
            let mut reads = rb(this) | rb(func);
            let start = usize::from(args_start);
            let argc = usize::from(argument_count);
            for i in 0..argc {
                let idx = start + i;
                if idx < reg_count && idx < 128 {
                    reads |= 1u128 << idx;
                }
            }
            (reads, rb(dst))
        }
        Instruction::ConstructReg {
            dst,
            func,
            args_start,
            argument_count,
            ..
        } => {
            let mut reads = rb(func);
            let start = usize::from(args_start);
            let argc = usize::from(argument_count);
            for i in 0..argc {
                let idx = start + i;
                if idx < reg_count && idx < 128 {
                    reads |= 1u128 << idx;
                }
            }
            (reads, rb(dst))
        }
        Instruction::Neg { value }
        | Instruction::BitNot { value }
        | Instruction::LogicalNot { value }
        | Instruction::TypeOf { value }
        | Instruction::GetHomeObject { function: value }
        | Instruction::IsObject { value }
        | Instruction::GetPrototype { object: value } => (rb(value), rb(value)),
        Instruction::In { dst, lhs, rhs } | Instruction::InstanceOf { dst, lhs, rhs } => {
            (rb(lhs) | rb(rhs), rb(dst))
        }
        Instruction::JumpIfTrue { value, .. }
        | Instruction::JumpIfFalse { value, .. }
        | Instruction::JumpIfNotUndefined { value, .. }
        | Instruction::JumpIfNullOrUndefined { value, .. }
        | Instruction::LogicalAnd { value, .. }
        | Instruction::LogicalOr { value, .. }
        | Instruction::Coalesce { value, .. } => (rb(value), 0),
        Instruction::JumpIfNotEqual { lhs, rhs, .. } => (rb(lhs) | rb(rhs), 0),
        Instruction::JumpTable { index, .. } => (rb(RegisterOperand::from(index)), 0),
        Instruction::Case {
            value, condition, ..
        } => (rb(value) | rb(condition), 0),
        Instruction::ConcatToString { dst, ref values } => {
            let mut reads = 0u128;
            for &v in values {
                reads |= rb(v);
            }
            (reads, rb(dst))
        }
        _ => (all_live, 0),
    }
}

const fn is_liveness_transparent(instr: &Instruction) -> bool {
    is_supported_instr(instr)
        || matches!(
            instr,
            Instruction::CreateUnmappedArgumentsObject { .. }
                | Instruction::SetName { .. }
                | Instruction::SetNameByLocator { .. }
                | Instruction::PutLexicalValue { .. }
                | Instruction::DefVar { .. }
                | Instruction::Throw { .. }
                | Instruction::ThrowNewTypeError { .. }
                | Instruction::GetIterator { .. }
                | Instruction::CreateForInIterator { .. }
                | Instruction::IteratorNext
                | Instruction::IteratorDone { .. }
                | Instruction::IteratorValue { .. }
                | Instruction::IteratorEntry { .. }
                | Instruction::IteratorReturn { .. }
        )
}

/// Forward must-dataflow analysis identifying virtual registers (and accumulator) proven to hold a
/// canonical 1-byte Latin-1 immortal `StringCell` (`HEAP_STRING_TAG`) at each basic-block entry
/// along all reachable paths from `entry_pc`.
pub(in crate::opt) fn compute_latin1_char_regs(
    decoded: &[DecodedInst],
    all_leaders: &[u32],
    reg_count: usize,
    snap: &OptSnapshot,
    entry_pc: u32,
) -> FxHashMap<u32, u128> {
    let mut out_map = FxHashMap::default();
    let Ok(entry_bi) = all_leaders.binary_search(&entry_pc) else {
        return out_map;
    };
    let n_blocks = all_leaders.len();
    let slot_count = reg_count + 1;
    let all_bits: u128 = if slot_count >= 128 {
        u128::MAX
    } else {
        (1u128 << slot_count) - 1
    };
    let acc_bit: u128 = if reg_count < 128 {
        1u128 << reg_count
    } else {
        0
    };
    let rb = |r: RegisterOperand| -> u128 {
        let i = usize::from(r);
        if i < reg_count && i < 128 {
            1u128 << i
        } else {
            0
        }
    };
    let mut leader_idx: FxHashMap<u32, usize> = FxHashMap::default();
    for (i, &lpc) in all_leaders.iter().enumerate() {
        leader_idx.insert(lpc, i);
    }

    let mut in_mask: Vec<Option<u128>> = vec![None; n_blocks];
    let mut worklist = VecDeque::new();
    in_mask[entry_bi] = Some(0u128);
    worklist.push_back(entry_bi);

    while let Some(bi) = worklist.pop_front() {
        let mut mask = in_mask[bi].unwrap_or(0);
        let lpc = all_leaders[bi];
        let next_leader = all_leaders.get(bi + 1).copied();
        let start = decoded.partition_point(|d| d.pc < lpc);
        let end = next_leader.map_or(decoded.len(), |nl| decoded.partition_point(|d| d.pc < nl));
        let mut terminated = false;
        let mut succs = [None; 2];
        let mut n_succs = 0usize;

        for item in &decoded[start..end] {
            if !is_supported_instr(&item.instr) {
                terminated = true;
                break;
            }
            match item.instr {
                Instruction::StoreLiteral { dst, index } => {
                    let is_1b = snap
                        .string_literal_bytes
                        .get(usize::from(index))
                        .copied()
                        .flatten()
                        .is_some();
                    let bit = rb(dst);
                    if is_1b {
                        mask |= bit;
                    } else {
                        mask &= !bit;
                    }
                }
                Instruction::GetPropertyByValue { dst, slot, .. }
                | Instruction::GetPropertyByValuePush { dst, slot, .. } => {
                    let is_sc = matches!(
                        snap.ic_entries.get(usize::from(slot)),
                        Some(IcPlan::Mono(MonoIc::StringChar,))
                    );
                    let bit = rb(dst);
                    if is_sc {
                        mask |= bit;
                    } else {
                        mask &= !bit;
                    }
                }
                Instruction::Move { dst, src } => {
                    let (db, sb) = (rb(dst), rb(src));
                    if sb != 0 && (mask & sb) != 0 {
                        mask |= db;
                    } else {
                        mask &= !db;
                    }
                }
                Instruction::SetAccumulator { src } => {
                    let sb = rb(src);
                    if sb != 0 && (mask & sb) != 0 {
                        mask |= acc_bit;
                    } else {
                        mask &= !acc_bit;
                    }
                }
                Instruction::SetRegisterFromAccumulator { dst } => {
                    let db = rb(dst);
                    if acc_bit != 0 && (mask & acc_bit) != 0 {
                        mask |= db;
                    } else {
                        mask &= !db;
                    }
                }
                _ => {
                    let (_, w) = instr_reg_rw(&item.instr, reg_count, all_bits);
                    mask &= !w;
                }
            }
            if let Some(target) = branch_target(&item.instr) {
                if let Some(&ti) = leader_idx.get(&target) {
                    succs[n_succs] = Some(ti);
                    n_succs += 1;
                }
                if !matches!(
                    item.instr,
                    Instruction::Jump { .. } | Instruction::JumpLoop { .. }
                ) && let Some(nl) = next_leader
                    && let Some(&ni) = leader_idx.get(&nl)
                {
                    succs[n_succs] = Some(ni);
                    n_succs += 1;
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
            && let Some(&ni) = leader_idx.get(&nl)
        {
            succs[n_succs] = Some(ni);
            n_succs += 1;
        }
        for si in succs[..n_succs].iter().flatten().copied() {
            let merged = match in_mask[si] {
                None => mask,
                Some(prev) => prev & mask,
            };
            if in_mask[si] != Some(merged) {
                in_mask[si] = Some(merged);
                worklist.push_back(si);
            }
        }
    }

    for (bi, &lpc) in all_leaders.iter().enumerate() {
        if let Some(m) = in_mask[bi]
            && m != 0
        {
            out_map.insert(lpc, m);
        }
    }
    out_map
}
