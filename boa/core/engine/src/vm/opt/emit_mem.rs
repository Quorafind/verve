//! T2 MIR lowering for property ICs, prototype loads, dense & typed arrays, lexical bindings,
//! and `this` (JIT v2 J7-2b1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{
    ARRAY_FLAGS_OFFSET, CONTEXT_PARENT_OFFSET, CONTEXT_SLOTS_OFFSET, ELEMENTS_CAPACITY_OFFSET,
    ELEMENTS_FLAGS_OFFSET, HOLE_BITS, INOBJECT_SLOTS_OFFSET, OBJECT_ELEMENTS_OFFSET,
    OBJECT_FLAGS_OFFSET, OBJECT_SLOTS_OFFSET, ObjectFlags, RuntimeFn, SLOT_ARRAY_DATA_OFFSET,
    SLOT_ARRAY_USED_OFFSET,
};

// Compile-time checks that `boa_jit_abi` / `boa_mir` string layout constants match `boa_string`.
const _: () = {
    assert!(boa_string::JS_STRING_LEN_OFFSET == boa_jit_abi::JS_STRING_LEN_OFFSET);
    assert!(boa_string::JS_STRING_KIND_OFFSET == boa_jit_abi::JS_STRING_KIND_OFFSET);
    assert!(boa_string::JS_STRING_KIND_LATIN1_SEQ == boa_jit_abi::JS_STRING_KIND_LATIN1_SEQ);
    assert!(boa_string::JS_STRING_SEQ_DATA_OFFSET == boa_jit_abi::JS_STRING_SEQ_DATA_OFFSET);
};

use boa_mir::{
    BitOp, ConstVal, DeoptReason, FieldKind, IntCmp, IntrinsicOp, OnOverflow, Op, ProtectorId,
    Repr, Terminator, TypeSet, ValueId,
};

use crate::heap::TracedValue;
use crate::object::dictionary::NAME_DICT_VERSION_OFFSET;
use crate::object::protectors::ProtectorKind;
use crate::vm::opcode::{IndexOperand, Instruction, RegisterOperand};

use super::graph::{
    BuildFailure, DecodedInst, GraphCtx, InlineFrame, PendingPolyMethod, PolyMethodEntry,
};
use super::snapshot::{
    BindingMeta, DictSlot, GlobalConstVal, IcPlan, MonoIc, ProtoDictEntry, ProtoMissingGuard,
    SuperSlotLoc, raw_const_type_set, read_proto_load_fn, u32_off,
};

impl GraphCtx {
    pub(super) fn emit_this_load(&mut self, dst: RegisterOperand) {
        if self.inline_frame.is_none() {
            self.uses_this = true;
        }
        self.set_reg(dst, self.this_param, TypeSet::ANY_JS);
    }

    #[inline]
    fn c_heap(&mut self, cell: CellPtr) -> ValueId {
        let href = self.consts.intern(cell);
        self.c_val(ConstVal::Heap(href))
    }

    pub(super) fn emit_get_function_object(
        &mut self,
        dst: RegisterOperand,
    ) -> Result<(), BuildFailure> {
        let func = self
            .snap
            .super_meta
            .as_ref()
            .ok_or(BuildFailure::Unsupported)?
            .func;
        if self.inline_frame.is_none() {
            self.expected_fn = Some(func);
        }
        let val = self.c_heap(func);
        self.set_reg(dst, val, TypeSet::OBJECT);
        Ok(())
    }

    pub(super) fn emit_get_home_object(
        &mut self,
        reg: RegisterOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let (func, home_obj) = {
            let meta = self
                .snap
                .super_meta
                .as_ref()
                .ok_or(BuildFailure::Unsupported)?;
            (meta.func, meta.home_obj)
        };
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let fn_val = self.reg_val(reg);
        let exp_fn = self.c_heap(func);
        let same = self.b.emit_val(Op::CmpTaggedIdentity(fn_val, exp_fn), None);
        self.emit_deopt_if_false(same, fs, DeoptReason::GuardFail);
        let home_val = self.c_heap(home_obj);
        self.set_reg(reg, home_val, TypeSet::OBJECT);
        Ok(())
    }

