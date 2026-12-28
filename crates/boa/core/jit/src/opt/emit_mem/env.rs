//! T2 MIR lowering for lexical environment and global name lookups/stores.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::RawValue;
use boa_jit_abi::{CONTEXT_PARENT_OFFSET, CONTEXT_SLOTS_OFFSET, RuntimeFn};
use boa_mir::{ConstVal, DeoptReason, FieldKind, Op, Repr, TypeSet, ValueId};

use boa_core::vm::opcode::{IndexOperand, RegisterOperand};

use crate::opt::graph::{BuildFailure, GraphCtx};
use crate::opt::snapshot::{
    BindingMeta, GlobalConstVal, IcPlan, MonoIc, raw_const_type_set, u32_off,
};

impl GraphCtx {
    pub(in crate::opt) fn emit_get_name(
        &mut self,
        dst: RegisterOperand,
        binding_index: IndexOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let meta = self
            .frame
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
                self.uses_non_stack_env = true;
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
                self.uses_non_stack_env = true;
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
                if parent_hops > 0 {
                    self.uses_parent_env = true;
                }
                if self.frame.inline_frame.is_none() {
                    if let Some(prev) = self.frame.env_stack_idx
                        && prev != env_idx
                    {
                        return Err(BuildFailure::Unsupported);
                    }
                    self.frame.env_stack_idx = Some(env_idx);
                }
                let env_val = self.load_env_at_hops(parent_hops, fs);
                self.emit_guard_fn(env_val, expected_ctx, fs);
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
                if parent_hops > 0 {
                    self.uses_parent_env = true;
                }
                if self.frame.inline_frame.is_none() {
                    if let Some(prev) = self.frame.env_stack_idx
                        && prev != env_idx
                    {
                        return Err(BuildFailure::Unsupported);
                    }
                    self.frame.env_stack_idx = Some(env_idx);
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
        let mut cur = self.frame.env_param;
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

    pub(in crate::opt) fn emit_set_name(
        &mut self,
        src: RegisterOperand,
        binding_index: IndexOperand,
        pc: u32,
    ) -> Result<(), BuildFailure> {
        self.is_pure_read_only = false;
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        let meta = self
            .frame
            .snap
            .bindings
            .get(usize::from(binding_index))
            .copied()
            .unwrap_or(BindingMeta::Other);
        if let BindingMeta::GlobalDeclarative(slot_idx) = meta {
            self.uses_env_chain = true;
            self.uses_non_stack_env = true;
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
        let val_ty = self.frame.state_ty[usize::from(src)];
        // `FunctionEnvironment` may participate in `StackConst` folding for never-mutated `Object`
        // slots; allow arbitrary-type writes once the target `ContextCell` slot is already marked
        // mutated (guarded by `env_val === expected_ctx`), otherwise restrict to scalar/string writes.
        let use_mutated_ctx_guard = !is_lexical
            && (mutated_ctx.is_some()
                || !matches!(
                    val_ty,
                    TypeSet::INT32 | TypeSet::DOUBLE | TypeSet::BOOL | TypeSet::STRING
                ));
        if use_mutated_ctx_guard && mutated_ctx.is_none() {
            return Err(BuildFailure::Unsupported);
        }
        self.uses_env_chain = true;
        if parent_hops > 0 {
            self.uses_parent_env = true;
        }
        if self.frame.inline_frame.is_none() {
            if let Some(prev) = self.frame.env_stack_idx
                && prev != env_idx
            {
                return Err(BuildFailure::Unsupported);
            }
            self.frame.env_stack_idx = Some(env_idx);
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
                    self.b.br(is_t, ok_bb, chk_f_bb);
                    self.b.switch_to_block(chk_f_bb);
                    let is_f = self.b.emit_val(Op::CmpTaggedIdentity(old, f), None);
                    self.emit_deopt_if_false(is_f, fs, DeoptReason::GuardFail);
                    self.b.jmp(ok_bb);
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

    pub(in crate::opt) fn emit_get_name_global(
        &mut self,
        dst: RegisterOperand,
        binding_index: IndexOperand,
        ic_index: IndexOperand,
        slot: IndexOperand,
        pc: u32,
    ) -> Result<bool, BuildFailure> {
        self.uses_env_chain = true;
        self.uses_non_stack_env = true;
        let g_ref = self.consts.intern(self.frame.snap.global_object);
        let obj = self.c_val(ConstVal::Heap(g_ref));
        if matches!(
            self.ic_plan(slot),
            IcPlan::Mono(
                MonoIc::OwnFixedLoad { .. }
                    | MonoIc::OwnDynamicLoad { .. }
                    | MonoIc::ProtoLoad { .. }
            ) | IcPlan::Poly(_)
                | IcPlan::MegaPoly(_)
        ) {
            return self.emit_get_named_from_val(dst, obj, slot, pc, None, None);
        }
        // Dictionary-mode global object fast path guarded by `(shape, dict_cell, version)` plus
        // entry check on unpoisoned global declarative environment length.
        let is_global_binding = matches!(
            self.frame.snap.bindings.get(usize::from(binding_index)),
            Some(BindingMeta::Other)
        );
        let (Some(gslot), Some(env_len)) = (
            self.frame
                .snap
                .global_dict_slots
                .get(usize::from(ic_index))
                .copied()
                .flatten(),
            self.frame.snap.global_env_len,
        ) else {
            return self.emit_cold_unreached_or_needs_fb(pc);
        };
        if !is_global_binding {
            return Err(BuildFailure::Unsupported);
        }
        let fs = self.frame_state(pc).ok_or(BuildFailure::Unsupported)?;
        if let Some(validity) = self.frame.snap.global_env_validity {
            let validity_ref = self.consts.intern(validity);
            self.b.emit_void(Op::GuardValidity(validity_ref), Some(fs));
        } else {
            self.global_env_len = Some(env_len);
        }
        let val = self.emit_dict_slot_load(obj, gslot, fs);
        self.set_reg(dst, val, TypeSet::ANY_JS);
        Ok(false)
    }
}
