//! T2 MIR lowering for monomorphic/polymorphic/dictionary named property loads and stores.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{OBJECT_SLOTS_OFFSET, RuntimeFn, SLOT_ARRAY_USED_OFFSET};
use boa_mir::{
    CallTarget, ConstVal, DeoptReason, FieldKind, IntCmp, IntrinsicOp, JsTypeTag, Op, ProtectorId,
    Repr, Terminator, TypeSet, ValueId,
};

use boa_core::object::dictionary::NAME_DICT_VERSION_OFFSET;
use boa_core::object::protectors::ProtectorKind;
use boa_core::vm::opcode::{IndexOperand, Instruction, RegisterOperand};

use super::{dynamic_slot_off, fixed_slot_off};
use crate::opt::graph::{BuildFailure, DecodedInst, GraphCtx, PendingPolyMethod, PolyMethodEntry};
use crate::opt::snapshot::{
    DictSlot, IcPlan, MonoIc, ProtoDictEntry, ProtoMissingGuard, read_proto_load_fn, u32_off,
};

impl GraphCtx {
    pub(super) fn emit_dict_slot_load(
        &mut self,
        obj: ValueId,
        dslot: DictSlot,
        fs: boa_mir::FsId,
    ) -> ValueId {
        let sref = self.consts.intern(dslot.shape);
        self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
        self.emit_dict_slot_load_body(obj, dslot, fs)
    }

