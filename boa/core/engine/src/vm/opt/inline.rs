//! Monomorphic small-function inlining for T2 SSA MIR (JIT v2 J7-2b2).
//!
//! Inlines hot monomorphic ordinary JS callees (pure getters/helpers up to depth 3, and
//! depth-1 single-tail-store methods) directly into the caller's MIR CFG. Every guard inside
//! an inlined callee runs strictly before any heap mutation, so any deoptimization safely
//! materializes the caller's `CallReg` `FrameState` and re-executes the call in T1/T0.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_ast::scope::BindingLocatorScope;
use boa_heap::CellPtr;
use boa_mir::{BlockId, ConstVal, FsId, Op, Repr, Terminator, TypeSet, ValueId};
use rustc_hash::FxHashMap;

use crate::Context;
use crate::builtins::function::ThisMode;
use crate::object::cell::{cell_function_feedback_cell, cell_function_inline_info};
use crate::vm::feedback::FeedbackCell;
use crate::vm::opcode::{Instruction, RegisterOperand};

use super::emit_mem::OptSnapshot;
use super::graph::{BuildFailure, DecodedInst, GraphCtx, scan_and_validate};

/// Maximum nested inlining depth.
pub(super) const MAX_INLINE_DEPTH: u8 = 3;
/// Maximum callee bytecode size in bytes eligible for inlining.
const MAX_INLINE_BYTECODE_LEN: usize = 256;
/// Maximum callee virtual registers eligible for inlining.
const MAX_INLINE_REGISTERS: u32 = 24;

/// Zero-GC snapshot of a verified monomorphic callee eligible for T2 inlining.
pub(super) struct InlineCallee {
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) strict: bool,
    pub(super) uses_this: bool,
    pub(super) decoded: Vec<DecodedInst>,
    pub(super) leaders: Vec<u32>,
    pub(super) snap: Box<OptSnapshot>,
}

