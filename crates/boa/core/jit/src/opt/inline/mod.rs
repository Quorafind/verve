//! Monomorphic and 1–4 target polymorphic JS function & constructor inlining for T2 SSA MIR
//! (JIT v2 O3 + O6).
//!
//! General JS callees are inlined with exact multi-frame `FrameState.outer` chains so arbitrary
//! heap stores, nested `CallJs` calls, and cold deopt exits reconstruct both the caller and
//! every inlined callee frame seamlessly on deoptimization.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod emit_call;
mod emit_ctor;
mod snap_callee;
mod snap_ctor;

use boa_heap::CellPtr;
use boa_jit_abi::{CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET};
use boa_mir::{
    BitOp, BlockId, ConstVal, DeoptReason, FieldKind, FsId, HeapRef, IntCmp, Op, Repr, TypeSet,
    ValueId,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::opt::graph::{
    BuildFailure, DecodedInst, GraphCtx, InlineFrame, LoweringFrame, VirtualArgsState,
};
use crate::opt::snapshot::OptSnapshot;

pub(in crate::opt) use snap_callee::{snapshot_inline_callee, snapshot_inline_callee_sfi};
pub(in crate::opt) use snap_ctor::snapshot_inline_ctor;

/// Maximum nested inlining depth for general callees.
pub(super) const MAX_INLINE_DEPTH: u8 = 4;
/// Extra nested inlining depth granted to small loop-free leaf callees (`<= SMALL_LEAF_MAX_LEN`).
const SMALL_LEAF_EXTRA_DEPTH: u8 = 2;
/// Hard ceiling on nested inlining depth including small-leaf depth extension.
pub(super) const MAX_TOTAL_INLINE_DEPTH: u8 = MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH;
/// Maximum bytecode length for small leaf callees eligible for extra depth and half budget cost.
const SMALL_LEAF_MAX_LEN: usize = 320;
/// Maximum callee bytecode size in bytes eligible for inlining.
const MAX_INLINE_BYTECODE_LEN: usize = 1200;
/// Maximum callee virtual registers eligible for inlining.
const MAX_INLINE_REGISTERS: u32 = 48;
/// Total bytecode-byte budget inlined into a single top-level T2 function.
pub(super) const MAX_TOTAL_INLINE_BYTECODE: usize = 4200;
/// Outer-function bytecode size at or below which a higher polymorphic-dispatch budget applies.
pub(super) const MEDIUM_CALLER_BYTECODE_LEN: usize = 800;
/// Expanded bytecode-byte budget for compact dispatch-loop callers (e.g. scheduler loops).
pub(super) const MAX_MEDIUM_CALLER_INLINE_BYTECODE: usize = 4800;
/// Maximum bytecode length for a tiny single-loop helper inlined into a compact loop-free caller.
const SMALL_LOOP_CALLEE_IN_COMPACT_CALLER: usize = 280;
/// Maximum bytecode length for a single-loop helper inlined at depth `<= 1` inside a compact
/// dispatch-loop caller (e.g. `RichardsWorkerTask.run` inside `schedule -> tcb.run`).
const MEDIUM_LOOP_CALLEE_IN_DISPATCH_CALLER: usize = 800;
/// Maximum bytecode length for loop-containing callees inlined into loop-containing callers.
const MAX_LOOP_CALLEE_IN_LARGE_CALLER: usize = 1100;
/// Outer-function bytecode size above which large loop callees compile independently instead of
/// being duplicated into the outer CFG (preventing giant CFGs & deopt-slot blowups).
const LARGE_CALLER_BYTECODE_LEN: usize = 1200;
/// Safety headroom kept below `MAX_DEOPT_SLOTS` when deciding whether to inline another frame.
const DEOPT_SLOT_HEADROOM: usize = 64;
/// Minimum MIR instruction ceiling for non-leaf inlining in compact callers (scaled up for
/// larger callers like `raytrace::trace` up to `MAX_INLINE_MIR_INSTS_CAP`).
const MIN_INLINE_MIR_INSTS: usize = 720;
/// Expanded MIR instruction ceiling for compact dispatch-loop callers (`bc <= 800` with loops,
/// e.g. `richards::schedule`), letting all polymorphic branches inline cleanly.
const DISPATCH_CALLER_MIR_INSTS: usize = 1150;
const MAX_INLINE_MIR_INSTS_CAP: usize = 850;
/// Extra MIR instruction headroom granted to loop-free small helpers (`<= SMALL_LEAF_MAX_LEN`,
/// e.g. `Vec3`/`RgbColor` arithmetic methods) so scalar replacement (SRA) still eliminates temporary
/// objects across large compute kernels like `raytrace::trace`.
const SMALL_HELPER_MIR_HEADROOM: usize = 350;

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

/// Single constructor stage inside an inlined base or derived constructor chain (`Derived -> ... -> Base`).
pub(super) struct CtorStage {
    pub(super) fn_cell: CellPtr,
    pub(super) ctor_shape: CellPtr,
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) is_strict: bool,
    pub(super) env_cell: Option<CellPtr>,
    pub(super) store_slots: FxHashMap<u32, u32>,
    pub(super) decoded: Vec<DecodedInst>,
    pub(super) leaders: Vec<u32>,
    pub(super) live_in: FxHashMap<u32, u128>,
    pub(super) snap: Box<OptSnapshot>,
    /// First PC after all `this.<prop> = ...` stores where post-init method calls begin
    /// (transitions `InlineFrame::Ctor` into `InlineFrame::Call { is_construct: true }`).
    pub(super) tail_call_pc: Option<u32>,
}

