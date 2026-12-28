//! T2 MIR lowering for property ICs, prototype loads, dense & typed arrays, lexical bindings,
//! and `this` (JIT v2 J7-2b1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod env;
mod keyed;
mod named;

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{INOBJECT_SLOTS_OFFSET, OBJECT_SLOTS_OFFSET, SLOT_ARRAY_DATA_OFFSET};
use boa_mir::{ConstVal, DeoptReason, FieldKind, Op, Repr, Terminator, TypeSet, ValueId};

use boa_core::heap::TracedValue;
use boa_core::vm::opcode::{IndexOperand, RegisterOperand};

use super::graph::{BuildFailure, GraphCtx};
use super::snapshot::{IcPlan, MonoIc, SuperSlotLoc, u32_off};

// Compile-time checks that `boa_jit_abi` / `boa_mir` string layout constants match `boa_string`.
const _: () = {
    assert!(boa_string::JS_STRING_LEN_OFFSET == boa_jit_abi::JS_STRING_LEN_OFFSET);
    assert!(boa_string::JS_STRING_KIND_OFFSET == boa_jit_abi::JS_STRING_KIND_OFFSET);
    assert!(boa_string::JS_STRING_KIND_LATIN1_SEQ == boa_jit_abi::JS_STRING_KIND_LATIN1_SEQ);
    assert!(boa_string::JS_STRING_KIND_STATIC == boa_jit_abi::JS_STRING_KIND_STATIC);
    assert!(boa_string::JS_STRING_SEQ_DATA_OFFSET == boa_jit_abi::JS_STRING_SEQ_DATA_OFFSET);
    assert!(
        boa_string::JS_STRING_STATIC_LATIN1_PTR_OFFSET
            == boa_jit_abi::JS_STRING_STATIC_LATIN1_PTR_OFFSET
    );
};

impl GraphCtx {
    pub(super) fn emit_this_load(&mut self, dst: RegisterOperand) {
        if self.frame.inline_frame.is_none() {
            self.uses_this = true;
        }
        self.set_reg(dst, self.frame.this_param, TypeSet::ANY_JS);
    }

    #[inline]
    pub(super) fn c_heap(&mut self, cell: CellPtr) -> ValueId {
        let href = self.consts.intern(cell);
        self.c_val(ConstVal::Heap(href))
    }

    pub(super) fn emit_get_function_object(
        &mut self,
        dst: RegisterOperand,
    ) -> Result<(), BuildFailure> {
        let func = self
            .frame
            .snap
            .super_meta
            .as_ref()
            .ok_or(BuildFailure::Unsupported)?
            .func;
        if self.frame.inline_frame.is_none() {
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
                .frame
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
        let ty = self.frame.state_ty[usize::from(reg)];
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
                .frame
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
                .frame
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
            self.frame.reg_known_fns[usize::from(dst)] = Some(vec![known_fn]);
        }
        Ok(false)
    }

    pub(in crate::opt) fn emit_ic_name_const(
        &mut self,
        ic_index: IndexOperand,
    ) -> Result<ValueId, BuildFailure> {
        let Some(s) = self.frame.snap.ic_names.get(usize::from(ic_index)).cloned() else {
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
        let wb = self.may_be_object(value) && !self.fresh_nursery_objs.contains(&obj);
        if !self.may_be_rc(value) {
            self.b
                .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
            return Ok(());
        }
        if self.in_inline_ctor() {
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
        self.b.br(not_rc, fast_bb, slow_bb);
        self.b.switch_to_block(fast_bb);
        self.b
            .emit_void(Op::StoreField(obj, FieldKind::Fixed, off, val, wb), None);
        self.b.jmp(merge_bb);
        self.b.switch_to_block(slow_bb);
        self.b.emit_void(Op::StoreFieldRc(obj, off, val), None);
        self.b.jmp(merge_bb);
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

    pub(super) fn ic_plan(&self, slot: IndexOperand) -> IcPlan {
        self.frame
            .snap
            .ic_entries
            .get(usize::from(slot))
            .cloned()
            .unwrap_or(IcPlan::Mono(MonoIc::Unsupported))
    }

    pub(super) fn may_be_object(&self, reg: RegisterOperand) -> bool {
        let idx = usize::from(reg);
        if self.perm_str_vals.contains(&self.frame.state[idx]) {
            return false;
        }
        let ty = self.frame.state_ty[idx];
        ty.intersects(TypeSet::OBJECT | TypeSet::STRING)
    }

    pub(super) fn may_be_rc(&self, reg: RegisterOperand) -> bool {
        let idx = usize::from(reg);
        if self.perm_str_vals.contains(&self.frame.state[idx]) {
            return false;
        }
        let ty = self.frame.state_ty[idx];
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

pub(super) fn dynamic_slot_off(dynamic_index: u32) -> Result<u32, BuildFailure> {
    u32_off(SLOT_ARRAY_DATA_OFFSET)
        .checked_add(
            dynamic_index
                .checked_mul(8)
                .ok_or(BuildFailure::Unsupported)?,
        )
        .ok_or(BuildFailure::Unsupported)
}
