//! Bytecode + [`FeedbackVector`] -> [`boa_mir::Func`] SSA graph builder (JIT v2 J7-1).
//!
//! Converts hot pure-compute and control-flow JS functions into block-parameter SSA MIR using
//! monotonic binary/comparison feedback, then delegates unboxing, LICM, GVN, range analysis,
//! bounds/overflow elimination, and DCE to `boa_mir::pass::run_default_pipeline`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::collections::{BTreeSet, VecDeque};

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{compare_bits, type_bits};
use boa_mir::{
    BitOp, BlockId, ConstVal, DeoptReason, FloatCmp, FrameState, FsId, FsValue, Func, FuncBuilder,
    FunctionRef, IntCmp, OnOverflow, Op, Reg, Repr, Terminator, TypeSet, ValueId,
};
use rustc_hash::FxHashMap;

use crate::Context;
use crate::vm::CodeBlock;
use crate::vm::opcode::{Address, Bytecode, IndexOperand, Instruction, RegisterOperand};

use super::emit_mem::{ENV_PARAM_IDX, HeapConstPool, OptSnapshot, THIS_PARAM_IDX};

/// Maximum virtual register count compiled by T2 to keep SSA block-parameter overhead tiny.
pub(super) const MAX_T2_REGISTERS: u32 = 64;
/// Maximum bytecode length compiled by T2.
pub(super) const MAX_T2_BYTECODE_LEN: usize = 4096;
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
pub(crate) struct BuiltMir {
    pub(crate) func: Func,
    pub(crate) max_arg_count: u32,
    pub(crate) uses_this: bool,
    pub(crate) uses_env_chain: bool,
    pub(crate) is_pure_read_only: bool,
    pub(crate) env_stack_idx: Option<u32>,
    pub(crate) global_env_len: Option<usize>,
    pub(crate) consts: HeapConstPool,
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

struct ScannedT2 {
    decoded: Vec<DecodedInst>,
    all_leaders: Vec<u32>,
    reachable: Vec<u32>,
    max_arg_count: u32,
    pure_for_self_call: bool,
}

/// Attempts to build a verified MIR [`Func`] from `code` and optional live `fb_cell`.
pub(crate) fn build_mir_from_bytecode(
    context: &Context,
    code: &CodeBlock,
    fb_cell: Option<CellPtr>,
    warm_for_cold_deopt: bool,
) -> Result<BuiltMir, BuildFailure> {
    let bytes = &code.bytecode.bytes;
    if bytes.is_empty()
        || bytes.len() > MAX_T2_BYTECODE_LEN
        || code.register_count > MAX_T2_REGISTERS
        || !code.handlers.is_empty()
    {
        return Err(BuildFailure::Unsupported);
    }

    let scanned = scan_for_t2(bytes).ok_or(BuildFailure::Unsupported)?;
    let snap = OptSnapshot::capture(context, code, fb_cell);
    let mut ctx = GraphCtx::new(
        code.register_count as usize,
        scanned.max_arg_count,
        scanned.pure_for_self_call,
        warm_for_cold_deopt,
        snap,
        &scanned.reachable,
    );
    ctx.emit_blocks_in(&scanned.decoded, &scanned.all_leaders, &scanned.reachable)?;
    Ok(BuiltMir {
        func: ctx.b.finish(),
        max_arg_count: scanned.max_arg_count,
        uses_this: ctx.uses_this,
        uses_env_chain: ctx.uses_env_chain,
        is_pure_read_only: ctx.is_pure_read_only,
        env_stack_idx: ctx.env_stack_idx,
        global_env_len: ctx.global_env_len,
        consts: ctx.consts,
    })
}

pub(super) fn scan_and_validate(bytes: &[u8]) -> Option<(Vec<DecodedInst>, Vec<u32>, u32, bool)> {
    let bc = Bytecode {
        bytes: bytes.to_vec().into_boxed_slice(),
    };
    let mut decoded = Vec::new();
    let mut leader_set = BTreeSet::new();
    leader_set.insert(0u32);
    let mut max_args = 0u32;
    let mut pure_for_self_call = true;

    let mut pc = 0usize;
    while pc < bytes.len() {
        let (instr, next_pc) = bc.next_instruction(pc);
        let pc_u32 = u32::try_from(pc).ok()?;
        let next_u32 = u32::try_from(next_pc).ok()?;
        if !is_supported_instr(&instr) {
            return None;
        }
        if matches!(
            instr,
            Instruction::SetPropertyByName { .. }
                | Instruction::SetPropertyByValue { .. }
                | Instruction::This { .. }
        ) {
            pure_for_self_call = false;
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
        } else if matches!(instr, Instruction::Return) && next_pc < bytes.len() {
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
    Some((decoded, leaders, max_args, pure_for_self_call))
}

/// Decodes bytecode for top-level T2 compilation, allowing unsupported opcodes inside non-entry
/// cold blocks (e.g. `if (err) throw new Error(...)`) to truncate cleanly into `Deopt(Unreached)`.
fn scan_for_t2(bytes: &[u8]) -> Option<ScannedT2> {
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
        } else if matches!(instr, Instruction::Return) && next_pc < bytes.len() {
            leader_set.insert(next_u32);
        }
        decoded.push(DecodedInst {
            pc: pc_u32,
            next_pc: next_u32,
            instr,
        });
        pc = next_pc;
    }
    let all_leaders: Vec<u32> = leader_set.into_iter().collect();

    // BFS from entry `pc = 0`, stopping propagation at unsupported opcodes in non-entry blocks.
    let mut reachable = BTreeSet::new();
    let mut queue = VecDeque::new();
    reachable.insert(0u32);
    queue.push_back(0u32);
    let mut max_args = 0u32;
    let mut pure_for_self_call = true;

    while let Some(lpc) = queue.pop_front() {
        let pos = all_leaders.binary_search(&lpc).unwrap_or(0);
        let next_leader = all_leaders.get(pos + 1).copied();
        let start = decoded.partition_point(|d| d.pc < lpc);
        let end = next_leader.map_or(decoded.len(), |nl| decoded.partition_point(|d| d.pc < nl));
        let mut terminated = false;
        for item in &decoded[start..end] {
            if !is_supported_instr(&item.instr) {
                if lpc == 0 {
                    return None;
                }
                pure_for_self_call = false;
                terminated = true;
                break;
            }
            if matches!(
                item.instr,
                Instruction::SetPropertyByName { .. }
                    | Instruction::SetPropertyByValue { .. }
                    | Instruction::This { .. }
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
            if matches!(item.instr, Instruction::Return) {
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
                | Instruction::GetArgument { .. }
                | Instruction::This { .. }
                | Instruction::GetName { .. }
                | Instruction::GetNameGlobal { .. }
                | Instruction::GetPropertyByName { .. }
                | Instruction::GetLengthProperty { .. }
                | Instruction::SetPropertyByName { .. }
                | Instruction::GetPropertyByValue { .. }
                | Instruction::SetPropertyByValue { .. }
                | Instruction::CallReg { .. }
                | Instruction::SetAccumulator { .. }
                | Instruction::SetRegisterFromAccumulator { .. }
                | Instruction::PushFromRegister { .. }
                | Instruction::PopIntoRegister { .. }
                | Instruction::Pop
                | Instruction::CheckReturn
                | Instruction::Return
                | Instruction::Inc { .. }
                | Instruction::Dec { .. }
                | Instruction::Neg { .. }
                | Instruction::BitNot { .. }
                | Instruction::LogicalNot { .. }
                | Instruction::Jump { .. }
                | Instruction::JumpLoop { .. }
                | Instruction::JumpIfTrue { .. }
                | Instruction::JumpIfFalse { .. }
                | Instruction::JumpIfNotUndefined { .. }
                | Instruction::JumpIfNullOrUndefined { .. }
                | Instruction::JumpIfNotEqual { .. }
                | Instruction::LogicalAnd { .. }
                | Instruction::LogicalOr { .. }
                | Instruction::Coalesce { .. }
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

#[allow(clippy::struct_excessive_bools)]
pub(super) struct GraphCtx {
    pub(super) b: FuncBuilder,
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) pure_for_self_call: bool,
    pub(super) uses_this: bool,
    pub(super) uses_env_chain: bool,
    pub(super) is_pure_read_only: bool,
    pub(super) warm_for_cold_deopt: bool,
    pub(super) cur_block_is_header: bool,
    pub(super) env_stack_idx: Option<u32>,
    pub(super) global_env_len: Option<usize>,
    pub(super) snap: OptSnapshot,
    pub(super) consts: HeapConstPool,
    pub(super) pc_to_block: FxHashMap<u32, BlockId>,
    pub(super) block_params: FxHashMap<BlockId, Vec<ValueId>>,
    /// Current SSA values for virtual registers `0..reg_count` plus accumulator at `reg_count`.
    pub(super) state: Vec<ValueId>,
    /// Known scalar tags tracked per slot inside a basic block to emit tight guards.
    pub(super) state_ty: Vec<TypeSet>,
    /// Cached `Op::Param(i)` emitted in entry block.
    pub(super) params: Vec<ValueId>,
    /// Cached `Op::Param(THIS_PARAM_IDX)` emitted in entry block.
    pub(super) this_param: ValueId,
    /// Cached `Op::Param(ENV_PARAM_IDX)` emitted in entry block.
    pub(super) env_param: ValueId,
    /// Intra-block virtual operand stack for `PushFromRegister`/`PopIntoRegister`/`Pop`.
    pub(super) vstack: Vec<(ValueId, TypeSet)>,
    /// Active monomorphic inlining depth (`0` = top-level function).
    pub(super) inline_depth: u8,
    /// Caller's `CallReg` `FrameState` reused for all guards while emitting an inlined callee.
    pub(super) inline_caller_fs: Option<FsId>,
    /// Merge block receiving the return value when emitting an inlined callee.
    pub(super) inline_return_bb: Option<BlockId>,
}

impl GraphCtx {
    fn new(
        reg_count: usize,
        max_arg_count: u32,
        pure_for_self_call: bool,
        warm_for_cold_deopt: bool,
        snap: OptSnapshot,
        leaders: &[u32],
    ) -> Self {
        let mut b = FuncBuilder::new();
        let entry_block = b.entry_block();
        let mut pc_to_block = FxHashMap::default();
        let mut block_params = FxHashMap::default();
        let slot_count = reg_count + 1;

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
        let init_state = vec![undef; slot_count];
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
            uses_this: false,
            uses_env_chain: false,
            is_pure_read_only: true,
            warm_for_cold_deopt,
            cur_block_is_header: true,
            env_stack_idx: None,
            global_env_len: None,
            snap,
            consts: HeapConstPool::default(),
            pc_to_block,
            block_params,
            state: init_state,
            state_ty: vec![TypeSet::ANY_JS; slot_count],
            params,
            this_param,
            env_param,
            vstack: Vec::new(),
            inline_depth: 0,
            inline_caller_fs: None,
            inline_return_bb: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_osr_parts(
        b: FuncBuilder,
        reg_count: usize,
        max_arg_count: u32,
        snap: OptSnapshot,
        pc_to_block: FxHashMap<u32, BlockId>,
        block_params: FxHashMap<BlockId, Vec<ValueId>>,
        state: Vec<ValueId>,
        params: Vec<ValueId>,
        this_param: ValueId,
        env_param: ValueId,
        warm_for_cold_deopt: bool,
    ) -> Self {
        let slot_count = reg_count + 1;
        Self {
            b,
            reg_count,
            max_arg_count,
            pure_for_self_call: false,
            uses_this: false,
            uses_env_chain: false,
            is_pure_read_only: true,
            warm_for_cold_deopt,
            cur_block_is_header: true,
            env_stack_idx: None,
            global_env_len: None,
            snap,
            consts: HeapConstPool::default(),
            pc_to_block,
            block_params,
            state,
            state_ty: vec![TypeSet::ANY_JS; slot_count],
            params,
            this_param,
            env_param,
            vstack: Vec::new(),
            inline_depth: 0,
            inline_caller_fs: None,
            inline_return_bb: None,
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
    }

    pub(super) fn frame_state(&mut self, pc: u32) -> Option<FsId> {
        if !self.vstack.is_empty() {
            return None;
        }
        if let Some(cfs) = self.inline_caller_fs {
            return Some(cfs);
        }
        let registers = self.state.iter().map(|&v| FsValue::Value(v)).collect();
        Some(self.b.create_frame_state(FrameState {
            function: FunctionRef::new(0),
            bytecode_offset: pc,
            outer: None,
            this: FsValue::Undefined,
            args: Vec::new(),
            registers,
            context: FsValue::Undefined,
            after_call: None,
        }))
    }

    pub(super) fn after_call_frame_state(
        &mut self,
        next_pc: u32,
        dst: RegisterOperand,
    ) -> Option<FsId> {
        if !self.vstack.is_empty() || self.inline_caller_fs.is_some() {
            return None;
        }
        let dst_reg = u16::try_from(u32::from(dst)).ok()?;
        let registers = self.state.iter().map(|&v| FsValue::Value(v)).collect();
        Some(self.b.create_frame_state(FrameState {
            function: FunctionRef::new(0),
            bytecode_offset: next_pc,
            outer: None,
            this: FsValue::Undefined,
            args: Vec::new(),
            registers,
            context: FsValue::Undefined,
            after_call: Some(Reg::new(dst_reg)),
        }))
    }

    #[inline]
    pub(super) const fn can_soft_deopt_cold(&self) -> bool {
        self.warm_for_cold_deopt
            && !self.cur_block_is_header
            && self.vstack.is_empty()
            && self.inline_caller_fs.is_none()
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
            self.vstack.clear();

            let start = decoded.partition_point(|d| d.pc < leader_pc);
            let mut terminated = false;
            for item in &decoded[start..] {
                if item.pc >= next_pc_bound || terminated {
                    break;
                }
                if !is_supported_instr(&item.instr) {
                    if !self.cur_block_is_header
                        && self.vstack.is_empty()
                        && self.inline_caller_fs.is_none()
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
                terminated = self.emit_instr(&item.instr, item.pc, item.next_pc)?;
            }

            if !self.vstack.is_empty() {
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

    fn terminate_return(&mut self) {
        let accum = self.state[self.reg_count];
        if let Some(ret_bb) = self.inline_return_bb {
            self.b.terminate(Terminator::Jump {
                target: ret_bb,
                args: vec![accum],
            });
        } else {
            self.b.terminate(Terminator::Return(accum));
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
    ) -> Result<bool, BuildFailure> {
        match *instr {
            Instruction::Move { dst, src } => {
                let s = usize::from(src);
                self.set_reg(dst, self.state[s], self.state_ty[s]);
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
            Instruction::GetArgument { index, dst } => {
                let idx = u16::try_from(u32::from(index)).map_err(|_| BuildFailure::Unsupported)?;
                let v = self.param_val(idx).ok_or(BuildFailure::Unsupported)?;
                self.set_reg(dst, v, TypeSet::ANY_JS);
            }
            Instruction::This { dst } => self.emit_this_load(dst),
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
                let (v, ty) = self.vstack.pop().ok_or(BuildFailure::Unsupported)?;
                self.set_reg(dst, v, ty);
            }
            Instruction::Pop => {
                let _ = self.vstack.pop().ok_or(BuildFailure::Unsupported)?;
            }
            Instruction::CheckReturn => {}
            Instruction::Return => {
                if !self.vstack.is_empty() {
                    return Err(BuildFailure::Unsupported);
                }
                self.terminate_return();
                return Ok(true);
            }
            Instruction::Jump { address } | Instruction::JumpLoop { address } => {
                if !self.vstack.is_empty() {
                    return Err(BuildFailure::Unsupported);
                }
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
            _ => return self.emit_mem_or_compute(instr, pc, next_pc),
        }
        Ok(false)
    }

    fn emit_mem_or_compute(
        &mut self,
        instr: &Instruction,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        match *instr {
            Instruction::GetName { dst, binding_index } => {
                self.emit_get_name(dst, binding_index, pc)?;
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
            } => self.emit_get_named(dst, value, ic_index, slot, pc),
            Instruction::SetPropertyByName {
                value,
                object,
                slot,
                ..
            } => self.emit_set_named(value, object, slot, pc),
            Instruction::GetPropertyByValue {
                dst,
                key,
                receiver,
                object,
                slot,
            } => self.emit_get_keyed(dst, key, receiver, object, slot, pc),
            Instruction::SetPropertyByValue {
                value,
                key,
                receiver,
                object,
                slot,
            } => self.emit_set_keyed(value, key, receiver, object, slot, pc),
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
            ),
            Instruction::JumpIfNotEqual { address, lhs, rhs } => self
                .emit_jump_not_eq(address, lhs, rhs, pc, next_pc)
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
        let cond = if is_identity_safe_ty(l_ty) || is_identity_safe_ty(r_ty) {
            let (a, b) = (self.reg_val(lhs), self.reg_val(rhs));
            self.b.emit_val(Op::CmpTaggedIdentity(a, b), None)
        } else if l_ty == TypeSet::DOUBLE || r_ty == TypeSet::DOUBLE {
            let (a, b) = (self.guard_unbox_f64(lhs, fs), self.guard_unbox_f64(rhs, fs));
            self.b.emit_val(Op::CmpF64(FloatCmp::Eq, a, b), None)
        } else {
            let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
            self.b.emit_val(Op::CmpI32(IntCmp::Eq, a, b), None)
        };
        let jump_bb = *self.pc_to_block.get(&u32::from(address))?;
        let fall_bb = *self.pc_to_block.get(&next_pc)?;
        self.branch_state(cond, fall_bb, jump_bb);
        Some(true)
    }

    fn emit_arith_or_bit(&mut self, instr: &Instruction, pc: u32, next_pc: u32) -> Option<bool> {
        if let Some((op, ops)) = as_num_bin(instr) {
            return self.emit_num_bin(op, ops, pc);
        }
        if let Some((op, (dst, lhs, rhs, _))) = as_bit_op(instr) {
            self.emit_bit(op, dst, lhs, rhs, pc)?;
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

    fn emit_num_bin(&mut self, op: NumBin, ops: BinOperands, pc: u32) -> Option<bool> {
        let (dst, lhs, rhs, slot) = ops;
        let fs = self.frame_state(pc)?;
        let bits = self.slot_bits(slot);
        let non_num = bits & (type_bits::STRING | type_bits::BIGINT | type_bits::OTHER);
        let use_float = matches!(op, NumBin::Div)
            || (bits & (type_bits::DOUBLE | type_bits::INT32_OVERFLOWED)) != 0
            || self.state_ty[usize::from(lhs)] == TypeSet::DOUBLE
            || self.state_ty[usize::from(rhs)] == TypeSet::DOUBLE;

        if non_num != 0 || (matches!(op, NumBin::Mod) && use_float) {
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

    fn emit_bit(
        &mut self,
        op: BitOp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        pc: u32,
    ) -> Option<()> {
        let fs = self.frame_state(pc)?;
        let (a, b) = (self.guard_unbox_i32(lhs, fs), self.guard_unbox_i32(rhs, fs));
        let res = self.b.emit_val(Op::BitOpI32(op, a, b), None);
        if matches!(op, BitOp::Ushr) {
            let zero = self.c_i32(0);
            let fits_i32 = self.b.emit_val(Op::CmpI32(IntCmp::Ge, res, zero), None);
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
        if self.state_ty[usize::from(value)] == TypeSet::DOUBLE {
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
        let use_float = (bits & compare_bits::NUMBER) != 0
            || self.state_ty[usize::from(lhs)] == TypeSet::DOUBLE
            || self.state_ty[usize::from(rhs)] == TypeSet::DOUBLE;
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
        let (l_ty, r_ty) = (
            self.state_ty[usize::from(lhs)],
            self.state_ty[usize::from(rhs)],
        );
        let (lv, rv) = (self.reg_val(lhs), self.reg_val(rhs));
        if is_identity_safe_ty(l_ty) || is_identity_safe_ty(r_ty) {
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        let fs = self.frame_state(pc)?;
        let bits = self.slot_bits(slot);
        let has_id_only = (bits
            & (compare_bits::RECEIVER | compare_bits::NULLISH | compare_bits::OTHER))
            != 0
            && (bits & (compare_bits::INT32 | compare_bits::NUMBER | compare_bits::STRING)) == 0;
        if has_id_only {
            self.emit_guard_identity_safe(lv, fs);
            return Some(self.b.emit_val(Op::CmpTaggedIdentity(lv, rv), None));
        }
        self.emit_cmp_bool(RelCmp::StrictEq, lhs, rhs, slot, pc)
    }

    fn emit_abstract_eq_bool(
        &mut self,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Option<ValueId> {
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

    fn box_bool_inverted(&mut self, cond: ValueId, invert: bool) -> ValueId {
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
