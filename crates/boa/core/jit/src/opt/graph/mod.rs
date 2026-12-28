//! Bytecode + [`FeedbackVector`] -> [`boa_mir::Func`] SSA graph builder (JIT v2 J7-1).
//!
//! Converts hot pure-compute and control-flow JS functions into block-parameter SSA MIR using
//! monotonic binary/comparison feedback, then delegates unboxing, LICM, GVN, range analysis,
//! bounds/overflow elimination, and DCE to `boa_mir::pass::run_default_pipeline`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod analysis;
mod emit_block;
mod emit_ops;
mod scan;

use boa_heap::{CellPtr, RawValue};
use boa_mir::{
    BitOp, BlockId, ConstVal, FloatCmp, FrameState, FsId, FsValue, Func, FuncBuilder, FunctionRef,
    HeapRef, IntCmp, Op, Reg, Repr, Terminator, TypeSet, ValueId,
};
use boa_string::JsString;
use rustc_hash::{FxHashMap, FxHashSet};

use boa_core::Context;
use boa_core::vm::CodeBlock;
use boa_core::vm::opcode::{Address, IndexOperand, Instruction, RegisterOperand};

use super::for_of::ForOfPlan;
use super::snapshot::{ENV_PARAM_IDX, HeapConstPool, OptSnapshot, THIS_PARAM_IDX};
use super::{OptCompileMeta, OptMetaFlags};

pub(in crate::opt) use analysis::{
    compute_latin1_char_regs, compute_reg_liveness, compute_reg_liveness_with_for_of,
    find_owned_string_append_pcs, instr_reg_rw, reg_bit,
};
pub(in crate::opt) use scan::{
    branch_target, is_supported_instr, scan_ctor_bytecode, scan_for_inline_callee, scan_for_t2,
};

/// Maximum virtual register count compiled by T2 to keep SSA block-parameter overhead tiny.
pub(in crate::opt) const MAX_T2_REGISTERS: u32 = 120;
/// Maximum bytecode length compiled by T2.
pub(in crate::opt) const MAX_T2_BYTECODE_LEN: usize = 32768;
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
    pub(super) meta: OptCompileMeta,
    pub(crate) expected_fn: Option<CellPtr>,
    pub(crate) consts: HeapConstPool,
}

#[derive(Clone, Copy)]
pub(super) enum NumBin {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

#[derive(Clone, Copy)]
pub(super) enum RelCmp {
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
    pub(super) const fn to_float(self) -> FloatCmp {
        match self {
            Self::Lt => FloatCmp::Lt,
            Self::Le => FloatCmp::Le,
            Self::Gt => FloatCmp::Gt,
            Self::Ge => FloatCmp::Ge,
            Self::StrictEq | Self::AbstractEq => FloatCmp::Eq,
            Self::StrictNe | Self::AbstractNe => FloatCmp::Ne,
        }
    }

