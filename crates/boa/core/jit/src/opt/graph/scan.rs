//! Bytecode decoding, leader discovery, and T2 instruction-eligibility scanning.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::collections::{BTreeSet, VecDeque};

use crate::opt::for_of::{ForOfPlan, analyze_for_of_handlers};
use boa_core::vm::opcode::{Bytecode, Instruction};

use super::{DecodedInst, MAX_T2_ARGS, ScannedT2, as_bit_op, as_cmp_op, as_fused_jump, as_num_bin};

/// Decodes constructor bytecode, additionally permitting derived-class `SuperCall`,
/// `SuperCallDerived`, and `BindThisValue` instructions for static constructor-chain inlining.
pub(in crate::opt) fn scan_ctor_bytecode(
    bytes: &[u8],
) -> Option<(Vec<DecodedInst>, Vec<u32>, u32)> {
    let mut decoded = Vec::new();
    let mut leader_set = BTreeSet::new();
    leader_set.insert(0u32);
    let mut max_args = 0u32;

    let mut pc = 0usize;
    while pc < bytes.len() {
        let (instr, next_pc) = Bytecode::next_instruction_in(bytes, pc);
        let pc_u32 = u32::try_from(pc).ok()?;
        let next_u32 = u32::try_from(next_pc).ok()?;
        let ctor_ok = (is_supported_instr(&instr)
            && !matches!(instr, Instruction::JumpTable { .. }))
            || matches!(
                instr,
                Instruction::SuperCall { .. }
                    | Instruction::SuperCallDerived
                    | Instruction::BindThisValue { .. }
            );
        if !ctor_ok {
            return None;
        }
        if let Instruction::GetArgument { index, .. } = instr {
            let idx = u32::from(index);
            if idx >= MAX_T2_ARGS {
                return None;
            }
            max_args = max_args.max(idx + 1);
        }
        if let Some(target) = branch_target(&instr) {
            leader_set.insert(target);
            if next_pc < bytes.len() {
                leader_set.insert(next_u32);
            }
        } else if matches!(
            instr,
            Instruction::Return | Instruction::Throw { .. } | Instruction::ThrowNewTypeError { .. }
        ) && next_pc < bytes.len()
        {
            leader_set.insert(next_u32);
        }
        decoded.push(DecodedInst {
            pc: pc_u32,
            next_pc: next_u32,
            instr,
        });
        pc = next_pc;
    }

    let leaders: Vec<u32> = leader_set.into_iter().collect();
    Some((decoded, leaders, max_args))
}

/// Decodes bytecode for top-level T2 compilation, allowing unsupported opcodes inside non-entry
/// cold blocks (e.g. `if (err) throw new Error(...)`) to truncate cleanly into `Deopt(Unreached)`,
/// verified synchronous `for-of` / `for-in` loops, and strict-mode entry `arguments` virtualization.
pub(in crate::opt) fn scan_for_t2(
    bytes: &[u8],
    handlers: &[boa_core::vm::code_block::Handler],
    allow_virtual_args: bool,
) -> Option<ScannedT2> {
    scan_for_t2_inner(bytes, handlers, allow_virtual_args)
}

/// Decodes bytecode for an inline callee, additionally allowing strict-mode entry-block
/// `CreateUnmappedArgumentsObject` for read-only `arguments.length` scalar replacement.
pub(in crate::opt) fn scan_for_inline_callee(
    bytes: &[u8],
    allow_virtual_args: bool,
) -> Option<ScannedT2> {
    scan_for_t2_inner(bytes, &[], allow_virtual_args)
}