    fn emit_dict_slot_load_body(
        &mut self,
        obj: ValueId,
        dslot: DictSlot,
        fs: boa_mir::FsId,
    ) -> ValueId {
        let dref = self.consts.intern(dslot.dict);
        let dict = self.b.emit_val(
            Op::LoadField(
                obj,
                FieldKind::Fixed,
                u32_off(OBJECT_SLOTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        let exp_dict = self.c_val(ConstVal::Heap(dref));
        let same_dict = self.b.emit_val(Op::CmpTaggedIdentity(dict, exp_dict), None);
        self.emit_deopt_if_false(same_dict, fs, DeoptReason::ShapeMismatch);
        let ver = self.b.emit_val(
            Op::LoadField(
                dict,
                FieldKind::Fixed,
                u32_off(NAME_DICT_VERSION_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let exp_ver = self.c_i32(dslot.version.cast_signed());
        let ver_ok = self.b.emit_val(Op::CmpI32(IntCmp::Eq, ver, exp_ver), None);
        self.emit_deopt_if_false(ver_ok, fs, DeoptReason::ShapeMismatch);
        self.b.emit_val(
            Op::LoadField(dict, FieldKind::Fixed, dslot.value_offset, Repr::Tagged),
            None,
        )
    }

    pub(super) fn emit_proto_missing_guard(&mut self, guard: ProtoMissingGuard, fs: boa_mir::FsId) {
        let (mid_obj, mid_shape, mid_dict) = guard;
        let mid_val = self.c_heap(mid_obj);
        let msref = self.consts.intern(mid_shape);
        self.b.emit_void(Op::GuardShape(mid_val, msref), Some(fs));
        if let Some((dict_cell, version)) = mid_dict {
            let dict = self.b.emit_val(
                Op::LoadField(
                    mid_val,
                    FieldKind::Fixed,
                    u32_off(OBJECT_SLOTS_OFFSET),
                    Repr::Tagged,
                ),
                None,
            );
            let exp_dict = self.c_heap(dict_cell);
            let same_dict = self.b.emit_val(Op::CmpTaggedIdentity(dict, exp_dict), None);
            self.emit_deopt_if_false(same_dict, fs, DeoptReason::ShapeMismatch);
            let ver = self.b.emit_val(
                Op::LoadField(
                    dict,
                    FieldKind::Fixed,
                    u32_off(NAME_DICT_VERSION_OFFSET),
                    Repr::Int32,
                ),
                None,
            );
            let exp_ver = self.c_i32(version.cast_signed());
            let ver_ok = self.b.emit_val(Op::CmpI32(IntCmp::Eq, ver, exp_ver), None);
            self.emit_deopt_if_false(ver_ok, fs, DeoptReason::ShapeMismatch);
        }
    }

    fn emit_proto_dict_entry_load(&mut self, entry: ProtoDictEntry, fs: boa_mir::FsId) -> ValueId {
        if let Some(guard) = entry.mid_guard {
            self.emit_proto_missing_guard(guard, fs);
        }
        let proto_ref = self.consts.intern(entry.holder_proto);
        let proto_val = self.c_val(ConstVal::Heap(proto_ref));
        self.emit_dict_slot_load(proto_val, entry.dslot, fs)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_proto_dict_candidates(
        &mut self,
        dst: RegisterOperand,
        obj: ValueId,
        obj_candidates: &[DictSlot],
        candidates: &[ProtoDictEntry],
        array_slot: Option<DictSlot>,
        string_slot: Option<DictSlot>,
        ic_fb: Option<(IndexOperand, u32)>,
        fs: boa_mir::FsId,
    ) {
        let can_generic_miss = self.frame.snap.deopt_count >= 1
            && !self.in_osr_tail
            && !self.in_inline_ctor()
            && self.frame.cur_strict == self.outer_strict
            && self.frame.pending_poly_method.is_none()
            && ic_fb.is_some();
        if !can_generic_miss {
            if obj_candidates.len() == 1
                && candidates.is_empty()
                && array_slot.is_none()
                && string_slot.is_none()
            {
                let val = self.emit_dict_slot_load(obj, obj_candidates[0], fs);
                self.set_reg(dst, val, TypeSet::ANY_JS);
                return;
            }
            if obj_candidates.is_empty()
                && candidates.is_empty()
                && array_slot.is_none()
                && let Some(sslot) = string_slot
            {
                self.b.emit_void(Op::GuardString(obj), Some(fs));
                let proto_ref = self.consts.intern(self.frame.snap.string_proto);
                let proto_val = self.c_val(ConstVal::Heap(proto_ref));
                let val = self.emit_dict_slot_load(proto_val, sslot, fs);
                self.set_reg(dst, val, TypeSet::ANY_JS);
                return;
            }
            if obj_candidates.is_empty()
                && candidates.len() == 1
                && array_slot.is_none()
                && string_slot.is_none()
            {
                let entry = candidates[0];
                let sref = self.consts.intern(entry.inst_shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                let val = self.emit_proto_dict_entry_load(entry, fs);
                self.set_reg(dst, val, TypeSet::ANY_JS);
                return;
            }
        }
        let merge_bb = self.b.create_block();
        let out_val = self
            .b
            .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
        for (idx, &dslot) in obj_candidates.iter().enumerate() {
            let is_last = !can_generic_miss
                && candidates.is_empty()
                && array_slot.is_none()
                && string_slot.is_none()
                && idx + 1 == obj_candidates.len();
            let sref = self.consts.intern(dslot.shape);
            if is_last {
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                let val = self.emit_dict_slot_load_body(obj, dslot, fs);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![val],
                });
            } else {
                let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
                self.b.br(cond, hit_bb, miss_bb);
                self.b.switch_to_block(hit_bb);
                let val = self.emit_dict_slot_load_body(obj, dslot, fs);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![val],
                });
                self.b.switch_to_block(miss_bb);
            }
        }
        for (idx, &entry) in candidates.iter().enumerate() {
            let is_last = !can_generic_miss
                && array_slot.is_none()
                && string_slot.is_none()
                && idx + 1 == candidates.len();
            let sref = self.consts.intern(entry.inst_shape);
            if is_last {
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                let val = self.emit_proto_dict_entry_load(entry, fs);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![val],
                });
            } else {
                let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
                self.b.br(cond, hit_bb, miss_bb);
                self.b.switch_to_block(hit_bb);
                let val = self.emit_proto_dict_entry_load(entry, fs);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![val],
                });
                self.b.switch_to_block(miss_bb);
            }
        }
        let mut need_miss_terminator =
            can_generic_miss && array_slot.is_none() && string_slot.is_none();
        if let Some(aslot) = array_slot {
            let shapes = self.frame.snap.array_shapes.clone();
            let hit_bb = self.b.create_block();
            for shape in shapes {
                let sref = self.consts.intern(shape);
                let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                let miss_bb = self.b.create_block();
                self.b.br(cond, hit_bb, miss_bb);
                self.b.switch_to_block(miss_bb);
            }
            if let Some(sslot) = string_slot {
                if !can_generic_miss {
                    self.b.emit_void(Op::GuardString(obj), Some(fs));
                    let proto_ref = self.consts.intern(self.frame.snap.string_proto);
                    let proto_val = self.c_val(ConstVal::Heap(proto_ref));
                    let val = self.emit_dict_slot_load(proto_val, sslot, fs);
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: vec![val],
                    });
                } else {
                    let is_str = self.b.emit_val(
                        Op::Intrinsic(IntrinsicOp::TestTypeTag(obj, JsTypeTag::String)),
                        None,
                    );
                    let (str_hit_bb, str_miss_bb) = (self.b.create_block(), self.b.create_block());
                    self.b.br(is_str, str_hit_bb, str_miss_bb);
                    self.b.switch_to_block(str_hit_bb);
                    let proto_ref = self.consts.intern(self.frame.snap.string_proto);
                    let proto_val = self.c_val(ConstVal::Heap(proto_ref));
                    let val = self.emit_dict_slot_load(proto_val, sslot, fs);
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: vec![val],
                    });
                    self.b.switch_to_block(str_miss_bb);
                    need_miss_terminator = true;
                }
            } else {
                need_miss_terminator = true;
            }
            if need_miss_terminator {
                self.emit_dict_miss_or_generic(dst, obj, ic_fb, fs, merge_bb);
                need_miss_terminator = false;
            }
            self.b.switch_to_block(hit_bb);
            let proto_ref = self.consts.intern(self.frame.snap.array_proto);
            let proto_val = self.c_val(ConstVal::Heap(proto_ref));
            let val = self.emit_dict_slot_load(proto_val, aslot, fs);
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![val],
            });
        } else if let Some(sslot) = string_slot {
            if can_generic_miss {
                let is_str = self.b.emit_val(
                    Op::Intrinsic(IntrinsicOp::TestTypeTag(obj, JsTypeTag::String)),
                    None,
                );
                let (str_hit_bb, str_miss_bb) = (self.b.create_block(), self.b.create_block());
                self.b.br(is_str, str_hit_bb, str_miss_bb);
                self.b.switch_to_block(str_hit_bb);
                let proto_ref = self.consts.intern(self.frame.snap.string_proto);
                let proto_val = self.c_val(ConstVal::Heap(proto_ref));
                let val = self.emit_dict_slot_load(proto_val, sslot, fs);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![val],
                });
                self.b.switch_to_block(str_miss_bb);
                need_miss_terminator = true;
            } else {
                self.b.emit_void(Op::GuardString(obj), Some(fs));
                let proto_ref = self.consts.intern(self.frame.snap.string_proto);
                let proto_val = self.c_val(ConstVal::Heap(proto_ref));
                let val = self.emit_dict_slot_load(proto_val, sslot, fs);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![val],
                });
            }
        }
        if need_miss_terminator {
            self.emit_dict_miss_or_generic(dst, obj, ic_fb, fs, merge_bb);
        }
        self.b.switch_to_block(merge_bb);
        self.set_reg(dst, out_val, TypeSet::ANY_JS);
    }

    fn emit_dict_miss_or_generic(
        &mut self,
        dst: RegisterOperand,
        obj: ValueId,
        ic_fb: Option<(IndexOperand, u32)>,
        fs: boa_mir::FsId,
        merge_bb: boa_mir::BlockId,
    ) {
        if self.frame.snap.deopt_count >= 1
            && !self.in_osr_tail
            && let Some((ic_index, next_pc)) = ic_fb
            && !self.in_inline_ctor()
            && self.frame.cur_strict == self.outer_strict
            && self.frame.pending_poly_method.is_none()
            && let Ok(name_val) = self.emit_ic_name_const(ic_index)
            && let Some(after_fs) = self.after_call_frame_state(next_pc, dst)
        {
            self.is_pure_read_only = false;
            let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(3)));
            let ret = self.b.emit_val(
                Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![obj, name_val, mode]),
                Some(after_fs),
            );
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![ret],
            });
        } else {
            self.b.terminate(Terminator::Deopt {
                fs,
                reason: DeoptReason::ShapeMismatch,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::opt) fn emit_get_named(
        &mut self,
        dst: RegisterOperand,
        value: RegisterOperand,
        ic_index: IndexOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
        block_tail: &[DecodedInst],
    ) -> Result<bool, BuildFailure> {
        let obj = self.reg_val(value);
        let plan = self.ic_plan(slot);
        let ic_fb = Some((ic_index, next_pc));
        if matches!(plan, IcPlan::Mono(MonoIc::Uninitialized)) {
            if self.in_osr_tail {
                return Err(BuildFailure::NeedsFeedback);
            }
            if let Some(fb_ic) = self
                .frame
                .snap
                .fallback_named_get_ic
                .get(usize::from(ic_index))
                .copied()
                .flatten()
            {
                return self.emit_get_named_with_plan(
                    dst,
                    obj,
                    IcPlan::Mono(fb_ic),
                    pc,
                    Some((usize::from(value), block_tail)),
                    ic_fb,
                );
            }
            let obj_candidates = self
                .frame
                .snap
                .builtin_dict_slots
                .get(usize::from(ic_index))
                .cloned()
                .unwrap_or_default();
            let candidates = self
                .frame
                .snap
                .proto_dict_slots
                .get(usize::from(ic_index))
                .cloned()
                .unwrap_or_default();
            let array_slot = if self.frame.snap.array_shapes.is_empty() {
                None
            } else {
                self.frame
                    .snap
                    .array_proto_dict_slots
                    .get(usize::from(ic_index))
                    .copied()
                    .flatten()
            };
            let string_slot = self
                .frame
                .snap
                .string_proto_dict_slots
                .get(usize::from(ic_index))
                .copied()
                .flatten();
            if !obj_candidates.is_empty()
                || !candidates.is_empty()
                || array_slot.is_some()
                || string_slot.is_some()
            {
                let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
                self.emit_proto_dict_candidates(
                    dst,
                    obj,
                    &obj_candidates,
                    &candidates,
                    array_slot,
                    string_slot,
                    ic_fb,
                    fs,
                );
                return Ok(false);
            }
        }
        self.emit_get_named_from_val(
            dst,
            obj,
            slot,
            pc,
            Some((usize::from(value), block_tail)),
            ic_fb,
        )
    }

    pub(super) fn emit_get_named_from_val(
        &mut self,
        dst: RegisterOperand,
        obj: ValueId,
        slot: IndexOperand,
        pc: u32,
        fuse_ctx: Option<(usize, &[DecodedInst])>,
        ic_fb: Option<(IndexOperand, u32)>,
    ) -> Result<bool, BuildFailure> {
        let plan = self.ic_plan(slot);
        self.emit_get_named_with_plan(dst, obj, plan, pc, fuse_ctx, ic_fb)
    }

    fn emit_get_named_with_plan(
        &mut self,
        dst: RegisterOperand,
        obj: ValueId,
        plan: IcPlan,
        pc: u32,
        fuse_ctx: Option<(usize, &[DecodedInst])>,
        ic_fb: Option<(IndexOperand, u32)>,
    ) -> Result<bool, BuildFailure> {
        let fs = if let Some(ref pending) = self.frame.pending_poly_method {
            pending.get_fs
        } else {
            self.frame_state(pc).ok_or(BuildFailure::Unsupported)?
        };
        let plan = if self.frame.snap.deopt_count >= 2
            && !self.in_osr_tail
            && !self.in_inline_ctor()
            && self.frame.cur_strict == self.outer_strict
            && self.frame.pending_poly_method.is_none()
            && ic_fb.is_some()
            && matches!(
                plan,
                IcPlan::Mono(
                    MonoIc::OwnFixedLoad { .. }
                        | MonoIc::OwnDynamicLoad { .. }
                        | MonoIc::ProtoLoad { .. }
                )
            ) {
            match plan {
                IcPlan::Mono(m) => IcPlan::Poly(vec![m]),
                other => other,
            }
        } else {
            plan
        };
        let is_mega = matches!(plan, IcPlan::MegaPoly(_));
        match plan {
            IcPlan::Mono(MonoIc::Uninitialized) => {
                if (self.frame.snap.deopt_count >= 1
                    || self.frame.snap.invocation_count >= 64
                    || (self.frame.snap.profiler_ticks >= 2048 && !self.can_soft_deopt_cold()))
                    && !self.in_osr_tail
                    && let Some((ic_index, next_pc)) = ic_fb
                    && !self.in_inline_ctor()
                    && self.frame.cur_strict == self.outer_strict
                    && self.frame.pending_poly_method.is_none()
                    && let Ok(name_val) = self.emit_ic_name_const(ic_index)
                    && let Some(after_fs) = self.after_call_frame_state(next_pc, dst)
                {
                    self.is_pure_read_only = false;
                    let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(3)));
                    let ret = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![obj, name_val, mode]),
                        Some(after_fs),
                    );
                    self.set_reg(dst, ret, TypeSet::ANY_JS);
                    return Ok(false);
                }
                self.emit_cold_unreached_or_needs_fb(pc)
            }
            IcPlan::Mono(MonoIc::OwnFixedLoad { shape, slot_index }) => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                let off = fixed_slot_off(slot_index)?;
                let v = self.b.emit_val(
                    Op::LoadField(obj, FieldKind::Fixed, off, Repr::Tagged),
                    None,
                );
                self.set_reg(dst, v, TypeSet::ANY_JS);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::OwnDynamicLoad {
                shape,
                dynamic_index,
            }) => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                let v = self.emit_load_dynamic_slot(obj, dynamic_index, fs)?;
                self.set_reg(dst, v, TypeSet::ANY_JS);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::ProtoLoad {
                shape,
                validity,
                holder,
                slot_index,
                in_object,
            }) => {
                let (sref, vref, href) = (
                    self.consts.intern(shape),
                    self.consts.intern(validity),
                    self.consts.intern(holder),
                );
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                self.b.emit_void(Op::GuardValidity(vref), Some(fs));
                let hval = self.c_val(ConstVal::Heap(href));
                let v = if in_object {
                    let off = fixed_slot_off(slot_index)?;
                    self.b.emit_val(
                        Op::LoadField(hval, FieldKind::Fixed, off, Repr::Tagged),
                        None,
                    )
                } else {
                    self.emit_load_dynamic_slot(hval, slot_index, fs)?
                };
                self.set_reg(dst, v, TypeSet::ANY_JS);
                if let Some(fn_cell) = read_proto_load_fn(holder, slot_index, in_object)
                    && self.frame.snap.inline_callees.contains_key(&fn_cell.addr())
                {
                    self.frame.reg_known_fns[usize::from(dst)] = Some(vec![fn_cell]);
                }
                Ok(false)
            }
            IcPlan::Mono(MonoIc::ProtoGetter {
                shape,
                validity,
                getter,
            }) => {
                if self.in_inline_ctor() || self.frame.pending_poly_method.is_some() {
                    return Err(BuildFailure::Unsupported);
                }
                let Some((_, next_pc)) = ic_fb else {
                    return Err(BuildFailure::Unsupported);
                };
                let after_fs = self
                    .after_call_frame_state(next_pc, dst)
                    .ok_or(BuildFailure::Unsupported)?;
                self.is_pure_read_only = false;
                let (sref, vref, gref) = (
                    self.consts.intern(shape),
                    self.consts.intern(validity),
                    self.consts.intern(getter),
                );
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                self.b.emit_void(Op::GuardValidity(vref), Some(fs));
                let ret = self.b.emit_val(
                    Op::CallJs(CallTarget::Known(gref), obj, Vec::new()),
                    Some(after_fs),
                );
                self.set_reg(dst, ret, TypeSet::ANY_JS);
                Ok(false)
            }
            IcPlan::Poly(entries) | IcPlan::MegaPoly(entries) => {
                // Single-pass fused dispatch: when every polymorphic entry is a `ProtoLoad`
                // resolving to a JS method and the same basic block immediately invokes it as
                // `recv.method(args...)` after pure argument moves (with `dst` dead afterward),
                // defer emission until `CallReg` so one `TestShape` chain drives both method
                // devirtualization and GVN receiver-shape propagation into each inlined body.
                let mut fused_entries: Option<Vec<PolyMethodEntry>> =
                    if self.frame.vstack.is_empty()
                        && !self.in_inline_ctor()
                        && self.frame.pending_poly_method.is_none()
                        && !self.in_osr_tail
                    {
                        Some(Vec::with_capacity(entries.len()))
                    } else {
                        None
                    };
                let mut poly_fns: Vec<CellPtr> = Vec::new();
                for entry in &entries {
                    if let MonoIc::ProtoLoad {
                        shape,
                        validity,
                        holder,
                        slot_index,
                        in_object,
                    } = *entry
                        && let Some(fn_cell) = read_proto_load_fn(holder, slot_index, in_object)
                    {
                        if !poly_fns.contains(&fn_cell) {
                            poly_fns.push(fn_cell);
                        }
                        if let Some(ref mut fe) = fused_entries {
                            fe.push(PolyMethodEntry {
                                shape,
                                validity,
                                holder,
                                slot_index,
                                in_object,
                                fn_cell,
                            });
                        }
                    } else {
                        fused_entries = None;
                    }
                }
                if let Some((recv_reg, block_tail)) = fuse_ctx
                    && let Some(fe) = fused_entries
                    && fe.iter().any(|e| {
                        self.frame
                            .snap
                            .inline_callees
                            .contains_key(&e.fn_cell.addr())
                    })
                    && can_fuse_poly_method_call(
                        usize::from(dst),
                        recv_reg,
                        block_tail,
                        &self.frame.live_in,
                        &self.frame.snap.ic_entries,
                    )
                {
                    let need_mega_fallback =
                        is_mega && (fe.len() >= 8 || self.frame.snap.deopt_count >= 1);
                    let mega_fallback = if need_mega_fallback
                        && !self.in_osr_tail
                        && !self.in_inline_ctor()
                        && self.frame.cur_strict == self.outer_strict
                    {
                        ic_fb
                    } else {
                        None
                    };
                    self.frame.pending_poly_method = Some(PendingPolyMethod {
                        dst: usize::from(dst),
                        recv_reg,
                        recv_val: obj,
                        get_fs: fs,
                        entries: fe,
                        is_mega,
                        mega_fallback,
                    });
                    return Ok(false);
                }
                let entry_count = entries.len();
                let merge_bb = self.b.create_block();
                let res = self
                    .b
                    .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);

                // Group shapes that perform identical loads (`OwnFixedLoad` at the same offset or
                // `ProtoLoad` from the same `(validity, holder, slot_index, in_object)`) so
                // multi-subclass hierarchies (e.g. 5-8 subclasses sharing base fixed slots) share
                // a single `LoadField` hit block.
                let mut grouped: Vec<(Vec<CellPtr>, MonoIc)> = Vec::new();
                for entry in entries {
                    let Some(shape) = entry.shape_cell() else {
                        return Err(BuildFailure::Unsupported);
                    };
                    let merged_into = grouped.iter_mut().find(|(_, rep)| match (rep, entry) {
                        (
                            MonoIc::OwnFixedLoad { slot_index: a, .. },
                            MonoIc::OwnFixedLoad { slot_index: b, .. },
                        ) => *a == b,
                        (
                            MonoIc::ProtoLoad {
                                validity: va,
                                holder: ha,
                                slot_index: sa,
                                in_object: ia,
                                ..
                            },
                            MonoIc::ProtoLoad {
                                validity: vb,
                                holder: hb,
                                slot_index: sb,
                                in_object: ib,
                                ..
                            },
                        ) => *va == vb && *ha == hb && *sa == sb && *ia == ib,
                        _ => false,
                    });
                    if let Some((shapes, _)) = merged_into {
                        shapes.push(shape);
                    } else {
                        grouped.push((vec![shape], entry));
                    }
                }

                for (shapes, entry) in grouped {
                    let hit_bb = self.b.create_block();
                    let mut next_miss_bb = hit_bb;
                    for shape in shapes {
                        let sref = self.consts.intern(shape);
                        let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                        let miss_bb = self.b.create_block();
                        self.b.br(cond, hit_bb, miss_bb);
                        self.b.switch_to_block(miss_bb);
                        next_miss_bb = miss_bb;
                    }
                    self.b.switch_to_block(hit_bb);
                    let v = match entry {
                        MonoIc::OwnFixedLoad { slot_index, .. } => {
                            let off = fixed_slot_off(slot_index)?;
                            self.b.emit_val(
                                Op::LoadField(obj, FieldKind::Fixed, off, Repr::Tagged),
                                None,
                            )
                        }
                        MonoIc::OwnDynamicLoad { dynamic_index, .. } => {
                            self.emit_load_dynamic_slot(obj, dynamic_index, fs)?
                        }
                        MonoIc::ProtoLoad {
                            validity,
                            holder,
                            slot_index,
                            in_object,
                            ..
                        } => {
                            let (vref, href) =
                                (self.consts.intern(validity), self.consts.intern(holder));
                            self.b.emit_void(Op::GuardValidity(vref), Some(fs));
                            let hval = self.c_val(ConstVal::Heap(href));
                            if in_object {
                                let off = fixed_slot_off(slot_index)?;
                                self.b.emit_val(
                                    Op::LoadField(hval, FieldKind::Fixed, off, Repr::Tagged),
                                    None,
                                )
                            } else {
                                self.emit_load_dynamic_slot(hval, slot_index, fs)?
                            }
                        }
                        MonoIc::ProtoGetter {
                            validity, getter, ..
                        } => {
                            if self.in_inline_ctor() || self.frame.pending_poly_method.is_some() {
                                return Err(BuildFailure::Unsupported);
                            }
                            let Some((_, next_pc)) = ic_fb else {
                                return Err(BuildFailure::Unsupported);
                            };
                            let after_fs = self
                                .after_call_frame_state(next_pc, dst)
                                .ok_or(BuildFailure::Unsupported)?;
                            self.is_pure_read_only = false;
                            let (vref, gref) =
                                (self.consts.intern(validity), self.consts.intern(getter));
                            self.b.emit_void(Op::GuardValidity(vref), Some(fs));
                            self.b.emit_val(
                                Op::CallJs(CallTarget::Known(gref), obj, Vec::new()),
                                Some(after_fs),
                            )
                        }
                        MonoIc::TypedArrayLength {
                            kind,
                            subclass: Some((_, validity)),
                        } => {
                            let vref = self.consts.intern(validity);
                            self.b.emit_void(Op::GuardValidity(vref), Some(fs));
                            self.b.emit_void(
                                Op::GuardProtector(ProtectorId::new(
                                    ProtectorKind::TypedArrayLength as u16,
                                )),
                                Some(fs),
                            );
                            let _ = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                            let len = self.emit_typed_len_i32(obj, fs);
                            self.b.emit_val(Op::BoxInt32(len), None)
                        }
                        _ => return Err(BuildFailure::Unsupported),
                    };
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: vec![v],
                    });
                    self.b.switch_to_block(next_miss_bb);
                }
                let need_mega_fallback =
                    is_mega && (entry_count >= 8 || self.frame.snap.deopt_count >= 1);
                if (need_mega_fallback || self.frame.snap.deopt_count >= 2)
                    && !self.in_osr_tail
                    && let Some((ic_index, next_pc)) = ic_fb
                    && !self.in_inline_ctor()
                    && self.frame.cur_strict == self.outer_strict
                    && self.frame.pending_poly_method.is_none()
                    && let Ok(name_val) = self.emit_ic_name_const(ic_index)
                    && let Some(after_fs) = self.after_call_frame_state(next_pc, dst)
                {
                    self.is_pure_read_only = false;
                    let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(3)));
                    let ret = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![obj, name_val, mode]),
                        Some(after_fs),
                    );
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: vec![ret],
                    });
                } else {
                    self.b.terminate(Terminator::Deopt {
                        fs,
                        reason: DeoptReason::ShapeMismatch,
                    });
                }
                self.b.switch_to_block(merge_bb);
                self.set_reg(dst, res, TypeSet::ANY_JS);
                if poly_fns
                    .iter()
                    .any(|f| self.frame.snap.inline_callees.contains_key(&f.addr()))
                {
                    self.frame.reg_known_fns[usize::from(dst)] = Some(poly_fns);
                }
                Ok(false)
            }
            IcPlan::Mono(MonoIc::ArrayLength) => {
                self.b.emit_void(Op::GuardDenseArray(obj), Some(fs));
                let len = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(obj)), None);
                let zero = self.c_i32(0);
                let ok = self.b.emit_val(Op::CmpI32(IntCmp::Ge, len, zero), None);
                self.emit_deopt_if_false(ok, fs, DeoptReason::Overflow);
                self.box_set_i32(dst, len);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::StringLength) => {
                self.b.emit_void(Op::GuardString(obj), Some(fs));
                let len = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::StringLength(obj)), None);
                self.box_set_i32(dst, len);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::TypedArrayLength { kind, subclass }) => {
                if let Some((shape, validity)) = subclass {
                    let sref = self.consts.intern(shape);
                    let vref = self.consts.intern(validity);
                    self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                    self.b.emit_void(Op::GuardValidity(vref), Some(fs));
                }
                self.b.emit_void(
                    Op::GuardProtector(ProtectorId::new(ProtectorKind::TypedArrayLength as u16)),
                    Some(fs),
                );
                let _ = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                let len = self.emit_typed_len_i32(obj, fs);
                self.box_set_i32(dst, len);
                Ok(false)
            }
            IcPlan::Mono(_) => {
                if let Some((ic_index, next_pc)) = ic_fb
                    && !self.in_inline_ctor()
                    && self.frame.cur_strict == self.outer_strict
                    && self.frame.pending_poly_method.is_none()
                    && let Ok(name_val) = self.emit_ic_name_const(ic_index)
                    && let Some(after_fs) = self.after_call_frame_state(next_pc, dst)
                {
                    self.is_pure_read_only = false;
                    let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(3)));
                    let ret = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![obj, name_val, mode]),
                        Some(after_fs),
                    );
                    self.set_reg(dst, ret, TypeSet::ANY_JS);
                    return Ok(false);
                }
                Err(BuildFailure::Unsupported)
            }
        }
    }

    pub(in crate::opt) fn emit_set_named(
        &mut self,
        value: RegisterOperand,
        object: RegisterOperand,
        ic_index: IndexOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        if let Some(slot_index) = self
            .frame
            .ctor_store_slots
            .as_ref()
            .and_then(|m| m.get(&pc).copied())
        {
            let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
            let (obj, val) = (self.reg_val(object), self.reg_val(value));
            let off = fixed_slot_off(slot_index)?;
            let wb = self.may_be_object(value);
            if !self.may_be_rc(value) {
                self.b
                    .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
                return Ok(false);
            }
            if self.frame.state_ty[usize::from(value)] == TypeSet::STRING {
                let not_rc = self.b.emit_val(Op::TestNotRc(val), None);
                let (fast_bb, slow_bb, merge_bb) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                self.b.br(not_rc, fast_bb, slow_bb);
                self.b.switch_to_block(fast_bb);
                self.b
                    .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
                self.b.jmp(merge_bb);
                self.b.switch_to_block(slow_bb);
                self.b.emit_void(Op::StoreFieldRc(obj, off, val), None);
                self.b.jmp(merge_bb);
                self.b.switch_to_block(merge_bb);
                return Ok(false);
            }
            self.b.emit_void(Op::GuardNotRc(val), Some(fs));
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(false);
        }
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (obj, val) = (self.reg_val(object), self.reg_val(value));
        let wb = self.may_be_object(value);
        let mut plan = self.ic_plan(slot);
        if matches!(plan, IcPlan::Mono(MonoIc::Uninitialized))
            && !self.in_osr_tail
            && !self.frame.snap.is_length_ic(ic_index)
            && let Some(fb_ic) = self
                .frame
                .snap
                .fallback_named_set_ic
                .get(usize::from(ic_index))
                .copied()
                .flatten()
        {
            plan = IcPlan::Mono(fb_ic);
        }
        if self.frame.snap.deopt_count >= 2
            && !self.in_osr_tail
            && !self.in_inline_ctor()
            && self.frame.cur_strict == self.outer_strict
            && matches!(
                plan,
                IcPlan::Mono(MonoIc::OwnFixedStore { .. } | MonoIc::OwnDynamicStore { .. })
            )
            && let IcPlan::Mono(m) = plan
        {
            plan = IcPlan::Poly(vec![m]);
        }
        let is_mega = matches!(plan, IcPlan::MegaPoly(_));
        match plan {
            IcPlan::Mono(MonoIc::Uninitialized) if self.frame.snap.is_length_ic(ic_index) => {
                let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
                if self.frame.state_ty[usize::from(value)] == TypeSet::INT32 {
                    self.emit_inline_set_array_length(obj, val, post_fs);
                } else {
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetArrayLength, vec![obj, val]),
                        Some(post_fs),
                    );
                }
                Ok(false)
            }
            IcPlan::Mono(MonoIc::Uninitialized) => {
                if (self.frame.snap.deopt_count >= 1
                    || self.frame.snap.invocation_count >= 64
                    || (self.frame.snap.profiler_ticks >= 2048 && !self.can_soft_deopt_cold()))
                    && !self.in_osr_tail
                    && !self.in_inline_ctor()
                    && self.frame.cur_strict == self.outer_strict
                    && let Ok(name_val) = self.emit_ic_name_const(ic_index)
                    && let Some(post_fs) = self.frame_state(next_pc)
                {
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, name_val, val]),
                        Some(post_fs),
                    );
                    return Ok(false);
                }
                self.emit_cold_unreached_or_needs_fb(pc)
            }
            IcPlan::Mono(MonoIc::OwnFixedStore { shape, slot_index }) => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                self.emit_fixed_store_unchecked(obj, value, val, slot_index, wb, fs, next_pc)?;
                Ok(false)
            }
            IcPlan::Mono(MonoIc::OwnDynamicStore {
                shape,
                dynamic_index,
            }) => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
                self.emit_dynamic_store_unchecked(obj, val, dynamic_index, wb, fs)?;
                Ok(false)
            }
            IcPlan::Poly(entries) | IcPlan::MegaPoly(entries) => {
                let entry_count = entries.len();
                let merge_bb = self.b.create_block();
                let mut grouped: Vec<(Vec<CellPtr>, MonoIc)> = Vec::new();
                for entry in entries {
                    let Some(shape) = entry.shape_cell() else {
                        return Err(BuildFailure::Unsupported);
                    };
                    let merged_into = grouped.iter_mut().find(|(_, rep)| match (rep, entry) {
                        (
                            MonoIc::OwnFixedStore { slot_index: a, .. },
                            MonoIc::OwnFixedStore { slot_index: b, .. },
                        ) => *a == b,
                        _ => false,
                    });
                    if let Some((shapes, _)) = merged_into {
                        shapes.push(shape);
                    } else {
                        grouped.push((vec![shape], entry));
                    }
                }
                for (shapes, entry) in grouped {
                    let hit_bb = self.b.create_block();
                    let mut next_miss_bb = hit_bb;
                    for shape in shapes {
                        let sref = self.consts.intern(shape);
                        let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                        let miss_bb = self.b.create_block();
                        self.b.br(cond, hit_bb, miss_bb);
                        self.b.switch_to_block(miss_bb);
                        next_miss_bb = miss_bb;
                    }
                    self.b.switch_to_block(hit_bb);
                    match entry {
                        MonoIc::OwnFixedStore { slot_index, .. } => {
                            self.emit_fixed_store_unchecked(
                                obj, value, val, slot_index, wb, fs, next_pc,
                            )?;
                        }
                        MonoIc::OwnDynamicStore { dynamic_index, .. } => {
                            self.emit_dynamic_store_unchecked(obj, val, dynamic_index, wb, fs)?;
                        }
                        _ => return Err(BuildFailure::Unsupported),
                    }
                    self.b.jmp(merge_bb);
                    self.b.switch_to_block(next_miss_bb);
                }
                let need_mega_fallback =
                    is_mega && (entry_count >= 8 || self.frame.snap.deopt_count >= 1);
                if (need_mega_fallback || self.frame.snap.deopt_count >= 2)
                    && !self.in_osr_tail
                    && !self.in_inline_ctor()
                    && self.frame.cur_strict == self.outer_strict
                    && let Ok(name_val) = self.emit_ic_name_const(ic_index)
                    && let Some(post_fs) = self.frame_state(next_pc)
                {
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, name_val, val]),
                        Some(post_fs),
                    );
                    self.b.jmp(merge_bb);
                } else {
                    self.b.terminate(Terminator::Deopt {
                        fs,
                        reason: DeoptReason::ShapeMismatch,
                    });
                }
                self.b.switch_to_block(merge_bb);
                Ok(false)
            }
            IcPlan::Mono(_) => {
                if !self.in_inline_ctor()
                    && self.frame.cur_strict == self.outer_strict
                    && let Ok(name_val) = self.emit_ic_name_const(ic_index)
                    && let Some(post_fs) = self.frame_state(next_pc)
                {
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, name_val, val]),
                        Some(post_fs),
                    );
                    return Ok(false);
                }
                Err(BuildFailure::Unsupported)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_fixed_store_unchecked(
        &mut self,
        obj: ValueId,
        val_reg: RegisterOperand,
        val: ValueId,
        slot_index: u32,
        wb: bool,
        fs: boa_mir::FsId,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        let off = fixed_slot_off(slot_index)?;
        if self.in_inline_ctor() {
            let old = self.b.emit_val(
                Op::LoadField(obj, FieldKind::Fixed, off, Repr::Tagged),
                None,
            );
            self.b.emit_void(Op::GuardNotRc(old), Some(fs));
            if self.may_be_rc(val_reg) {
                self.b.emit_void(Op::GuardNotRc(val), Some(fs));
            }
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(());
        }
        let _ = next_pc;
        self.b.emit_void(
            Op::StoreFieldChecked(obj, off, val, wb, self.may_be_rc(val_reg)),
            None,
        );
        Ok(())
    }

    fn emit_dynamic_store_unchecked(
        &mut self,
        obj: ValueId,
        val: ValueId,
        dynamic_index: u32,
        wb: bool,
        fs: boa_mir::FsId,
    ) -> Result<(), BuildFailure> {
        let slots = self.b.emit_val(
            Op::LoadField(
                obj,
                FieldKind::Fixed,
                u32_off(OBJECT_SLOTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        self.b.emit_void(Op::GuardObject(slots), Some(fs));
        let used = self.b.emit_val(
            Op::LoadField(
                slots,
                FieldKind::Fixed,
                u32_off(SLOT_ARRAY_USED_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let idx_i32 = i32::try_from(dynamic_index).map_err(|_| BuildFailure::Unsupported)?;
        let idx_v = self.c_i32(idx_i32);
        self.b.emit_void(Op::GuardBounds(idx_v, used), Some(fs));
        let off = dynamic_slot_off(dynamic_index)?;
        let old = self.b.emit_val(
            Op::LoadField(slots, FieldKind::Fixed, off, Repr::Tagged),
            None,
        );
        self.b.emit_void(Op::GuardNotRc(old), Some(fs));
        self.b.emit_void(Op::GuardNotRc(val), Some(fs));
        self.b
            .emit_void(Op::StoreField(slots, FieldKind::Fixed, off, val, wb), None);
        Ok(())
    }
}

/// Returns `true` if `block_tail` reaches a `CallReg { this == recv_reg, func == dst }` within
/// a short sequence of pure, non-throwing argument setup instructions (including monomorphic
/// `OwnFixedLoad` field reads that safely deopt back to `pending.get_fs`), and `dst` is never
/// read after that `CallReg`.
fn can_fuse_poly_method_call(
    dst: usize,
    recv_reg: usize,
    block_tail: &[DecodedInst],
    live_in: &rustc_hash::FxHashMap<u32, u128>,
    ic_entries: &[IcPlan],
) -> bool {
    for (idx, item) in block_tail.iter().take(12).enumerate() {
        match item.instr {
            Instruction::CallReg {
                dst: call_dst,
                this,
                func,
                args_start,
                argument_count,
                ..
            } => {
                if usize::from(func) != dst || usize::from(this) != recv_reg {
                    return false;
                }
                let start = usize::from(args_start);
                let argc = usize::from(argument_count);
                if dst >= start && dst < start + argc {
                    return false;
                }
                if usize::from(call_dst) == dst {
                    return true;
                }
                if let Some(&mask) = live_in.get(&item.next_pc) {
                    return dst < 128 && ((mask >> dst) & 1) == 0;
                }
                return block_tail.get(idx + 1).is_some_and(|next_item| {
                    live_in
                        .get(&next_item.pc)
                        .is_some_and(|&mask| dst < 128 && ((mask >> dst) & 1) == 0)
                });
            }
            Instruction::Move { dst: d, src } => {
                let (di, si) = (usize::from(d), usize::from(src));
                if di == dst || di == recv_reg || si == dst {
                    return false;
                }
            }
            Instruction::GetPropertyByName {
                dst: d,
                value: v,
                slot,
                ..
            } => {
                let (di, vi) = (usize::from(d), usize::from(v));
                if di == dst
                    || di == recv_reg
                    || vi == dst
                    || !matches!(
                        ic_entries.get(usize::from(slot)),
                        Some(IcPlan::Mono(MonoIc::OwnFixedLoad { .. }))
                    )
                {
                    return false;
                }
            }
            Instruction::StoreUndefined { dst: d }
            | Instruction::StoreNull { dst: d }
            | Instruction::StoreTrue { dst: d }
            | Instruction::StoreFalse { dst: d }
            | Instruction::StoreZero { dst: d }
            | Instruction::StoreOne { dst: d }
            | Instruction::StoreInt8 { dst: d, .. }
            | Instruction::StoreInt16 { dst: d, .. }
            | Instruction::StoreInt32 { dst: d, .. }
            | Instruction::StoreFloat { dst: d, .. }
            | Instruction::StoreDouble { dst: d, .. }
            | Instruction::This { dst: d }
            | Instruction::GetArgument { dst: d, .. } => {
                let di = usize::from(d);
                if di == dst || di == recv_reg {
                    return false;
                }
            }
            _ => return false,
        }
    }
    false
}