    pub(super) const fn to_int(self) -> IntCmp {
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
pub(super) enum NullishJump {
    NotUndef,
    Nullish,
    NotNullish,
}

pub(super) type BinOperands = (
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

pub(super) const fn as_num_bin(instr: &Instruction) -> Option<(NumBin, BinOperands)> {
    match_bin4!(instr, Add => NumBin::Add, Sub => NumBin::Sub, Mul => NumBin::Mul, Div => NumBin::Div, Mod => NumBin::Mod)
}

pub(super) const fn as_bit_op(instr: &Instruction) -> Option<(BitOp, BinOperands)> {
    match_bin4!(instr, BitAnd => BitOp::And, BitOr => BitOp::Or, BitXor => BitOp::Xor, ShiftLeft => BitOp::Shl, ShiftRight => BitOp::Shr, UnsignedShiftRight => BitOp::Ushr)
}

pub(super) const fn as_cmp_op(instr: &Instruction) -> Option<(RelCmp, BinOperands)> {
    match_bin4!(instr, LessThan => RelCmp::Lt, LessThanOrEq => RelCmp::Le, GreaterThan => RelCmp::Gt, GreaterThanOrEq => RelCmp::Ge, StrictEq => RelCmp::StrictEq, StrictNotEq => RelCmp::StrictNe, Eq => RelCmp::AbstractEq, NotEq => RelCmp::AbstractNe)
}

type FusedJump = (
    RelCmp,
    Address,
    RegisterOperand,
    RegisterOperand,
    IndexOperand,
);

pub(super) const fn as_fused_jump(instr: &Instruction) -> Option<FusedJump> {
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

pub(in crate::opt) struct DecodedInst {
    pub(super) pc: u32,
    pub(super) next_pc: u32,
    pub(super) instr: Instruction,
}

pub(in crate::opt) struct ScannedT2 {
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

    let scanned =
        scan_for_t2(bytes, &code.handlers, code.strict()).ok_or(BuildFailure::Unsupported)?;
    let iter_loop_count = scanned.for_of.loop_count();
    let for_in_mask = scanned.for_of.for_in_mask;
    let has_for_of_handlers = scanned.for_of.has_for_of();
    let has_try_handlers = !scanned.try_handler_ranges.is_empty();
    let live_in = compute_reg_liveness_with_for_of(
        &scanned.decoded,
        &scanned.all_leaders,
        code.register_count as usize,
        &scanned.for_of,
    );
    let top_virtual_args = validate_top_level_virtual_args(code, &scanned, &live_in)
        .ok_or(BuildFailure::Unsupported)?;
    let virtual_args_meta = top_virtual_args.as_ref().and_then(|(va, create_end_pc)| {
        u16::try_from(va.args_reg).ok().map(|r| (r, *create_end_pc))
    });
    let snap = OptSnapshot::capture_with_depth_and_env(
        context,
        code,
        fb_cell,
        0,
        warm_for_cold_deopt,
        None,
        self_fn_override,
        false,
    );
    let has_loop = scanned
        .decoded
        .iter()
        .any(|d| branch_target(&d.instr).is_some_and(|t| t <= d.pc));
    let mut ctx = GraphCtx::new(
        code.register_count as usize,
        scanned.max_arg_count,
        code.strict(),
        scanned.pure_for_self_call && top_virtual_args.is_none(),
        warm_for_cold_deopt,
        snap,
        &scanned.reachable,
        live_in,
        scanned.for_of,
        scanned.try_handler_ranges,
    );
    ctx.frame.virtual_args = top_virtual_args.map(|(va, _)| va);
    if has_try_handlers || virtual_args_meta.is_some() {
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
        &ctx.frame.snap,
        &ctx.frame.live_in,
    );
    ctx.latin1_char_reg_in = compute_latin1_char_regs(
        &scanned.decoded,
        &scanned.all_leaders,
        code.register_count as usize,
        &ctx.frame.snap,
        0,
    );
    ctx.no_group0_exec_pcs = find_no_group0_exec_pcs(
        &scanned.decoded,
        &ctx.frame.snap,
        code.register_count as usize,
    );
    ctx.emit_blocks_in(&scanned.decoded, &scanned.all_leaders, &scanned.reachable)?;
    Ok(BuiltMir {
        func: ctx.b.finish(),
        meta: OptCompileMeta {
            max_arg_count: scanned.max_arg_count,
            flags: OptMetaFlags::default()
                .with(OptMetaFlags::USES_THIS, ctx.uses_this)
                .with(OptMetaFlags::USES_ENV_CHAIN, ctx.uses_env_chain)
                .with(OptMetaFlags::USES_NON_STACK_ENV, ctx.uses_non_stack_env)
                .with(OptMetaFlags::USES_PARENT_ENV, ctx.uses_parent_env)
                .with(OptMetaFlags::PURE_READ_ONLY, ctx.is_pure_read_only)
                .with(OptMetaFlags::FOR_OF_HANDLERS, has_for_of_handlers),
            env_stack_idx: ctx.frame.env_stack_idx,
            global_env_len: ctx.global_env_len,
            string_consts: ctx.string_consts,
            osr_end_pc: 0,
            osr_enclosing_pc: None,
            osr_entry_for_of: false,
            iter_loop_count,
            for_in_mask,
            virtual_args: virtual_args_meta,
        },
        expected_fn: ctx.expected_fn,
        consts: ctx.consts,
    })
}

/// Validates a top-level strict-mode function's entry-block `CreateUnmappedArgumentsObject`
/// so read-only `arguments.length` (`RuntimeFn::GetActualArgc`) and `arguments[i]`
/// (`RuntimeFn::GetActualArg` + `GuardNotHole`) execute without allocating an `UnmappedArguments`
/// object, while any non-entry cold escape block deoptimizes cleanly and materializes `arguments`.
///
/// Returns `Some(None)` when the function has no `CreateUnmappedArgumentsObject`, `Some(Some(...))`
/// when virtualized safely, or `None` to decline T2 compilation.
fn validate_top_level_virtual_args(
    code: &CodeBlock,
    scanned: &ScannedT2,
    live_in: &FxHashMap<u32, u128>,
) -> Option<Option<(VirtualArgsState, u32)>> {
    let first_end = scanned.all_leaders.get(1).copied().unwrap_or(u32::MAX);
    let mut create_info: Option<(usize, u32, u32, u32)> = None;
    for (idx, d) in scanned.decoded.iter().enumerate() {
        if let Instruction::CreateUnmappedArgumentsObject { dst } = d.instr {
            if !code.strict() || d.pc >= first_end || create_info.is_some() {
                return None;
            }
            create_info = Some((idx, d.pc, d.next_pc, u32::from(dst)));
        }
    }
    let Some((create_idx, create_pc, create_next_pc, tmp_reg)) = create_info else {
        return Some(None);
    };
    let (args_reg, init_move_pc, create_end_pc) = match scanned.decoded.get(create_idx + 1) {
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
            (u32::from(dst), Some(next.pc), next.next_pc)
        }
        _ => (tmp_reg, None, create_next_pc),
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
    let is_elem_read_of = |instr: &Instruction, reg: u32| -> bool {
        matches!(
            *instr,
            Instruction::GetPropertyByValue {
                key,
                receiver,
                object,
                ..
            } if u32::from(receiver) == reg && u32::from(object) == reg && u32::from(key) != reg
        )
    };

    let is_pure_idx_instr = |instr: &Instruction| -> bool {
        matches!(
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
                | Instruction::Add { .. }
                | Instruction::Sub { .. }
                | Instruction::Mul { .. }
                | Instruction::BitAnd { .. }
                | Instruction::BitOr { .. }
                | Instruction::BitXor { .. }
                | Instruction::ShiftLeft { .. }
                | Instruction::ShiftRight { .. }
                | Instruction::UnsignedShiftRight { .. }
                | Instruction::Inc { .. }
                | Instruction::Dec { .. }
        )
    };

    let mut len_read_pcs: FxHashSet<u32> = FxHashSet::default();
    let mut elem_read_pcs: FxHashMap<u32, u32> = FxHashMap::default();
    let mut cold_escape_blocks: FxHashSet<u32> = FxHashSet::default();

    for &lpc in &scanned.reachable {
        let pos = scanned.all_leaders.binary_search(&lpc).unwrap_or(0);
        let next_leader = scanned.all_leaders.get(pos + 1).copied();
        let next_bound = next_leader.unwrap_or(u32::MAX);
        let start = scanned.decoded.partition_point(|d| d.pc < lpc);
        let end = next_leader.map_or(scanned.decoded.len(), |nl| {
            scanned.decoded.partition_point(|d| d.pc < nl)
        });
        let slice = &scanned.decoded[start..end];
        let mut escapes = false;
        let mut idx = 0usize;
        while idx < slice.len() {
            let item = &slice[idx];
            if item.pc >= next_bound {
                break;
            }
            let is_init_instr = item.pc == create_pc || Some(item.pc) == init_move_pc;
            if !is_init_instr {
                // Pattern: `Move { dst: tmp, src: args_reg }; [pure index ops]; GetLengthProperty/GetPropertyByValue(tmp)`
                // where `tmp` is dead immediately after the access and restarting from the `Move`
                // on `GuardNotHole` deopt is strictly idempotent (no input register clobbered).
                if let Instruction::Move { dst: tmp, src } = item.instr
                    && u32::from(src) == args_reg
                    && u32::from(tmp) != args_reg
                {
                    let tmp_u32 = u32::from(tmp);
                    let tmp_bit = if (tmp_u32 as usize) < reg_count && tmp_u32 < 128 {
                        1u128 << tmp_u32
                    } else {
                        0
                    };
                    if tmp_bit != 0 {
                        let mut matched_end: Option<usize> = None;
                        let mut ext_inputs = 0u128;
                        let mut written_mid = tmp_bit;
                        let max_j = slice.len().min(idx + 12);
                        for j in (idx + 1)..max_j {
                            let cand = &slice[j];
                            if cand.pc >= next_bound {
                                break;
                            }
                            let (cr, cw) = instr_reg_rw(&cand.instr, reg_count, all_live);
                            if (cr & tmp_bit) != 0 {
                                let tmp_live_after = slice.get(j + 1).is_some_and(|after| {
                                    (live_in.get(&after.pc).copied().unwrap_or(u128::MAX) & tmp_bit)
                                        != 0
                                });
                                let final_inputs = ext_inputs | ((cr & !tmp_bit) & !written_mid);
                                let idempotent = (written_mid & final_inputs) == 0;
                                if !tmp_live_after && idempotent {
                                    if is_len_read_of(&cand.instr, tmp_u32) {
                                        len_read_pcs.insert(cand.pc);
                                        matched_end = Some(j + 1);
                                    } else if is_elem_read_of(&cand.instr, tmp_u32) {
                                        elem_read_pcs.insert(cand.pc, item.pc);
                                        matched_end = Some(j + 1);
                                    }
                                }
                                break;
                            }
                            if (cw & (tmp_bit | args_bit)) != 0
                                || (cr & args_bit) != 0
                                || !is_pure_idx_instr(&cand.instr)
                            {
                                break;
                            }
                            ext_inputs |= cr & !written_mid;
                            written_mid |= cw;
                        }
                        if let Some(next_idx) = matched_end {
                            idx = next_idx;
                            continue;
                        }
                    }
                }
                let (reads, writes) = instr_reg_rw(&item.instr, reg_count, all_live);
                if (writes & args_bit) != 0 {
                    // Reject any overwrite of `args_reg` so deopt can unconditionally materialize.
                    return None;
                }
                if (reads & args_bit) != 0 {
                    if is_len_read_of(&item.instr, args_reg) {
                        len_read_pcs.insert(item.pc);
                    } else if is_elem_read_of(&item.instr, args_reg) {
                        elem_read_pcs.insert(item.pc, item.pc);
                    } else {
                        escapes = true;
                        break;
                    }
                }
            }
            if scanned.for_of.by_loop_pc.contains_key(&item.pc)
                || branch_target(&item.instr).is_some()
                || matches!(
                    item.instr,
                    Instruction::Return
                        | Instruction::Throw { .. }
                        | Instruction::ThrowNewTypeError { .. }
                        | Instruction::JumpTable { .. }
                )
            {
                break;
            }
            idx += 1;
        }
        if escapes {
            if lpc == 0 {
                return None;
            }
            cold_escape_blocks.insert(lpc);
        }
    }

    Some(Some((
        VirtualArgsState {
            args_reg,
            const_argc: None,
            entry_fs: None,
            len_read_pcs,
            elem_read_pcs,
            cold_escape_blocks,
        },
        create_end_pc,
    )))
}

/// Virtualized strict-mode `arguments` metadata for top-level functions (dynamic `GetActualArgc` /
/// `GetActualArg`) or inlined callees (constant `argc`, cold escape back to `entry_fs`).
pub(in crate::opt) struct VirtualArgsState {
    pub(super) args_reg: u32,
    /// `Some(argc)` for inlined callees; `None` for top-level dynamic `RuntimeFn::GetActualArgc`.
    pub(super) const_argc: Option<i32>,
    /// Entry `FrameState` used by inlined callees on cold escape (`None` for top-level functions).
    pub(super) entry_fs: Option<FsId>,
    pub(super) len_read_pcs: FxHashSet<u32>,
    /// Maps `GetPropertyByValue` PC -> restart PC (either the preceding `Move` or itself).
    pub(super) elem_read_pcs: FxHashMap<u32, u32>,
    pub(super) cold_escape_blocks: FxHashSet<u32>,
}

/// Active inlined frame context inside [`GraphCtx`].
pub(in crate::opt) enum InlineFrame {
    /// Side-effect-free constructor inlining: guards deopt back to the caller's `ConstructReg`.
    Ctor { caller_fs: FsId },
    /// General JS function inlining with exact multi-frame `FrameState.outer` materialization.
    Call {
        outer_fs: FsId,
        fn_href: HeapRef,
        /// Present for SFI-based multi-closure inlining so deoptimization reconstructs the exact
        /// runtime closure object (and its captured `ContextCell`) rather than the example closure.
        dynamic_callee: Option<ValueId>,
        raw_args: Vec<ValueId>,
        is_construct: bool,
    },
}

/// Single `(receiver_shape -> prototype method)` entry for fused polymorphic method dispatch.
#[derive(Clone, Copy)]
pub(in crate::opt) struct PolyMethodEntry {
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
pub(in crate::opt) struct PendingPolyMethod {
    pub(super) dst: usize,
    pub(super) recv_reg: usize,
    pub(super) recv_val: ValueId,
    pub(super) get_fs: FsId,
    pub(super) entries: Vec<PolyMethodEntry>,
    /// True when originating from `IcPlan::MegaPoly` (5–8 shapes), gating method inlining to tiny
    /// leaf getters/setters even when `mega_fallback` is `None`.
    pub(super) is_mega: bool,
    /// When originating from an unexhausted or previously-deopted `IcPlan::MegaPoly`, holds
    /// `(ic_index, next_pc)` for zero-deopt generic lookup + dynamic call fallback.
    pub(super) mega_fallback: Option<(IndexOperand, u32)>,
}

/// Per-frame SSA lowering state swapped as a single unit when entering/exiting an inlined callee.
#[allow(clippy::struct_excessive_bools)]
pub(in crate::opt) struct LoweringFrame {
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) pure_for_self_call: bool,
    pub(super) cur_strict: bool,
    pub(super) warm_for_cold_deopt: bool,
    pub(super) cur_block_is_header: bool,
    pub(super) pc_to_block: FxHashMap<u32, BlockId>,
    pub(super) block_params: FxHashMap<BlockId, Vec<ValueId>>,
    /// Current SSA values for virtual registers `0..reg_count` plus accumulator at `reg_count`.
    pub(super) state: Vec<ValueId>,
    /// Known scalar tags tracked per slot inside a basic block to emit tight guards.
    pub(super) state_ty: Vec<TypeSet>,
    /// Intra-block known candidate JS method cells loaded via mono/poly `ProtoLoad` ICs.
    pub(super) reg_known_fns: Vec<Option<Vec<CellPtr>>>,
    /// Deferred polymorphic `ProtoLoad` waiting to fuse into its matching intra-block `CallReg`.
    pub(super) pending_poly_method: Option<PendingPolyMethod>,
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
    pub(super) env_stack_idx: Option<u32>,
    /// Intra-block virtual operand stack for `PushFromRegister`/`PopIntoRegister`/`Pop`.
    pub(super) vstack: Vec<(ValueId, TypeSet)>,
    /// Intra-block compile-time binding index stack for `GetLocator`/`GetNameAndLocator`/`SetNameByLocator`.
    pub(super) binding_stack: Vec<IndexOperand>,
    pub(super) snap: OptSnapshot,
    /// Per-bytecode-PC backward register liveness bitmask (`bit i` = register `i` live, `bit reg_count` = accumulator).
    pub(super) live_in: FxHashMap<u32, u128>,
    /// Active monomorphic/polymorphic inlining depth (`0` = top-level function).
    pub(super) inline_depth: u8,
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
    /// Virtualized strict-mode `arguments.length` state for eligible inlined callees.
    pub(super) virtual_args: Option<VirtualArgsState>,
}

#[allow(clippy::struct_excessive_bools)]
pub(in crate::opt) struct GraphCtx {
    pub(super) b: FuncBuilder,
    pub(super) frame: LoweringFrame,
    pub(super) caller_has_loop: bool,
    pub(super) outer_bytecode_len: usize,
    pub(super) uses_this: bool,
    pub(super) uses_env_chain: bool,
    pub(super) uses_non_stack_env: bool,
    pub(super) uses_parent_env: bool,
    pub(super) is_pure_read_only: bool,
    pub(super) outer_strict: bool,
    pub(super) global_env_len: Option<usize>,
    pub(super) expected_fn: Option<CellPtr>,
    pub(super) consts: HeapConstPool,
    pub(super) string_consts: Vec<JsString>,
    /// Pre-estimated initial element capacity for fresh `StoreNewArray` SSA values (O26).
    pub(super) array_init_cap: FxHashMap<ValueId, u16>,
    /// True while lowering an OSR post-loop tail block where `CallReg` forces a cold deopt.
    pub(super) in_osr_tail: bool,
    /// Remaining bytecode-byte inlining budget for the entire compiled T2 function.
    pub(super) inline_budget: usize,
    /// Stack of currently active inlined callee `CellPtr::addr()`s preventing recursive cycles.
    pub(super) inline_stack: Vec<usize>,
    /// Set of top-level `Add` instruction PCs proven to append onto a uniquely-owned local string
    /// accumulator (`let s = <str_lit>; loop { s += rhs; }`, unaliased while accumulating).
    pub(super) owned_str_append_pcs: FxHashSet<u32>,
    /// Set of `CallReg` PCs whose `RegExp.prototype.exec` match array result never escapes and
    /// never reads `m[0]`, `m.input`, or `m.groups` (only `null` checks, `.index`, and `m[1..=15]`).
    pub(super) no_group0_exec_pcs: FxHashSet<u32>,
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
    /// Deferred `Instruction::TypeOf { value }` `(dst_reg, src_val, pre_fs)` that avoids emitting
    /// `Op::CallRuntime(RuntimeFn::TypeOf)` into `FrameState` when immediately consumed by
    /// `try_emit_typeof_cmp` (`typeof x === "<lit>"`).
    pub(super) deferred_typeof: Option<(usize, ValueId, Option<FsId>)>,
    /// Pre-`TypeOf` `(typeof_res, pre_typeof_fs)` valid within the same block across pure loads
    /// so `typeof x === "object"` can emit a straight-line `Deopt(pre_typeof_fs)` without retaining
    /// the dead `CallRuntime(RuntimeFn::TypeOf)` in the deopt frame state.
    pub(super) recent_typeof_fs: Option<(ValueId, FsId)>,
    /// Maps boxed boolean results from `box_bool_inverted` back to `(unboxed_bool, inverted)` so
    /// immediately following `JumpIfTrue`/`JumpIfFalse`/`LogicalNot` bypasses box+unbox diamonds.
    pub(super) bool_conds: FxHashMap<ValueId, (ValueId, bool)>,
    /// Maps compile-time string-literal SSA values to their `JsString` content for `typeof` fusion.
    pub(super) const_str_vals: FxHashMap<ValueId, JsString>,
    /// Intra-block freshly `Op::Allocate`d young nursery objects with no intervening GC point:
    /// fixed-slot initialization stores into these objects can safely omit the generational WB.
    pub(super) fresh_nursery_objs: FxHashSet<ValueId>,
    /// Verified synchronous array `for-of` loop lowering plan for the outer function.
    pub(super) for_of: ForOfPlan,
    /// Enclosing outer-frame `try/catch/finally` handler ranges `[start, end)` (empty when none).
    pub(super) try_handler_ranges: Vec<(u32, u32)>,
    /// Current outer-frame bytecode PC (kept steady while lowering inlined callees).
    pub(super) cur_outer_pc: u32,
}

impl GraphCtx {
    fn from_frame(
        b: FuncBuilder,
        frame: LoweringFrame,
        is_strict: bool,
        caller_has_loop: bool,
        for_of: ForOfPlan,
        try_handler_ranges: Vec<(u32, u32)>,
    ) -> Self {
        Self {
            b,
            frame,
            caller_has_loop,
            outer_bytecode_len: 0,
            uses_this: false,
            uses_env_chain: false,
            uses_non_stack_env: false,
            uses_parent_env: false,
            is_pure_read_only: true,
            outer_strict: is_strict,
            global_env_len: None,
            expected_fn: None,
            consts: HeapConstPool::default(),
            string_consts: Vec::new(),
            array_init_cap: FxHashMap::default(),
            in_osr_tail: false,
            inline_budget: super::inline::MAX_TOTAL_INLINE_BYTECODE,
            inline_stack: Vec::new(),
            owned_str_append_pcs: FxHashSet::default(),
            no_group0_exec_pcs: FxHashSet::default(),
            perm_str_vals: FxHashSet::default(),
            latin1_char_vals: FxHashMap::default(),
            latin1_char_reg_in: FxHashMap::default(),
            typeof_src_vals: FxHashMap::default(),
            deferred_typeof: None,
            recent_typeof_fs: None,
            bool_conds: FxHashMap::default(),
            const_str_vals: FxHashMap::default(),
            fresh_nursery_objs: FxHashSet::default(),
            for_of,
            try_handler_ranges,
            cur_outer_pc: 0,
        }
    }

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

        let frame = LoweringFrame {
            reg_count,
            max_arg_count,
            pure_for_self_call,
            cur_strict: is_strict,
            warm_for_cold_deopt,
            cur_block_is_header: true,
            pc_to_block,
            block_params,
            state: init_state,
            state_ty: vec![TypeSet::ANY_JS; slot_count],
            reg_known_fns: vec![None; slot_count],
            pending_poly_method: None,
            inline_slot_depth: 0,
            params,
            param_tys: vec![TypeSet::ANY_JS; max_arg_count as usize],
            this_param,
            env_param,
            env_stack_idx: None,
            vstack: Vec::new(),
            binding_stack: Vec::new(),
            snap,
            live_in,
            inline_depth: 0,
            inline_frame: None,
            inline_return_bb: None,
            inline_in_place: false,
            inline_ret_val: None,
            inline_ret_ty: TypeSet::empty(),
            inline_is_ctor: false,
            ctor_store_slots: None,
            ctor_chain: None,
            virtual_args: None,
        };
        Self::from_frame(b, frame, is_strict, false, for_of, try_handler_ranges)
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
        for_of: ForOfPlan,
    ) -> Self {
        let slot_count = state.len();
        let frame = LoweringFrame {
            reg_count,
            max_arg_count,
            pure_for_self_call: false,
            cur_strict: is_strict,
            warm_for_cold_deopt,
            cur_block_is_header: true,
            pc_to_block,
            block_params,
            state,
            state_ty: vec![TypeSet::ANY_JS; slot_count],
            reg_known_fns: vec![None; slot_count],
            pending_poly_method: None,
            inline_slot_depth: 0,
            params,
            param_tys: vec![TypeSet::ANY_JS; max_arg_count as usize],
            this_param,
            env_param,
            env_stack_idx: None,
            vstack: Vec::new(),
            binding_stack: Vec::new(),
            snap,
            live_in,
            inline_depth: 0,
            inline_frame: None,
            inline_return_bb: None,
            inline_in_place: false,
            inline_ret_val: None,
            inline_ret_ty: TypeSet::empty(),
            inline_is_ctor: false,
            ctor_store_slots: None,
            ctor_chain: None,
            virtual_args: None,
        };
        Self::from_frame(b, frame, is_strict, true, for_of, Vec::new())
    }

    pub(super) fn slot_bits(&self, slot: IndexOperand) -> u8 {
        self.frame
            .snap
            .fb_bits
            .get(usize::from(slot))
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn reg_val(&self, reg: RegisterOperand) -> ValueId {
        self.frame.state[usize::from(reg)]
    }

    pub(super) fn set_reg(&mut self, reg: RegisterOperand, val: ValueId, ty: TypeSet) {
        let idx = usize::from(reg);
        self.frame.state[idx] = val;
        self.frame.state_ty[idx] = ty;
        self.frame.reg_known_fns[idx] = None;
    }

    #[inline]
    pub(super) const fn in_inline_ctor(&self) -> bool {
        matches!(self.frame.inline_frame, Some(InlineFrame::Ctor { .. }))
    }

    #[inline]
    pub(super) fn emit_guard_fn(&mut self, val: ValueId, expected: CellPtr, fs: FsId) -> HeapRef {
        let fref = self.consts.intern(expected);
        self.b.emit_void(Op::GuardFunction(val, fref), Some(fs));
        fref
    }

    #[inline]
    pub(super) fn has_try_vstack(&self) -> bool {
        self.frame.inline_frame.is_none()
            && !self.try_handler_ranges.is_empty()
            && self.for_of.loops.is_empty()
    }

    /// Moves a single pending `PushFromRegister` value (emitted by `try { return expr; } finally`)
    /// into the cross-block `(flag, value)` SSA slots so it survives `Jump`/`JumpTable` into `finally`.
    pub(super) fn flush_try_vstack(&mut self) -> Result<(), BuildFailure> {
        if self.frame.vstack.is_empty() {
            return Ok(());
        }
        if self.has_try_vstack() && self.frame.vstack.len() == 1 {
            let (v, ty) = self.frame.vstack.pop().ok_or(BuildFailure::Unsupported)?;
            let flag_slot = self.frame.reg_count + 1;
            let val_slot = self.frame.reg_count + 2;
            let t_val = self.c_val(ConstVal::Raw(RawValue::TRUE));
            self.frame.state[flag_slot] = t_val;
            self.frame.state_ty[flag_slot] = TypeSet::BOOL;
            self.frame.state[val_slot] = v;
            self.frame.state_ty[val_slot] = ty;
            return Ok(());
        }
        Err(BuildFailure::Unsupported)
    }

    #[inline]
    pub(super) fn cur_outer_in_try(&self) -> bool {
        self.try_handler_ranges
            .iter()
            .any(|&(s, e)| self.cur_outer_pc >= s && self.cur_outer_pc < e)
    }

    pub(super) fn frame_state(&mut self, pc: u32) -> Option<FsId> {
        if !self.frame.vstack.is_empty() {
            return None;
        }
        if !self.frame.binding_stack.is_empty() && self.frame.inline_frame.is_some() {
            return None;
        }
        if let Some(ref va) = self.frame.virtual_args
            && let Some(efs) = va.entry_fs
        {
            let live_mask = self.frame.live_in.get(&pc).copied().unwrap_or(u128::MAX);
            if va.args_reg < 128 && ((live_mask >> va.args_reg) & 1) != 0 {
                return Some(efs);
            }
        }
        let in_try = self.cur_outer_in_try();
        let (function, outer, this, args, context) = match self.frame.inline_frame.as_ref() {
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
                dynamic_callee,
                raw_args,
                is_construct,
            }) => (
                FunctionRef::new(fn_href.raw()),
                Some(*outer_fs),
                FsValue::Value(self.frame.this_param),
                raw_args.iter().map(|&v| FsValue::Value(v)).collect(),
                if let Some(callee_v) = *dynamic_callee {
                    FsValue::Value(callee_v)
                } else if *is_construct {
                    FsValue::Const(ConstVal::Raw(RawValue::TRUE))
                } else {
                    FsValue::Undefined
                },
            ),
        };
        let live_mask = if self.frame.inline_frame.is_none() && in_try {
            u128::MAX
        } else {
            self.frame.live_in.get(&pc).copied().unwrap_or(u128::MAX)
        };
        let base_slots = self.frame.reg_count + 1;
        let has_iters = self.frame.inline_frame.is_none() && !self.for_of.loops.is_empty();
        let has_try_vstack = self.has_try_vstack();
        let registers = self
            .frame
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
                } else if has_iters
                    && self
                        .for_of
                        .slot_to_loop(i - base_slots)
                        .is_some_and(|lid| self.for_of.is_active_at(lid, pc))
                {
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
        if self.frame.inline_frame.is_none() && !self.frame.binding_stack.is_empty() {
            let indices: Box<[u32]> = self
                .frame
                .binding_stack
                .iter()
                .map(|&idx| u32::from(idx))
                .collect();
            self.b.record_binding_stack(fs_id, indices);
        }
        Some(fs_id)
    }

    pub(super) fn after_call_frame_state(
        &mut self,
        next_pc: u32,
        dst: RegisterOperand,
    ) -> Option<FsId> {
        if !self.frame.vstack.is_empty() {
            return None;
        }
        if !self.frame.binding_stack.is_empty() && self.frame.inline_frame.is_some() {
            return None;
        }
        let in_try = self.cur_outer_in_try();
        let (function, outer, this, args, context) = match self.frame.inline_frame.as_ref() {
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
                dynamic_callee,
                raw_args,
                is_construct,
            }) => (
                FunctionRef::new(fn_href.raw()),
                Some(*outer_fs),
                FsValue::Value(self.frame.this_param),
                raw_args.iter().map(|&v| FsValue::Value(v)).collect(),
                if let Some(callee_v) = *dynamic_callee {
                    FsValue::Value(callee_v)
                } else if *is_construct {
                    FsValue::Const(ConstVal::Raw(RawValue::TRUE))
                } else {
                    FsValue::Undefined
                },
            ),
        };
        let dst_idx = usize::from(dst);
        let dst_reg = u16::try_from(u32::from(dst)).ok()?;
        let preserve_outer_try = self.frame.inline_frame.is_none() && in_try;
        let live_mask = if preserve_outer_try {
            u128::MAX
        } else {
            self.frame
                .live_in
                .get(&next_pc)
                .copied()
                .unwrap_or(u128::MAX)
        };
        let base_slots = self.frame.reg_count + 1;
        let has_iters = self.frame.inline_frame.is_none() && !self.for_of.loops.is_empty();
        let has_try_vstack = self.has_try_vstack();
        let registers = self
            .frame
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
                    && self
                        .for_of
                        .slot_to_loop(i - base_slots)
                        .is_some_and(|lid| self.for_of.is_active_at(lid, next_pc))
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
        if self.frame.inline_frame.is_none() && !self.frame.binding_stack.is_empty() {
            let indices: Box<[u32]> = self
                .frame
                .binding_stack
                .iter()
                .map(|&idx| u32::from(idx))
                .collect();
            self.b.record_binding_stack(fs_id, indices);
        }
        Some(fs_id)
    }

