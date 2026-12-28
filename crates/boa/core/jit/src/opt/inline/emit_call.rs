//! MIR emission for monomorphic, polymorphic, and fused-method inlined JS calls.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::CellPtr;
use boa_jit_abi::{FUNCTION_CONTEXT_OFFSET, FUNCTION_SFI_OFFSET};
use boa_mir::{
    BlockId, CallTarget, ConstVal, DeoptReason, FieldKind, FsId, HeapRef, Op, Repr, Terminator,
    TypeSet, ValueId,
};
use rustc_hash::FxHashMap;

use crate::opt::emit_mem::fixed_slot_off;
use crate::opt::graph::{
    BuildFailure, GraphCtx, InlineFrame, PendingPolyMethod, PolyMethodEntry, VirtualArgsState,
    branch_target,
};
use crate::opt::runtime::MAX_DEOPT_SLOTS;
use crate::opt::snapshot::u32_off;
use boa_core::vm::opcode::RegisterOperand;

use super::{
    CalleeCfg, DEOPT_SLOT_HEADROOM, InlineCallee, InlineFrameEnter, InlineOutcome,
    MAX_INLINE_DEPTH, SMALL_LEAF_EXTRA_DEPTH,
};

impl GraphCtx {
    /// Attempts to inline a monomorphic JS call directly into the current MIR CFG with exact
    /// multi-frame `FrameState.outer` chains.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn try_emit_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        if self.frame.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.frame.vstack.is_empty()
            || self.in_inline_ctor()
            || self.inline_stack.contains(&target_cell.addr())
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some((bc_len, callee_regs, has_loop, multi_loop, is_small_leaf)) = self
            .frame
            .snap
            .inline_callees
            .get(&target_cell.addr())
            .map(|c| {
                (
                    c.bytecode_len,
                    c.reg_count,
                    c.has_loop(),
                    c.has_multi_loop(),
                    c.is_small_leaf(),
                )
            })
        else {
            return Ok(InlineOutcome::NotInlined);
        };
        if (!is_small_leaf && self.frame.inline_depth >= MAX_INLINE_DEPTH)
            || self.skip_loop_callee(has_loop, multi_loop, bc_len)
            || !self.can_fit_mir_budget(has_loop, bc_len)
            || !self.can_fit_deopt_slots(callee_regs, argc)
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let cost = if is_small_leaf { bc_len / 2 } else { bc_len };
        if cost > self.inline_budget {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };
        let Some(callee) = self.frame.snap.inline_callees.remove(&target_cell.addr()) else {
            return Ok(InlineOutcome::NotInlined);
        };

        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let raw_args: Vec<ValueId> = (0..argc)
            .map(|i| self.frame.state[args_start + i])
            .collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc)
            .map(|i| self.frame.state_ty[args_start + i])
            .collect();
        let fref = self.emit_guard_fn(callee_val, target_cell, call_fs);

        let ret_opt = self.emit_inlined_callee_body(
            callee,
            target_cell,
            fref,
            None,
            this_val,
            &raw_args,
            &raw_arg_tys,
            call_fs,
            outer_fs,
        )?;
        let Some((ret_val, ret_ty)) = ret_opt else {
            return Ok(InlineOutcome::Terminated);
        };
        self.set_reg(dst, ret_val, ret_ty);
        Ok(InlineOutcome::Continued)
    }

    /// Attempts to inline a multi-closure same-SFI (`MONOMORPHIC_SFI`) JS call site by guarding
    /// the callee's shared function shape and `SharedFunctionInfo` and dynamically loading each
    /// closure's own top `ContextCell` (`FUNCTION_CONTEXT_OFFSET`) when needed.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn try_emit_sfi_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        example_fn: CellPtr,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        if self.frame.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.frame.vstack.is_empty()
            || self.in_inline_ctor()
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some((
            bc_len,
            callee_regs,
            has_loop,
            multi_loop,
            is_small_leaf,
            fn_shape,
            expected_sfi,
        )) = self
            .frame
            .snap
            .sfi_inline_callees
            .get(&example_fn.addr())
            .and_then(|c| {
                let (fn_shape, sfi) = c.sfi_guard?;
                Some((
                    c.bytecode_len,
                    c.reg_count,
                    c.has_loop(),
                    c.has_multi_loop(),
                    c.is_small_leaf(),
                    fn_shape,
                    sfi,
                ))
            })
        else {
            return Ok(InlineOutcome::NotInlined);
        };
        if self.inline_stack.contains(&expected_sfi.addr())
            || (!is_small_leaf && self.frame.inline_depth >= MAX_INLINE_DEPTH)
            || self.skip_loop_callee(has_loop, multi_loop, bc_len)
            || !self.can_fit_mir_budget(has_loop, bc_len)
            || !self.can_fit_deopt_slots(callee_regs, argc)
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let cost = if is_small_leaf { bc_len / 2 } else { bc_len };
        if cost > self.inline_budget {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };
        let Some(callee) = self
            .frame
            .snap
            .sfi_inline_callees
            .remove(&example_fn.addr())
        else {
            return Ok(InlineOutcome::NotInlined);
        };

        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let raw_args: Vec<ValueId> = (0..argc)
            .map(|i| self.frame.state[args_start + i])
            .collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc)
            .map(|i| self.frame.state_ty[args_start + i])
            .collect();

        // Guard same-realm function shape + matching `SharedFunctionInfo` pointer.
        let shape_ref = self.consts.intern(fn_shape);
        self.b
            .emit_void(Op::GuardShape(callee_val, shape_ref), Some(call_fs));
        let actual_sfi = self.b.emit_val(
            Op::LoadField(
                callee_val,
                FieldKind::Fixed,
                u32_off(FUNCTION_SFI_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        let sfi_ref = self.consts.intern(expected_sfi);
        let exp_sfi = self.c_val(ConstVal::Heap(sfi_ref));
        let same_sfi = self
            .b
            .emit_val(Op::CmpTaggedIdentity(actual_sfi, exp_sfi), None);
        self.emit_deopt_if_false(same_sfi, call_fs, DeoptReason::GuardFail);

        let fref = self.consts.intern(example_fn);
        let ret_opt = self.emit_inlined_callee_body(
            callee,
            example_fn,
            fref,
            Some(callee_val),
            this_val,
            &raw_args,
            &raw_arg_tys,
            call_fs,
            outer_fs,
        )?;
        let Some((ret_val, ret_ty)) = ret_opt else {
            return Ok(InlineOutcome::Terminated);
        };
        self.set_reg(dst, ret_val, ret_ty);
        Ok(InlineOutcome::Continued)
    }

    /// Attempts to inline `target_fn.call(thisArg, ...args)` when the `Function.prototype.call`
    /// call site observed a monomorphic closure (`MONOMORPHIC_FN`) or monomorphic SFI
    /// (`MONOMORPHIC_SFI`) receiver.
    ///
    /// Caller has already emitted `GuardFn(callee, Function.prototype.call)` with `call_fs`.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn try_emit_fn_call_inlined(
        &mut self,
        dst: RegisterOperand,
        target_fn_reg: RegisterOperand,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
        recv_state: u8,
        recv_target: CellPtr,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        let actual_argc = argc.saturating_sub(1);
        if self.frame.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.frame.vstack.is_empty()
            || self.in_inline_ctor()
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let target_fn_val = self.reg_val(target_fn_reg);
        let new_this_val = if argc > 0 {
            self.frame.state[args_start]
        } else {
            self.c_val(ConstVal::Undefined)
        };
        let raw_args: Vec<ValueId> = (0..actual_argc)
            .map(|i| self.frame.state[args_start + 1 + i])
            .collect();
        let raw_arg_tys: Vec<TypeSet> = (0..actual_argc)
            .map(|i| self.frame.state_ty[args_start + 1 + i])
            .collect();

        if recv_state == boa_jit_abi::call_state::MONOMORPHIC_FN {
            if self.inline_stack.contains(&recv_target.addr()) {
                return Ok(InlineOutcome::NotInlined);
            }
            let Some((bc_len, callee_regs, has_loop, multi_loop, is_small_leaf)) = self
                .frame
                .snap
                .inline_callees
                .get(&recv_target.addr())
                .map(|c| {
                    (
                        c.bytecode_len,
                        c.reg_count,
                        c.has_loop(),
                        c.has_multi_loop(),
                        c.is_small_leaf(),
                    )
                })
            else {
                return Ok(InlineOutcome::NotInlined);
            };
            if (!is_small_leaf && self.frame.inline_depth >= MAX_INLINE_DEPTH)
                || self.skip_loop_callee(has_loop, multi_loop, bc_len)
                || !self.can_fit_mir_budget(has_loop, bc_len)
                || !self.can_fit_deopt_slots(callee_regs, actual_argc)
            {
                return Ok(InlineOutcome::NotInlined);
            }
            let cost = if is_small_leaf { bc_len / 2 } else { bc_len };
            if cost > self.inline_budget {
                return Ok(InlineOutcome::NotInlined);
            }
            let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
                return Ok(InlineOutcome::NotInlined);
            };
            let Some(callee) = self.frame.snap.inline_callees.remove(&recv_target.addr()) else {
                return Ok(InlineOutcome::NotInlined);
            };
            let fref = self.emit_guard_fn(target_fn_val, recv_target, call_fs);
            let ret_opt = self.emit_inlined_callee_body(
                callee,
                recv_target,
                fref,
                None,
                new_this_val,
                &raw_args,
                &raw_arg_tys,
                call_fs,
                outer_fs,
            )?;
            let Some((ret_val, ret_ty)) = ret_opt else {
                return Ok(InlineOutcome::Terminated);
            };
            self.set_reg(dst, ret_val, ret_ty);
            return Ok(InlineOutcome::Continued);
        }

        if recv_state == boa_jit_abi::call_state::MONOMORPHIC_SFI {
            let Some((
                bc_len,
                callee_regs,
                has_loop,
                multi_loop,
                is_small_leaf,
                fn_shape,
                expected_sfi,
            )) = self
                .frame
                .snap
                .sfi_inline_callees
                .get(&recv_target.addr())
                .and_then(|c| {
                    let (fn_shape, sfi) = c.sfi_guard?;
                    Some((
                        c.bytecode_len,
                        c.reg_count,
                        c.has_loop(),
                        c.has_multi_loop(),
                        c.is_small_leaf(),
                        fn_shape,
                        sfi,
                    ))
                })
            else {
                return Ok(InlineOutcome::NotInlined);
            };
            if self.inline_stack.contains(&expected_sfi.addr())
                || (!is_small_leaf && self.frame.inline_depth >= MAX_INLINE_DEPTH)
                || self.skip_loop_callee(has_loop, multi_loop, bc_len)
                || !self.can_fit_mir_budget(has_loop, bc_len)
                || !self.can_fit_deopt_slots(callee_regs, actual_argc)
            {
                return Ok(InlineOutcome::NotInlined);
            }
            let cost = if is_small_leaf { bc_len / 2 } else { bc_len };
            if cost > self.inline_budget {
                return Ok(InlineOutcome::NotInlined);
            }
            let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
                return Ok(InlineOutcome::NotInlined);
            };
            let Some(callee) = self
                .frame
                .snap
                .sfi_inline_callees
                .remove(&recv_target.addr())
            else {
                return Ok(InlineOutcome::NotInlined);
            };
            let shape_ref = self.consts.intern(fn_shape);
            self.b
                .emit_void(Op::GuardShape(target_fn_val, shape_ref), Some(call_fs));
            let actual_sfi = self.b.emit_val(
                Op::LoadField(
                    target_fn_val,
                    FieldKind::Fixed,
                    u32_off(FUNCTION_SFI_OFFSET),
                    Repr::Tagged,
                ),
                None,
            );
            let sfi_ref = self.consts.intern(expected_sfi);
            let exp_sfi = self.c_val(ConstVal::Heap(sfi_ref));
            let same_sfi = self
                .b
                .emit_val(Op::CmpTaggedIdentity(actual_sfi, exp_sfi), None);
            self.emit_deopt_if_false(same_sfi, call_fs, DeoptReason::GuardFail);

            let fref = self.consts.intern(recv_target);
            let ret_opt = self.emit_inlined_callee_body(
                callee,
                recv_target,
                fref,
                Some(target_fn_val),
                new_this_val,
                &raw_args,
                &raw_arg_tys,
                call_fs,
                outer_fs,
            )?;
            let Some((ret_val, ret_ty)) = ret_opt else {
                return Ok(InlineOutcome::Terminated);
            };
            self.set_reg(dst, ret_val, ret_ty);
            return Ok(InlineOutcome::Continued);
        }

        Ok(InlineOutcome::NotInlined)
    }

    /// Attempts to devirtualize and inline a 2–4 target polymorphic SFI (`call_state::POLYMORPHIC`)
    /// call site by guarding function shape(s) and dispatching on `SharedFunctionInfo` identity.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn try_emit_poly_sfi_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        candidates: &[CellPtr],
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        if candidates.is_empty()
            || self.frame.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.frame.vstack.is_empty()
            || self.in_inline_ctor()
            || self.cur_outer_in_try()
        {
            return Ok(InlineOutcome::NotInlined);
        }
        let mut sorted: Vec<CellPtr> = candidates.to_vec();
        sorted.sort_by(|a, b| {
            let ha = self
                .frame
                .snap
                .sfi_inline_callees
                .get(&a.addr())
                .map_or(0, |c| c.invocation_count);
            let hb = self
                .frame
                .snap
                .sfi_inline_callees
                .get(&b.addr())
                .map_or(0, |c| c.invocation_count);
            hb.cmp(&ha)
        });
        let mut eligible: Vec<(CellPtr, CellPtr, CellPtr)> = Vec::new();
        let mut seen_sfis: Vec<CellPtr> = Vec::new();
        let mut needed_budget = 0usize;
        let mut all_covered = true;
        for cand in sorted {
            let Some((bc_len, callee_regs, has_loop, multi_loop, is_small_leaf, fn_shape, sfi)) =
                self.frame
                    .snap
                    .sfi_inline_callees
                    .get(&cand.addr())
                    .and_then(|c| {
                        let (fn_shape, sfi) = c.sfi_guard?;
                        Some((
                            c.bytecode_len,
                            c.reg_count,
                            c.has_loop(),
                            c.has_multi_loop(),
                            c.is_small_leaf(),
                            fn_shape,
                            sfi,
                        ))
                    })
            else {
                all_covered = false;
                continue;
            };
            if seen_sfis.contains(&sfi) {
                continue;
            }
            if self.inline_stack.contains(&sfi.addr())
                || (!is_small_leaf && self.frame.inline_depth >= MAX_INLINE_DEPTH)
                || self.skip_loop_callee(has_loop, multi_loop, bc_len)
                || !self.can_fit_mir_budget(has_loop, bc_len)
                || !self.can_fit_deopt_slots(callee_regs, argc)
            {
                all_covered = false;
                continue;
            }
            let cost = if is_small_leaf { bc_len / 2 } else { bc_len };
            if needed_budget + cost <= self.inline_budget {
                needed_budget += cost;
                seen_sfis.push(sfi);
                eligible.push((cand, fn_shape, sfi));
            } else {
                all_covered = false;
            }
        }
        if eligible.is_empty() {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };

        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let raw_args: Vec<ValueId> = (0..argc)
            .map(|i| self.frame.state[args_start + i])
            .collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc)
            .map(|i| self.frame.state_ty[args_start + i])
            .collect();

        let shared_shape = eligible
            .first()
            .map(|&(_, s, _)| s)
            .filter(|&first_s| eligible.iter().all(|&(_, s, _)| s == first_s));
        // When every observed polymorphic SFI target is inlined, deoptimize on an unseen target so
        // the call feedback slot advances `POLYMORPHIC -> MEGAMORPHIC` (bounded to at most 2
        // transitions) and no unreachable `Op::CallJs` pollutes enclosing loop LICM / SRA.
        let deopt_on_miss = all_covered;
        let preloaded_sfi = if let Some(s) = shared_shape
            && deopt_on_miss
        {
            let sref = self.consts.intern(s);
            self.b
                .emit_void(Op::GuardShape(callee_val, sref), Some(call_fs));
            Some(self.b.emit_val(
                Op::LoadField(
                    callee_val,
                    FieldKind::Fixed,
                    u32_off(FUNCTION_SFI_OFFSET),
                    Repr::Tagged,
                ),
                None,
            ))
        } else {
            None
        };

        if !deopt_on_miss {
            self.is_pure_read_only = false;
        }
        let merge_bb = self.b.create_block();
        let merged_res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let mut merged_ty = TypeSet::empty();

        for (cand, fn_shape, expected_sfi) in eligible {
            let can_still_fit = self
                .frame
                .snap
                .sfi_inline_callees
                .get(&cand.addr())
                .is_some_and(|c| self.can_fit_mir_budget(c.has_loop(), c.bytecode_len));
            if !can_still_fit {
                all_covered = false;
                continue;
            }
            let Some(callee) = self.frame.snap.sfi_inline_callees.remove(&cand.addr()) else {
                continue;
            };
            let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
            if let Some(actual_sfi) = preloaded_sfi {
                let sfi_ref = self.consts.intern(expected_sfi);
                let exp_sfi = self.c_val(ConstVal::Heap(sfi_ref));
                let same_sfi = self
                    .b
                    .emit_val(Op::CmpTaggedIdentity(actual_sfi, exp_sfi), None);
                self.b.br(same_sfi, hit_bb, miss_bb);
            } else {
                let sref = self.consts.intern(fn_shape);
                let shape_ok = self.b.emit_val(Op::TestShape(callee_val, sref), None);
                let chk_sfi_bb = self.b.create_block();
                self.b.br(shape_ok, chk_sfi_bb, miss_bb);
                self.b.switch_to_block(chk_sfi_bb);
                let actual_sfi = self.b.emit_val(
                    Op::LoadField(
                        callee_val,
                        FieldKind::Fixed,
                        u32_off(FUNCTION_SFI_OFFSET),
                        Repr::Tagged,
                    ),
                    None,
                );
                let sfi_ref = self.consts.intern(expected_sfi);
                let exp_sfi = self.c_val(ConstVal::Heap(sfi_ref));
                let same_sfi = self
                    .b
                    .emit_val(Op::CmpTaggedIdentity(actual_sfi, exp_sfi), None);
                self.b.br(same_sfi, hit_bb, miss_bb);
            }
            self.b.switch_to_block(hit_bb);
            let fref = self.consts.intern(cand);
            if let Some((ret_val, ret_ty)) = self.emit_inlined_callee_body(
                callee,
                cand,
                fref,
                Some(callee_val),
                this_val,
                &raw_args,
                &raw_arg_tys,
                call_fs,
                outer_fs,
            )? {
                merged_ty = merged_ty.union(ret_ty);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![ret_val],
                });
            }
            self.b.switch_to_block(miss_bb);
        }

        if all_covered && deopt_on_miss {
            self.b.terminate(Terminator::Deopt {
                fs: call_fs,
                reason: DeoptReason::GuardFail,
            });
        } else {
            self.is_pure_read_only = false;
            merged_ty = TypeSet::ANY_JS;
            let fallback_ret = self.b.emit_val(
                Op::CallJs(CallTarget::Dynamic(callee_val), this_val, raw_args),
                Some(outer_fs),
            );
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![fallback_ret],
            });
        }
        self.b.switch_to_block(merge_bb);
        let final_ty = if merged_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            merged_ty
        };
        self.set_reg(dst, merged_res, final_ty);
        Ok(InlineOutcome::Continued)
    }

    /// Attempts to devirtualize and inline a 1–4 target polymorphic method call loaded from a
    /// `ProtoLoad` IC via `CmpTaggedIdentity` dispatch chain with a zero-deopt `Op::CallJs` miss.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn try_emit_poly_inlined_call(
        &mut self,
        dst: RegisterOperand,
        this_reg: RegisterOperand,
        func: RegisterOperand,
        candidates: &[CellPtr],
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        call_fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        if self.frame.inline_depth >= MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            || !self.frame.vstack.is_empty()
            || self.in_inline_ctor()
        {
            return Ok(InlineOutcome::NotInlined);
        }
        // Sort polymorphic candidates by observed `invocation_count` descending so the hottest
        // targets are dispatched first and claim inline budget before cold arms.
        let mut sorted_candidates: Vec<CellPtr> = candidates.to_vec();
        sorted_candidates.sort_by(|a, b| {
            let ha = self
                .frame
                .snap
                .inline_callees
                .get(&a.addr())
                .map_or(0, |c| c.invocation_count);
            let hb = self
                .frame
                .snap
                .inline_callees
                .get(&b.addr())
                .map_or(0, |c| c.invocation_count);
            hb.cmp(&ha)
        });
        let mut eligible: Vec<CellPtr> = Vec::new();
        let mut needed_budget = 0usize;
        let mut all_candidates_covered = true;
        for cand in sorted_candidates {
            if eligible.contains(&cand) {
                continue;
            }
            if self.inline_stack.contains(&cand.addr()) || self.frame.snap.self_fn == Some(cand) {
                all_candidates_covered = false;
                continue;
            }
            if let Some(callee) = self.frame.snap.inline_callees.get(&cand.addr()) {
                if (!callee.is_small_leaf() && self.frame.inline_depth >= MAX_INLINE_DEPTH)
                    || self.skip_loop_callee(
                        callee.has_loop(),
                        callee.has_multi_loop(),
                        callee.bytecode_len,
                    )
                    || !self.can_fit_mir_budget(callee.has_loop(), callee.bytecode_len)
                    || !self.can_fit_deopt_slots(callee.reg_count, argc)
                {
                    all_candidates_covered = false;
                    continue;
                }
                let cost = if callee.is_small_leaf() {
                    callee.bytecode_len / 2
                } else {
                    callee.bytecode_len
                };
                if needed_budget + cost <= self.inline_budget {
                    needed_budget += cost;
                    eligible.push(cand);
                } else {
                    all_candidates_covered = false;
                }
            } else {
                all_candidates_covered = false;
            }
        }
        if eligible.is_empty() {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };

        self.is_pure_read_only = false;
        let callee_val = self.reg_val(func);
        let this_val = self.reg_val(this_reg);
        let raw_args: Vec<ValueId> = (0..argc)
            .map(|i| self.frame.state[args_start + i])
            .collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc)
            .map(|i| self.frame.state_ty[args_start + i])
            .collect();

        let merge_bb = self.b.create_block();
        let merged_res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let mut merged_ty = TypeSet::empty();

        for cand in eligible {
            let can_still_fit = self
                .frame
                .snap
                .inline_callees
                .get(&cand.addr())
                .is_some_and(|c| self.can_fit_mir_budget(c.has_loop(), c.bytecode_len));
            if !can_still_fit {
                all_candidates_covered = false;
                continue;
            }
            let Some(callee) = self.frame.snap.inline_callees.remove(&cand.addr()) else {
                continue;
            };
            let fref = self.consts.intern(cand);
            let exp = self.c_val(ConstVal::Heap(fref));
            let cond = self
                .b
                .emit_val(Op::CmpTaggedIdentity(callee_val, exp), None);
            let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
            self.b.br(cond, hit_bb, miss_bb);
            self.b.switch_to_block(hit_bb);
            if let Some((ret_val, ret_ty)) = self.emit_inlined_callee_body(
                callee,
                cand,
                fref,
                None,
                this_val,
                &raw_args,
                &raw_arg_tys,
                call_fs,
                outer_fs,
            )? {
                merged_ty = merged_ty.union(ret_ty);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![ret_val],
                });
            }
            self.b.switch_to_block(miss_bb);
        }

        if all_candidates_covered {
            // Every shape permitted by the preceding polymorphic IC was inlined; an unseen callee
            // means a prototype slot was mutated, so deoptimize instead of polluting LICM/GVN/SRA
            // with an unreachable `Op::CallJs` merge edge.
            self.b.terminate(Terminator::Deopt {
                fs: call_fs,
                reason: DeoptReason::GuardFail,
            });
        } else {
            merged_ty = TypeSet::ANY_JS;
            let fallback_ret = self.b.emit_val(
                Op::CallJs(CallTarget::Dynamic(callee_val), this_val, raw_args),
                Some(outer_fs),
            );
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![fallback_ret],
            });
        }
        self.b.switch_to_block(merge_bb);
        let final_ty = if merged_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            merged_ty
        };
        self.set_reg(dst, merged_res, final_ty);
        Ok(InlineOutcome::Continued)
    }

    /// Single-pass fused polymorphic `ProtoLoad + CallReg`: emits one `TestShape(recv, shape_i)`
    /// chain where each hit branch verifies the prototype validity & method identity and directly
    /// inlines (or calls) the target while GVN propagates `GuardShape(recv, shape_i)` into the body.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn try_emit_fused_poly_method_call(
        &mut self,
        dst: RegisterOperand,
        pending: PendingPolyMethod,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
    ) -> Result<InlineOutcome, BuildFailure> {
        let (args_start, argc) = arg_span;
        let (_pc, next_pc) = pc_span;
        let Some(outer_fs) = self.after_call_frame_state(next_pc, dst) else {
            return Ok(InlineOutcome::NotInlined);
        };
        self.is_pure_read_only = false;
        let this_val = pending.recv_val;
        let get_fs = pending.get_fs;
        let raw_args: Vec<ValueId> = (0..argc)
            .map(|i| self.frame.state[args_start + i])
            .collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc)
            .map(|i| self.frame.state_ty[args_start + i])
            .collect();

        let merge_bb = self.b.create_block();
        let merged_res = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        let mut merged_ty = TypeSet::empty();

        // Sort polymorphic method arms by callee `invocation_count` descending so the hottest
        // receiver shapes match earliest and take priority in `inline_budget`.
        let mut entries = pending.entries;
        entries.sort_by(|a, b| {
            let ha = self
                .frame
                .snap
                .inline_callees
                .get(&a.fn_cell.addr())
                .map_or(0, |c| c.invocation_count);
            let hb = self
                .frame
                .snap
                .inline_callees
                .get(&b.fn_cell.addr())
                .map_or(0, |c| c.invocation_count);
            hb.cmp(&ha)
        });

        // Group shapes sharing identical `(fn_cell, holder, in_object, slot_index)` while keeping
        // the hottest targets first so large/budget-tight inherited methods share a single inlined
        // body instead of blowing `inline_budget` across subclasses.
        let mut groups: Vec<Vec<PolyMethodEntry>> = Vec::new();
        for entry in entries {
            if let Some(list) = groups.iter_mut().find(|list| {
                let rep = list[0];
                rep.fn_cell == entry.fn_cell
                    && rep.holder == entry.holder
                    && rep.in_object == entry.in_object
                    && rep.slot_index == entry.slot_index
            }) {
                list.push(entry);
            } else {
                groups.push(vec![entry]);
            }
        }
        let unshared_cost: usize = groups
            .iter()
            .map(|list| {
                let per_arm = self
                    .frame
                    .snap
                    .inline_callees
                    .get(&list[0].fn_cell.addr())
                    .map_or(0, |c| {
                        if c.is_small_leaf() {
                            c.bytecode_len / 2
                        } else {
                            c.bytecode_len
                        }
                    });
                per_arm.saturating_mul(list.len())
            })
            .sum();

        let is_mega_poly = pending.is_mega;
        for group in groups {
            let rep = group[0];
            let share_body = group.len() >= 2
                && self
                    .frame
                    .snap
                    .inline_callees
                    .get(&rep.fn_cell.addr())
                    .is_none_or(|c| c.bytecode_len > 48 || unshared_cost > self.inline_budget);
            if share_body {
                let all_same_validity = group.iter().all(|e| e.validity == rep.validity);
                let group_hit_bb = self.b.create_block();
                let mut next_miss_bb = group_hit_bb;
                for entry in &group {
                    let sref = self.consts.intern(entry.shape);
                    let cond = self.b.emit_val(Op::TestShape(this_val, sref), None);
                    let miss_bb = self.b.create_block();
                    if all_same_validity {
                        self.b.br(cond, group_hit_bb, miss_bb);
                    } else {
                        let arm_bb = self.b.create_block();
                        self.b.br(cond, arm_bb, miss_bb);
                        self.b.switch_to_block(arm_bb);
                        let vref = self.consts.intern(entry.validity);
                        self.b.emit_void(Op::GuardValidity(vref), Some(get_fs));
                        self.b.jmp(group_hit_bb);
                    }
                    self.b.switch_to_block(miss_bb);
                    next_miss_bb = miss_bb;
                }
                self.b.switch_to_block(group_hit_bb);
                if all_same_validity {
                    let vref = self.consts.intern(rep.validity);
                    self.b.emit_void(Op::GuardValidity(vref), Some(get_fs));
                }
                let href = self.consts.intern(rep.holder);
                let hval = self.c_val(ConstVal::Heap(href));
                let loaded_fn = if rep.in_object {
                    let off = fixed_slot_off(rep.slot_index)?;
                    self.b.emit_val(
                        Op::LoadField(hval, FieldKind::Fixed, off, Repr::Tagged),
                        None,
                    )
                } else {
                    self.emit_load_dynamic_slot(hval, rep.slot_index, get_fs)?
                };
                self.emit_fused_poly_arm_call(
                    rep.fn_cell,
                    loaded_fn,
                    this_val,
                    &raw_args,
                    &raw_arg_tys,
                    (get_fs, outer_fs),
                    merge_bb,
                    &mut merged_ty,
                    is_mega_poly,
                )?;
                self.b.switch_to_block(next_miss_bb);
                continue;
            }
            for entry in group {
                let sref = self.consts.intern(entry.shape);
                let cond = self.b.emit_val(Op::TestShape(this_val, sref), None);
                let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
                self.b.br(cond, hit_bb, miss_bb);
                self.b.switch_to_block(hit_bb);

                let (vref, href) = (
                    self.consts.intern(entry.validity),
                    self.consts.intern(entry.holder),
                );
                self.b.emit_void(Op::GuardValidity(vref), Some(get_fs));
                let hval = self.c_val(ConstVal::Heap(href));
                let loaded_fn = if entry.in_object {
                    let off = fixed_slot_off(entry.slot_index)?;
                    self.b.emit_val(
                        Op::LoadField(hval, FieldKind::Fixed, off, Repr::Tagged),
                        None,
                    )
                } else {
                    self.emit_load_dynamic_slot(hval, entry.slot_index, get_fs)?
                };
                self.emit_fused_poly_arm_call(
                    entry.fn_cell,
                    loaded_fn,
                    this_val,
                    &raw_args,
                    &raw_arg_tys,
                    (get_fs, outer_fs),
                    merge_bb,
                    &mut merged_ty,
                    is_mega_poly,
                )?;
                self.b.switch_to_block(miss_bb);
            }
        }

        if let Some((ic_index, _)) = pending.mega_fallback
            && let Ok(name_val) = self.emit_ic_name_const(ic_index)
        {
            merged_ty = TypeSet::ANY_JS;
            let mode = self.c_val(ConstVal::Raw(boa_heap::RawValue::from_i32(3)));
            let fallback_fn = self.b.emit_val(
                Op::CallRuntime(
                    boa_jit_abi::RuntimeFn::GetKeyedGeneric,
                    vec![this_val, name_val, mode],
                ),
                Some(get_fs),
            );
            let fallback_ret = self.b.emit_val(
                Op::CallJs(CallTarget::Dynamic(fallback_fn), this_val, raw_args),
                Some(outer_fs),
            );
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![fallback_ret],
            });
        } else {
            self.b.terminate(Terminator::Deopt {
                fs: get_fs,
                reason: DeoptReason::ShapeMismatch,
            });
        }
        self.b.switch_to_block(merge_bb);
        let final_ty = if merged_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            merged_ty
        };
        self.set_reg(dst, merged_res, final_ty);
        Ok(InlineOutcome::Continued)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_fused_poly_arm_call(
        &mut self,
        fn_cell: CellPtr,
        loaded_fn: ValueId,
        this_val: ValueId,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
        fs_pair: (FsId, FsId),
        merge_bb: BlockId,
        merged_ty: &mut TypeSet,
        is_mega_poly: bool,
    ) -> Result<(), BuildFailure> {
        let (get_fs, outer_fs) = fs_pair;
        let argc = raw_args.len();
        let can_inline = self.frame.inline_depth < MAX_INLINE_DEPTH + SMALL_LEAF_EXTRA_DEPTH
            && self.frame.vstack.is_empty()
            && !self.in_inline_ctor()
            && !self.inline_stack.contains(&fn_cell.addr())
            && self.frame.snap.self_fn != Some(fn_cell)
            && self
                .frame
                .snap
                .inline_callees
                .get(&fn_cell.addr())
                .is_some_and(|c| {
                    // For 5–8 shape `MegaPoly` sites, inline only tiny leaf getters/setters to
                    // prevent recursive CFG blowup across class hierarchies (e.g. `DeltaBlue`).
                    if is_mega_poly && (!c.is_small_leaf() || c.bytecode_len > 160) {
                        return false;
                    }
                    let cost = if c.is_small_leaf() {
                        c.bytecode_len / 2
                    } else {
                        c.bytecode_len
                    };
                    (c.is_small_leaf() || self.frame.inline_depth < MAX_INLINE_DEPTH)
                        && !self.skip_loop_callee(c.has_loop(), c.has_multi_loop(), c.bytecode_len)
                        && self.can_fit_mir_budget(c.has_loop(), c.bytecode_len)
                        && self.can_fit_deopt_slots(c.reg_count, argc)
                        && cost <= self.inline_budget
                });

        if can_inline && let Some(callee) = self.frame.snap.inline_callees.remove(&fn_cell.addr()) {
            let fref = self.emit_guard_fn(loaded_fn, fn_cell, get_fs);
            if let Some((ret_val, ret_ty)) = self.emit_inlined_callee_body(
                callee,
                fn_cell,
                fref,
                None,
                this_val,
                raw_args,
                raw_arg_tys,
                get_fs,
                outer_fs,
            )? {
                *merged_ty = merged_ty.union(ret_ty);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![ret_val],
                });
            }
        } else {
            *merged_ty = TypeSet::ANY_JS;
            let fallback_ret = self.b.emit_val(
                Op::CallJs(CallTarget::Dynamic(loaded_fn), this_val, raw_args.to_vec()),
                Some(outer_fs),
            );
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![fallback_ret],
            });
        }
        Ok(())
    }

    #[inline]
    const fn can_fit_deopt_slots(&self, callee_regs: usize, argc: usize) -> bool {
        self.frame.inline_slot_depth
            + self.frame.reg_count
            + callee_regs
            + argc
            + DEOPT_SLOT_HEADROOM
            <= MAX_DEOPT_SLOTS
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_inlined_callee_body(
        &mut self,
        callee: InlineCallee,
        target_cell: CellPtr,
        fref: HeapRef,
        dynamic_callee: Option<ValueId>,
        this_val: ValueId,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
        call_fs: FsId,
        outer_fs: FsId,
    ) -> Result<Option<(ValueId, TypeSet)>, BuildFailure> {
        let budget_cost = if callee.is_small_leaf() {
            callee.bytecode_len / 2
        } else {
            callee.bytecode_len
        };
        self.inline_budget = self.inline_budget.saturating_sub(budget_cost);
        if callee.uses_this() && !callee.strict() {
            self.b.emit_void(Op::GuardObject(this_val), Some(call_fs));
        }
        let callee_env_val = if callee.dynamic_top_env()
            && let Some(dyn_fn) = dynamic_callee
        {
            let ev = self.b.emit_val(
                Op::LoadField(
                    dyn_fn,
                    FieldKind::Fixed,
                    u32_off(FUNCTION_CONTEXT_OFFSET),
                    Repr::Tagged,
                ),
                None,
            );
            self.b.emit_void(Op::GuardObject(ev), Some(call_fs));
            self.emit_inline_env_val_guard(ev, call_fs)
        } else {
            self.emit_inline_env_guard(callee.env_cell, call_fs)
        };

        let is_in_place = callee.virtual_args.is_none()
            && callee.reachable.len() == 1
            && !callee
                .decoded
                .iter()
                .any(|d| branch_target(&d.instr).is_some());
        let (reg_count, max_arg_count, callee_strict, callee_warm) = (
            callee.reg_count,
            callee.max_arg_count,
            callee.strict(),
            callee.warm_for_cold_deopt(),
        );
        let inline_frame = InlineFrame::Call {
            outer_fs,
            fn_href: fref,
            dynamic_callee,
            raw_args: raw_args.to_vec(),
            is_construct: false,
        };
        let stack_key = callee
            .sfi_guard
            .map_or(target_cell.addr(), |(_, sfi)| sfi.addr());
        let is_sfi_mode = dynamic_callee.is_some();

        self.inline_stack.push(stack_key);
        if is_in_place {
            let (params, param_tys, init_state) = self.prepare_in_place_args_from_vals(
                reg_count,
                max_arg_count,
                raw_args,
                raw_arg_tys,
            );
            let saved = self.push_inline_frame(InlineFrameEnter {
                reg_count,
                max_arg_count,
                snap: *callee.snap,
                live_in: callee.live_in,
                cfg: CalleeCfg {
                    params,
                    param_tys,
                    init_state,
                    pc_map: FxHashMap::default(),
                    bp_map: FxHashMap::default(),
                },
                this_val,
                env_val: callee_env_val,
                frame: inline_frame,
                return_bb: None,
                is_ctor: false,
                store_slots: None,
                virtual_args: None,
            });
            self.frame.cur_strict = callee_strict;
            self.frame.warm_for_cold_deopt |= callee_warm;
            let res = self.emit_in_place_body(&callee.decoded);
            let ret_opt = self.frame.inline_ret_val;
            let ret_ty = if self.frame.inline_ret_ty.is_empty() {
                TypeSet::ANY_JS
            } else {
                self.frame.inline_ret_ty
            };
            let (callee_snap, callee_live) = self.pop_inline_frame(saved);
            self.inline_stack.pop();
            let restored = InlineCallee {
                live_in: callee_live,
                snap: Box::new(callee_snap),
                ..callee
            };
            if is_sfi_mode {
                self.frame
                    .snap
                    .sfi_inline_callees
                    .insert(target_cell.addr(), restored);
            } else {
                self.frame
                    .snap
                    .inline_callees
                    .insert(target_cell.addr(), restored);
            }
            res?;
            return Ok(ret_opt.map(|v| (v, ret_ty)));
        }

        let ret_bb = self.b.create_block();
        let ret_val = self
            .b
            .add_block_param(ret_bb, Repr::Tagged, TypeSet::ANY_JS);
        let cfg = self.prepare_cfg_from_vals(
            reg_count,
            max_arg_count,
            &callee.reachable,
            raw_args,
            raw_arg_tys,
        );
        self.b.terminate(Terminator::Jump {
            target: cfg.pc_map[&0],
            args: cfg.init_state.clone(),
        });

        let virtual_args_state = callee.virtual_args.as_ref().map(|(areg, len_pcs, cold)| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            let argc = raw_args.len() as i32;
            VirtualArgsState {
                args_reg: *areg,
                const_argc: Some(argc),
                entry_fs: Some(call_fs),
                len_read_pcs: len_pcs.clone(),
                elem_read_pcs: FxHashMap::default(),
                cold_escape_blocks: cold.clone(),
            }
        });
        let saved = self.push_inline_frame(InlineFrameEnter {
            reg_count,
            max_arg_count,
            snap: *callee.snap,
            live_in: callee.live_in,
            cfg,
            this_val,
            env_val: callee_env_val,
            frame: inline_frame,
            return_bb: Some(ret_bb),
            is_ctor: false,
            store_slots: None,
            virtual_args: virtual_args_state,
        });
        self.frame.cur_strict = callee_strict;
        self.frame.warm_for_cold_deopt |= callee_warm;
        let res = self.emit_blocks_in(&callee.decoded, &callee.all_leaders, &callee.reachable);
        let ret_ty = if self.frame.inline_ret_ty.is_empty() {
            TypeSet::ANY_JS
        } else {
            self.frame.inline_ret_ty
        };
        let (callee_snap, callee_live) = self.pop_inline_frame(saved);
        self.inline_stack.pop();
        let restored = InlineCallee {
            live_in: callee_live,
            snap: Box::new(callee_snap),
            ..callee
        };
        if is_sfi_mode {
            self.frame
                .snap
                .sfi_inline_callees
                .insert(target_cell.addr(), restored);
        } else {
            self.frame
                .snap
                .inline_callees
                .insert(target_cell.addr(), restored);
        }
        res?;
        self.b.switch_to_block(ret_bb);
        Ok(Some((ret_val, ret_ty)))
    }
}