/// Zero-GC snapshot of a verified monomorphic base or derived constructor chain eligible for T2 inlining.
pub(super) struct InlineCtor {
    pub(super) proto_dyn_idx: u32,
    pub(super) expected_proto: CellPtr,
    pub(super) proto_guard: ProtoChainGuard,
    pub(super) final_shape: CellPtr,
    pub(super) final_words: u16,
    /// Ordered outer-to-inner (`stages[0]` = leaf constructor being `new`-ed, `stages[last]` = base).
    pub(super) stages: Vec<CtorStage>,
}

/// Active constructor-chain emission state held on `GraphCtx` while lowering `new Derived(...)`.
pub(super) struct ActiveCtorChain {
    /// Super stages remaining to be consumed by `SuperCall` / `SuperCallDerived` (top = direct super).
    pub(super) pending_supers: Vec<CtorStage>,
    /// Consumed super stages stored in consumption order so `InlineCtor` can be restored cleanly.
    pub(super) completed_supers: Vec<CtorStage>,
    /// Outer caller `FrameState` immediately after `ConstructReg`, used by Phase 3 tail calls.
    pub(super) caller_after_fs: Option<FsId>,
    /// Outer caller `FrameState` at `ConstructReg`, used by pre-Phase-3 guards.
    pub(super) caller_fs: FsId,
    /// Optional Phase 3 activation info for the active stage: `(tail_call_pc, fn_href, raw_args)`.
    pub(super) cur_tail: Option<(u32, HeapRef, Vec<ValueId>)>,
    /// Full raw arguments of the active stage (forwarded verbatim by `SuperCallDerived`).
    pub(super) cur_raw_args: Vec<ValueId>,
    pub(super) cur_raw_arg_tys: Vec<TypeSet>,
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
const CALLEE_FLAG_MULTI_LOOP: u8 = 1 << 5;
const CALLEE_FLAG_DYNAMIC_TOP_ENV: u8 = 1 << 6;

/// Zero-GC snapshot of a verified ordinary JS callee eligible for T2 multi-frame inlining.
pub(super) struct InlineCallee {
    pub(super) reg_count: usize,
    pub(super) max_arg_count: u32,
    pub(super) bytecode_len: usize,
    pub(super) invocation_count: u32,
    flags: u8,
    pub(super) env_cell: Option<CellPtr>,
    /// Example closure `ShapeCell` and `SharedFunctionInfo` for `MONOMORPHIC_SFI` multi-closure
    /// inlining (`None` for single-closure `MONOMORPHIC_FN` callees).
    pub(super) sfi_guard: Option<(CellPtr, CellPtr)>,
    /// Virtualized strict-mode `arguments` metadata: `(args_reg, len_read_pcs, cold_escape_blocks)`.
    pub(super) virtual_args: Option<(u32, FxHashSet<u32>, FxHashSet<u32>)>,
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
    const fn has_multi_loop(&self) -> bool {
        (self.flags & CALLEE_FLAG_MULTI_LOOP) != 0
    }
    #[inline]
    const fn is_small_leaf(&self) -> bool {
        (self.flags & CALLEE_FLAG_SMALL_LEAF) != 0
    }
    #[inline]
    const fn warm_for_cold_deopt(&self) -> bool {
        (self.flags & CALLEE_FLAG_WARM_DEOPT) != 0
    }
    #[inline]
    const fn dynamic_top_env(&self) -> bool {
        (self.flags & CALLEE_FLAG_DYNAMIC_TOP_ENV) != 0
    }
}

struct CalleeCfg {
    params: Vec<ValueId>,
    param_tys: Vec<TypeSet>,
    init_state: Vec<ValueId>,
    pc_map: FxHashMap<u32, BlockId>,
    bp_map: FxHashMap<BlockId, Vec<ValueId>>,
}

struct InlineFrameEnter {
    reg_count: usize,
    max_arg_count: u32,
    snap: OptSnapshot,
    live_in: FxHashMap<u32, u128>,
    cfg: CalleeCfg,
    this_val: ValueId,
    env_val: ValueId,
    frame: InlineFrame,
    return_bb: Option<BlockId>,
    is_ctor: bool,
    store_slots: Option<FxHashMap<u32, u32>>,
    virtual_args: Option<VirtualArgsState>,
}

impl GraphCtx {
    /// Avoid duplicating multi-loop kernels or large loop-containing callees into straight-line
    /// (loop-free) wrappers or large outer functions while still allowing tiny single-loop helpers
    /// (`<= SMALL_LOOP_CALLEE_IN_COMPACT_CALLER`) inside compact callers and small single-loop
    /// helpers (`<= MAX_LOOP_CALLEE_IN_LARGE_CALLER`) inside loop-containing callers.
    #[inline]
    const fn skip_loop_callee(&self, has_loop: bool, multi_loop: bool, bc_len: usize) -> bool {
        let dispatch_loop_depth1_ok = self.caller_has_loop
            && self.outer_bytecode_len <= MEDIUM_CALLER_BYTECODE_LEN
            && self.frame.inline_depth == 1
            && bc_len <= MEDIUM_LOOP_CALLEE_IN_DISPATCH_CALLER;
        multi_loop
            || (has_loop
                && self.frame.inline_depth >= 1
                && bc_len > SMALL_LOOP_CALLEE_IN_COMPACT_CALLER
                && !dispatch_loop_depth1_ok)
            || (has_loop
                && !self.caller_has_loop
                && (bc_len > SMALL_LOOP_CALLEE_IN_COMPACT_CALLER
                    || self.outer_bytecode_len > MEDIUM_CALLER_BYTECODE_LEN))
            || (has_loop
                && bc_len > MAX_LOOP_CALLEE_IN_LARGE_CALLER
                && self.outer_bytecode_len > LARGE_CALLER_BYTECODE_LEN)
    }

