//! Bytecode + [`FeedbackVector`] -> [`boa_mir::Func`] SSA graph builder (JIT v2 J7-1).
//!
//! Converts hot pure-compute and control-flow JS functions into block-parameter SSA MIR using
//! monotonic binary/comparison feedback, then delegates unboxing, LICM, GVN, range analysis,
//! bounds/overflow elimination, and DCE to `boa_mir::pass::run_default_pipeline`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::collections::{BTreeSet, VecDeque};

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{RuntimeFn, compare_bits, type_bits};
use boa_mir::{
    BitOp, BlockId, ConstVal, DeoptReason, FloatCmp, FrameState, FsId, FsValue, Func, FuncBuilder,
    FunctionRef, HeapRef, IntCmp, IntrinsicOp, JsTypeTag, ObjKindTest, OnOverflow, Op, Reg, Repr,
    Terminator, TypeSet, ValueId,
};
use boa_string::JsString;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::Context;
use crate::vm::CodeBlock;
use crate::vm::opcode::{Address, Bytecode, IndexOperand, Instruction, RegisterOperand};

use super::for_of::{ForOfPlan, analyze_for_of_handlers};
use super::snapshot::{ENV_PARAM_IDX, HeapConstPool, OptSnapshot, THIS_PARAM_IDX};

/// Maximum virtual register count compiled by T2 to keep SSA block-parameter overhead tiny.
pub(super) const MAX_T2_REGISTERS: u32 = 120;
/// Maximum bytecode length compiled by T2.
pub(super) const MAX_T2_BYTECODE_LEN: usize = 16384;
/// Maximum formal argument index copied into the stack argument buffer for T2 calls (`0..14`).
pub(crate) const MAX_T2_ARGS: u32 = 14;

/// Reason why MIR construction declined a function.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuildFailure {
    /// Function uses unsupported opcodes/features; permanently stay on T1.
    Unsupported,
    /// At least one IC or call feedback slot is still uninitialized; retry after T1 collects data.
    NeedsFeedback,
}

/// Output of bytecode-to-MIR graph construction prior to optimization and lowering.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct BuiltMir {
    pub(crate) func: Func,
    pub(crate) max_arg_count: u32,
    pub(crate) uses_this: bool,
    pub(crate) uses_env_chain: bool,
    pub(crate) is_pure_read_only: bool,
    pub(crate) has_for_of_handlers: bool,
    pub(crate) env_stack_idx: Option<u32>,
    pub(crate) global_env_len: Option<usize>,
    pub(crate) expected_fn: Option<CellPtr>,
    pub(crate) consts: HeapConstPool,
    pub(crate) string_consts: Vec<JsString>,
}

#[derive(Clone, Copy)]
enum NumBin {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Clone, Copy)]
enum RelCmp {
    Lt,
    Le,
    Gt,
    Ge,
    StrictEq,
    StrictNe,
    AbstractEq,
    AbstractNe,
}

impl RelCmp {
    const fn to_float(self) -> FloatCmp {
        match self {
            Self::Lt => FloatCmp::Lt,
            Self::Le => FloatCmp::Le,
            Self::Gt => FloatCmp::Gt,
            Self::Ge => FloatCmp::Ge,
            Self::StrictEq | Self::AbstractEq => FloatCmp::Eq,
            Self::StrictNe | Self::AbstractNe => FloatCmp::Ne,
        }
    }

    const fn to_int(self) -> IntCmp {
        match self {
            Self::Lt => IntCmp::Lt,
            Self::Le => IntCmp::Le,
            Self::Gt => IntCmp::Gt,
            Self::Ge => IntCmp::Ge,
            Self::StrictEq | Self::AbstractEq => IntCmp::Eq,
            Self::StrictNe | Self::AbstractNe => IntCmp::Ne,
        }
    }
}

#[derive(Clone, Copy)]
enum NullishJump {
    NotUndef,
    Nullish,
    NotNullish,
}

type BinOperands = (
    RegisterOperand,
    RegisterOperand,
    RegisterOperand,
    IndexOperand,
);

macro_rules! match_bin4 {
    ($instr:expr, $( $var:ident => $out:expr ),+ $(,)?) => {
        match *$instr {
            $( Instruction::$var { dst, lhs, rhs, slot } => Some(($out, (dst, lhs, rhs, slot))), )+
            _ => None,
        }
    };
}

const fn as_num_bin(instr: &Instruction) -> Option<(NumBin, BinOperands)> {
    match_bin4!(instr, Add => NumBin::Add, Sub => NumBin::Sub, Mul => NumBin::Mul, Div => NumBin::Div, Mod => NumBin::Mod)
}

const fn as_bit_op(instr: &Instruction) -> Option<(BitOp, BinOperands)> {
    match_bin4!(instr, BitAnd => BitOp::And, BitOr => BitOp::Or, BitXor => BitOp::Xor, ShiftLeft => BitOp::Shl, ShiftRight => BitOp::Shr, UnsignedShiftRight => BitOp::Ushr)
}

const fn as_cmp_op(instr: &Instruction) -> Option<(RelCmp, BinOperands)> {
    match_bin4!(instr, LessThan => RelCmp::Lt, LessThanOrEq => RelCmp::Le, GreaterThan => RelCmp::Gt, GreaterThanOrEq => RelCmp::Ge, StrictEq => RelCmp::StrictEq, StrictNotEq => RelCmp::StrictNe, Eq => RelCmp::AbstractEq, NotEq => RelCmp::AbstractNe)
}

type FusedJump = (
    RelCmp,
    Address,
    RegisterOperand,
    RegisterOperand,
    IndexOperand,
);

const fn as_fused_jump(instr: &Instruction) -> Option<FusedJump> {
    macro_rules! m {
        ($( $var:ident => $out:expr ),+ $(,)?) => {
            match *instr {
                $( Instruction::$var { address, lhs, rhs, slot } => Some(($out, address, lhs, rhs, slot)), )+
                _ => None,
            }
        };
    }
    m!(JumpIfNotLessThan => RelCmp::Lt, JumpIfNotLessThanOrEqual => RelCmp::Le, JumpIfNotGreaterThan => RelCmp::Gt, JumpIfNotGreaterThanOrEqual => RelCmp::Ge)
}

pub(super) struct DecodedInst {
    pub(super) pc: u32,
    pub(super) next_pc: u32,
    pub(super) instr: Instruction,
}

pub(super) struct ScannedT2 {
    pub(super) decoded: Vec<DecodedInst>,
    pub(super) all_leaders: Vec<u32>,
    pub(super) reachable: Vec<u32>,
    pub(super) max_arg_count: u32,
    pub(super) pure_for_self_call: bool,
    pub(super) for_of: ForOfPlan,
    pub(super) try_handler_ranges: Vec<(u32, u32)>,
}

/// Attempts to build a verified MIR [`Func`] from `code` and optional live `fb_cell`.
pub(crate) fn build_mir_from_bytecode(
    context: &mut Context,
    code: &CodeBlock,
    fb_cell: Option<CellPtr>,
    warm_for_cold_deopt: bool,
) -> Result<BuiltMir, BuildFailure> {
    build_mir_from_bytecode_with_self(context, code, fb_cell, warm_for_cold_deopt, None)
}

pub(crate) fn build_mir_from_bytecode_with_self(
    context: &mut Context,
    code: &CodeBlock,
    fb_cell: Option<CellPtr>,
    warm_for_cold_deopt: bool,
    self_fn_override: Option<CellPtr>,
) -> Result<BuiltMir, BuildFailure> {
    let bytes = &code.bytecode.bytes;
    if bytes.is_empty()
        || bytes.len() > MAX_T2_BYTECODE_LEN
        || code.register_count > MAX_T2_REGISTERS
    {
        return Err(BuildFailure::Unsupported);
    }
    if !code.handlers.is_empty()
        && (code.is_generator() || code.is_async() || code.is_async_generator())
    {
        return Err(BuildFailure::Unsupported);
    }

    let scanned = scan_for_t2(bytes, &code.handlers).ok_or(BuildFailure::Unsupported)?;
    let has_for_of_handlers = !scanned.for_of.loops.is_empty();
    let has_try_handlers = !scanned.try_handler_ranges.is_empty();
    let live_in = compute_reg_liveness_with_for_of(
        &scanned.decoded,
        &scanned.all_leaders,
        code.register_count as usize,
        &scanned.for_of,
    );
    let snap = OptSnapshot::capture_with_depth_and_env(
        context,
        code,
        fb_cell,
        0,
        warm_for_cold_deopt,
        None,
        self_fn_override,
    );
    let has_loop = scanned
        .decoded
        .iter()
        .any(|d| branch_target(&d.instr).is_some_and(|t| t <= d.pc));
    let mut ctx = GraphCtx::new(
        code.register_count as usize,
        scanned.max_arg_count,
        code.strict(),
        scanned.pure_for_self_call,
        warm_for_cold_deopt,
        snap,
        &scanned.reachable,
        live_in,
        scanned.for_of,
        scanned.try_handler_ranges,
    );
    if has_try_handlers {
        ctx.is_pure_read_only = false;
    }
    ctx.caller_has_loop = has_loop;
    ctx.outer_bytecode_len = bytes.len();
    if bytes.len() <= super::inline::MEDIUM_CALLER_BYTECODE_LEN {
        ctx.inline_budget = super::inline::MAX_MEDIUM_CALLER_INLINE_BYTECODE;
    }
    ctx.owned_str_append_pcs = find_owned_string_append_pcs(
        &scanned.decoded,
        &scanned.all_leaders,
        code.register_count as usize,
        &ctx.snap,
        &ctx.live_in,
    );
    ctx.latin1_char_reg_in = compute_latin1_char_regs(
        &scanned.decoded,
        &scanned.all_leaders,
        code.register_count as usize,
        &ctx.snap,
        0,
    );
    ctx.emit_blocks_in(&scanned.decoded, &scanned.all_leaders, &scanned.reachable)?;
    Ok(BuiltMir {
        func: ctx.b.finish(),
        max_arg_count: scanned.max_arg_count,
        uses_this: ctx.uses_this,
        uses_env_chain: ctx.uses_env_chain,
        is_pure_read_only: ctx.is_pure_read_only,
        has_for_of_handlers,
        env_stack_idx: ctx.env_stack_idx,
        global_env_len: ctx.global_env_len,
        expected_fn: ctx.expected_fn,
        consts: ctx.consts,
        string_consts: ctx.string_consts,
    })
}