    pub(super) fn emit_is_object(
        &mut self,
        reg: RegisterOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        let ty = self.state_ty[usize::from(reg)];
        if ty == TypeSet::OBJECT {
            let v = self.c_val(ConstVal::Raw(RawValue::TRUE));
            self.set_reg(reg, v, TypeSet::BOOL);
            return Ok(false);
        }
        if matches!(
            ty,
            TypeSet::INT32
                | TypeSet::DOUBLE
                | TypeSet::BOOL
                | TypeSet::NULL
                | TypeSet::UNDEFINED
                | TypeSet::STRING
        ) {
            let v = self.c_val(ConstVal::Raw(RawValue::FALSE));
            self.set_reg(reg, v, TypeSet::BOOL);
            return Ok(false);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        self.b.terminate(Terminator::Deopt {
            fs,
            reason: DeoptReason::GuardFail,
        });
        Ok(true)
    }

    pub(super) fn emit_get_prototype(
        &mut self,
        reg: RegisterOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let (home_obj, home_shape, super_proto) = {
            let meta = self
                .snap
                .super_meta
                .as_ref()
                .ok_or(BuildFailure::Unsupported)?;
            (meta.home_obj, meta.home_shape, meta.super_proto)
        };
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let obj = self.reg_val(reg);
        let exp_home = self.c_heap(home_obj);
        let same = self.b.emit_val(Op::CmpTaggedIdentity(obj, exp_home), None);
        self.emit_deopt_if_false(same, fs, DeoptReason::ShapeMismatch);
        let sref = self.consts.intern(home_shape);
        self.b.emit_void(Op::GuardShape(obj, sref), Some(fs));
        let proto_val = self.c_heap(super_proto);
        self.set_reg(reg, proto_val, TypeSet::OBJECT);
        Ok(())
    }

    pub(super) fn emit_get_named_with_this(
        &mut self,
        dst: RegisterOperand,
        value: RegisterOperand,
        ic_index: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        let (super_proto, sslot) = {
            let meta = self
                .snap
                .super_meta
                .as_ref()
                .ok_or(BuildFailure::Unsupported)?;
            let sslot = meta
                .slots
                .get(usize::from(ic_index))
                .and_then(Option::as_ref)
                .cloned()
                .ok_or(BuildFailure::Unsupported)?;
            (meta.super_proto, sslot)
        };
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let obj = self.reg_val(value);
        let exp_proto = self.c_heap(super_proto);
        let same = self.b.emit_val(Op::CmpTaggedIdentity(obj, exp_proto), None);
        self.emit_deopt_if_false(same, fs, DeoptReason::ShapeMismatch);

        for guard in sslot.missing_guards {
            self.emit_proto_missing_guard(guard, fs);
        }

        let holder_val = self.c_heap(sslot.holder);
        let val = match sslot.slot {
            SuperSlotLoc::InObject { shape, slot_index } => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(holder_val, sref), Some(fs));
                let off = fixed_slot_off(slot_index)?;
                self.b.emit_val(
                    Op::LoadField(holder_val, FieldKind::Fixed, off, Repr::Tagged),
                    None,
                )
            }
            SuperSlotLoc::OutOfObject {
                shape,
                dynamic_index,
            } => {
                let sref = self.consts.intern(shape);
                self.b.emit_void(Op::GuardShape(holder_val, sref), Some(fs));
                self.emit_load_dynamic_slot(holder_val, dynamic_index, fs)?
            }
            SuperSlotLoc::Dict(dslot) => self.emit_dict_slot_load(holder_val, dslot, fs),
        };
        self.set_reg(dst, val, TypeSet::ANY_JS);
        if let Some(known_fn) = sslot.known_fn {
            self.reg_known_fns[usize::from(dst)] = Some(vec![known_fn]);
        }
        Ok(false)
    }

    pub(super) fn emit_get_name(
        &mut self,
        dst: RegisterOperand,
        binding_index: IndexOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let meta = self
            .snap
            .bindings
            .get(usize::from(binding_index))
            .copied()
            .unwrap_or(BindingMeta::Other);
        match meta {
            BindingMeta::GlobalConst { val, validity } => {
                let v_ref = self.consts.intern(validity);
                self.b.emit_void(Op::GuardValidity(v_ref), Some(fs));
                let (v, ty) = match val {
                    GlobalConstVal::Raw(raw) => {
                        (self.c_val(ConstVal::Raw(raw)), raw_const_type_set(raw))
                    }
                    GlobalConstVal::Object(cell) => {
                        let href = self.consts.intern(cell);
                        (self.c_val(ConstVal::Heap(href)), TypeSet::OBJECT)
                    }
                };
                self.set_reg(dst, v, ty);
                Ok(())
            }
            BindingMeta::GlobalDeclarative(slot_idx) => {
                self.uses_env_chain = true;
                let env_raw = self.c_val(ConstVal::Undefined);
                let idx_i32 = i32::try_from(slot_idx).map_err(|_| BuildFailure::Unsupported)?;
                let idx_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(idx_i32)));
                let val = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::GetNamedGeneric, vec![env_raw, idx_raw]),
                    Some(fs),
                );
                self.b.emit_void(Op::GuardNotHole(val), Some(fs));
                self.set_reg(dst, val, TypeSet::ANY_JS);
                Ok(())
            }
            BindingMeta::ModuleDeclarative { env_cell, slot_idx } => {
                self.uses_env_chain = true;
                let env_val = self.c_heap(env_cell);
                let idx_i32 = i32::try_from(slot_idx).map_err(|_| BuildFailure::Unsupported)?;
                let idx_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(idx_i32)));
                let val = self.b.emit_val(
                    Op::CallRuntime(RuntimeFn::GetNamedGeneric, vec![env_val, idx_raw]),
                    Some(fs),
                );
                self.b.emit_void(Op::GuardNotHole(val), Some(fs));
                self.set_reg(dst, val, TypeSet::ANY_JS);
                Ok(())
            }
            BindingMeta::StackConst {
                env_idx,
                parent_hops,
                expected_ctx,
                val,
                validity,
            } => {
                self.uses_env_chain = true;
                if self.inline_frame.is_none() {
                    if let Some(prev) = self.env_stack_idx
                        && prev != env_idx
                    {
                        return Err(BuildFailure::Unsupported);
                    }
                    self.env_stack_idx = Some(env_idx);
                }
                let env_val = self.load_env_at_hops(parent_hops, fs);
                let ctx_ref = self.consts.intern(expected_ctx);
                self.b
                    .emit_void(Op::GuardFunction(env_val, ctx_ref), Some(fs));
                let v_ref = self.consts.intern(validity);
                self.b.emit_void(Op::GuardValidity(v_ref), Some(fs));
                let (v, ty) = match val {
                    GlobalConstVal::Raw(raw) => {
                        (self.c_val(ConstVal::Raw(raw)), raw_const_type_set(raw))
                    }
                    GlobalConstVal::Object(cell) => {
                        let href = self.consts.intern(cell);
                        (self.c_val(ConstVal::Heap(href)), TypeSet::OBJECT)
                    }
                };
                self.set_reg(dst, v, ty);
                Ok(())
            }
            BindingMeta::StackDeclarative {
                env_idx,
                parent_hops,
                slot_idx,
                ..
            } => {
                self.uses_env_chain = true;
                if self.inline_frame.is_none() {
                    if let Some(prev) = self.env_stack_idx
                        && prev != env_idx
                    {
                        return Err(BuildFailure::Unsupported);
                    }
                    self.env_stack_idx = Some(env_idx);
                }
                let env_val = self.load_env_at_hops(parent_hops, fs);
                let byte_off = u32_off(CONTEXT_SLOTS_OFFSET)
                    .checked_add(slot_idx.checked_mul(8).ok_or(BuildFailure::Unsupported)?)
                    .ok_or(BuildFailure::Unsupported)?;
                let val = self.b.emit_val(
                    Op::LoadField(env_val, FieldKind::Context, byte_off, Repr::Tagged),
                    None,
                );
                self.b.emit_void(Op::GuardNotHole(val), Some(fs));
                self.set_reg(dst, val, TypeSet::ANY_JS);
                Ok(())
            }
            BindingMeta::Other => Err(BuildFailure::Unsupported),
        }
    }

    fn load_env_at_hops(&mut self, parent_hops: u8, fs: boa_mir::FsId) -> ValueId {
        let mut cur = self.env_param;
        for _ in 0..parent_hops {
            cur = self.b.emit_val(
                Op::LoadField(
                    cur,
                    FieldKind::Fixed,
                    u32_off(CONTEXT_PARENT_OFFSET),
                    Repr::Tagged,
                ),
                None,
            );
            self.b.emit_void(Op::GuardObject(cur), Some(fs));
        }
        cur
    }

    pub(super) fn emit_set_name(
        &mut self,
        src: RegisterOperand,
        binding_index: IndexOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let meta = self
            .snap
            .bindings
            .get(usize::from(binding_index))
            .copied()
            .unwrap_or(BindingMeta::Other);
        if let BindingMeta::GlobalDeclarative(slot_idx) = meta {
            self.uses_env_chain = true;
            let undef = self.c_val(ConstVal::Undefined);
            let idx_i32 = i32::try_from(slot_idx).map_err(|_| BuildFailure::Unsupported)?;
            let idx_raw = self.c_val(ConstVal::Raw(RawValue::from_i32(idx_i32)));
            let val = self.reg_val(src);
            let res = self.b.emit_val(
                Op::CallRuntime(RuntimeFn::SetNamedGeneric, vec![undef, idx_raw, val]),
                Some(fs),
            );
            self.b.emit_void(Op::GuardNotHole(res), Some(fs));
            return Ok(());
        }
        let BindingMeta::StackDeclarative {
            env_idx,
            parent_hops,
            slot_idx,
            is_lexical,
            can_store: true,
            mutated_ctx,
        } = meta
        else {
            return Err(BuildFailure::Unsupported);
        };
        let val = self.reg_val(src);
        let val_ty = self.state_ty[usize::from(src)];
        // `FunctionEnvironment` may participate in `StackConst` folding for never-mutated `Object`
        // slots; allow arbitrary-type writes once the target `ContextCell` slot is already marked
        // mutated (guarded by `env_val === expected_ctx`), otherwise restrict to scalar/string writes.
        let use_mutated_ctx_guard = !is_lexical
            && !matches!(
                val_ty,
                TypeSet::INT32 | TypeSet::DOUBLE | TypeSet::BOOL | TypeSet::STRING
            );
        if use_mutated_ctx_guard && mutated_ctx.is_none() {
            return Err(BuildFailure::Unsupported);
        }
        self.uses_env_chain = true;
        if self.inline_frame.is_none() {
            if let Some(prev) = self.env_stack_idx
                && prev != env_idx
            {
                return Err(BuildFailure::Unsupported);
            }
            self.env_stack_idx = Some(env_idx);
        }
        let env_val = self.load_env_at_hops(parent_hops, fs);
        if use_mutated_ctx_guard && let Some(expected_ctx) = mutated_ctx {
            let exp_val = self.c_heap(expected_ctx);
            let same = self
                .b
                .emit_val(Op::CmpTaggedIdentity(env_val, exp_val), None);
            self.emit_deopt_if_false(same, fs, DeoptReason::GuardFail);
        }
        let byte_off = u32_off(CONTEXT_SLOTS_OFFSET)
            .checked_add(slot_idx.checked_mul(8).ok_or(BuildFailure::Unsupported)?)
            .ok_or(BuildFailure::Unsupported)?;
        let old = self.b.emit_val(
            Op::LoadField(env_val, FieldKind::Context, byte_off, Repr::Tagged),
            None,
        );
        if is_lexical || use_mutated_ctx_guard {
            self.b.emit_void(Op::GuardNotHole(old), Some(fs));
            self.b.emit_void(Op::GuardNotRc(old), Some(fs));
        } else {
            match val_ty {
                TypeSet::INT32 => {
                    self.b.emit_void(Op::GuardInt32(old), Some(fs));
                }
                TypeSet::DOUBLE => {
                    self.b.emit_void(Op::GuardNumber(old), Some(fs));
                }
                TypeSet::STRING => {
                    self.b.emit_void(Op::GuardString(old), Some(fs));
                    self.b.emit_void(Op::GuardNotRc(old), Some(fs));
                }
                TypeSet::BOOL => {
                    let t = self.c_val(ConstVal::Raw(RawValue::TRUE));
                    let f = self.c_val(ConstVal::Raw(RawValue::FALSE));
                    let is_t = self.b.emit_val(Op::CmpTaggedIdentity(old, t), None);
                    let (ok_bb, chk_f_bb) = (self.b.create_block(), self.b.create_block());
                    self.b.terminate(Terminator::Branch {
                        cond: is_t,
                        then_target: ok_bb,
                        then_args: Vec::new(),
                        else_target: chk_f_bb,
                        else_args: Vec::new(),
                    });
                    self.b.switch_to_block(chk_f_bb);
                    let is_f = self.b.emit_val(Op::CmpTaggedIdentity(old, f), None);
                    self.emit_deopt_if_false(is_f, fs, DeoptReason::GuardFail);
                    self.b.terminate(Terminator::Jump {
                        target: ok_bb,
                        args: Vec::new(),
                    });
                    self.b.switch_to_block(ok_bb);
                }
                _ => return Err(BuildFailure::Unsupported),
            }
        }
        if self.may_be_rc(src) {
            self.b.emit_void(Op::GuardNotRc(val), Some(fs));
        }
        let wb = self.may_be_object(src);
        self.b.emit_void(
            Op::StoreField(env_val, FieldKind::Context, byte_off, val, wb),
            None,
        );
        Ok(())
    }

    pub(super) fn emit_get_name_global(
        &mut self,
        dst: RegisterOperand,
        binding_index: IndexOperand,
        ic_index: IndexOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        self.uses_env_chain = true;
        let g_ref = self.consts.intern(self.snap.global_object);
        let obj = self.c_val(ConstVal::Heap(g_ref));
        if matches!(
            self.ic_plan(slot),
            IcPlan::Mono(
                MonoIc::OwnFixedLoad { .. }
                    | MonoIc::OwnDynamicLoad { .. }
                    | MonoIc::ProtoLoad { .. }
            ) | IcPlan::Poly(_)
        ) {
            return self.emit_get_named_from_val(dst, obj, slot, pc, None, None);
        }
        // Dictionary-mode global object fast path guarded by `(shape, dict_cell, version)` plus
        // entry check on unpoisoned global declarative environment length.
        let is_global_binding = matches!(
            self.snap.bindings.get(usize::from(binding_index)),
            Some(BindingMeta::Other)
        );
        let (Some(gslot), Some(env_len)) = (
            self.snap
                .global_dict_slots
                .get(usize::from(ic_index))
                .copied()
                .flatten(),
            self.snap.global_env_len,
        ) else {
            return self.emit_cold_unreached_or_needs_fb(pc);
        };
        if !is_global_binding {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        if let Some(validity) = self.snap.global_env_validity {
            let validity_ref = self.consts.intern(validity);
            self.b.emit_void(Op::GuardValidity(validity_ref), Some(fs));
        } else {
            self.global_env_len = Some(env_len);
        }
        let val = self.emit_dict_slot_load(obj, gslot, fs);
        self.set_reg(dst, val, TypeSet::ANY_JS);
        Ok(false)
    }

    fn emit_dict_slot_load(&mut self, obj: ValueId, dslot: DictSlot, fs: boa_mir::FsId) -> ValueId {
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

    fn emit_proto_missing_guard(&mut self, guard: ProtoMissingGuard, fs: boa_mir::FsId) {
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
        let can_generic_miss = self.snap.deopt_count >= 1
            && !self.in_osr_tail
            && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
            && self.cur_strict == self.outer_strict
            && self.pending_poly_method.is_none()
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
                let proto_ref = self.consts.intern(self.snap.string_proto);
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
                self.b.terminate(Terminator::Branch {
                    cond,
                    then_target: hit_bb,
                    then_args: Vec::new(),
                    else_target: miss_bb,
                    else_args: Vec::new(),
                });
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
                self.b.terminate(Terminator::Branch {
                    cond,
                    then_target: hit_bb,
                    then_args: Vec::new(),
                    else_target: miss_bb,
                    else_args: Vec::new(),
                });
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
            let shapes = self.snap.array_shapes.clone();
            let hit_bb = self.b.create_block();
            for shape in shapes {
                let sref = self.consts.intern(shape);
                let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                let miss_bb = self.b.create_block();
                self.b.terminate(Terminator::Branch {
                    cond,
                    then_target: hit_bb,
                    then_args: Vec::new(),
                    else_target: miss_bb,
                    else_args: Vec::new(),
                });
                self.b.switch_to_block(miss_bb);
            }
            if let Some(sslot) = string_slot
                && !can_generic_miss
            {
                self.b.emit_void(Op::GuardString(obj), Some(fs));
                let proto_ref = self.consts.intern(self.snap.string_proto);
                let proto_val = self.c_val(ConstVal::Heap(proto_ref));
                let val = self.emit_dict_slot_load(proto_val, sslot, fs);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: vec![val],
                });
            } else {
                need_miss_terminator = true;
            }
            if need_miss_terminator {
                self.emit_dict_miss_or_generic(dst, obj, ic_fb, fs, merge_bb);
                need_miss_terminator = false;
            }
            self.b.switch_to_block(hit_bb);
            let proto_ref = self.consts.intern(self.snap.array_proto);
            let proto_val = self.c_val(ConstVal::Heap(proto_ref));
            let val = self.emit_dict_slot_load(proto_val, aslot, fs);
            self.b.terminate(Terminator::Jump {
                target: merge_bb,
                args: vec![val],
            });
        } else if let Some(sslot) = string_slot {
            if can_generic_miss {
                need_miss_terminator = true;
            } else {
                self.b.emit_void(Op::GuardString(obj), Some(fs));
                let proto_ref = self.consts.intern(self.snap.string_proto);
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
        if self.snap.deopt_count >= 1
            && !self.in_osr_tail
            && let Some((ic_index, next_pc)) = ic_fb
            && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
            && self.cur_strict == self.outer_strict
            && self.pending_poly_method.is_none()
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
    pub(super) fn emit_get_named(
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
            if let Some(fb_ic) = self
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
                .snap
                .builtin_dict_slots
                .get(usize::from(ic_index))
                .cloned()
                .unwrap_or_default();
            let candidates = self
                .snap
                .proto_dict_slots
                .get(usize::from(ic_index))
                .cloned()
                .unwrap_or_default();
            let array_slot = if self.snap.array_shapes.is_empty() {
                None
            } else {
                self.snap
                    .array_proto_dict_slots
                    .get(usize::from(ic_index))
                    .copied()
                    .flatten()
            };
            let string_slot = self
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

    fn emit_get_named_from_val(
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
        let fs = if let Some(ref pending) = self.pending_poly_method {
            pending.get_fs
        } else {
            self.frame_state(pc).ok_or(BuildFailure::Unsupported)?
        };
        match plan {
            IcPlan::Mono(MonoIc::Uninitialized) => {
                if (self.snap.deopt_count >= 1 || self.snap.invocation_count >= 64)
                    && !self.in_osr_tail
                    && let Some((ic_index, next_pc)) = ic_fb
                    && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
                    && self.pending_poly_method.is_none()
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
                    && self.snap.inline_callees.contains_key(&fn_cell.addr())
                {
                    self.reg_known_fns[usize::from(dst)] = Some(vec![fn_cell]);
                }
                Ok(false)
            }
            IcPlan::Poly(entries) => {
                // Single-pass fused dispatch: when every polymorphic entry is a `ProtoLoad`
                // resolving to a JS method and the same basic block immediately invokes it as
                // `recv.method(args...)` after pure argument moves (with `dst` dead afterward),
                // defer emission until `CallReg` so one `TestShape` chain drives both method
                // devirtualization and GVN receiver-shape propagation into each inlined body.
                let mut fused_entries: Option<Vec<PolyMethodEntry>> = if self.vstack.is_empty()
                    && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.pending_poly_method.is_none()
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
                    && fe
                        .iter()
                        .any(|e| self.snap.inline_callees.contains_key(&e.fn_cell.addr()))
                    && can_fuse_poly_method_call(
                        usize::from(dst),
                        recv_reg,
                        block_tail,
                        &self.live_in,
                        &self.snap.ic_entries,
                    )
                {
                    self.pending_poly_method = Some(PendingPolyMethod {
                        dst: usize::from(dst),
                        recv_reg,
                        recv_val: obj,
                        get_fs: fs,
                        entries: fe,
                    });
                    return Ok(false);
                }
                let merge_bb = self.b.create_block();
                let res = self
                    .b
                    .add_block_param(merge_bb, Repr::Tagged, TypeSet::ANY_JS);
                for entry in entries {
                    let Some(shape) = entry.shape_cell() else {
                        return Err(BuildFailure::Unsupported);
                    };
                    let sref = self.consts.intern(shape);
                    let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                    let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
                    self.b.terminate(Terminator::Branch {
                        cond,
                        then_target: hit_bb,
                        then_args: Vec::new(),
                        else_target: miss_bb,
                        else_args: Vec::new(),
                    });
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
                        _ => return Err(BuildFailure::Unsupported),
                    };
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: vec![v],
                    });
                    self.b.switch_to_block(miss_bb);
                }
                if self.snap.deopt_count >= 2
                    && !self.in_osr_tail
                    && let Some((ic_index, next_pc)) = ic_fb
                    && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
                    && self.pending_poly_method.is_none()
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
                    .any(|f| self.snap.inline_callees.contains_key(&f.addr()))
                {
                    self.reg_known_fns[usize::from(dst)] = Some(poly_fns);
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
            IcPlan::Mono(MonoIc::TypedArrayLength(kind)) => {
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
                    && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
                    && self.pending_poly_method.is_none()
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

    pub(super) fn emit_set_named(
        &mut self,
        value: RegisterOperand,
        object: RegisterOperand,
        ic_index: IndexOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        if let Some(slot_index) = self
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
            if self.state_ty[usize::from(value)] == TypeSet::STRING {
                let not_rc = self.b.emit_val(Op::TestNotRc(val), None);
                let (fast_bb, slow_bb, merge_bb) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                self.b.terminate(Terminator::Branch {
                    cond: not_rc,
                    then_target: fast_bb,
                    then_args: Vec::new(),
                    else_target: slow_bb,
                    else_args: Vec::new(),
                });
                self.b.switch_to_block(fast_bb);
                self.b
                    .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: Vec::new(),
                });
                self.b.switch_to_block(slow_bb);
                self.b.emit_void(Op::StoreFieldRc(obj, off, val), None);
                self.b.terminate(Terminator::Jump {
                    target: merge_bb,
                    args: Vec::new(),
                });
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
            && !self.snap.is_length_ic(ic_index)
            && let Some(fb_ic) = self
                .snap
                .fallback_named_set_ic
                .get(usize::from(ic_index))
                .copied()
                .flatten()
        {
            plan = IcPlan::Mono(fb_ic);
        }
        match plan {
            IcPlan::Mono(MonoIc::Uninitialized) if self.snap.is_length_ic(ic_index) => {
                let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
                if self.state_ty[usize::from(value)] == TypeSet::INT32 {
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
                if (self.snap.deopt_count >= 1 || self.snap.invocation_count >= 64)
                    && !self.in_osr_tail
                    && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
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
            IcPlan::Poly(entries) => {
                let merge_bb = self.b.create_block();
                for entry in entries {
                    let Some(shape) = entry.shape_cell() else {
                        return Err(BuildFailure::Unsupported);
                    };
                    let sref = self.consts.intern(shape);
                    let cond = self.b.emit_val(Op::TestShape(obj, sref), None);
                    let (hit_bb, miss_bb) = (self.b.create_block(), self.b.create_block());
                    self.b.terminate(Terminator::Branch {
                        cond,
                        then_target: hit_bb,
                        then_args: Vec::new(),
                        else_target: miss_bb,
                        else_args: Vec::new(),
                    });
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
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: Vec::new(),
                    });
                    self.b.switch_to_block(miss_bb);
                }
                if self.snap.deopt_count >= 2
                    && !self.in_osr_tail
                    && !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
                    && let Ok(name_val) = self.emit_ic_name_const(ic_index)
                    && let Some(post_fs) = self.frame_state(next_pc)
                {
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, name_val, val]),
                        Some(post_fs),
                    );
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: Vec::new(),
                    });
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
                if !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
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

    /// Inline fast path for `arr.length = int32`: handles no-op (`new_len == old_len`),
    /// backing-less shrink (`elements == NULL`), and O(1) `arr.length = 0` clear when the backing
    /// store has neither `COW` nor `HAS_RC` flags, falling back to `RuntimeFn::SetArrayLength`.
    fn emit_inline_set_array_length(&mut self, arr: ValueId, val: ValueId, post_fs: boa_mir::FsId) {
        let new_len = self.b.emit_val(Op::UnboxInt32(val), None);
        let zero = self.c_i32(0);
        let proto_ref = self.consts.intern(self.snap.array_proto);
        let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());

        let ge0 = self.b.emit_val(Op::CmpI32(IntCmp::Ge, new_len, zero), None);
        let chk_arr = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: ge0,
            then_target: chk_arr,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_arr);
        let is_dense = self.b.emit_val(Op::TestDenseArray(arr, proto_ref), None);
        let chk_flags = self.b.create_block();
        let chk_empty_noop = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_dense,
            then_target: chk_flags,
            then_args: Vec::new(),
            else_target: chk_empty_noop,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_empty_noop);
        if let Some(empty_shape) = self.snap.empty_array_shape {
            let eref = self.consts.intern(empty_shape);
            let is_empty = self.b.emit_val(Op::TestShape(arr, eref), None);
            self.b.terminate(Terminator::Branch {
                cond: is_empty,
                then_target: chk_flags,
                then_args: Vec::new(),
                else_target: slow_bb,
                else_args: Vec::new(),
            });
        } else {
            self.b.terminate(Terminator::Jump {
                target: slow_bb,
                args: Vec::new(),
            });
        }

        self.b.switch_to_block(chk_flags);
        let oflags = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_FLAGS_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let forbidden = self.c_i32(
            (ObjectFlags::NOT_EXTENSIBLE.bits()
                | ObjectFlags::IS_PROTOTYPE.bits()
                | ObjectFlags::WATCHED.bits()) as i32,
        );
        let bad_o = self
            .b
            .emit_val(Op::BitOpI32(BitOp::And, oflags, forbidden), None);
        let oflags_ok = self.b.emit_val(Op::CmpI32(IntCmp::Eq, bad_o, zero), None);
        let chk_writable = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: oflags_ok,
            then_target: chk_writable,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_writable);
        let aflags = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(ARRAY_FLAGS_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let one = self.c_i32(1);
        let writable = self.b.emit_val(Op::BitOpI32(BitOp::And, aflags, one), None);
        let aflags_ok = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ne, writable, zero), None);
        let chk_len = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: aflags_ok,
            then_target: chk_len,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_len);
        let old_len = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(arr)), None);
        let same_len = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Eq, new_len, old_len), None);
        let chk_shrink = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: same_len,
            then_target: merge_bb,
            then_args: Vec::new(),
            else_target: chk_shrink,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_shrink);
        let is_shrink = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ult, new_len, old_len), None);
        let chk_elems = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_shrink,
            then_target: chk_elems,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_elems);
        let elems = self.b.emit_val(
            Op::LoadField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                Repr::Tagged,
            ),
            None,
        );
        let null_v = self.c_val(ConstVal::Null);
        let is_null = self.b.emit_val(Op::CmpTaggedIdentity(elems, null_v), None);
        let set_len_only = self.b.create_block();
        let chk_clear_zero = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_null,
            then_target: set_len_only,
            then_args: Vec::new(),
            else_target: chk_clear_zero,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(set_len_only);
        let _ = self.b.emit_val(
            Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, new_len)),
            None,
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });

        self.b.switch_to_block(chk_clear_zero);
        let is_zero = self.b.emit_val(Op::CmpI32(IntCmp::Eq, new_len, zero), None);
        let chk_backing = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: is_zero,
            then_target: chk_backing,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_backing);
        let eflags = self.b.emit_val(
            Op::LoadField(
                elems,
                FieldKind::Fixed,
                u32_off(ELEMENTS_FLAGS_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        // Reject `COW` (bit 0) and `HAS_RC` (bit 1); non-RC non-COW backing can be dropped in O(1).
        let mask3 = self.c_i32(3);
        let bad_e = self
            .b
            .emit_val(Op::BitOpI32(BitOp::And, eflags, mask3), None);
        let eflags_ok = self.b.emit_val(Op::CmpI32(IntCmp::Eq, bad_e, zero), None);
        let fast_clear = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: eflags_ok,
            then_target: fast_clear,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });

        // Keep small non-COW/non-RC backing stores (`cap <= 32 && old_len <= cap`) alive by
        // clearing `elems[0..old_len]` to `HOLE_BITS` in place so repeated `buf.length = 0;
        // buf.push(...)` loops reuse capacity with zero heap allocations or growth calls.
        self.b.switch_to_block(fast_clear);
        let cap = self.b.emit_val(
            Op::LoadField(
                elems,
                FieldKind::Fixed,
                u32_off(ELEMENTS_CAPACITY_OFFSET),
                Repr::Int32,
            ),
            None,
        );
        let max_reuse_cap = self.c_i32(32);
        let cap_small = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ule, cap, max_reuse_cap), None);
        let chk_len_le_cap = self.b.create_block();
        let drop_backing = self.b.create_block();
        let reuse_hdr = self.b.create_block();
        let reuse_idx = self
            .b
            .add_block_param(reuse_hdr, Repr::Int32, TypeSet::INT32);
        let reuse_body = self.b.create_block();
        let reuse_done = self.b.create_block();
        self.b.terminate(Terminator::Branch {
            cond: cap_small,
            then_target: chk_len_le_cap,
            then_args: Vec::new(),
            else_target: drop_backing,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(chk_len_le_cap);
        let len_le_cap = self.b.emit_val(Op::CmpI32(IntCmp::Ule, old_len, cap), None);
        self.b.terminate(Terminator::Branch {
            cond: len_le_cap,
            then_target: reuse_hdr,
            then_args: vec![zero],
            else_target: drop_backing,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(reuse_hdr);
        let more = self
            .b
            .emit_val(Op::CmpI32(IntCmp::Ult, reuse_idx, old_len), None);
        self.b.terminate(Terminator::Branch {
            cond: more,
            then_target: reuse_body,
            then_args: Vec::new(),
            else_target: reuse_done,
            else_args: Vec::new(),
        });

        self.b.switch_to_block(reuse_body);
        let hole_v = self.c_val(ConstVal::Raw(RawValue::from_bits(HOLE_BITS)));
        self.b
            .emit_void(Op::StoreElement(elems, reuse_idx, hole_v, false), None);
        let next_idx = self
            .b
            .emit_val(Op::AddI32(reuse_idx, one, OnOverflow::Wrap), None);
        self.b.terminate(Terminator::Jump {
            target: reuse_hdr,
            args: vec![next_idx],
        });

        self.b.switch_to_block(reuse_done);
        let _ = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, zero)), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });

        self.b.switch_to_block(drop_backing);
        self.b.emit_void(
            Op::StoreField(
                arr,
                FieldKind::Fixed,
                u32_off(OBJECT_ELEMENTS_OFFSET),
                null_v,
                false,
            ),
            None,
        );
        let _ = self
            .b
            .emit_val(Op::Intrinsic(IntrinsicOp::SetArrayLength(arr, zero)), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });

        self.b.switch_to_block(slow_bb);
        let _ = self.b.emit_val(
            Op::CallRuntime(RuntimeFn::SetArrayLength, vec![arr, val]),
            Some(post_fs),
        );
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });

        self.b.switch_to_block(merge_bb);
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
        if matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_get_keyed(
        &mut self,
        dst: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        object: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        if u32::from(receiver) != u32::from(object) {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let obj = self.reg_val(object);
        match self.ic_plan(slot) {
            IcPlan::Mono(MonoIc::Uninitialized) => self.emit_cold_unreached_or_needs_fb(pc),
            IcPlan::Mono(MonoIc::DenseElementLoad) => {
                self.b.emit_void(Op::GuardDenseArray(obj), Some(fs));
                let elems = self.b.emit_val(
                    Op::LoadField(
                        obj,
                        FieldKind::Fixed,
                        u32_off(OBJECT_ELEMENTS_OFFSET),
                        Repr::Tagged,
                    ),
                    None,
                );
                self.b.emit_void(Op::GuardObject(elems), Some(fs));
                let cap = self.b.emit_val(
                    Op::LoadField(
                        elems,
                        FieldKind::Fixed,
                        u32_off(ELEMENTS_CAPACITY_OFFSET),
                        Repr::Int32,
                    ),
                    None,
                );
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, cap), Some(fs));
                let val = self.b.emit_val(Op::LoadElement(elems, idx), None);
                self.b.emit_void(Op::GuardNotHole(val), Some(fs));
                self.set_reg(dst, val, TypeSet::ANY_JS);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::TypedElementLoad(kind)) => {
                let data = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                let len = self.emit_typed_len_i32(obj, fs);
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let raw = self.b.emit_val(Op::LoadTypedRaw(data, idx, kind), None);
                match kind.repr_and_type().0 {
                    Repr::Int32 => self.box_set_i32(dst, raw),
                    Repr::Float64 => self.box_set_f64(dst, raw),
                    _ => return Err(BuildFailure::Unsupported),
                }
                Ok(false)
            }
            IcPlan::Mono(MonoIc::StringChar) => {
                self.b.emit_void(Op::GuardString(obj), Some(fs));
                let idx = self.guard_unbox_i32(key, fs);
                let len = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::StringLength(obj)), None);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let ch = self
                    .b
                    .emit_val(Op::Intrinsic(IntrinsicOp::StringChar(obj, idx)), Some(fs));
                self.perm_str_vals.insert(ch);
                self.latin1_char_vals.insert(ch, None);
                self.set_reg(dst, ch, TypeSet::STRING);
                Ok(false)
            }
            _ => {
                if !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
                    && let Some(after_fs) = self.after_call_frame_state(next_pc, dst)
                {
                    self.is_pure_read_only = false;
                    let key_val = self.reg_val(key);
                    let mode = self.c_val(ConstVal::Raw(RawValue::from_i32(3)));
                    let ret = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::GetKeyedGeneric, vec![obj, key_val, mode]),
                        Some(after_fs),
                    );
                    self.set_reg(dst, ret, TypeSet::ANY_JS);
                    return Ok(false);
                }
                Err(BuildFailure::Unsupported)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_set_keyed(
        &mut self,
        value: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        object: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<bool, BuildFailure> {
        self.is_pure_read_only = false;
        if u32::from(receiver) != u32::from(object) {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (obj, val) = (self.reg_val(object), self.reg_val(value));
        match self.ic_plan(slot) {
            IcPlan::Mono(MonoIc::Uninitialized) => self.emit_cold_unreached_or_needs_fb(pc),
            IcPlan::Mono(MonoIc::DenseElementStore) => {
                if !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
                {
                    self.b.emit_void(
                        Op::GuardProtector(ProtectorId::new(ProtectorKind::NoElements as u16)),
                        Some(fs),
                    );
                    let key_val = self.reg_val(key);
                    let idx = self.guard_unbox_i32(key, fs);
                    let post_fs = self.frame_state(next_pc).ok_or(BuildFailure::Unsupported)?;
                    let proto_ref = self.consts.intern(self.snap.array_proto);
                    let (slow_bb, merge_bb) = (self.b.create_block(), self.b.create_block());

                    let is_arr = self.b.emit_val(Op::TestDenseArray(obj, proto_ref), None);
                    let chk_elems = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: is_arr,
                        then_target: chk_elems,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_elems);
                    let elems = self.b.emit_val(
                        Op::LoadField(
                            obj,
                            FieldKind::Fixed,
                            u32_off(OBJECT_ELEMENTS_OFFSET),
                            Repr::Tagged,
                        ),
                        None,
                    );
                    let null_v = self.c_val(ConstVal::Null);
                    let is_null = self.b.emit_val(Op::CmpTaggedIdentity(elems, null_v), None);
                    let chk_bounds = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: is_null,
                        then_target: slow_bb,
                        then_args: Vec::new(),
                        else_target: chk_bounds,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_bounds);
                    let cap = self.b.emit_val(
                        Op::LoadField(
                            elems,
                            FieldKind::Fixed,
                            u32_off(ELEMENTS_CAPACITY_OFFSET),
                            Repr::Int32,
                        ),
                        None,
                    );
                    let in_cap = self.b.emit_val(Op::CmpI32(IntCmp::Ult, idx, cap), None);
                    let chk_len = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: in_cap,
                        then_target: chk_len,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_len);
                    let len = self
                        .b
                        .emit_val(Op::Intrinsic(IntrinsicOp::ArrayLength(obj)), None);
                    let in_len = self.b.emit_val(Op::CmpI32(IntCmp::Ult, idx, len), None);
                    let chk_store = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: in_len,
                        then_target: chk_store,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_store);
                    let store_ok = self.b.emit_val(Op::TestDenseStore(obj, elems, val), None);
                    let chk_rc = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: store_ok,
                        then_target: chk_rc,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    // Skip `LoadElement + TestNotRc` completely when `ElementsFlags::HAS_RC` is
                    // clear (all numeric/object arrays), avoiding an 8B RAM read per store.
                    self.b.switch_to_block(chk_rc);
                    let eflags = self.b.emit_val(
                        Op::LoadField(
                            elems,
                            FieldKind::Fixed,
                            u32_off(ELEMENTS_FLAGS_OFFSET),
                            Repr::Int32,
                        ),
                        None,
                    );
                    let rc_bit = self.c_i32(2);
                    let has_rc = self
                        .b
                        .emit_val(Op::BitOpI32(BitOp::And, eflags, rc_bit), None);
                    let zero = self.c_i32(0);
                    let no_rc = self.b.emit_val(Op::CmpI32(IntCmp::Eq, has_rc, zero), None);
                    let chk_old = self.b.create_block();
                    let fast_bb = self.b.create_block();
                    self.b.terminate(Terminator::Branch {
                        cond: no_rc,
                        then_target: fast_bb,
                        then_args: Vec::new(),
                        else_target: chk_old,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(chk_old);
                    let old = self.b.emit_val(Op::LoadElement(elems, idx), None);
                    let old_not_rc = self.b.emit_val(Op::TestNotRc(old), None);
                    self.b.terminate(Terminator::Branch {
                        cond: old_not_rc,
                        then_target: fast_bb,
                        then_args: Vec::new(),
                        else_target: slow_bb,
                        else_args: Vec::new(),
                    });

                    self.b.switch_to_block(fast_bb);
                    let wb = self.may_be_object(value);
                    self.b
                        .emit_void(Op::StoreElement(elems, idx, val, wb), None);
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: Vec::new(),
                    });

                    self.b.switch_to_block(slow_bb);
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, key_val, val]),
                        Some(post_fs),
                    );
                    self.b.terminate(Terminator::Jump {
                        target: merge_bb,
                        args: Vec::new(),
                    });

                    self.b.switch_to_block(merge_bb);
                    return Ok(false);
                }
                self.b.emit_void(Op::GuardDenseArray(obj), Some(fs));
                let elems = self.b.emit_val(
                    Op::LoadField(
                        obj,
                        FieldKind::Fixed,
                        u32_off(OBJECT_ELEMENTS_OFFSET),
                        Repr::Tagged,
                    ),
                    None,
                );
                self.b.emit_void(Op::GuardObject(elems), Some(fs));
                self.b
                    .emit_void(Op::GuardDenseStore(obj, elems, val), Some(fs));
                let cap = self.b.emit_val(
                    Op::LoadField(
                        elems,
                        FieldKind::Fixed,
                        u32_off(ELEMENTS_CAPACITY_OFFSET),
                        Repr::Int32,
                    ),
                    None,
                );
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, cap), Some(fs));
                let old = self.b.emit_val(Op::LoadElement(elems, idx), None);
                self.b.emit_void(Op::GuardNotHole(old), Some(fs));
                self.b.emit_void(Op::GuardNotRc(old), Some(fs));
                let wb = self.may_be_object(value);
                self.b
                    .emit_void(Op::StoreElement(elems, idx, val, wb), None);
                Ok(false)
            }
            IcPlan::Mono(MonoIc::TypedElementStore(kind)) => {
                let data = self.b.emit_val(Op::LoadTypedData(obj, kind), Some(fs));
                let len = self.emit_typed_len_i32(obj, fs);
                let idx = self.guard_unbox_i32(key, fs);
                self.b.emit_void(Op::GuardBounds(idx, len), Some(fs));
                let unboxed = match kind.repr_and_type().0 {
                    Repr::Float64 => self.guard_unbox_f64(value, fs),
                    Repr::Int32 => {
                        if self.state_ty[usize::from(value)] == TypeSet::DOUBLE {
                            let f = self.guard_unbox_f64(value, fs);
                            self.b.emit_val(Op::TruncateToInt32(f), None)
                        } else {
                            self.guard_unbox_i32(value, fs)
                        }
                    }
                    _ => return Err(BuildFailure::Unsupported),
                };
                self.b
                    .emit_void(Op::StoreTypedRaw(data, idx, unboxed, kind), None);
                Ok(false)
            }
            _ => {
                if !matches!(self.inline_frame, Some(InlineFrame::Ctor { .. }))
                    && self.cur_strict == self.outer_strict
                    && let Some(post_fs) = self.frame_state(next_pc)
                {
                    let key_val = self.reg_val(key);
                    let _ = self.b.emit_val(
                        Op::CallRuntime(RuntimeFn::SetKeyedGeneric, vec![obj, key_val, val]),
                        Some(post_fs),
                    );
                    return Ok(false);
                }
                Err(BuildFailure::Unsupported)
            }
        }
    }

    fn emit_ic_name_const(&mut self, ic_index: IndexOperand) -> Result<ValueId, BuildFailure> {
        let Some(s) = self.snap.ic_names.get(usize::from(ic_index)).cloned() else {
            return Err(BuildFailure::Unsupported);
        };
        let tv = TracedValue::from_js_value(s.clone().into());
        let raw = tv.raw();
        drop(tv);
        self.string_consts.push(s);
        Ok(self.c_val(ConstVal::Raw(raw)))
    }

    pub(super) fn emit_init_in_object_slot(
        &mut self,
        object: RegisterOperand,
        value: RegisterOperand,
        index: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let (obj, val) = (self.reg_val(object), self.reg_val(value));
        let slot_idx = u32::from(index);
        let off = fixed_slot_off(slot_idx)?;
        let wb = self.may_be_object(value);
        if !self.may_be_rc(value) {
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(());
        }
        if matches!(self.inline_frame, Some(InlineFrame::Ctor { .. })) {
            self.b.emit_void(Op::GuardNotRc(val), Some(fs));
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(());
        }
        let _ = next_pc;
        let not_rc = self.b.emit_val(Op::TestNotRc(val), None);
        let (fast_bb, slow_bb, merge_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.terminate(Terminator::Branch {
            cond: not_rc,
            then_target: fast_bb,
            then_args: Vec::new(),
            else_target: slow_bb,
            else_args: Vec::new(),
        });
        self.b.switch_to_block(fast_bb);
        self.b
            .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });
        self.b.switch_to_block(slow_bb);
        self.b.emit_void(Op::StoreFieldRc(obj, off, val), None);
        self.b.terminate(Terminator::Jump {
            target: merge_bb,
            args: Vec::new(),
        });
        self.b.switch_to_block(merge_bb);
        Ok(())
    }

    pub(super) fn emit_cold_unreached_or_needs_fb(
        &mut self,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        if self.can_soft_deopt_cold() {
            let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
            self.b.terminate(Terminator::Deopt {
                fs,
                reason: DeoptReason::GuardFail,
            });
            return Ok(true);
        }
        Err(BuildFailure::NeedsFeedback)
    }

    pub(super) fn emit_load_dynamic_slot(
        &mut self,
        obj: ValueId,
        dynamic_index: u32,
        fs: boa_mir::FsId,
    ) -> Result<ValueId, BuildFailure> {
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
        let off = dynamic_slot_off(dynamic_index)?;
        Ok(self.b.emit_val(
            Op::LoadField(slots, FieldKind::Fixed, off, Repr::Tagged),
            None,
        ))
    }

    fn emit_typed_len_i32(&mut self, obj: ValueId, fs: boa_mir::FsId) -> ValueId {
        self.b.emit_val(Op::LoadTypedLength(obj), Some(fs))
    }

    fn ic_plan(&self, slot: IndexOperand) -> IcPlan {
        self.snap
            .ic_entries
            .get(usize::from(slot))
            .cloned()
            .unwrap_or(IcPlan::Mono(MonoIc::Unsupported))
    }

    pub(super) fn may_be_object(&self, reg: RegisterOperand) -> bool {
        let idx = usize::from(reg);
        if self.perm_str_vals.contains(&self.state[idx]) {
            return false;
        }
        let ty = self.state_ty[idx];
        ty.intersects(TypeSet::OBJECT | TypeSet::STRING)
    }

    pub(super) fn may_be_rc(&self, reg: RegisterOperand) -> bool {
        let idx = usize::from(reg);
        if self.perm_str_vals.contains(&self.state[idx]) {
            return false;
        }
        let ty = self.state_ty[idx];
        ty.intersects(TypeSet::STRING | TypeSet::SYMBOL | TypeSet::BIGINT)
    }

    pub(super) fn guard_unbox_i32_val(&mut self, v: ValueId, fs: boa_mir::FsId) -> ValueId {
        self.b.emit_void(Op::GuardInt32(v), Some(fs));
        self.b.emit_val(Op::UnboxInt32(v), None)
    }

    pub(super) fn guard_unbox_f64_val(&mut self, v: ValueId, fs: boa_mir::FsId) -> ValueId {
        self.b.emit_void(Op::GuardNumber(v), Some(fs));
        self.b.emit_val(Op::UnboxFloat64(v), None)
    }
}

pub(super) fn fixed_slot_off(slot_index: u32) -> Result<u32, BuildFailure> {
    u32_off(INOBJECT_SLOTS_OFFSET)
        .checked_add(slot_index.checked_mul(8).ok_or(BuildFailure::Unsupported)?)
        .ok_or(BuildFailure::Unsupported)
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

fn dynamic_slot_off(dynamic_index: u32) -> Result<u32, BuildFailure> {
    u32_off(SLOT_ARRAY_DATA_OFFSET)
        .checked_add(
            dynamic_index
                .checked_mul(8)
                .ok_or(BuildFailure::Unsupported)?,
        )
        .ok_or(BuildFailure::Unsupported)
}