    #[inline]
    fn can_fit_mir_budget(&self, has_loop: bool, bc_len: usize) -> bool {
        let base_cap =
            if self.caller_has_loop && self.outer_bytecode_len <= MEDIUM_CALLER_BYTECODE_LEN {
                DISPATCH_CALLER_MIR_INSTS
            } else {
                (self.outer_bytecode_len / 2).clamp(MIN_INLINE_MIR_INSTS, MAX_INLINE_MIR_INSTS_CAP)
            };
        let limit = if !has_loop && bc_len <= SMALL_LEAF_MAX_LEN {
            base_cap + SMALL_HELPER_MIR_HEADROOM
        } else {
            base_cap
        };
        self.b.inst_count() < limit
    }

    fn emit_inline_env_val_guard(&mut self, ev: ValueId, fs: FsId) -> ValueId {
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
    }

    fn emit_inline_env_guard(&mut self, env_cell: Option<CellPtr>, fs: FsId) -> ValueId {
        if let Some(cell) = env_cell {
            let eref = self.consts.intern(cell);
            let ev = self.c_val(ConstVal::Heap(eref));
            self.emit_inline_env_val_guard(ev, fs)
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
            self.maybe_activate_ctor_tail_frame(item.pc);
            terminated =
                self.emit_instr(&item.instr, item.pc, item.next_pc, &decoded[idx + 1..])?;
        }
        if !self.frame.vstack.is_empty() || !self.frame.binding_stack.is_empty() {
            return Err(BuildFailure::Unsupported);
        }
        if !terminated {
            self.terminate_return();
        }
        Ok(())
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

    fn push_inline_frame(&mut self, enter: InlineFrameEnter) -> LoweringFrame {
        let slot_count = enter.reg_count + 1;
        let next_depth = self.frame.inline_depth + 1;
        let next_slot_depth = self.frame.inline_slot_depth
            + self.frame.reg_count
            + usize::try_from(self.frame.max_arg_count).unwrap_or(0)
            + 3;
        let ctor_chain = if enter.is_ctor {
            self.frame.ctor_chain.take()
        } else {
            None
        };
        let next = LoweringFrame {
            reg_count: enter.reg_count,
            max_arg_count: enter.max_arg_count,
            pure_for_self_call: false,
            cur_strict: self.frame.cur_strict,
            warm_for_cold_deopt: self.frame.warm_for_cold_deopt,
            cur_block_is_header: true,
            pc_to_block: enter.cfg.pc_map,
            block_params: enter.cfg.bp_map,
            state: enter.cfg.init_state,
            state_ty: vec![TypeSet::ANY_JS; slot_count],
            reg_known_fns: vec![None; slot_count],
            pending_poly_method: None,
            inline_slot_depth: next_slot_depth,
            params: enter.cfg.params,
            param_tys: enter.cfg.param_tys,
            this_param: enter.this_val,
            env_param: enter.env_val,
            env_stack_idx: self.frame.env_stack_idx,
            vstack: Vec::new(),
            binding_stack: Vec::new(),
            snap: enter.snap,
            live_in: enter.live_in,
            inline_depth: next_depth,
            inline_frame: Some(enter.frame),
            inline_return_bb: enter.return_bb,
            inline_in_place: enter.return_bb.is_none(),
            inline_ret_val: None,
            inline_ret_ty: TypeSet::empty(),
            inline_is_ctor: enter.is_ctor,
            ctor_store_slots: enter.store_slots,
            ctor_chain,
            virtual_args: enter.virtual_args,
        };
        core::mem::replace(&mut self.frame, next)
    }

    fn pop_inline_frame(
        &mut self,
        mut saved: LoweringFrame,
    ) -> (OptSnapshot, FxHashMap<u32, u128>) {
        if self.frame.inline_is_ctor {
            saved.ctor_chain = self.frame.ctor_chain.take();
        }
        let finished = core::mem::replace(&mut self.frame, saved);
        (finished.snap, finished.live_in)
    }
}