/// Decodes constructor bytecode, additionally permitting derived-class `SuperCall`,
/// `SuperCallDerived`, and `BindThisValue` instructions for static constructor-chain inlining.
pub(super) fn scan_ctor_bytecode(bytes: &[u8]) -> Option<(Vec<DecodedInst>, Vec<u32>, u32)> {
    let bc = Bytecode {
        bytes: bytes.to_vec().into_boxed_slice(),
    };
    let mut decoded = Vec::new();
    let mut leader_set = BTreeSet::new();
    leader_set.insert(0u32);
    let mut max_args = 0u32;

    let mut pc = 0usize;
    while pc < bytes.len() {
        let (instr, next_pc) = bc.next_instruction(pc);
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
/// cold blocks (e.g. `if (err) throw new Error(...)`) to truncate cleanly into `Deopt(Unreached)`
/// and permitting verified synchronous array `for-of` exception-closing handlers.
pub(super) fn scan_for_t2(
    bytes: &[u8],
    handlers: &[crate::vm::code_block::Handler],
) -> Option<ScannedT2> {
    let bc = Bytecode {
        bytes: bytes.to_vec().into_boxed_slice(),
    };
    let mut decoded = Vec::new();
    let mut leader_set = BTreeSet::new();
    leader_set.insert(0u32);
    let mut pc = 0usize;
    while pc < bytes.len() {
        let (instr, next_pc) = bc.next_instruction(pc);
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
            if !is_supported_instr(&item.instr) && !for_of.is_managed_pc(item.pc) {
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

pub(super) const fn is_supported_instr(instr: &Instruction) -> bool {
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
                | Instruction::GetFunctionObject { .. }
                | Instruction::GetHomeObject { .. }
                | Instruction::IsObject { .. }
                | Instruction::GetPrototype { .. }
                | Instruction::GetName { .. }
                | Instruction::SetName { .. }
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

pub(super) fn branch_target(instr: &Instruction) -> Option<u32> {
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

/// Computes conservative backward virtual-register liveness (`live_in[pc]`) across all basic
/// blocks so `FrameState`s mark dead slots `FsValue::OptimizedOut`, unlocking loop-local SRA and
/// reducing loop block-parameter pressure.
pub(super) fn compute_reg_liveness(
    decoded: &[DecodedInst],
    all_leaders: &[u32],
    reg_count: usize,
) -> FxHashMap<u32, u128> {
    compute_reg_liveness_with_for_of(decoded, all_leaders, reg_count, &ForOfPlan::default())
}

fn compute_reg_liveness_with_for_of(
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
pub(super) fn find_owned_string_append_pcs(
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

pub(super) fn reg_bit(r: RegisterOperand, reg_count: usize) -> u128 {
    let idx = usize::from(r);
    if idx < reg_count && idx < 128 {
        1u128 << idx
    } else {
        0
    }
}

pub(super) fn instr_reg_rw(instr: &Instruction, reg_count: usize, all_live: u128) -> (u128, u128) {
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
        | Instruction::GetNameGlobal { dst, .. }
        | Instruction::StoreEmptyObject { dst }
        | Instruction::StoreObjectLiteral { dst, .. }
        | Instruction::StoreNewArray { dst }
        | Instruction::StoreArrayLiteral { dst, .. }
        | Instruction::PopIntoRegister { dst }
        | Instruction::IteratorDone { dst }
        | Instruction::IteratorValue { dst } => (0, rb(dst)),
        Instruction::IteratorEntry { key, value, fast } => (0, rb(key) | rb(value) | rb(fast)),
        Instruction::IteratorReturn { value, called } => (0, rb(value) | rb(called)),
        Instruction::PushValueToArray { value, array } => (rb(value) | rb(array), 0),
        Instruction::SetAccumulator { src } => (rb(src), acc),
        Instruction::SetRegisterFromAccumulator { dst } => (acc, rb(dst)),
        Instruction::PushFromRegister { src }
        | Instruction::SetName { src, .. }
        | Instruction::SetNameByLocator { src }
        | Instruction::PutLexicalValue { src, .. }
        | Instruction::GetIterator { src }
        | Instruction::Throw { src } => (rb(src), 0),
        Instruction::Pop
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
            Instruction::SetName { .. }
                | Instruction::SetNameByLocator { .. }
                | Instruction::PutLexicalValue { .. }
                | Instruction::DefVar { .. }
                | Instruction::Throw { .. }
                | Instruction::ThrowNewTypeError { .. }
                | Instruction::GetIterator { .. }
                | Instruction::IteratorNext
                | Instruction::IteratorDone { .. }
                | Instruction::IteratorValue { .. }
                | Instruction::IteratorEntry { .. }
                | Instruction::IteratorReturn { .. }
        )
}

/// Active inlined frame context inside [`GraphCtx`].
pub(super) enum InlineFrame {
    /// Side-effect-free constructor inlining: guards deopt back to the caller's `ConstructReg`.
    Ctor { caller_fs: FsId },
    /// General JS function inlining with exact multi-frame `FrameState.outer` materialization.
    Call {
        outer_fs: FsId,
        fn_href: HeapRef,
        raw_args: Vec<ValueId>,
        is_construct: bool,
    },
}

/// Single `(receiver_shape -> prototype method)` entry for fused polymorphic method dispatch.
#[derive(Clone, Copy)]
pub(super) struct PolyMethodEntry {
    pub(super) shape: CellPtr,
    pub(super) validity: CellPtr,
    pub(super) holder: CellPtr,
    pub(super) slot_index: u32,
    pub(super) in_object: bool,
    pub(super) fn_cell: CellPtr,
}

/// Deferred polymorphic `GetPropertyByName(PolyIc ProtoLoad)` fused directly into its matching
/// intra-block `CallReg` so a single `TestShape` chain drives both devirtualization and GVN shape
/// propagation into each inlined method body.
pub(super) struct PendingPolyMethod {
    pub(super) dst: usize,
    pub(super) recv_reg: usize,
    pub(super) recv_val: ValueId,
    pub(super) get_fs: FsId,
    pub(super) entries: Vec<PolyMethodEntry>,
}

#[allow(clippy::struct_excessive_bools)]
pub(super) struct GraphCtx {
    pub(super) b: FuncBuilder,
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) pure_for_self_call: bool,
    pub(super) caller_has_loop: bool,
    pub(super) outer_bytecode_len: usize,
    pub(super) uses_this: bool,
    pub(super) uses_env_chain: bool,
    pub(super) is_pure_read_only: bool,
    pub(super) outer_strict: bool,
    pub(super) cur_strict: bool,
    pub(super) warm_for_cold_deopt: bool,
    pub(super) cur_block_is_header: bool,
    pub(super) env_stack_idx: Option<u32>,
    pub(super) global_env_len: Option<usize>,
    pub(super) expected_fn: Option<CellPtr>,
    pub(super) snap: OptSnapshot,
    pub(super) consts: HeapConstPool,
    pub(super) string_consts: Vec<JsString>,
    pub(super) pc_to_block: FxHashMap<u32, BlockId>,
    pub(super) block_params: FxHashMap<BlockId, Vec<ValueId>>,
    /// Current SSA values for virtual registers `0..reg_count` plus accumulator at `reg_count`.
    pub(super) state: Vec<ValueId>,
    /// Known scalar tags tracked per slot inside a basic block to emit tight guards.
    pub(super) state_ty: Vec<TypeSet>,
    /// Intra-block known candidate JS method cells loaded via mono/poly `ProtoLoad` ICs.
    pub(super) reg_known_fns: Vec<Option<Vec<CellPtr>>>,
    /// Pre-estimated initial element capacity for fresh `StoreNewArray` SSA values (O26).
    pub(super) array_init_cap: FxHashMap<ValueId, u16>,
    /// Deferred polymorphic `ProtoLoad` waiting to fuse into its matching intra-block `CallReg`.
    pub(super) pending_poly_method: Option<PendingPolyMethod>,
    /// True while lowering an OSR post-loop tail block where `CallReg` forces a cold deopt.
    pub(super) in_osr_tail: bool,
    /// Cumulative outer-frame slot estimate guarding against exceeding `MAX_DEOPT_SLOTS`.
    pub(super) inline_slot_depth: usize,
    /// Cached `Op::Param(i)` emitted in entry block.
    pub(super) params: Vec<ValueId>,
    /// Known scalar types for each formal parameter (`ANY_JS` at top level, caller types when inlined).
    pub(super) param_tys: Vec<TypeSet>,
    /// Cached `Op::Param(THIS_PARAM_IDX)` emitted in entry block.
    pub(super) this_param: ValueId,
    /// Cached `Op::Param(ENV_PARAM_IDX)` emitted in entry block.
    pub(super) env_param: ValueId,
    /// Intra-block virtual operand stack for `PushFromRegister`/`PopIntoRegister`/`Pop`.
    pub(super) vstack: Vec<(ValueId, TypeSet)>,
    /// Active monomorphic/polymorphic inlining depth (`0` = top-level function).
    pub(super) inline_depth: u8,
    /// Remaining bytecode-byte inlining budget for the entire compiled T2 function.
    pub(super) inline_budget: usize,
    /// Stack of currently active inlined callee `CellPtr::addr()`s preventing recursive cycles.
    pub(super) inline_stack: Vec<usize>,
    /// Active inlined frame descriptor (`None` = top-level function).
    pub(super) inline_frame: Option<InlineFrame>,
    /// Merge block receiving the return value when emitting an inlined callee.
    pub(super) inline_return_bb: Option<BlockId>,
    /// True when currently emitting a single-block callee inline in the caller's active block.
    pub(super) inline_in_place: bool,
    /// Return value captured by `terminate_return` during single-block in-place inlining.
    pub(super) inline_ret_val: Option<ValueId>,
    /// Union of returned `TypeSet`s across all `terminate_return` exits of the active inlined frame.
    pub(super) inline_ret_ty: TypeSet,
    /// True when the active inlined frame is an ordinary/class constructor (implicit return `this`).
    pub(super) inline_is_ctor: bool,
    /// Pre-validated `pc -> in-object slot index` map for `this.<prop> = val` inside an inlined ctor.
    pub(super) ctor_store_slots: Option<FxHashMap<u32, u32>>,
    /// Active derived-constructor chain context (`super` stages + optional post-init tail-call switch).
    pub(super) ctor_chain: Option<Box<super::inline::ActiveCtorChain>>,
    /// Per-bytecode-PC backward register liveness bitmask (`bit i` = register `i` live, `bit reg_count` = accumulator).
    pub(super) live_in: FxHashMap<u32, u128>,
    /// Set of top-level `Add` instruction PCs proven to append onto a uniquely-owned local string
    /// accumulator (`let s = <str_lit>; loop { s += rhs; }`, unaliased while accumulating).
    pub(super) owned_str_append_pcs: FxHashSet<u32>,
    /// SSA `ValueId`s known to hold immortal `PermSpace` `StringCell`s (`HEAP_STRING_TAG`):
    /// neither external RC leaves nor young GC pointers (skip `TestNotRc`, `StoreFieldRc`, and WB).
    pub(super) perm_str_vals: FxHashSet<ValueId>,
    /// SSA `ValueId`s proven to hold a canonical 1-byte Latin-1 immortal `StringCell` (`Some(byte)`
    /// for single-byte literals, `None` for runtime `StringChar` results / merged block params).
    pub(super) latin1_char_vals: FxHashMap<ValueId, Option<u8>>,
    /// Per-block-leader entry bitmask of virtual registers proven to hold a canonical 1-byte
    /// Latin-1 immortal `StringCell` along all paths from entry (outer function / OSR only).
    pub(super) latin1_char_reg_in: FxHashMap<u32, u128>,
    /// Maps dynamic `CallRuntime(RuntimeFn::TypeOf, [v])` results back to `v` for `typeof v === <lit>` fusion.
    pub(super) typeof_src_vals: FxHashMap<ValueId, ValueId>,
    /// Maps compile-time string-literal SSA values to their `JsString` content for `typeof` fusion.
    pub(super) const_str_vals: FxHashMap<ValueId, JsString>,
    /// Verified synchronous array `for-of` loop lowering plan for the outer function.
    pub(super) for_of: ForOfPlan,
    /// Enclosing outer-frame `try/catch/finally` handler ranges `[start, end)` (empty when none).
    pub(super) try_handler_ranges: Vec<(u32, u32)>,
    /// Current outer-frame bytecode PC (kept steady while lowering inlined callees).
    pub(super) cur_outer_pc: u32,
}

impl GraphCtx {
    #[allow(clippy::too_many_arguments)]
    fn new(
        reg_count: usize,
        max_arg_count: u32,
        is_strict: bool,
        pure_for_self_call: bool,
        warm_for_cold_deopt: bool,
        snap: OptSnapshot,
        leaders: &[u32],
        live_in: FxHashMap<u32, u128>,
        for_of: ForOfPlan,
        try_handler_ranges: Vec<(u32, u32)>,
    ) -> Self {
        let mut b = FuncBuilder::new();
        let entry_block = b.entry_block();
        let mut pc_to_block = FxHashMap::default();
        let mut block_params = FxHashMap::default();
        let has_try_vstack = !try_handler_ranges.is_empty() && for_of.loops.is_empty();
        let extra_slots = if has_try_vstack {
            2
        } else {
            for_of.extra_slots()
        };
        let slot_count = reg_count + 1 + extra_slots;

        for &pc in leaders {
            let bb = b.create_block();
            let mut ps = Vec::with_capacity(slot_count);
            for _ in 0..slot_count {
                ps.push(b.add_block_param(bb, Repr::Tagged, TypeSet::ANY_JS));
            }
            pc_to_block.insert(pc, bb);
            block_params.insert(bb, ps);
        }

        b.switch_to_block(entry_block);
        let mut params = Vec::with_capacity(max_arg_count as usize);
        for i in 0..max_arg_count {
            #[allow(clippy::cast_possible_truncation)]
            params.push(b.emit_val(Op::Param(i as u16), None));
        }
        let env_param = b.emit_val(Op::Param(ENV_PARAM_IDX), None);
        let this_param = b.emit_val(Op::Param(THIS_PARAM_IDX), None);
        let undef = b.emit_val(Op::Const(ConstVal::Undefined), None);
        let mut init_state = vec![undef; slot_count];
        if has_try_vstack {
            init_state[reg_count + 1] = b.emit_val(Op::Const(ConstVal::Raw(RawValue::FALSE)), None);
        }
        let pc0_bb = pc_to_block[&0];
        b.terminate(Terminator::Jump {
            target: pc0_bb,
            args: init_state.clone(),
        });

        Self {
            b,
            reg_count,
            max_arg_count,
            pure_for_self_call,
            caller_has_loop: false,
            outer_bytecode_len: 0,
            uses_this: false,
            uses_env_chain: false,
            is_pure_read_only: true,
            outer_strict: is_strict,
            cur_strict: is_strict,
            warm_for_cold_deopt,
            cur_block_is_header: true,
            env_stack_idx: None,
            global_env_len: None,
            expected_fn: None,
            snap,
            consts: HeapConstPool::default(),
            string_consts: Vec::new(),
            pc_to_block,
            block_params,
            state: init_state,
            state_ty: vec![TypeSet::ANY_JS; slot_count],
            reg_known_fns: vec![None; slot_count],
            array_init_cap: FxHashMap::default(),
            pending_poly_method: None,
            in_osr_tail: false,
            inline_slot_depth: 0,
            params,
            param_tys: vec![TypeSet::ANY_JS; max_arg_count as usize],
            this_param,
            env_param,
            vstack: Vec::new(),
            inline_depth: 0,
            inline_budget: super::inline::MAX_TOTAL_INLINE_BYTECODE,
            inline_stack: Vec::new(),
            inline_frame: None,
            inline_return_bb: None,
            inline_in_place: false,
            inline_ret_val: None,
            inline_ret_ty: TypeSet::empty(),
            inline_is_ctor: false,
            ctor_store_slots: None,
            ctor_chain: None,
            live_in,
            owned_str_append_pcs: FxHashSet::default(),
            perm_str_vals: FxHashSet::default(),
            latin1_char_vals: FxHashMap::default(),
            latin1_char_reg_in: FxHashMap::default(),
            typeof_src_vals: FxHashMap::default(),
            const_str_vals: FxHashMap::default(),
            for_of,
            try_handler_ranges,
            cur_outer_pc: 0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_osr_parts(
        b: FuncBuilder,
        reg_count: usize,
        max_arg_count: u32,
        is_strict: bool,
        snap: OptSnapshot,
        pc_to_block: FxHashMap<u32, BlockId>,
        block_params: FxHashMap<BlockId, Vec<ValueId>>,
        state: Vec<ValueId>,
        params: Vec<ValueId>,
        this_param: ValueId,
        env_param: ValueId,
        warm_for_cold_deopt: bool,
        live_in: FxHashMap<u32, u128>,
    ) -> Self {
        let slot_count = reg_count + 1;
        Self {
            b,
            reg_count,
            max_arg_count,
            pure_for_self_call: false,
            caller_has_loop: true,
            outer_bytecode_len: 0,
            uses_this: false,
            uses_env_chain: false,
            is_pure_read_only: true,
            outer_strict: is_strict,
            cur_strict: is_strict,
            warm_for_cold_deopt,
            cur_block_is_header: true,
            env_stack_idx: None,
            global_env_len: None,
            expected_fn: None,
            snap,
            consts: HeapConstPool::default(),
            string_consts: Vec::new(),
            pc_to_block,
            block_params,
            state,
            state_ty: vec![TypeSet::ANY_JS; slot_count],
            reg_known_fns: vec![None; slot_count],
            array_init_cap: FxHashMap::default(),
            pending_poly_method: None,
            in_osr_tail: false,
            inline_slot_depth: 0,
            params,
            param_tys: vec![TypeSet::ANY_JS; max_arg_count as usize],
            this_param,
            env_param,
            vstack: Vec::new(),
            inline_depth: 0,
            inline_budget: super::inline::MAX_TOTAL_INLINE_BYTECODE,
            inline_stack: Vec::new(),
            inline_frame: None,
            inline_return_bb: None,
            inline_in_place: false,
            inline_ret_val: None,
            inline_ret_ty: TypeSet::empty(),
            inline_is_ctor: false,
            ctor_store_slots: None,
            ctor_chain: None,
            live_in,
            owned_str_append_pcs: FxHashSet::default(),
            perm_str_vals: FxHashSet::default(),
            latin1_char_vals: FxHashMap::default(),
            latin1_char_reg_in: FxHashMap::default(),
            typeof_src_vals: FxHashMap::default(),
            const_str_vals: FxHashMap::default(),
            for_of: ForOfPlan::default(),
            try_handler_ranges: Vec::new(),
            cur_outer_pc: 0,
        }
    }

    fn slot_bits(&self, slot: IndexOperand) -> u8 {
        self.snap
            .fb_bits
            .get(usize::from(slot))
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn reg_val(&self, reg: RegisterOperand) -> ValueId {
        self.state[usize::from(reg)]
    }

    pub(super) fn set_reg(&mut self, reg: RegisterOperand, val: ValueId, ty: TypeSet) {
        let idx = usize::from(reg);
        self.state[idx] = val;
        self.state_ty[idx] = ty;
        self.reg_known_fns[idx] = None;
    }

    #[inline]
    fn has_try_vstack(&self) -> bool {
        self.inline_frame.is_none()
            && !self.try_handler_ranges.is_empty()
            && self.for_of.loops.is_empty()
    }

    /// Moves a single pending `PushFromRegister` value (emitted by `try { return expr; } finally`)
    /// into the cross-block `(flag, value)` SSA slots so it survives `Jump`/`JumpTable` into `finally`.
    fn flush_try_vstack(&mut self) -> Result<(), BuildFailure> {
        if self.vstack.is_empty() {
            return Ok(());
        }
        if self.has_try_vstack() && self.vstack.len() == 1 {
            let (v, ty) = self.vstack.pop().ok_or(BuildFailure::Unsupported)?;
            let flag_slot = self.reg_count + 1;
            let val_slot = self.reg_count + 2;
            let t_val = self.c_val(ConstVal::Raw(RawValue::TRUE));
            self.state[flag_slot] = t_val;
            self.state_ty[flag_slot] = TypeSet::BOOL;
            self.state[val_slot] = v;
            self.state_ty[val_slot] = ty;
            return Ok(());
        }
        Err(BuildFailure::Unsupported)
    }

    #[inline]
    fn cur_outer_in_try(&self) -> bool {
        self.try_handler_ranges
            .iter()
            .any(|&(s, e)| self.cur_outer_pc >= s && self.cur_outer_pc < e)
    }

    pub(super) fn frame_state(&mut self, pc: u32) -> Option<FsId> {
        if !self.vstack.is_empty() {
            return None;
        }
        let in_try = self.cur_outer_in_try();
        let (function, outer, this, args, context) = match self.inline_frame.as_ref() {
            None => (
                FunctionRef::new(0),
                None,
                FsValue::Undefined,
                Vec::new(),
                FsValue::Undefined,
            ),
            Some(InlineFrame::Ctor { caller_fs }) => return Some(*caller_fs),
            Some(InlineFrame::Call {
                outer_fs,
                fn_href,
                raw_args,
                is_construct,
            }) => (
                FunctionRef::new(fn_href.raw()),
                Some(*outer_fs),
                FsValue::Value(self.this_param),
                raw_args.iter().map(|&v| FsValue::Value(v)).collect(),
                if *is_construct {
                    FsValue::Const(ConstVal::Raw(RawValue::TRUE))
                } else {
                    FsValue::Undefined
                },
            ),
        };
        let live_mask = if self.inline_frame.is_none() && in_try {
            u128::MAX
        } else {
            self.live_in.get(&pc).copied().unwrap_or(u128::MAX)
        };
        let base_slots = self.reg_count + 1;
        let has_iters = self.inline_frame.is_none() && !self.for_of.loops.is_empty();
        let has_try_vstack = self.has_try_vstack();
        let registers = self
            .state
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                if i < base_slots {
                    if i < 128 && ((live_mask >> i) & 1) != 0 {
                        FsValue::Value(v)
                    } else {
                        FsValue::OptimizedOut
                    }
                } else if has_try_vstack {
                    FsValue::Value(v)
                } else if has_iters && self.for_of.is_active_at((i - base_slots) / 2, pc) {
                    FsValue::Value(v)
                } else {
                    FsValue::OptimizedOut
                }
            })
            .collect();
        let fs_id = self.b.create_frame_state(FrameState {
            function,
            bytecode_offset: pc,
            outer,
            this,
            args,
            registers,
            context,
            after_call: None,
        });
        if in_try {
            self.b.record_try_exc_pc(fs_id, self.cur_outer_pc);
        }
        Some(fs_id)
    }

    pub(super) fn after_call_frame_state(
        &mut self,
        next_pc: u32,
        dst: RegisterOperand,
    ) -> Option<FsId> {
        if !self.vstack.is_empty() {
            return None;
        }
        let in_try = self.cur_outer_in_try();
        let (function, outer, this, args, context) = match self.inline_frame.as_ref() {
            None => (
                FunctionRef::new(0),
                None,
                FsValue::Undefined,
                Vec::new(),
                FsValue::Undefined,
            ),
            Some(InlineFrame::Ctor { .. }) => return None,
            Some(InlineFrame::Call {
                outer_fs,
                fn_href,
                raw_args,
                is_construct,
            }) => (
                FunctionRef::new(fn_href.raw()),
                Some(*outer_fs),
                FsValue::Value(self.this_param),
                raw_args.iter().map(|&v| FsValue::Value(v)).collect(),
                if *is_construct {
                    FsValue::Const(ConstVal::Raw(RawValue::TRUE))
                } else {
                    FsValue::Undefined
                },
            ),
        };
        let dst_idx = usize::from(dst);
        let dst_reg = u16::try_from(u32::from(dst)).ok()?;
        let preserve_outer_try = self.inline_frame.is_none() && in_try;
        let live_mask = if preserve_outer_try {
            u128::MAX
        } else {
            self.live_in.get(&next_pc).copied().unwrap_or(u128::MAX)
        };
        let base_slots = self.reg_count + 1;
        let has_iters = self.inline_frame.is_none() && !self.for_of.loops.is_empty();
        let has_try_vstack = self.has_try_vstack();
        let registers = self
            .state
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                if i < base_slots {
                    if (i != dst_idx || preserve_outer_try)
                        && i < 128
                        && ((live_mask >> i) & 1) != 0
                    {
                        FsValue::Value(v)
                    } else {
                        FsValue::OptimizedOut
                    }
                } else if has_try_vstack {
                    FsValue::Value(v)
                } else if i != dst_idx
                    && has_iters
                    && self.for_of.is_active_at((i - base_slots) / 2, next_pc)
                {
                    FsValue::Value(v)
                } else {
                    FsValue::OptimizedOut
                }
            })
            .collect();
        let fs_id = self.b.create_frame_state(FrameState {
            function,
            bytecode_offset: next_pc,
            outer,
            this,
            args,
            registers,
            context,
            after_call: Some(Reg::new(dst_reg)),
        });
        if in_try {
            self.b.record_try_exc_pc(fs_id, self.cur_outer_pc);
        }
        Some(fs_id)
    }

    #[inline]
    pub(super) const fn can_soft_deopt_cold(&self) -> bool {
        self.warm_for_cold_deopt
            && !self.cur_block_is_header
            && self.vstack.is_empty()
            && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
    }

    fn param_val(&self, idx: u16) -> Option<ValueId> {
        self.params.get(usize::from(idx)).copied()
    }

    pub(super) fn emit_blocks(
        &mut self,
        decoded: &[DecodedInst],
        leaders: &[u32],
    ) -> Result<(), BuildFailure> {
        self.emit_blocks_in(decoded, leaders, leaders)
    }

    pub(super) fn emit_blocks_in(
        &mut self,
        decoded: &[DecodedInst],
        all_leaders: &[u32],
        reachable: &[u32],
    ) -> Result<(), BuildFailure> {
        for &leader_pc in reachable {
            let pos = all_leaders.binary_search(&leader_pc).unwrap_or(0);
            let next_leader = all_leaders.get(pos + 1).copied();
            let next_pc_bound = next_leader.unwrap_or(u32::MAX);
            let bb = self.pc_to_block[&leader_pc];
            self.b.switch_to_block(bb);
            self.cur_block_is_header = leader_pc == 0;
            self.state = self.block_params[&bb].clone();
            self.state_ty.fill(TypeSet::ANY_JS);
            self.seed_block_latin1_chars(leader_pc);
            for slot in &mut self.reg_known_fns {
                *slot = None;
            }
            self.pending_poly_method = None;
            self.vstack.clear();

            let start = decoded.partition_point(|d| d.pc < leader_pc);
            let end =
                next_leader.map_or(decoded.len(), |nl| decoded.partition_point(|d| d.pc < nl));
            let block_slice = &decoded[start..end];
            let mut terminated = false;
            for (idx, item) in block_slice.iter().enumerate() {
                if item.pc >= next_pc_bound || terminated {
                    break;
                }
                if self.inline_frame.is_none() {
                    self.cur_outer_pc = item.pc;
                }
                let ctor_special = self.inline_is_ctor
                    && matches!(
                        item.instr,
                        Instruction::SuperCall { .. }
                            | Instruction::SuperCallDerived
                            | Instruction::BindThisValue { .. }
                    );
                if !(is_supported_instr(&item.instr)
                    || self.for_of.is_managed_pc(item.pc)
                    || ctor_special)
                {
                    if !self.cur_block_is_header
                        && self.vstack.is_empty()
                        && self.pending_poly_method.is_none()
                        && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    {
                        let fs = self.frame_state(item.pc).ok_or(BuildFailure::Unsupported)?;
                        self.b.terminate(Terminator::Deopt {
                            fs,
                            reason: DeoptReason::Unreached,
                        });
                        terminated = true;
                        break;
                    }
                    return Err(BuildFailure::Unsupported);
                }
                self.maybe_activate_ctor_tail_frame(item.pc);
                terminated =
                    self.emit_instr(&item.instr, item.pc, item.next_pc, &block_slice[idx + 1..])?;
            }

            if !terminated {
                self.flush_try_vstack()?;
            }
            if !self.vstack.is_empty() || self.pending_poly_method.is_some() {
                return Err(BuildFailure::Unsupported);
            }
            if !terminated {
                if let Some(fallthrough_pc) = next_leader
                    && let Some(&target) = self.pc_to_block.get(&fallthrough_pc)
                {
                    self.b.terminate(Terminator::Jump {
                        target,
                        args: self.state.clone(),
                    });
                } else {
                    self.terminate_return();
                }
            }
        }
        Ok(())
    }

    pub(super) fn terminate_return(&mut self) {
        let (ret_val, ret_ty) = if self.inline_is_ctor {
            (self.this_param, TypeSet::OBJECT)
        } else {
            (self.state[self.reg_count], self.state_ty[self.reg_count])
        };
        if self.inline_frame.is_some() {
            self.inline_ret_ty = self.inline_ret_ty.union(ret_ty);
        }
        if self.inline_in_place {
            self.inline_ret_val = Some(ret_val);
            return;
        }
        if let Some(ret_bb) = self.inline_return_bb {
            self.b.terminate(Terminator::Jump {
                target: ret_bb,
                args: vec![ret_val],
            });
        } else {
            self.b.terminate(Terminator::Return(ret_val));
        }
    }

    pub(super) fn c_val(&mut self, c: ConstVal) -> ValueId {
        self.b.emit_val(Op::Const(c), None)
    }

    pub(super) fn c_i32(&mut self, n: i32) -> ValueId {
        self.c_val(ConstVal::Int32(n))
    }

    fn c_f64(&mut self, x: f64) -> ValueId {
        self.c_val(ConstVal::Float64(x.to_bits()))
    }

    pub(super) fn emit_instr(
        &mut self,
        instr: &Instruction,
        pc: u32,
        next_pc: u32,
        block_tail: &[DecodedInst],
    ) -> Result<bool, BuildFailure> {
        match *instr {
            Instruction::Move { dst, src } => {
                let s = usize::from(src);
                let fns = self.reg_known_fns[s].clone();
                self.set_reg(dst, self.state[s], self.state_ty[s]);
                self.reg_known_fns[usize::from(dst)] = fns;
            }
            Instruction::StoreUndefined { dst } => {
                let v = self.c_val(ConstVal::Undefined);
                self.set_reg(dst, v, TypeSet::UNDEFINED);
            }
            Instruction::StoreNull { dst } => {
                let v = self.c_val(ConstVal::Null);
                self.set_reg(dst, v, TypeSet::NULL);
            }
            Instruction::StoreTrue { dst } => {
                let v = self.c_val(ConstVal::Raw(RawValue::TRUE));
                self.set_reg(dst, v, TypeSet::BOOL);
            }
            Instruction::StoreFalse { dst } => {
                let v = self.c_val(ConstVal::Raw(RawValue::FALSE));
                self.set_reg(dst, v, TypeSet::BOOL);
            }
            Instruction::StoreZero { dst } => self.emit_const_i32(dst, 0),
            Instruction::StoreOne { dst } => self.emit_const_i32(dst, 1),
            Instruction::StoreInt8 { dst, value } => self.emit_const_i32(dst, i32::from(value)),
            Instruction::StoreInt16 { dst, value } => self.emit_const_i32(dst, i32::from(value)),
            Instruction::StoreInt32 { dst, value } => self.emit_const_i32(dst, value),
            Instruction::StoreFloat { dst, value } => self.emit_const_f64(dst, f64::from(value)),
            Instruction::StoreDouble { dst, value } => self.emit_const_f64(dst, value),
            Instruction::StoreLiteral { dst, index } => self.emit_store_literal(dst, index)?,
            Instruction::StoreRegexp {
                dst,
                pattern_index,
                flags_index,
            } => self.emit_store_regexp(dst, pattern_index, flags_index, next_pc)?,
            Instruction::ConcatToString { dst, ref values } => {
                if values.len() > 64 {
                    return Err(BuildFailure::Unsupported);
                }
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let vals: Vec<ValueId> = values.iter().map(|&r| self.reg_val(r)).collect();
                let res = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::ConcatSlice, vals),
                    Some(after_fs),
                );
                self.set_reg(dst, res, TypeSet::STRING);
            }
            Instruction::GetArgument { index, dst } => {
                let idx = u16::try_from(u32::from(index)).map_err(|_| BuildFailure::Unsupported)?;
                let v = self.param_val(idx).ok_or(BuildFailure::Unsupported)?;
                let ty = self
                    .param_tys
                    .get(usize::from(idx))
                    .copied()
                    .unwrap_or(TypeSet::ANY_JS);
                self.set_reg(dst, v, ty);
            }
            Instruction::This { dst } => self.emit_this_load(dst),
            Instruction::GetFunctionObject { function_object } => {
                if self.inline_is_ctor {
                    self.emit_inlined_ctor_get_fn_obj(function_object)?;
                } else {
                    self.emit_get_function_object(function_object)?;
                }
            }
            Instruction::GetHomeObject { function } => {
                self.emit_get_home_object(function, pc)?;
            }
            Instruction::IsObject { value } => {
                return self.emit_is_object(value, pc);
            }
            Instruction::TypeOf { value } => {
                let ty = self.state_ty[usize::from(value)];
                let folded =
                    if ty == TypeSet::INT32 || ty == TypeSet::DOUBLE || ty == TypeSet::NUMBER {
                        Some(crate::js_string!("number"))
                    } else if ty == TypeSet::STRING {
                        Some(crate::js_string!("string"))
                    } else if ty == TypeSet::BOOL {
                        Some(crate::js_string!("boolean"))
                    } else if ty == TypeSet::UNDEFINED {
                        Some(crate::js_string!("undefined"))
                    } else if ty == TypeSet::NULL {
                        Some(crate::js_string!("object"))
                    } else if ty == TypeSet::SYMBOL {
                        Some(crate::js_string!("symbol"))
                    } else if ty == TypeSet::BIGINT {
                        Some(crate::js_string!("bigint"))
                    } else {
                        None
                    };
                let res = if let Some(s) = folded {
                    let raw = crate::value::inner::pack_string_leaf(s.clone());
                    self.string_consts.push(s.clone());
                    let v = self.c_val(ConstVal::Raw(raw));
                    self.const_str_vals.insert(v, s);
                    v
                } else {
                    let v = self.reg_val(value);
                    let res = self
                        .b
                        .emit_val(Op::CallRuntime(RuntimeFn::TypeOf, vec![v]), None);
                    self.typeof_src_vals.insert(res, v);
                    res
                };
                self.set_reg(value, res, TypeSet::STRING);
            }
            Instruction::In { dst, lhs, rhs } => {
                self.is_pure_read_only = false;
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
                let res = self
                    .b
                    .emit_val(Op::CallRuntime(RuntimeFn::In, vec![lv, rv]), Some(after_fs));
                self.set_reg(dst, res, TypeSet::BOOL);
            }
            Instruction::InstanceOf { dst, lhs, rhs } => {
                self.is_pure_read_only = false;
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
                let res = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::InstanceOf, vec![lv, rv]),
                    Some(after_fs),
                );
                self.set_reg(dst, res, TypeSet::BOOL);
            }
            Instruction::GetPrototype { object } => {
                if self.inline_is_ctor {
                    self.emit_inlined_ctor_get_super_proto(object)?;
                } else {
                    self.emit_get_prototype(object, pc)?;
                }
            }
            Instruction::SetAccumulator { src } => {
                let s = usize::from(src);
                self.state[self.reg_count] = self.state[s];
                self.state_ty[self.reg_count] = self.state_ty[s];
            }
            Instruction::SetRegisterFromAccumulator { dst } => {
                let (acc, ty) = (self.state[self.reg_count], self.state_ty[self.reg_count]);
                self.set_reg(dst, acc, ty);
            }
            Instruction::PushFromRegister { src } => {
                let s = usize::from(src);
                self.vstack.push((self.state[s], self.state_ty[s]));
            }
            Instruction::PopIntoRegister { dst } => {
                let (v, ty) = if let Some(pair) = self.vstack.pop() {
                    pair
                } else if self.has_try_vstack() {
                    let flag_slot = self.reg_count + 1;
                    let val_slot = self.reg_count + 2;
                    let pair = (self.state[val_slot], self.state_ty[val_slot]);
                    let f_val = self.c_val(ConstVal::Raw(RawValue::FALSE));
                    let undef = self.c_val(ConstVal::Undefined);
                    self.state[flag_slot] = f_val;
                    self.state_ty[flag_slot] = TypeSet::BOOL;
                    self.state[val_slot] = undef;
                    self.state_ty[val_slot] = TypeSet::UNDEFINED;
                    pair
                } else {
                    return Err(BuildFailure::Unsupported);
                };
                self.set_reg(dst, v, ty);
            }
            Instruction::SuperCall { argument_count } => {
                self.emit_inlined_super_call(usize::from(argument_count))?;
            }
            Instruction::SuperCallDerived => {
                self.emit_inlined_super_call_derived()?;
            }
            Instruction::BindThisValue { .. } => {
                if !self.inline_is_ctor {
                    return Err(BuildFailure::Unsupported);
                }
            }
            Instruction::Pop => {
                if self.vstack.pop().is_none() {
                    if self.has_try_vstack() {
                        let flag_slot = self.reg_count + 1;
                        let val_slot = self.reg_count + 2;
                        let f_val = self.c_val(ConstVal::Raw(RawValue::FALSE));
                        let undef = self.c_val(ConstVal::Undefined);
                        self.state[flag_slot] = f_val;
                        self.state_ty[flag_slot] = TypeSet::BOOL;
                        self.state[val_slot] = undef;
                        self.state_ty[val_slot] = TypeSet::UNDEFINED;
                    } else {
                        return Err(BuildFailure::Unsupported);
                    }
                }
            }
            Instruction::CheckReturn => {}
            Instruction::Return => {
                if !self.vstack.is_empty() {
                    return Err(BuildFailure::Unsupported);
                }
                self.terminate_return();
                return Ok(true);
            }
            Instruction::Throw { .. } | Instruction::ThrowNewTypeError { .. } => {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                self.b.terminate(Terminator::Deopt {
                    fs,
                    reason: DeoptReason::GuardFail,
                });
                return Ok(true);
            }
            Instruction::Jump { address } | Instruction::JumpLoop { address } => {
                self.flush_try_vstack()?;
                let target = *self
                    .pc_to_block
                    .get(&u32::from(address))
                    .ok_or(BuildFailure::Unsupported)?;
                self.b.terminate(Terminator::Jump {
                    target,
                    args: self.state.clone(),
                });
                return Ok(true);
            }
            Instruction::JumpTable {
                index,
                ref addresses,
            } => {
                self.flush_try_vstack()?;
                let idx_usize = index as usize;
                if idx_usize >= self.reg_count {
                    return Err(BuildFailure::Unsupported);
                }
                let idx_val = self.state[idx_usize];
                for (i, &addr) in addresses.iter().enumerate() {
                    let target = *self
                        .pc_to_block
                        .get(&u32::from(addr))
                        .ok_or(BuildFailure::Unsupported)?;
                    let i_i32 = i32::try_from(i).map_err(|_| BuildFailure::Unsupported)?;
                    let k_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(i_i32)));
                    let matched = self.b.emit_val(Op::CmpTaggedIdentity(idx_val, k_raw), None);
                    let next_bb = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: matched,
                        then_target: target,
                        then_args: self.state.clone(),
                        else_target: next_bb,
                        else_args: Vec::new(),
                    });
                    self.b.switch_to_block(next_bb);
                }
                if let Some(&fallthrough) = self.pc_to_block.get(&next_pc) {
                    self.b.terminate(Terminator::Jump {
                        target: fallthrough,
                        args: self.state.clone(),
                    });
                } else {
                    self.terminate_return();
                }
                return Ok(true);
            }
            _ => return self.emit_mem_or_compute(instr, pc, next_pc, block_tail),
        }
        Ok(false)
    }

    fn emit_mem_or_compute(
        &mut self,
        instr: &Instruction,
        pc: u32,
        next_pc: u32,
        block_tail: &[DecodedInst],
    ) -> Result<bool, BuildFailure> {
        match *instr {
            Instruction::GetName { dst, binding_index } => {
                self.emit_get_name(dst, binding_index, pc)?;
                Ok(false)
            }
            Instruction::SetName { src, binding_index } => {
                self.emit_set_name(src, binding_index, pc)?;
                Ok(false)
            }
            Instruction::GetNameGlobal {
                dst,
                binding_index,
                ic_index,
                slot,
            } => self.emit_get_name_global(dst, binding_index, ic_index, slot, pc),
            Instruction::GetPropertyByName {
                dst,
                value,
                ic_index,
                slot,
                ..
            }
            | Instruction::GetLengthProperty {
                dst,
                value,
                ic_index,
                slot,
                ..
            } => self.emit_get_named(dst, value, ic_index, slot, pc, next_pc, block_tail),
            Instruction::GetPropertyByNameWithThis {
                dst,
                value,
                ic_index,
                ..
            } => self.emit_get_named_with_this(dst, value, ic_index, pc),
            Instruction::SetPropertyByName {
                value,
                object,
                ic_index,
                slot,
            } => self.emit_set_named(value, object, ic_index, slot, pc, next_pc),
            Instruction::GetPropertyByValue {
                dst,
                key,
                receiver,
                object,
                slot,
            }
            | Instruction::GetPropertyByValuePush {
                dst,
                key,
                receiver,
                object,
                slot,
            } => self.emit_get_keyed(dst, key, receiver, object, slot, pc, next_pc),
            Instruction::SetPropertyByValue {
                value,
                key,
                receiver,
                object,
                slot,
            } => self.emit_set_keyed(value, key, receiver, object, slot, pc, next_pc),
            Instruction::StoreEmptyObject { dst } => {
                self.emit_store_empty_object(dst, pc)?;
                Ok(false)
            }
            Instruction::StoreObjectLiteral { dst, index } => {
                self.emit_store_object_literal(dst, index, pc)
            }
            Instruction::InitInObjectSlot {
                object,
                value,
                index,
            } => {
                self.emit_init_in_object_slot(object, value, index, pc, next_pc)?;
                Ok(false)
            }
            Instruction::StoreNewArray { dst } => {
                self.emit_store_new_array(dst, pc, block_tail)?;
                Ok(false)
            }
            Instruction::StoreArrayLiteral { dst, index } => {
                self.emit_store_array_literal(dst, index, pc)
            }
            Instruction::PushValueToArray { value, array } => {
                self.emit_push_value_to_array(value, array, pc, next_pc)?;
                Ok(false)
            }
            Instruction::CallReg {
                dst,
                this,
                func,
                args_start,
                argument_count,
                slot,
            } => self.emit_call_reg(
                dst,
                this,
                func,
                args_start,
                argument_count,
                slot,
                pc,
                next_pc,
                block_tail,
            ),
            Instruction::ConstructReg {
                dst,
                func,
                args_start,
                argument_count,
                slot,
            } => self.emit_construct_reg(dst, func, args_start, argument_count, slot, pc, next_pc),
            Instruction::GetIterator { src } => {
                self.emit_for_of_get_iterator(src, pc)?;
                Ok(false)
            }
            Instruction::IteratorNext => self.emit_for_of_step(pc),
            Instruction::IteratorValue { .. } if self.for_of.by_iter_val.contains_key(&pc) => {
                Ok(false)
            }
            Instruction::JumpIfNotEqual { address, lhs, rhs } => self
                .emit_jump_not_eq(address, lhs, rhs, pc, next_pc)
                .ok_or(BuildFailure::Unsupported),
            Instruction::Case {
                address,
                value,
                condition,
            } => self
                .emit_case(address, value, condition, pc, next_pc)
                .ok_or(BuildFailure::Unsupported),
            _ => self
                .emit_arith_or_bit(instr, pc, next_pc)
                .ok_or(BuildFailure::Unsupported),
        }
    }

    fn emit_jump_not_eq(
        &mut self,
        address: Address,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) -> Option<bool> {
        let fs = self.frame_state(pc)?;
        let (l_ty, r_ty) = (
            self.state_ty[usize::from(lhs)],
            self.state_ty[usize::from(rhs)],
        );
        let jump_bb = *self.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.pc_to_block.get(&next_pc)?;
        // `null != <object>` is always true per Abstract Equality Comparison (used by `super`).
        if (l_ty == TypeSet::NULL && r_ty == TypeSet::OBJECT)
            || (r_ty == TypeSet::NULL && l_ty == TypeSet::OBJECT)
        {
            self.b.terminate(Terminator::Jump {
                target: jump_bb,
                args: self.state.clone(),
            });
            return Some(true);
        }
        let cond = if let Some(fused) = self.try_emit_typeof_cmp(lhs, rhs) {
            fused
        } else if is_identity_safe_ty(l_ty) || is_identity_safe_ty(r_ty) {
            let (a, b) = (self.reg_val(lhs), self.reg_val(rhs));
            self.b.emit_val(Op::CmpTaggedIdentity(a, b), None)
        } else if l_ty == TypeSet::DOUBLE || r_ty == TypeSet::DOUBLE {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            self.b.emit_val(Op::CmpF64(FloatCmp::Eq, a, b), None)
        } else {
            let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
            self.b.emit_val(Op::CmpI32(IntCmp::Eq, a, b), None)
        };
        self.branch_state(cond, fall_bb, jump_bb);
        Some(true)
    }

    fn emit_arith_or_bit(&mut self, instr: &Instruction, pc: u32, next_pc: u32) -> Option<bool> {
        if let Some((op, ops)) = as_num_bin(instr) {
            return self.emit_num_bin(op, ops, pc, next_pc);
        }
        if let Some((op, ops)) = as_bit_op(instr) {
            self.emit_bit(op, ops, pc)?;
            return Some(false);
        }
        match *instr {
            Instruction::Inc { dst, src } => self.emit_inc_dec(true, dst, src, pc)?,
            Instruction::Dec { dst, src } => self.emit_inc_dec(false, dst, src, pc)?,
            Instruction::Neg { value } => self.emit_neg(value, pc)?,
            Instruction::BitNot { value } => self.emit_bit_not(value, pc)?,
            Instruction::LogicalNot { value } => self.emit_logical_not(value, pc)?,
            _ => return self.emit_cmp_or_branch(instr, pc, next_pc),
        }
        Some(false)
    }

    fn emit_cmp_or_branch(&mut self, instr: &Instruction, pc: u32, next_pc: u32) -> Option<bool> {
        if let Some((op, (dst, lhs, rhs, slot))) = as_cmp_op(instr) {
            self.emit_cmp_store(op, dst, lhs, rhs, slot, pc)?;
            return Some(false);
        }
        if let Some((op, address, lhs, rhs, slot)) = as_fused_jump(instr) {
            return self.emit_fused_jump(op, address, lhs, rhs, slot, (pc, next_pc));
        }
        match *instr {
            Instruction::JumpIfTrue { address, value }
            | Instruction::LogicalOr { address, value } => {
                self.emit_jump_truthy(true, address, value, pc, next_pc)
            }
            Instruction::JumpIfFalse { address, value }
            | Instruction::LogicalAnd { address, value } => {
                self.emit_jump_truthy(false, address, value, pc, next_pc)
            }
            Instruction::JumpIfNotUndefined { address, value } => {
                self.emit_jump_nullish(NullishJump::NotUndef, address, value, next_pc)
            }
            Instruction::JumpIfNullOrUndefined { address, value } => {
                self.emit_jump_nullish(NullishJump::Nullish, address, value, next_pc)
            }
            Instruction::Coalesce { address, value } => {
                self.emit_jump_nullish(NullishJump::NotNullish, address, value, next_pc)
            }
            _ => None,
        }
    }

    pub(super) fn guard_unbox_i32(&mut self, reg: RegisterOperand, fs: FsId) -> ValueId {
        let v = self.reg_val(reg);
        self.b.emit_void(Op::GuardInt32(v), Some(fs));
        self.b.emit_val(Op::UnboxInt32(v), None)
    }

    pub(super) fn guard_unbox_f64(&mut self, reg: RegisterOperand, fs: FsId) -> ValueId {
        let v = self.reg_val(reg);
        self.b.emit_void(Op::GuardNumber(v), Some(fs));
        self.b.emit_val(Op::UnboxFloat64(v), None)
    }

    pub(super) fn box_set_i32(&mut self, dst: RegisterOperand, val: ValueId) {
        let boxed = self.b.emit_val(Op::BoxInt32(val), None);
        self.set_reg(dst, boxed, TypeSet::INT32);
    }

    pub(super) fn box_set_f64(&mut self, dst: RegisterOperand, val: ValueId) {
        let boxed = self.b.emit_val(Op::BoxFloat64(val), None);
        self.set_reg(dst, boxed, TypeSet::DOUBLE);
    }

    fn emit_const_i32(&mut self, dst: RegisterOperand, val: i32) {
        let c = self.c_i32(val);
        self.box_set_i32(dst, c);
    }

    fn emit_const_f64(&mut self, dst: RegisterOperand, val: f64) {
        let c = self.c_f64(val);
        self.box_set_f64(dst, c);
    }

    fn emit_num_bin(
        &mut self,
        op: NumBin,
        ops: BinOperands,
        pc: u32,
        next_pc: u32,
    ) -> Option<bool> {
        let (dst, lhs, rhs, slot) = ops;
        let fs = self.frame_state(pc)?;
        let bits = self.slot_bits(slot);
        let non_num = bits & (type_bits::STRING | type_bits::BIGINT | type_bits::OTHER);
        let l_str = self.state_ty[usize::from(lhs)] == TypeSet::STRING;
        let r_str = self.state_ty[usize::from(rhs)] == TypeSet::STRING;
        if matches!(op, NumBin::Add)
            && (non_num != 0 || l_str || r_str)
            && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
        {
            let after_fs = self.after_call_frame_state(next_pc, dst)?;
            let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
            let is_owned_append =
                self.inline_frame.is_none() && self.owned_str_append_pcs.contains(&pc);
            let rt_fn = if is_owned_append {
                self.is_pure_read_only = false;
                RuntimeFn::StringAppendOwned
            } else {
                RuntimeFn::AddGeneric
            };
            let res = self
                .b
                .emit_val(Op::CallRuntime(rt_fn, vec![lv, rv]), Some(after_fs));
            let res_ty = if l_str || r_str || is_owned_append {
                TypeSet::STRING
            } else {
                TypeSet::ANY_JS
            };
            self.set_reg(dst, res, res_ty);
            return Some(false);
        }
        let use_float = matches!(op, NumBin::Div)
            || (bits & (type_bits::DOUBLE | type_bits::INT32_OVERFLOWED)) != 0
            || self.state_ty[usize::from(lhs)] == TypeSet::DOUBLE
            || self.state_ty[usize::from(rhs)] == TypeSet::DOUBLE;

        if non_num != 0 || l_str || r_str || (matches!(op, NumBin::Mod) && use_float) {
            self.b.terminate(Terminator::Deopt {
                fs,
                reason: DeoptReason::TypeMismatch,
            });
            return Some(true);
        }
        if use_float {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            let mir_op = match op {
                NumBin::Add => Op::AddF64(a, b),
                NumBin::Sub => Op::SubF64(a, b),
                NumBin::Mul => Op::MulF64(a, b),
                NumBin::Div => Op::DivF64(a, b),
                NumBin::Mod => unreachable!(),
            };
            let res = self.b.emit_val(mir_op, None);
            self.box_set_f64(dst, res);
            return Some(false);
        }
        let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
        if matches!(op, NumBin::Mod) {
            let zero = self.c_i32(0);
            let non_neg = self.b.emit_val(Op::CmpI32(IntCmp::Ge, a, zero), None);
            self.emit_deopt_if_false(non_neg, fs, DeoptReason::Overflow);
        }
        let mir_op = match op {
            NumBin::Add => Op::AddI32(a, b, OnOverflow::Deopt),
            NumBin::Sub => Op::SubI32(a, b, OnOverflow::Deopt),
            NumBin::Mul => Op::MulI32(a, b, OnOverflow::Deopt),
            NumBin::Mod => Op::ModI32(a, b, OnOverflow::Deopt),
            NumBin::Div => unreachable!(),
        };
        let res = self.b.emit_val(mir_op, Some(fs));
        self.box_set_i32(dst, res);
        Some(false)
    }

    fn guard_to_i32_for_bit(
        &mut self,
        reg: RegisterOperand,
        allow_float: bool,
        fs: FsId,
    ) -> ValueId {
        if allow_float && self.state_ty[usize::from(reg)] != TypeSet::INT32 {
            let f = self.guard_unbox_f64(reg, fs);
            let abs_f = self
                .b
                .emit_val(Op::Intrinsic(IntrinsicOp::MathAbsF64(f)), None);
            // `2^63`: every finite `f64` with `|f| < 2^63` has `|trunc(f)| <= 2^63 - 1024 <= i64::MAX`,
            // so `TruncateToInt32(f)` (`fcvt_to_sint(I64) as i32`) is 100% bit-exact with ECMA-262
            // `ToInt32(f)`. NaN / Inf / `|f| >= 2^63` compare false and deoptimize to T1/T0.
            let limit = self.c_f64(9_223_372_036_854_775_808.0);
            let in_range = self
                .b
                .emit_val(Op::CmpF64(FloatCmp::Lt, abs_f, limit), None);
            self.emit_deopt_if_false(in_range, fs, DeoptReason::Overflow);
            return self.b.emit_val(Op::TruncateToInt32(f), None);
        }
        self.guard_unbox_i32(reg, fs)
    }

    fn emit_bit(&mut self, op: BitOp, ops: BinOperands, pc: u32) -> Option<()> {
        let (dst, lhs, rhs, slot) = ops;
        let fs = self.frame_state(pc)?;
        let bits = self.slot_bits(slot);
        let allow_float = (bits & (type_bits::DOUBLE | type_bits::INT32_OVERFLOWED)) != 0
            || self.state_ty[usize::from(lhs)] == TypeSet::DOUBLE
            || self.state_ty[usize::from(rhs)] == TypeSet::DOUBLE;
        let a = self.guard_to_i32_for_bit(lhs, allow_float, fs);
        let b = self.guard_to_i32_for_bit(rhs, allow_float, fs);
        let res = self.b.emit_val(Op::BitOpI32(op, a, b), None);
        if matches!(op, BitOp::Ushr) {
            let zero = self.c_i32(0);
            let fits_i32 = self.b.emit_val(Op::CmpI32(IntCmp::Ge, res, zero), None);
            if allow_float {
                let (i32_bb, f64_bb, merge_bb) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                let out_param = self.b.add_block_param(
                    merge_bb,
                    Repr::Tagged,
                    TypeSet::INT32.union(TypeSet::DOUBLE),
                );
                self.b.terminate(Terminator::Branch {
                    cond: fits_i32,
                    then_target: i32_bb,
                    then_args: Vec::new(),
                    else_target: f64_bb,
                    else_args: Vec::new(),
                });
                self.b.switch_to_block(i32_bb);
                let boxed_int = self.b.emit_val(Op::BoxInt32(res), None);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![boxed_int],
                });
                self.b.switch_to_block(f64_bb);
                let as_f64 = self.b.emit_val(Op::Uint32ToFloat64(res), None);
                let boxed_float = self.b.emit_val(Op::BoxFloat64(as_f64), None);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![boxed_float],
                });
                self.b.switch_to_block(merge_bb);
                self.set_reg(dst, out_param, TypeSet::INT32.union(TypeSet::DOUBLE));
                return Some(());
            }
            self.emit_deopt_if_false(fits_i32, fs, DeoptReason::Overflow);
        }
        self.box_set_i32(dst, res);
        Some(())
    }

    fn emit_inc_dec(
        &mut self,
        is_inc: bool,
        dst: RegisterOperand,
        src: RegisterOperand,
        pc: u32,
    ) -> Option<()> {
        let fs = self.frame_state(pc)?;
        if self.state_ty[usize::from(src)] == TypeSet::DOUBLE {
            let (a, one) = (self.guard_unbox_f64(src, fs), self.c_f64(1.0));
            let res = self.b.emit_val(
                if is_inc {
                    Op::AddF64(a, one)
                } else {
                    Op::SubF64(a, one)
                },
                None,
            );
            self.box_set_f64(dst, res);
            return Some(());
        }
        let (a, one) = (self.guard_unbox_i32(src, fs), self.c_i32(1));
        let op = if is_inc {
            Op::AddI32(a, one, OnOverflow::Deopt)
        } else {
            Op::SubI32(a, one, OnOverflow::Deopt)
        };
        let res = self.b.emit_val(op, Some(fs));
        self.box_set_i32(dst, res);
        Some(())
    }

    fn emit_neg(&mut self, value: RegisterOperand, pc: u32) -> Option<()> {
        let fs = self.frame_state(pc)?;
        if self.state_ty[usize::from(value)] != TypeSet::INT32 {
            let (f, m1) = (self.guard_unbox_f64(value, fs), self.c_f64(-1.0));
            let res = self.b.emit_val(Op::MulF64(f, m1), None);
            self.box_set_f64(value, res);
            return Some(());
        }
        let (x, zero) = (self.guard_unbox_i32(value, fs), self.c_i32(0));
        let non_zero = self.b.emit_val(Op::CmpI32(IntCmp::Ne, x, zero), None);
        self.emit_deopt_if_false(non_zero, fs, DeoptReason::Overflow);
        let res = self
            .b
            .emit_val(Op::SubI32(zero, x, OnOverflow::Deopt), Some(fs));
        self.box_set_i32(value, res);
        Some(())
    }

    fn emit_bit_not(&mut self, value: RegisterOperand, pc: u32) -> Option<()> {
        let fs = self.frame_state(pc)?;
        let (x, m1) = (self.guard_unbox_i32(value, fs), self.c_i32(-1));
        let res = self.b.emit_val(Op::BitOpI32(BitOp::Xor, x, m1), None);
        self.box_set_i32(value, res);
        Some(())
    }

    fn emit_logical_not(&mut self, value: RegisterOperand, pc: u32) -> Option<()> {
        let fs = self.frame_state(pc)?;
        let cond = self.emit_to_bool_fast(value, fs);
        let boxed = self.box_bool_inverted(cond, true);
        self.set_reg(value, boxed, TypeSet::BOOL);
        Some(())
    }

    pub(super) fn seed_block_latin1_chars(&mut self, leader_pc: u32) {
        if self.inline_frame.is_some() {
            return;
        }
        let Some(&mask) = self.latin1_char_reg_in.get(&leader_pc) else {
            return;
        };
        if mask == 0 {
            return;
        }
        let limit = (self.reg_count + 1).min(128);
        let mut bits = mask;
        while bits != 0 {
            let idx = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if idx < limit {
                let val = self.state[idx];
                self.state_ty[idx] = TypeSet::STRING;
                self.perm_str_vals.insert(val);
                self.latin1_char_vals.entry(val).or_insert(None);
            }
        }
    }

    fn latin1_char_byte_val(&mut self, reg: RegisterOperand) -> Option<ValueId> {
        let v = self.reg_val(reg);
        let opt_byte = *self.latin1_char_vals.get(&v)?;
        Some(match opt_byte {
            Some(b) => self.c_i32(i32::from(b)),
            None => self
                .b
                .emit_val(Op::Intrinsic(IntrinsicOp::Latin1CharByte(v)), None),
        })
    }

    fn emit_case(
        &mut self,
        address: Address,
        value: RegisterOperand,
        condition: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) -> Option<bool> {
        if !self.vstack.is_empty() {
            return None;
        }
        let cond = self.emit_strict_eq_bool_inner(value, condition, None, pc)?;
        let jump_bb = *self.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.pc_to_block.get(&next_pc)?;
        self.branch_state(cond, jump_bb, fall_bb);
        Some(true)
    }

    fn emit_cmp_bool(
        &mut self,
        op: RelCmp,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<ValueId> {
        let fs = self.frame_state(pc)?;
        let bits = self.slot_bits(slot);
        let (l_ty, r_ty) = (
            self.state_ty[usize::from(lhs)],
            self.state_ty[usize::from(rhs)],
        );
        let has_str = l_ty == TypeSet::STRING
            || r_ty == TypeSet::STRING
            || (bits & compare_bits::STRING) != 0;
        if has_str {
            if self.latin1_char_vals.contains_key(&self.reg_val(lhs))
                && self.latin1_char_vals.contains_key(&self.reg_val(rhs))
                && let (Some(a), Some(b)) = (
                    self.latin1_char_byte_val(lhs),
                    self.latin1_char_byte_val(rhs),
                )
            {
                return Some(self.b.emit_val(Op::CmpI32(op.to_int(), a, b), None));
            }
            let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
            self.b.emit_void(Op::GuardString(lv), Some(fs));
            self.b.emit_void(Op::GuardString(rv), Some(fs));
            let cmp_raw = self.b.emit_val(
                Op::CallRuntime(RuntimeFn::StringCmp, vec![lv, rv]),
                Some(fs),
            );
            let cmp_i32 = self.b.emit_val(Op::UnboxInt32(cmp_raw), None);
            let zero = self.c_i32(0);
            return Some(
                self.b
                    .emit_val(Op::CmpI32(op.to_int(), cmp_i32, zero), None),
            );
        }
        let use_float = (bits & compare_bits::NUMBER) != 0
            || l_ty == TypeSet::DOUBLE
            || r_ty == TypeSet::DOUBLE;
        if use_float {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            return Some(self.b.emit_val(Op::CmpF64(op.to_float(), a, b), None));
        }
        let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
        Some(self.b.emit_val(Op::CmpI32(op.to_int(), a, b), None))
    }

    fn emit_cmp_store(
        &mut self,
        op: RelCmp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<()> {
        let (cond, invert) = match op {
            RelCmp::StrictEq => (self.emit_strict_eq_bool(lhs, rhs, slot, pc)?, false),
            RelCmp::StrictNe => (self.emit_strict_eq_bool(lhs, rhs, slot, pc)?, true),
            RelCmp::AbstractEq => (self.emit_abstract_eq_bool(lhs, rhs, slot, pc)?, false),
            RelCmp::AbstractNe => (self.emit_abstract_eq_bool(lhs, rhs, slot, pc)?, true),
            RelCmp::Lt | RelCmp::Le | RelCmp::Gt | RelCmp::Ge => {
                (self.emit_cmp_bool(op, lhs, rhs, slot, pc)?, false)
            }
        };
        let boxed = self.box_bool_inverted(cond, invert);
        self.set_reg(dst, boxed, TypeSet::BOOL);
        Some(())
    }

    fn emit_strict_eq_bool(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<ValueId> {
        self.emit_strict_eq_bool_inner(lhs, rhs, Some(slot), pc)
    }

    /// Fuses `typeof x ===/!==/==/!= "<type>"` into branchless `TestTypeTag` or `TestObjKind`
    /// with a cold runtime fallback for `Proxy`/`Host`/`Boxed` objects so the unused
    /// `CallRuntime(RuntimeFn::TypeOf)` on the hot path is eliminated by MIR DCE.
    fn try_emit_typeof_cmp(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
    ) -> Option<ValueId> {
        let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
        let (orig_v, lit_val, lit_str) = if let Some(&src) = self.typeof_src_vals.get(&lv)
            && let Some(s) = self.const_str_vals.get(&rv).cloned()
        {
            (src, rv, s)
        } else if let Some(&src) = self.typeof_src_vals.get(&rv)
            && let Some(s) = self.const_str_vals.get(&lv).cloned()
        {
            (src, lv, s)
        } else {
            return None;
        };
        let tag = match lit_str.as_str().as_latin1() {
            Some(b"number") => Some(JsTypeTag::Number),
            Some(b"string") => Some(JsTypeTag::String),
            Some(b"boolean") => Some(JsTypeTag::Boolean),
            Some(b"symbol") => Some(JsTypeTag::Symbol),
            Some(b"bigint") => Some(JsTypeTag::BigInt),
            #[cfg(not(feature = "annex-b"))]
            Some(b"undefined") => Some(JsTypeTag::Undefined),
            #[cfg(feature = "annex-b")]
            Some(b"undefined") => {
                return Some(self.emit_typeof_obj_kind_bool(
                    orig_v,
                    lit_val,
                    ObjKindTest::TypeOfUndefined,
                ));
            }
            Some(b"object") => {
                return Some(self.emit_typeof_obj_kind_bool(
                    orig_v,
                    lit_val,
                    ObjKindTest::TypeOfObject,
                ));
            }
            Some(b"function") => {
                return Some(self.emit_typeof_obj_kind_bool(
                    orig_v,
                    lit_val,
                    ObjKindTest::TypeOfFunction,
                ));
            }
            _ => return Some(self.c_val(ConstVal::Bool(false))),
        };
        tag.map(|t| {
            self.b
                .emit_val(Op::Intrinsic(IntrinsicOp::TestTypeTag(orig_v, t)), None)
        })
    }

    fn emit_typeof_obj_kind_bool(
        &mut self,
        orig_v: ValueId,
        lit_val: ValueId,
        kind: ObjKindTest,
    ) -> ValueId {
        let k = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::TestObjKind(orig_v, kind)), None);
        let two = self.c_i32(2);
        let is_slow = self.b.emit_val(Op::CmpI32(IntCmp::Eq, k, two), None);
        let (fast_bb, slow_bb, merge_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let out = self.b.add_block_param(merge_bb, Repr::Bool, TypeSet::BOOL);
        self.b.terminate(Terminator::Branch {
            cond: is_slow,
            then_target: slow_bb,
            then_args: Vec::new(),
            else_target: fast_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(fast_bb);
        let one = self.c_i32(1);
        let fast_res = self.b.emit_val(Op::CmpI32(IntCmp::Eq, k, one), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![fast_res],
        });

        self.b.switch_to_block(slow_bb);
        let slow_ty = self
            .b
            .emit_val(Op::CallRuntime(RuntimeFn::TypeOf, vec![orig_v]), None);
        let raw_eq = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::StrictEq, vec![slow_ty, lit_val]),
            None,
        );
        let t_raw = self.c_val(ConstVal::Raw(RawValue::TRUE));
        let slow_res = self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: vec![slow_res],
        });

        self.b.switch_to_block(merge_bb);
        out
    }

    fn emit_strict_eq_bool_inner(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: Option<IndexOperand>,
        pc: u32,
    ) -> Option<ValueId> {
        if let Some(fused) = self.try_emit_typeof_cmp(lhs, rhs) {
            return Some(fused);
        }
        let (l_ty, r_ty) = (
            self.state_ty[usize::from(lhs)],
            self.state_ty[usize::from(rhs)],
        );
        let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
        if self.latin1_char_vals.contains_key(&lv)
            && self.latin1_char_vals.contains_key(&rv)
            && let (Some(a), Some(b)) = (
                self.latin1_char_byte_val(lhs),
                self.latin1_char_byte_val(rhs),
            )
        {
            return Some(self.b.emit_val(Op::CmpI32(IntCmp::Eq, a, b), None));
        }
        if self.perm_str_vals.contains(&lv) && self.perm_str_vals.contains(&rv) {
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        if is_identity_safe_ty(l_ty) || is_identity_safe_ty(r_ty) {
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        let fs = self.frame_state(pc)?;
        let bits = slot.map_or(0, |s| self.slot_bits(s));
        let has_id_only = (bits
            & (compare_bits::RECEIVER | compare_bits::NULLISH | compare_bits::OTHER))
            != 0
            && (bits & (compare_bits::INT32 | compare_bits::NUMBER | compare_bits::STRING)) == 0;
        if has_id_only {
            self.emit_guard_identity_safe(lv, fs);
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        let has_str = l_ty == TypeSet::STRING
            || r_ty == TypeSet::STRING
            || (bits & compare_bits::STRING) != 0;
        if has_str {
            let t_raw = self.c_val(ConstVal::Raw(RawValue::TRUE));
            let safe_bit_eq = l_ty == TypeSet::STRING
                || r_ty == TypeSet::STRING
                || (bits & compare_bits::NUMBER) == 0;
            if safe_bit_eq {
                let same = self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None);
                let (eq_bb, slow_bb, merge_bb) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                let out = self.b.add_block_param(merge_bb, Repr::Bool, TypeSet::BOOL);
                self.b.terminate(Terminator::Branch {
                    cond: same,
                    then_target: eq_bb,
                    then_args: Vec::new(),
                    else_target: slow_bb,
                    else_args: Vec::new(),
                });
                self.b.switch_to_block(eq_bb);
                let t_bool = self.c_val(ConstVal::Bool(true));
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![t_bool],
                });
                self.b.switch_to_block(slow_bb);
                let raw_eq = self
                    .b
                    .emit_val(Op::CallRuntime(RuntimeFn::StrictEq, vec![lv, rv]), Some(fs));
                let is_t = self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![is_t],
                });
                self.b.switch_to_block(merge_bb);
                return Some(out);
            }
            let raw_eq = self
                .b
                .emit_val(Op::CallRuntime(RuntimeFn::StrictEq, vec![lv, rv]), Some(fs));
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None));
        }
        let has_non_num = (bits
            & (compare_bits::SYMBOL
                | compare_bits::RECEIVER
                | compare_bits::NULLISH
                | compare_bits::OTHER))
            != 0;
        if let Some(slot) = slot
            && !has_non_num
            && (bits & (compare_bits::INT32 | compare_bits::NUMBER)) != 0
        {
            return self.emit_cmp_bool(RelCmp::StrictEq, lhs, rhs, slot, pc);
        }
        if !has_non_num && (l_ty == TypeSet::DOUBLE || r_ty == TypeSet::DOUBLE) {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            return Some(self.b.emit_val(Op::CmpF64(FloatCmp::Eq, a, b), None));
        }
        if !has_non_num && (l_ty == TypeSet::INT32 || r_ty == TypeSet::INT32) {
            let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
            return Some(self.b.emit_val(Op::CmpI32(IntCmp::Eq, a, b), None));
        }
        let t_raw = self.c_val(ConstVal::Raw(RawValue::TRUE));
        let raw_eq = self
            .b
            .emit_val(Op::CallRuntime(RuntimeFn::StrictEq, vec![lv, rv]), Some(fs));
        Some(self.b.emit_val(Op::CmpTaggedIdentity(raw_eq, t_raw), None))
    }

    fn emit_abstract_eq_bool(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<ValueId> {
        if let Some(fused) = self.try_emit_typeof_cmp(lhs, rhs) {
            return Some(fused);
        }
        let (l_ty, r_ty) = (
            self.state_ty[usize::from(lhs)],
            self.state_ty[usize::from(rhs)],
        );
        let l_nullish = matches!(l_ty, TypeSet::NULL | TypeSet::UNDEFINED);
        let r_nullish = matches!(r_ty, TypeSet::NULL | TypeSet::UNDEFINED);
        if l_nullish || r_nullish {
            let other = if l_nullish {
                self.reg_val(rhs)
            } else {
                self.reg_val(lhs)
            };
            let fs = self.frame_state(pc)?;
            return Some(self.emit_is_nullish_abstract(other, fs));
        }
        let bits = self.slot_bits(slot);
        if bits != 0
            && (bits & compare_bits::RECEIVER) != 0
            && (bits & !compare_bits::RECEIVER) == 0
        {
            let fs = self.frame_state(pc)?;
            let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
            self.b.emit_void(Op::GuardObject(lv), Some(fs));
            self.b.emit_void(Op::GuardObject(rv), Some(fs));
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        self.emit_cmp_bool(RelCmp::AbstractEq, lhs, rhs, slot, pc)
    }

    fn emit_guard_identity_safe(&mut self, v: ValueId, fs: FsId) {
        let ok_bb = self.b.create_block();
        for raw in [
            RawValue::NULL,
            RawValue::UNDEFINED,
            RawValue::TRUE,
            RawValue::FALSE,
        ] {
            let next_bb = self.b.create_block();
            let c = self.c_val(ConstVal::Raw(raw));
            let hit = self.b.emit_val(Op::CmpTaggedIdentity(v, c), None);
            self.b.terminate(Terminator::Branch {
                cond: hit,
                then_target: ok_bb,
                then_args: Vec::new(),
                else_target: next_bb,
                else_args: Vec::new(),
            });
            self.b.switch_to_block(next_bb);
        }
        self.b.emit_void(Op::GuardObject(v), Some(fs));
        self.b.terminate(Terminator::Jump {
            target: ok_bb,
            args: Vec::new(),
        });
        self.b.switch_to_block(ok_bb);
    }

    fn emit_is_nullish_abstract(&mut self, v: ValueId, fs: FsId) -> ValueId {
        let merge = self.b.create_block();
        let res = self.b.add_block_param(merge, Repr::Bool, TypeSet::BOOL);
        let t_val = self.c_val(ConstVal::Bool(true));
        let f_val = self.c_val(ConstVal::Bool(false));
        for raw in [RawValue::NULL, RawValue::UNDEFINED] {
            let next = self.b.create_block();
            let c = self.c_val(ConstVal::Raw(raw));
            let hit = self.b.emit_val(Op::CmpTaggedIdentity(v, c), None);
            self.b.terminate(Terminator::Branch {
                cond: hit,
                then_target: merge,
                then_args: vec![t_val],
                else_target: next,
                else_args: Vec::new(),
            });
            self.b.switch_to_block(next);
        }
        // Under Annex B, `IsHTMLDDA` objects (InstanceType::Host) are loosely equal to null/undefined.
        #[cfg(feature = "annex-b")]
        {
            let _ = self.b.emit_val(Op::ToBool(v), Some(fs));
        }
        #[cfg(not(feature = "annex-b"))]
        let _ = fs;
        self.b.terminate(Terminator::Jump {
            target: merge,
            args: vec![f_val],
        });
        self.b.switch_to_block(merge);
        res
    }

    fn emit_fused_jump(
        &mut self,
        op: RelCmp,
        address: Address,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        span: (u32, u32),
    ) -> Option<bool> {
        let (pc, next_pc) = span;
        let cond = self.emit_cmp_bool(op, lhs, rhs, slot, pc)?;
        let jump_bb = *self.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.pc_to_block.get(&next_pc)?;
        // `JumpIfNot*` jumps when comparison is `false` (including `NaN`).
        self.branch_state(cond, fall_bb, jump_bb);
        Some(true)
    }

    fn emit_jump_truthy(
        &mut self,
        jump_if_true: bool,
        address: Address,
        value: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) -> Option<bool> {
        let fs = self.frame_state(pc)?;
        let cond = self.emit_to_bool_fast(value, fs);
        let jump_bb = *self.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.pc_to_block.get(&next_pc)?;
        let (then_target, else_target) = if jump_if_true {
            (jump_bb, fall_bb)
        } else {
            (fall_bb, jump_bb)
        };
        self.branch_state(cond, then_target, else_target);
        Some(true)
    }

    fn branch_state(&mut self, cond: ValueId, then_target: BlockId, else_target: BlockId) {
        self.b.terminate(Terminator::Branch {
            cond,
            then_target,
            then_args: self.state.clone(),
            else_target,
            else_args: self.state.clone(),
        });
    }

    fn emit_jump_nullish(
        &mut self,
        kind: NullishJump,
        address: Address,
        value: RegisterOperand,
        next_pc: u32,
    ) -> Option<bool> {
        if !self.vstack.is_empty() {
            return None;
        }
        let v = self.reg_val(value);
        let (jump_bb, fall_bb) = (
            *self.pc_to_block.get(&u32::from(address))?,
            *self.pc_to_block.get(&next_pc)?,
        );
        let undef = self.b.emit_val(Op::Const(ConstVal::Undefined), None);
        let is_undef = self.b.emit_val(Op::CmpTaggedIdentity(v, undef), None);
        if matches!(kind, NullishJump::NotUndef) {
            self.branch_state(is_undef, fall_bb, jump_bb);
            return Some(true);
        }
        let (on_null, on_other) = if matches!(kind, NullishJump::Nullish) {
            (jump_bb, fall_bb)
        } else {
            (fall_bb, jump_bb)
        };
        let check_null = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_undef,
            then_target: on_null,
            then_args: self.state.clone(),
            else_target: check_null,
            else_args: Vec::new(),
        });
        self.b.switch_to_block(check_null);
        let null = self.b.emit_val(Op::Const(ConstVal::Null), None);
        let is_null = self.b.emit_val(Op::CmpTaggedIdentity(v, null), None);
        self.branch_state(is_null, on_null, on_other);
        Some(true)
    }

    fn emit_to_bool_fast(&mut self, reg: RegisterOperand, fs: FsId) -> ValueId {
        let (v, ty) = (self.reg_val(reg), self.state_ty[usize::from(reg)]);
        if ty == TypeSet::BOOL {
            let t = self.c_val(ConstVal::Raw(RawValue::TRUE));
            return self.b.emit_val(Op::CmpTaggedIdentity(v, t), None);
        }
        if ty == TypeSet::INT32 {
            let (x, z) = (self.b.emit_val(Op::UnboxInt32(v), None), self.c_i32(0));
            return self.b.emit_val(Op::CmpI32(IntCmp::Ne, x, z), None);
        }
        if matches!(ty, TypeSet::NULL | TypeSet::UNDEFINED) {
            return self.c_val(ConstVal::Bool(false));
        }
        self.b.emit_val(Op::ToBool(v), Some(fs))
    }

    pub(super) fn box_bool_inverted(&mut self, cond: ValueId, invert: bool) -> ValueId {
        let (t_bb, f_bb, merge) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let out = self.b.add_block_param(merge, Repr::Tagged, TypeSet::BOOL);
        let (then_raw, else_raw) = if invert {
            (RawValue::FALSE, RawValue::TRUE)
        } else {
            (RawValue::TRUE, RawValue::FALSE)
        };
        self.b.terminate(Terminator::Branch {
            cond,
            then_target: t_bb,
            then_args: Vec::new(),
            else_target: f_bb,
            else_args: Vec::new(),
        });
        for (bb, raw) in [(t_bb, then_raw), (f_bb, else_raw)] {
            self.b.switch_to_block(bb);
            let val = self.b.emit_val(Op::Const(ConstVal::Raw(raw)), None);
            self.b.terminate(Terminator::Jump {
                target: merge,
                args: vec![val],
            });
        }
        self.b.switch_to_block(merge);
        out
    }

    pub(super) fn emit_deopt_if_false(&mut self, cond: ValueId, fs: FsId, reason: DeoptReason) {
        let (ok_bb, deopt_bb) = (self.b.create_block(), self.b.create_block());
        self.b.terminate(Terminator::Branch {
            cond,
            then_target: ok_bb,
            then_args: Vec::new(),
            else_target: deopt_bb,
            else_args: Vec::new(),
        });
        self.b.switch_to_block(deopt_bb);
        self.b.terminate(Terminator::Deopt { fs, reason });
        self.b.switch_to_block(ok_bb);
    }
}

#[inline]
const fn is_identity_safe_ty(ty: TypeSet) -> bool {
    matches!(
        ty,
        TypeSet::NULL | TypeSet::UNDEFINED | TypeSet::BOOL | TypeSet::OBJECT
    )
}

/// Forward must-dataflow analysis identifying virtual registers (and accumulator) proven to hold a
/// canonical 1-byte Latin-1 immortal `StringCell` (`HEAP_STRING_TAG`) at each basic-block entry
/// along all reachable paths from `entry_pc`.
pub(super) fn compute_latin1_char_regs(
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
                        Some(super::snapshot::IcPlan::Mono(
                            super::snapshot::MonoIc::StringChar
                        ))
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