/// Captures a zero-GC [`InlineCallee`] snapshot if `target_cell` is a small, same-realm,
/// ordinary JS function safe to inline with caller-`CallReg` deoptimization.
pub(super) fn snapshot_inline_callee(
    context: &Context,
    target_cell: CellPtr,
    caller_global: CellPtr,
    depth: u8,
) -> Option<InlineCallee> {
    if depth >= MAX_INLINE_DEPTH {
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
        || !code.handlers.is_empty()
    {
        return None;
    }
    let bytes = &code.bytecode.bytes;
    if bytes.is_empty()
        || bytes.len() > MAX_INLINE_BYTECODE_LEN
        || code.register_count > MAX_INLINE_REGISTERS
        || code
            .bindings
            .iter()
            .any(|b| matches!(b.scope(), BindingLocatorScope::Stack(_)))
    {
        return None;
    }

    let (decoded, leaders, max_arg_count, _) = scan_and_validate(bytes)?;
    let uses_this = decoded
        .iter()
        .any(|d| matches!(d.instr, Instruction::This { .. }));
    if uses_this && code.this_mode == ThisMode::Lexical {
        return None;
    }
    if !can_inline_safely(&decoded, &leaders, depth) {
        return None;
    }

    let fb_cell = cell_function_feedback_cell(target_cell)
        .and_then(|fc| FeedbackCell::from_cell(fc).vector());
    let snap = OptSnapshot::capture_with_depth(context, &code, fb_cell, depth + 1);
    Some(InlineCallee {
        reg_count: code.register_count as usize,
        max_arg_count,
        strict: code.strict(),
        uses_this,
        decoded,
        leaders,
        snap: Box::new(snap),
    })
}

/// Verifies that no guard can execute after a heap mutation inside an inlined callee tree.
///
/// - Zero-write callees are safe at any depth `0..MAX_INLINE_DEPTH` with arbitrary control flow.
/// - Single-tail-write callees (e.g. short setter methods) are allowed only at `depth == 0`,
///   must be single-block with no nested calls, and may only have unguarded ops after the store.
fn can_inline_safely(decoded: &[DecodedInst], leaders: &[u32], depth: u8) -> bool {
    let mut store_idx: Option<usize> = None;
    let mut has_call = false;
    for (idx, item) in decoded.iter().enumerate() {
        if matches!(item.instr, Instruction::CallReg { .. }) {
            has_call = true;
        }
        if matches!(
            item.instr,
            Instruction::SetPropertyByName { .. } | Instruction::SetPropertyByValue { .. }
        ) {
            if store_idx.is_some() {
                return false;
            }
            store_idx = Some(idx);
        }
    }
    let Some(s_idx) = store_idx else {
        return true;
    };
    if depth != 0 || has_call || leaders.len() != 1 {
        return false;
    }
    decoded[s_idx + 1..].iter().all(|item| {
        matches!(
            item.instr,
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
                | Instruction::SetAccumulator { .. }
                | Instruction::SetRegisterFromAccumulator { .. }
                | Instruction::PushFromRegister { .. }
                | Instruction::PopIntoRegister { .. }
                | Instruction::Pop
                | Instruction::CheckReturn
                | Instruction::Return
        )
    })
}

struct CalleeCfg {
    params: Vec<ValueId>,
    init_state: Vec<ValueId>,
    pc_map: FxHashMap<u32, BlockId>,
    bp_map: FxHashMap<BlockId, Vec<ValueId>>,
}

struct SavedCallerFrame {
    reg_count: usize,
    max_arg_count: u32,
    pure_for_self_call: bool,
    pc_to_block: FxHashMap<u32, BlockId>,
    block_params: FxHashMap<BlockId, Vec<ValueId>>,
    state: Vec<ValueId>,
    state_ty: Vec<TypeSet>,
    params: Vec<ValueId>,
    this_param: ValueId,
    vstack: Vec<(ValueId, TypeSet)>,
    snap: OptSnapshot,
    inline_depth: u8,
    inline_caller_fs: Option<FsId>,
    inline_return_bb: Option<BlockId>,
}

impl GraphCtx {
    /// Attempts to inline a monomorphic JS call directly into the current MIR CFG.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_emit_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        fs: FsId,
    ) -> Result<bool, BuildFailure> {
        if self.inline_depth >= MAX_INLINE_DEPTH || !self.vstack.is_empty() {
            return Ok(false);
        }
        let Some(callee) = self.snap.inline_callees.remove(&target_cell.addr()) else {
            return Ok(false);
        };

        let (args_start, argc) = arg_span;
        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let fref = self.consts.intern(target_cell);
        self.b
            .emit_void(Op::GuardFunction(callee_val, fref), Some(fs));
        if callee.uses_this && !callee.strict {
            self.b.emit_void(Op::GuardObject(this_val), Some(fs));
        }

        let ret_bb = self.b.create_block();
        let ret_val = self
            .b
            .add_block_param(ret_bb, Repr::Tagged, TypeSet::ANY_JS);
        let cfg = self.prepare_callee_cfg(&callee, args_start, argc);
        self.b.terminate(Terminator::Jump {
            target: cfg.pc_map[&0],
            args: cfg.init_state.clone(),
        });

        let (reg_count, max_arg_count) = (callee.reg_count, callee.max_arg_count);
        let saved = self.enter_inline_frame(
            (reg_count, max_arg_count),
            *callee.snap,
            cfg,
            (this_val, fs, ret_bb),
        );
        let res = self.emit_blocks(&callee.decoded, &callee.leaders);
        let callee_snap = self.exit_inline_frame(saved);

        self.snap.inline_callees.insert(
            target_cell.addr(),
            InlineCallee {
                snap: Box::new(callee_snap),
                ..callee
            },
        );
        res?;
        self.b.switch_to_block(ret_bb);
        self.set_reg(dst, ret_val, TypeSet::ANY_JS);
        Ok(true)
    }

    fn prepare_callee_cfg(
        &mut self,
        callee: &InlineCallee,
        args_start: usize,
        argc: usize,
    ) -> CalleeCfg {
        let slot_count = callee.reg_count + 1;
        let mut pc_map = FxHashMap::default();
        let mut bp_map = FxHashMap::default();
        for &lpc in &callee.leaders {
            let bb = self.b.create_block();
            let mut ps = Vec::with_capacity(slot_count);
            for _ in 0..slot_count {
                ps.push(self.b.add_block_param(bb, Repr::Tagged, TypeSet::ANY_JS));
            }
            pc_map.insert(lpc, bb);
            bp_map.insert(bb, ps);
        }
        let undef = self.c_val(ConstVal::Undefined);
        let mut params = Vec::with_capacity(callee.max_arg_count as usize);
        for i in 0..callee.max_arg_count as usize {
            params.push(if i < argc {
                self.state[args_start + i]
            } else {
                undef
            });
        }
        CalleeCfg {
            params,
            init_state: vec![undef; slot_count],
            pc_map,
            bp_map,
        }
    }

    fn enter_inline_frame(
        &mut self,
        counts: (usize, u32),
        callee_snap: OptSnapshot,
        cfg: CalleeCfg,
        ctx: (ValueId, FsId, BlockId),
    ) -> SavedCallerFrame {
        let (reg_count, max_arg_count) = counts;
        let (this_val, fs, ret_bb) = ctx;
        let slot_count = reg_count + 1;
        let saved = SavedCallerFrame {
            reg_count: core::mem::replace(&mut self.reg_count, reg_count),
            max_arg_count: core::mem::replace(&mut self.max_arg_count, max_arg_count),
            pure_for_self_call: core::mem::replace(&mut self.pure_for_self_call, false),
            pc_to_block: core::mem::replace(&mut self.pc_to_block, cfg.pc_map),
            block_params: core::mem::replace(&mut self.block_params, cfg.bp_map),
            state: core::mem::replace(&mut self.state, cfg.init_state),
            state_ty: core::mem::replace(&mut self.state_ty, vec![TypeSet::ANY_JS; slot_count]),
            params: core::mem::replace(&mut self.params, cfg.params),
            this_param: core::mem::replace(&mut self.this_param, this_val),
            vstack: core::mem::take(&mut self.vstack),
            snap: core::mem::replace(&mut self.snap, callee_snap),
            inline_depth: self.inline_depth,
            inline_caller_fs: self.inline_caller_fs.replace(fs),
            inline_return_bb: self.inline_return_bb.replace(ret_bb),
        };
        self.inline_depth = saved.inline_depth + 1;
        saved
    }

    fn exit_inline_frame(&mut self, saved: SavedCallerFrame) -> OptSnapshot {
        let callee_snap = core::mem::replace(&mut self.snap, saved.snap);
        self.inline_return_bb = saved.inline_return_bb;
        self.inline_caller_fs = saved.inline_caller_fs;
        self.inline_depth = saved.inline_depth;
        self.vstack = saved.vstack;
        self.this_param = saved.this_param;
        self.params = saved.params;
        self.state_ty = saved.state_ty;
        self.state = saved.state;
        self.block_params = saved.block_params;
        self.pc_to_block = saved.pc_to_block;
        self.pure_for_self_call = saved.pure_for_self_call;
        self.max_arg_count = saved.max_arg_count;
        self.reg_count = saved.reg_count;
        callee_snap
    }
}
