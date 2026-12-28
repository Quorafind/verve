//! MIR emission for inlined base/derived constructor chains and `super(...)` stages.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::CellPtr;
use boa_jit_abi::OBJECT_SLOTS_OFFSET;
use boa_mir::{
    ConstVal, DeoptReason, FieldKind, FsId, IntCmp, Op, Repr, Terminator, TypeSet, ValueId,
};
use rustc_hash::FxHashMap;

use crate::opt::graph::{BuildFailure, GraphCtx, InlineFrame};
use boa_core::object::dictionary::NAME_DICT_VERSION_OFFSET;
use boa_core::vm::opcode::RegisterOperand;

use super::{
    ActiveCtorChain, CalleeCfg, CtorSnap, CtorStage, InlineCtor, InlineFrameEnter, InlineOutcome,
    MAX_INLINE_DEPTH, MAX_TOTAL_INLINE_DEPTH, ProtoChainGuard, ProtoNodeGuard,
};

impl GraphCtx {
    /// Attempts to inline a monomorphic base or derived constructor chain (`new Ctor(...)`)
    /// directly into the current MIR CFG, emitting a single `Op::Allocate(final_shape, final_words)`
    /// plus fixed-slot stores and optional post-init tail method calls.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn try_emit_inlined_construct(
        &mut self,
        dst: RegisterOperand,
        func: RegisterOperand,
        target_cell: CellPtr,
        arg_span: (usize, usize),
        pc_span: (u32, u32),
        fs: FsId,
    ) -> Result<InlineOutcome, BuildFailure> {
        if self.frame.inline_depth >= MAX_TOTAL_INLINE_DEPTH || !self.frame.vstack.is_empty() {
            return Ok(InlineOutcome::NotInlined);
        }
        let Some(CtorSnap::Ready(mut ctor)) =
            self.frame.snap.inline_ctors.remove(&target_cell.addr())
        else {
            return Ok(InlineOutcome::NotInlined);
        };
        let has_tail = ctor.stages.iter().any(|s| s.tail_call_pc.is_some());
        if has_tail && self.frame.inline_depth >= MAX_INLINE_DEPTH {
            self.frame
                .snap
                .inline_ctors
                .insert(target_cell.addr(), CtorSnap::Ready(ctor));
            return Ok(InlineOutcome::NotInlined);
        }
        let is_non_micro_ctor =
            has_tail || ctor.stages.len() > 1 || ctor.stages[0].decoded.len() > 20;
        if is_non_micro_ctor && !self.can_fit_mir_budget(false, 320) {
            self.frame
                .snap
                .inline_ctors
                .insert(target_cell.addr(), CtorSnap::Ready(ctor));
            return Ok(InlineOutcome::NotInlined);
        }
        let (_pc, next_pc) = pc_span;
        let caller_after_fs = if has_tail {
            if self.in_inline_ctor() {
                self.frame
                    .snap
                    .inline_ctors
                    .insert(target_cell.addr(), CtorSnap::Ready(ctor));
                return Ok(InlineOutcome::NotInlined);
            }
            let Some(afs) = self.after_call_frame_state(next_pc, dst) else {
                self.frame
                    .snap
                    .inline_ctors
                    .insert(target_cell.addr(), CtorSnap::Ready(ctor));
                return Ok(InlineOutcome::NotInlined);
            };
            Some(afs)
        } else {
            None
        };

        let (args_start, argc) = arg_span;
        let callee_val = self.reg_val(func);
        self.emit_guard_fn(callee_val, target_cell, fs);

        // Guard `Ctor.prototype === expected_proto` and every derived constructor's `[[Prototype]]`
        // link (via its shape) so `Object.setPrototypeOf(Derived, ...)` deoptimizes cleanly.
        let leaf_ctor_sref = self.consts.intern(ctor.stages[0].ctor_shape);
        self.b
            .emit_void(Op::GuardShape(callee_val, leaf_ctor_sref), Some(fs));
        let proto_val = self.emit_load_dynamic_slot(callee_val, ctor.proto_dyn_idx, fs)?;
        let exp_proto_ref = self.consts.intern(ctor.expected_proto);
        let exp_proto_val = self.c_val(ConstVal::Heap(exp_proto_ref));
        let same_proto = self
            .b
            .emit_val(Op::CmpTaggedIdentity(proto_val, exp_proto_val), None);
        self.emit_deopt_if_false(same_proto, fs, DeoptReason::ShapeMismatch);

        for stage in ctor.stages.iter().skip(1) {
            let cref = self.consts.intern(stage.fn_cell);
            let sref = self.consts.intern(stage.ctor_shape);
            let cval = self.c_val(ConstVal::Heap(cref));
            self.b.emit_void(Op::GuardShape(cval, sref), Some(fs));
        }

        // Guard that no prototype in the chain gained a conflicting setter or readonly property.
        match &ctor.proto_guard {
            ProtoChainGuard::Validity(vc) => {
                let vref = self.consts.intern(*vc);
                self.b.emit_void(Op::GuardValidity(vref), Some(fs));
            }
            ProtoChainGuard::Chain(nodes) => {
                for &node in nodes {
                    match node {
                        ProtoNodeGuard::Shape { proto, shape } => {
                            let pref = self.consts.intern(proto);
                            let sref = self.consts.intern(shape);
                            let pval = self.c_val(ConstVal::Heap(pref));
                            self.b.emit_void(Op::GuardShape(pval, sref), Some(fs));
                        }
                        ProtoNodeGuard::Dict {
                            proto,
                            shape,
                            dict,
                            version,
                        } => {
                            let pref = self.consts.intern(proto);
                            let sref = self.consts.intern(shape);
                            let dref = self.consts.intern(dict);
                            let pval = self.c_val(ConstVal::Heap(pref));
                            self.b.emit_void(Op::GuardShape(pval, sref), Some(fs));
                            #[allow(clippy::cast_possible_truncation)]
                            let actual_dict = self.b.emit_val(
                                Op::LoadField(
                                    pval,
                                    FieldKind::Fixed,
                                    OBJECT_SLOTS_OFFSET as u32,
                                    Repr::Tagged,
                                ),
                                None,
                            );
                            let exp_dict = self.c_val(ConstVal::Heap(dref));
                            let same_dict = self
                                .b
                                .emit_val(Op::CmpTaggedIdentity(actual_dict, exp_dict), None);
                            self.emit_deopt_if_false(same_dict, fs, DeoptReason::ShapeMismatch);
                            #[allow(clippy::cast_possible_truncation)]
                            let cur_ver = self.b.emit_val(
                                Op::LoadField(
                                    actual_dict,
                                    FieldKind::Fixed,
                                    NAME_DICT_VERSION_OFFSET as u32,
                                    Repr::Int32,
                                ),
                                None,
                            );
                            let exp_ver = self.c_i32(version.cast_signed());
                            let ver_ok = self
                                .b
                                .emit_val(Op::CmpI32(IntCmp::Eq, cur_ver, exp_ver), None);
                            self.emit_deopt_if_false(ver_ok, fs, DeoptReason::ShapeMismatch);
                        }
                    }
                }
            }
        }

        // Allocate the new instance at its warmed-up `final_shape` in the nursery TLAB.
        let final_sref = self.consts.intern(ctor.final_shape);
        let new_obj = self
            .b
            .emit_val(Op::Allocate(final_sref, ctor.final_words), Some(fs));

        let raw_args: Vec<ValueId> = (0..argc)
            .map(|i| self.frame.state[args_start + i])
            .collect();
        let raw_arg_tys: Vec<TypeSet> = (0..argc)
            .map(|i| self.frame.state_ty[args_start + i])
            .collect();

        let outer_stage = ctor.stages.remove(0);
        ctor.stages.reverse();
        let saved_chain = self.frame.ctor_chain.replace(Box::new(ActiveCtorChain {
            pending_supers: ctor.stages,
            completed_supers: Vec::new(),
            caller_after_fs,
            caller_fs: fs,
            cur_tail: None,
            cur_raw_args: Vec::new(),
            cur_raw_arg_tys: Vec::new(),
        }));

        let stage_res = self.emit_ctor_stage(outer_stage, new_obj, &raw_args, &raw_arg_tys);
        let active_chain = self.frame.ctor_chain.take();
        self.frame.ctor_chain = saved_chain;

        let (ret_opt, recovered_outer) = stage_res?;
        let mut restored_stages = Vec::new();
        restored_stages.push(recovered_outer);
        if let Some(chain) = active_chain {
            restored_stages.extend(chain.completed_supers.into_iter().rev());
            restored_stages.extend(chain.pending_supers.into_iter().rev());
        }
        self.frame.snap.inline_ctors.insert(
            target_cell.addr(),
            CtorSnap::Ready(InlineCtor {
                stages: restored_stages,
                ..ctor
            }),
        );
        let Some(ret_val) = ret_opt else {
            return Ok(InlineOutcome::Terminated);
        };
        self.set_reg(dst, ret_val, TypeSet::OBJECT);
        Ok(InlineOutcome::Continued)
    }

    fn emit_ctor_stage(
        &mut self,
        stage: CtorStage,
        new_obj: ValueId,
        raw_args: &[ValueId],
        raw_arg_tys: &[TypeSet],
    ) -> Result<(Option<ValueId>, CtorStage), BuildFailure> {
        let caller_fs = self
            .frame
            .ctor_chain
            .as_ref()
            .map_or_else(|| Err(BuildFailure::Unsupported), |c| Ok(c.caller_fs))?;
        let callee_env_val = self.emit_inline_env_guard(stage.env_cell, caller_fs);
        let stage_fref = self.consts.intern(stage.fn_cell);

        let prev_stage_meta = if let Some(ref mut chain) = self.frame.ctor_chain {
            let prev_tail = chain.cur_tail.replace(
                stage
                    .tail_call_pc
                    .map(|tpc| (tpc, stage_fref, raw_args.to_vec()))
                    .unwrap_or((u32::MAX, stage_fref, Vec::new())),
            );
            let prev_args = core::mem::replace(&mut chain.cur_raw_args, raw_args.to_vec());
            let prev_arg_tys = core::mem::replace(&mut chain.cur_raw_arg_tys, raw_arg_tys.to_vec());
            Some((prev_tail, prev_args, prev_arg_tys))
        } else {
            None
        };

        let (reg_count, max_arg_count, is_strict) =
            (stage.reg_count, stage.max_arg_count, stage.is_strict);
        let is_in_place = stage.leaders.len() == 1;

        let (res, ret_opt, recovered_slots, ctor_snap, ctor_live) = if is_in_place {
            let (params, param_tys, init_state) = self.prepare_in_place_args_from_vals(
                reg_count,
                max_arg_count,
                raw_args,
                raw_arg_tys,
            );
            let saved = self.push_inline_frame(InlineFrameEnter {
                reg_count,
                max_arg_count,
                snap: *stage.snap,
                live_in: stage.live_in,
                cfg: CalleeCfg {
                    params,
                    param_tys,
                    init_state,
                    pc_map: FxHashMap::default(),
                    bp_map: FxHashMap::default(),
                },
                this_val: new_obj,
                env_val: callee_env_val,
                frame: InlineFrame::Ctor { caller_fs },
                return_bb: None,
                is_ctor: true,
                store_slots: Some(stage.store_slots),
                virtual_args: None,
            });
            self.frame.cur_strict = is_strict;
            let res = self.emit_in_place_body(&stage.decoded);
            let ret_opt = self.frame.inline_ret_val;
            let recovered_slots = self.frame.ctor_store_slots.take().unwrap_or_default();
            let (ctor_snap, ctor_live) = self.pop_inline_frame(saved);
            (res, ret_opt, recovered_slots, ctor_snap, ctor_live)
        } else {
            let ret_bb = self.b.create_block();
            let ret_val = self
                .b
                .add_block_param(ret_bb, Repr::Tagged, TypeSet::OBJECT);
            let cfg = self.prepare_cfg_from_vals(
                reg_count,
                max_arg_count,
                &stage.leaders,
                raw_args,
                raw_arg_tys,
            );
            self.b.terminate(Terminator::Jump {
                target: cfg.pc_map[&0],
                args: cfg.init_state.clone(),
            });
            let saved = self.push_inline_frame(InlineFrameEnter {
                reg_count,
                max_arg_count,
                snap: *stage.snap,
                live_in: stage.live_in,
                cfg,
                this_val: new_obj,
                env_val: callee_env_val,
                frame: InlineFrame::Ctor { caller_fs },
                return_bb: Some(ret_bb),
                is_ctor: true,
                store_slots: Some(stage.store_slots),
                virtual_args: None,
            });
            self.frame.cur_strict = is_strict;
            let res = self.emit_blocks(&stage.decoded, &stage.leaders);
            let recovered_slots = self.frame.ctor_store_slots.take().unwrap_or_default();
            let (ctor_snap, ctor_live) = self.pop_inline_frame(saved);
            if res.is_ok() {
                self.b.switch_to_block(ret_bb);
            }
            (res, Some(ret_val), recovered_slots, ctor_snap, ctor_live)
        };

        if let (Some(chain), Some((prev_tail, prev_args, prev_arg_tys))) =
            (self.frame.ctor_chain.as_mut(), prev_stage_meta)
        {
            chain.cur_tail = prev_tail;
            chain.cur_raw_args = prev_args;
            chain.cur_raw_arg_tys = prev_arg_tys;
        }
        res?;
        Ok((
            ret_opt,
            CtorStage {
                store_slots: recovered_slots,
                live_in: ctor_live,
                snap: Box::new(ctor_snap),
                ..stage
            },
        ))
    }

    /// Transitions an active inlined constructor stage from `InlineFrame::Ctor` into
    /// `InlineFrame::Call { is_construct: true }` upon reaching its post-init `tail_call_pc`.
    pub(in crate::opt) fn maybe_activate_ctor_tail_frame(&mut self, pc: u32) {
        if !self.in_inline_ctor() {
            return;
        }
        let Some(chain) = self.frame.ctor_chain.as_ref() else {
            return;
        };
        let Some(outer_fs) = chain.caller_after_fs else {
            return;
        };
        if let Some((tail_pc, fn_href, ref raw_args)) = chain.cur_tail
            && tail_pc == pc
        {
            self.frame.inline_frame = Some(InlineFrame::Call {
                outer_fs,
                fn_href,
                dynamic_callee: None,
                raw_args: raw_args.clone(),
                is_construct: true,
            });
        }
    }

    /// Lowers `Instruction::GetFunctionObject` inside an inlined derived constructor stage to the
    /// statically guarded current constructor function cell.
    pub(in crate::opt) fn emit_inlined_ctor_get_fn_obj(
        &mut self,
        dst: RegisterOperand,
    ) -> Result<(), BuildFailure> {
        if !self.frame.inline_is_ctor {
            return Err(BuildFailure::Unsupported);
        }
        let fn_href = self
            .frame
            .ctor_chain
            .as_ref()
            .and_then(|c| c.cur_tail.as_ref().map(|t| t.1))
            .ok_or(BuildFailure::Unsupported)?;
        let val = self.c_val(ConstVal::Heap(fn_href));
        self.set_reg(dst, val, TypeSet::OBJECT);
        Ok(())
    }

    /// Lowers `Instruction::GetPrototype` on the current derived constructor inside an inlined
    /// constructor stage to the statically guarded direct super constructor cell.
    pub(in crate::opt) fn emit_inlined_ctor_get_super_proto(
        &mut self,
        dst: RegisterOperand,
    ) -> Result<(), BuildFailure> {
        if !self.frame.inline_is_ctor {
            return Err(BuildFailure::Unsupported);
        }
        let super_cell = self
            .frame
            .ctor_chain
            .as_ref()
            .and_then(|c| c.pending_supers.last().map(|s| s.fn_cell))
            .ok_or(BuildFailure::Unsupported)?;
        let sref = self.consts.intern(super_cell);
        let val = self.c_val(ConstVal::Heap(sref));
        self.set_reg(dst, val, TypeSet::OBJECT);
        Ok(())
    }

    /// Lowers `Instruction::SuperCall { argument_count }` inside a derived constructor stage by
    /// popping `argc` arguments plus the calling-convention `(undefined, super_ctor)` pair from
    /// `vstack`, inlining the next super stage, and pushing `this_param`.
    pub(in crate::opt) fn emit_inlined_super_call(
        &mut self,
        argc: usize,
    ) -> Result<(), BuildFailure> {
        if !self.frame.inline_is_ctor || self.frame.vstack.len() < argc + 2 {
            return Err(BuildFailure::Unsupported);
        }
        let mut sargs = Vec::with_capacity(argc);
        let mut sarg_tys = Vec::with_capacity(argc);
        for _ in 0..argc {
            let (v, ty) = self.frame.vstack.pop().ok_or(BuildFailure::Unsupported)?;
            sargs.push(v);
            sarg_tys.push(ty);
        }
        // Discard `(super_ctor, undefined)` pushed by `GetFunctionObject; GetPrototype; Push*2`.
        let _ = self.frame.vstack.pop().ok_or(BuildFailure::Unsupported)?;
        let _ = self.frame.vstack.pop().ok_or(BuildFailure::Unsupported)?;
        sargs.reverse();
        sarg_tys.reverse();
        self.emit_inlined_super_stage(&sargs, &sarg_tys)
    }

    /// Lowers `Instruction::SuperCallDerived` by forwarding the derived stage's full raw args.
    pub(in crate::opt) fn emit_inlined_super_call_derived(&mut self) -> Result<(), BuildFailure> {
        if !self.frame.inline_is_ctor || !self.frame.vstack.is_empty() {
            return Err(BuildFailure::Unsupported);
        }
        let (sargs, sarg_tys) = self
            .frame
            .ctor_chain
            .as_ref()
            .map(|c| (c.cur_raw_args.clone(), c.cur_raw_arg_tys.clone()))
            .ok_or(BuildFailure::Unsupported)?;
        self.emit_inlined_super_stage(&sargs, &sarg_tys)
    }

    fn emit_inlined_super_stage(
        &mut self,
        sargs: &[ValueId],
        sarg_tys: &[TypeSet],
    ) -> Result<(), BuildFailure> {
        let super_stage = self
            .frame
            .ctor_chain
            .as_mut()
            .and_then(|c| c.pending_supers.pop())
            .ok_or(BuildFailure::Unsupported)?;
        let this_obj = self.frame.this_param;
        let (ret_opt, completed) = self.emit_ctor_stage(super_stage, this_obj, sargs, sarg_tys)?;
        if let Some(chain) = self.frame.ctor_chain.as_mut() {
            chain.completed_supers.push(completed);
        }
        let ret_this = ret_opt.unwrap_or(this_obj);
        self.frame.vstack.push((ret_this, TypeSet::OBJECT));
        Ok(())
    }
}