    #[inline]
    pub(super) const fn can_soft_deopt_cold(&self) -> bool {
        self.frame.warm_for_cold_deopt
            && !self.frame.cur_block_is_header
            && self.frame.vstack.is_empty()
            && self.frame.binding_stack.is_empty()
            && !self.in_inline_ctor()
    }

    pub(super) fn param_val(&self, idx: u16) -> Option<ValueId> {
        self.frame.params.get(usize::from(idx)).copied()
    }
}

/// Conservatively identifies `CallReg` PCs whose `RegExp.prototype.exec` match array result
/// never escapes the function and is only ever consumed by identity/`null`/truthiness tests,
/// `.index` reads, or positive constant capture-group reads `m[1..=15]` (so `m[0]`, `m.input`,
/// and `m.groups` can be skipped safely on the TLAB match-array fast path).
pub(in crate::opt) fn find_no_group0_exec_pcs(
    decoded: &[DecodedInst],
    snap: &OptSnapshot,
    reg_count: usize,
) -> FxHashSet<u32> {
    let mut out = FxHashSet::default();
    if reg_count == 0 || reg_count > 128 {
        return out;
    }
    let is_reg_safe_for_skip0 = |target_reg: usize| -> bool {
        let target_bit = 1u128 << target_reg;
        for (i, item) in decoded.iter().enumerate() {
            let (reads, _) = instr_reg_rw(&item.instr, reg_count, 0);
            if (reads & target_bit) == 0 {
                continue;
            }
            let allowed = match item.instr {
                Instruction::StrictEq { .. }
                | Instruction::StrictNotEq { .. }
                | Instruction::Eq { .. }
                | Instruction::NotEq { .. }
                | Instruction::JumpIfNotEqual { .. }
                | Instruction::JumpIfTrue { .. }
                | Instruction::JumpIfFalse { .. }
                | Instruction::JumpIfNullOrUndefined { .. }
                | Instruction::LogicalNot { .. } => true,
                Instruction::GetPropertyByName {
                    value, ic_index, ..
                } if usize::from(value) == target_reg => snap
                    .ic_names
                    .get(usize::from(ic_index))
                    .is_some_and(|s| s.as_str().as_latin1() == Some(b"index")),
                Instruction::GetPropertyByValue {
                    key,
                    receiver,
                    object,
                    ..
                }
                | Instruction::GetPropertyByValuePush {
                    key,
                    receiver,
                    object,
                    ..
                } if usize::from(object) == target_reg
                    && usize::from(receiver) == target_reg
                    && usize::from(key) != target_reg =>
                {
                    let key_reg = usize::from(key);
                    i > 0
                        && matches!(
                            decoded[i - 1].instr,
                            Instruction::StoreOne { dst } if usize::from(dst) == key_reg
                        )
                        || (i > 0
                            && matches!(
                                decoded[i - 1].instr,
                                Instruction::StoreInt8 { dst, value }
                                    if usize::from(dst) == key_reg && (1..=15).contains(&value)
                            ))
                        || (i > 0
                            && matches!(
                                decoded[i - 1].instr,
                                Instruction::StoreInt16 { dst, value }
                                    if usize::from(dst) == key_reg && (1..=15).contains(&value)
                            ))
                        || (i > 0
                            && matches!(
                                decoded[i - 1].instr,
                                Instruction::StoreInt32 { dst, value }
                                    if usize::from(dst) == key_reg && (1..=15).contains(&value)
                            ))
                }
                _ => false,
            };
            if !allowed {
                return false;
            }
        }
        true
    };

    for (idx, item) in decoded.iter().enumerate() {
        let Instruction::CallReg {
            dst,
            argument_count,
            ..
        } = item.instr
        else {
            continue;
        };
        if usize::from(argument_count) != 1 {
            continue;
        }
        let call_dst = usize::from(dst);
        if call_dst >= reg_count {
            continue;
        }
        if is_reg_safe_for_skip0(call_dst) {
            out.insert(item.pc);
            continue;
        }
        if let Some(next) = decoded.get(idx + 1)
            && let Instruction::Move {
                dst: m_dst,
                src: m_src,
            } = next.instr
            && usize::from(m_src) == call_dst
            && usize::from(m_dst) != call_dst
            && usize::from(m_dst) < reg_count
        {
            let m_reg = usize::from(m_dst);
            let call_bit = 1u128 << call_dst;
            let temp_only_moved_or_tested = decoded.iter().enumerate().all(|(j, d)| {
                if j == idx + 1 {
                    return true;
                }
                let (reads, _) = instr_reg_rw(&d.instr, reg_count, 0);
                if (reads & call_bit) == 0 {
                    return true;
                }
                matches!(
                    d.instr,
                    Instruction::StrictEq { .. }
                        | Instruction::StrictNotEq { .. }
                        | Instruction::Eq { .. }
                        | Instruction::NotEq { .. }
                        | Instruction::JumpIfNotEqual { .. }
                        | Instruction::JumpIfTrue { .. }
                        | Instruction::JumpIfFalse { .. }
                        | Instruction::JumpIfNullOrUndefined { .. }
                        | Instruction::LogicalNot { .. }
                )
            });
            if temp_only_moved_or_tested && is_reg_safe_for_skip0(m_reg) {
                out.insert(item.pc);
            }
        }
    }
    out
}