fn scan_for_t2_inner(
    bytes: &[u8],
    handlers: &[boa_core::vm::code_block::Handler],
    allow_virtual_args: bool,
) -> Option<ScannedT2> {
    let mut decoded = Vec::new();
    let mut leader_set = BTreeSet::new();
    leader_set.insert(0u32);
    let mut pc = 0usize;
    while pc < bytes.len() {
        let (instr, next_pc) = Bytecode::next_instruction_in(bytes, pc);
        let pc_u32 = u32::try_from(pc).ok()?;
        let next_u32 = u32::try_from(next_pc).ok()?;
        if let Some(target) = branch_target(&instr) {
            leader_set.insert(target);
            if next_pc < bytes.len() {
                leader_set.insert(next_u32);
            }
        } else if let Instruction::JumpTable { ref addresses, .. } = instr {
            for &addr in addresses {
                leader_set.insert(u32::from(addr));
            }
            if next_pc < bytes.len() {
                leader_set.insert(next_u32);
            }
        } else if matches!(
            instr,
            Instruction::Return | Instruction::Throw { .. } | Instruction::ThrowNewTypeError { .. }
        ) && next_pc < bytes.len()
        {
            leader_set.insert(next_u32);
        }
        decoded.push(DecodedInst {
            pc: pc_u32,
            next_pc: next_u32,
            instr,
        });
        pc = next_pc;
    }
    let has_iter_ops = decoded.iter().any(|d| {
        matches!(
            d.instr,
            Instruction::GetIterator { .. }
                | Instruction::GetAsyncIterator { .. }
                | Instruction::IteratorNext
                | Instruction::IteratorReturn { .. }
                | Instruction::IteratorPop { .. }
                | Instruction::CreateForInIterator { .. }
        )
    });
    let (for_of, try_handler_ranges) =
        if let Some(plan) = analyze_for_of_handlers(&decoded, handlers) {
            (plan, Vec::new())
        } else if !has_iter_ops
            && handlers.len() <= 8
            && handlers.iter().all(|h| h.environment_count == 0)
        {
            let ranges = handlers
                .iter()
                .map(|h| (u32::from(h.start), u32::from(h.end)))
                .collect();
            (ForOfPlan::default(), ranges)
        } else {
            return None;
        };
    for spec in &for_of.loops {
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
    let all_leaders: Vec<u32> = leader_set.into_iter().collect();

    // BFS from entry `pc = 0`, stopping propagation at unsupported opcodes in non-entry blocks.
    let mut reachable = BTreeSet::new();
    let mut queue = VecDeque::new();
    reachable.insert(0u32);
    queue.push_back(0u32);
    let mut max_args = 0u32;
    let mut pure_for_self_call = for_of.loops.is_empty() && try_handler_ranges.is_empty();

    while let Some(lpc) = queue.pop_front() {
        let pos = all_leaders.binary_search(&lpc).unwrap_or(0);
        let next_leader = all_leaders.get(pos + 1).copied();
        let start = decoded.partition_point(|d| d.pc < lpc);
        let end = next_leader.map_or(decoded.len(), |nl| decoded.partition_point(|d| d.pc < nl));
        let mut terminated = false;
        for item in &decoded[start..end] {
            if let Some(&loop_id) = for_of.by_loop_pc.get(&item.pc) {
                let spec = for_of.loops[loop_id];
                let body_target = spec.entry.map_or(spec.iter_val_pc, |e| e.after_if_pc);
                if reachable.insert(body_target) {
                    queue.push_back(body_target);
                }
                if (spec.after_exit_pc as usize) < bytes.len()
                    && reachable.insert(spec.after_exit_pc)
                {
                    queue.push_back(spec.after_exit_pc);
                }
                terminated = true;
                break;
            }
            let virtual_args_entry = allow_virtual_args
                && lpc == 0
                && matches!(
                    item.instr,
                    Instruction::CreateUnmappedArgumentsObject { .. }
                );
            if !is_supported_instr(&item.instr)
                && !for_of.is_managed_pc(item.pc)
                && !virtual_args_entry
            {
                if lpc == 0 {
                    return None;
                }
                pure_for_self_call = false;
                terminated = true;
                break;
            }
            if matches!(
                item.instr,
                Instruction::SetName { .. }
                    | Instruction::SetNameByLocator { .. }
                    | Instruction::SetPropertyByName { .. }
                    | Instruction::SetPropertyByValue { .. }
                    | Instruction::This { .. }
                    | Instruction::StoreEmptyObject { .. }
                    | Instruction::StoreObjectLiteral { .. }
                    | Instruction::InitInObjectSlot { .. }
                    | Instruction::StoreNewArray { .. }
                    | Instruction::StoreArrayLiteral { .. }
                    | Instruction::PushValueToArray { .. }
                    | Instruction::ConstructReg { .. }
            ) {
                pure_for_self_call = false;
            }
            if let Instruction::GetArgument { index, .. } = item.instr {
                let idx = u32::from(index);
                if idx >= MAX_T2_ARGS {
                    return None;
                }
                max_args = max_args.max(idx + 1);
            }
            if let Instruction::JumpTable { ref addresses, .. } = item.instr {
                for &addr in addresses {
                    let target = u32::from(addr);
                    if reachable.insert(target) {
                        queue.push_back(target);
                    }
                }
                if let Some(nl) = next_leader
                    && reachable.insert(nl)
                {
                    queue.push_back(nl);
                }
                terminated = true;
                break;
            }
            if let Some(target) = branch_target(&item.instr) {
                if reachable.insert(target) {
                    queue.push_back(target);
                }
                if !matches!(
                    item.instr,
                    Instruction::Jump { .. } | Instruction::JumpLoop { .. }
                ) && let Some(nl) = next_leader
                    && reachable.insert(nl)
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
            && reachable.insert(nl)
        {
            queue.push_back(nl);
        }
    }

    let reachable_vec: Vec<u32> = reachable.into_iter().collect();
    Some(ScannedT2 {
        decoded,
        all_leaders,
        reachable: reachable_vec,
        max_arg_count: max_args,
        pure_for_self_call,
        for_of,
        try_handler_ranges,
    })
}

pub(in crate::opt) const fn is_supported_instr(instr: &Instruction) -> bool {
    as_num_bin(instr).is_some()
        || as_bit_op(instr).is_some()
        || as_cmp_op(instr).is_some()
        || as_fused_jump(instr).is_some()
        || matches!(
            instr,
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
                | Instruction::StoreLiteral { .. }
                | Instruction::StoreRegexp { .. }
                | Instruction::GetArgument { .. }
                | Instruction::This { .. }
                | Instruction::ValueNotNullOrUndefined { .. }
                | Instruction::GetFunctionObject { .. }
                | Instruction::GetHomeObject { .. }
                | Instruction::IsObject { .. }
                | Instruction::GetPrototype { .. }
                | Instruction::GetName { .. }
                | Instruction::GetLocator { .. }
                | Instruction::GetNameAndLocator { .. }
                | Instruction::SetName { .. }
                | Instruction::SetNameByLocator { .. }
                | Instruction::GetNameGlobal { .. }
                | Instruction::GetPropertyByName { .. }
                | Instruction::GetPropertyByNameWithThis { .. }
                | Instruction::GetLengthProperty { .. }
                | Instruction::SetPropertyByName { .. }
                | Instruction::GetPropertyByValue { .. }
                | Instruction::GetPropertyByValuePush { .. }
                | Instruction::SetPropertyByValue { .. }
                | Instruction::StoreEmptyObject { .. }
                | Instruction::StoreObjectLiteral { .. }
                | Instruction::InitInObjectSlot { .. }
                | Instruction::StoreNewArray { .. }
                | Instruction::StoreArrayLiteral { .. }
                | Instruction::PushValueToArray { .. }
                | Instruction::CallReg { .. }
                | Instruction::ConstructReg { .. }
                | Instruction::SetAccumulator { .. }
                | Instruction::SetRegisterFromAccumulator { .. }
                | Instruction::PushFromRegister { .. }
                | Instruction::PopIntoRegister { .. }
                | Instruction::Pop
                | Instruction::CheckReturn
                | Instruction::Return
                | Instruction::Throw { .. }
                | Instruction::ThrowNewTypeError { .. }
                | Instruction::Inc { .. }
                | Instruction::Dec { .. }
                | Instruction::Neg { .. }
                | Instruction::BitNot { .. }
                | Instruction::LogicalNot { .. }
                | Instruction::TypeOf { .. }
                | Instruction::In { .. }
                | Instruction::InstanceOf { .. }
                | Instruction::Jump { .. }
                | Instruction::JumpLoop { .. }
                | Instruction::JumpIfTrue { .. }
                | Instruction::JumpIfFalse { .. }
                | Instruction::JumpIfNotUndefined { .. }
                | Instruction::JumpIfNullOrUndefined { .. }
                | Instruction::JumpIfNotEqual { .. }
                | Instruction::JumpTable { .. }
                | Instruction::Case { .. }
                | Instruction::LogicalAnd { .. }
                | Instruction::LogicalOr { .. }
                | Instruction::Coalesce { .. }
                | Instruction::ConcatToString { .. }
        )
}

pub(in crate::opt) fn branch_target(instr: &Instruction) -> Option<u32> {
    match *instr {
        Instruction::Jump { address }
        | Instruction::JumpLoop { address }
        | Instruction::JumpIfTrue { address, .. }
        | Instruction::JumpIfFalse { address, .. }
        | Instruction::JumpIfNotUndefined { address, .. }
        | Instruction::JumpIfNullOrUndefined { address, .. }
        | Instruction::JumpIfNotEqual { address, .. }
        | Instruction::Case { address, .. }
        | Instruction::LogicalAnd { address, .. }
        | Instruction::LogicalOr { address, .. }
        | Instruction::Coalesce { address, .. }
        | Instruction::JumpIfNotLessThan { address, .. }
        | Instruction::JumpIfNotLessThanOrEqual { address, .. }
        | Instruction::JumpIfNotGreaterThan { address, .. }
        | Instruction::JumpIfNotGreaterThanOrEqual { address, .. } => Some(u32::from(address)),
        _ => None,
    }
}
