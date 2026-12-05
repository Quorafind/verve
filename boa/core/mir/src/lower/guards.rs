//! Lowering of MIR guards, field/element memory operations, write barriers, and inline allocation.

use boa_jit_abi::{
    ELEMENTS_DATA_OFFSET, HOLE_BITS, OBJECT_TAG, RuntimeFn, TAG_MASK, jit_context_offsets,
};
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{F32, F64, I8, I16, I32, I64};
use cranelift_codegen::ir::{BlockArg, InstBuilder, Type, Value};

use crate::index::{FsId, HeapRef, ProtectorId, ValueId};
use crate::ir::{DeoptReason, FieldKind, Repr, TypedArrayKind};
use crate::snapshot::Dependency;

use super::{LowerError, Lowerer, OptVal, ValRes, jcx_offset, repr_to_clif};

/// Byte offset of `ObjectHeader::slots` (`Member<SlotArray>`) in an object cell.
const OBJECT_SLOTS_OFFSET: i32 = 8;
/// Byte offset of `ElementsCell` data payload (`ELEMENTS_DATA_OFFSET`).
const ELEMENTS_DATA_I32: i32 = 16;
const _: () = assert!(ELEMENTS_DATA_OFFSET == 16);

impl Lowerer<'_, '_> {
    pub(super) fn emit_guard_check(
        &mut self,
        cond: Value,
        fs: FsId,
        reason: DeoptReason,
    ) -> Result<(), LowerError> {
        let (deopt_bb, cont_bb) = (self.register_deopt(fs, reason)?, self.b.create_block());
        self.b.ins().brif(cond, cont_bb, &[], deopt_bb, &[]);
        self.b.switch_to_block(cont_bb);
        Ok(())
    }

    pub(super) fn lower_guard_tag(&mut self, val: ValueId, expected_tag: u64, fs: FsId) -> OptVal {
        let (v, mask, exp) = (
            self.clif_val(val)?,
            self.iconst64(TAG_MASK),
            self.iconst64(expected_tag),
        );
        let tag = self.b.ins().band(v, mask);
        let ok = self.b.ins().icmp(IntCC::Equal, tag, exp);
        self.emit_guard_check(ok, fs, DeoptReason::TypeMismatch)?;
        Ok(None)
    }

    /// Checks whether `val` is `Int32` or `Float64` (non-numeric tags occupy `top16 in 0x7FFA..=0x7FFF`).
    pub(super) fn lower_guard_number(&mut self, val: ValueId, fs: FsId) -> OptVal {
        let v = self.clif_val(val)?;
        let top16 = self.b.ins().ushr_imm_s(v, 48);
        let diff = self.b.ins().iadd_imm_s(top16, -0x7FFA);
        let ok = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, diff, 5);
        self.emit_guard_check(ok, fs, DeoptReason::TypeMismatch)?;
        Ok(None)
    }

    pub(super) fn lower_guard_not_hole(&mut self, val: ValueId, fs: FsId) -> OptVal {
        let (v, hole) = (self.clif_val(val)?, self.iconst64(HOLE_BITS));
        let ok = self.b.ins().icmp(IntCC::NotEqual, v, hole);
        self.emit_guard_check(ok, fs, DeoptReason::HoleCheck)?;
        Ok(None)
    }

    pub(super) fn lower_guard_bounds(&mut self, idx: ValueId, len: ValueId, fs: FsId) -> OptVal {
        let (i, l) = (self.clif_val(idx)?, self.clif_val(len)?);
        let ge0 = self
            .b
            .ins()
            .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, i, 0);
        let lt = self.b.ins().icmp(IntCC::SignedLessThan, i, l);
        let ok = self.b.ins().band(ge0, lt);
        self.emit_guard_check(ok, fs, DeoptReason::BoundsCheck)?;
        Ok(None)
    }

    pub(super) fn lower_guard_shape(
        &mut self,
        obj: ValueId,
        expected_shape: HeapRef,
        fs: FsId,
    ) -> OptVal {
        let v = self.clif_val(obj)?;
        let deopt_bb = self.register_deopt(fs, DeoptReason::ShapeMismatch)?;
        let (check_hdr, cont_bb) = (self.b.create_block(), self.b.create_block());
        let (mask, obj_tag) = (self.iconst64(TAG_MASK), self.iconst64(OBJECT_TAG));
        let tag = self.b.ins().band(v, mask);
        let is_obj = self.b.ins().icmp(IntCC::Equal, tag, obj_tag);
        self.b.ins().brif(is_obj, check_hdr, &[], deopt_bb, &[]);

        self.b.switch_to_block(check_hdr);
        let ptr = self.untag_pointer(v);
        let raw_hdr = self.load_t(I64, ptr, 0);
        let actual = self.b.ins().band_imm_s(raw_hdr, -8);
        let exp_raw = self.load_heap_ref(expected_shape)?;
        let exp = self.untag_pointer(exp_raw);
        let ok = self.b.ins().icmp(IntCC::Equal, actual, exp);
        self.b.ins().brif(ok, cont_bb, &[], deopt_bb, &[]);
        self.b.switch_to_block(cont_bb);
        Ok(None)
    }

    pub(super) fn lower_guard_function(
        &mut self,
        callee: ValueId,
        expected: HeapRef,
        fs: FsId,
    ) -> OptVal {
        let (c, exp) = (self.clif_val(callee)?, self.load_heap_ref(expected)?);
        let ok = self.b.ins().icmp(IntCC::Equal, c, exp);
        self.emit_guard_check(ok, fs, DeoptReason::GuardFail)?;
        Ok(None)
    }

    pub(super) fn lower_guard_validity(&mut self, cell: HeapRef, fs: FsId) -> OptVal {
        self.record_dependency(Dependency::Validity(cell));
        let raw_cell = self.load_heap_ref(cell)?;
        let ptr = self.untag_pointer(raw_cell);
        let deopt_bb = self.register_deopt(fs, DeoptReason::Invalidated)?;
        let (check_byte, cont_bb) = (self.b.create_block(), self.b.create_block());
        self.br_nz(ptr, check_byte, deopt_bb);

        self.b.switch_to_block(check_byte);
        let valid = self.load_t(I8, ptr, 8);
        self.br_nz(valid, cont_bb, deopt_bb);
        self.b.switch_to_block(cont_bb);
        Ok(None)
    }

    /// Lowers a protector guard via [`Dependency::Protector`] and `JitContext::code_invalidated`.
    pub(super) fn lower_guard_protector(&mut self, protector: ProtectorId, fs: FsId) -> OptVal {
        self.record_dependency(Dependency::Protector(protector));
        self.emit_invalidation_check(fs)?;
        Ok(None)
    }

    pub(super) fn lower_load_field(
        &mut self,
        obj: ValueId,
        kind: FieldKind,
        offset: u32,
        repr: Repr,
    ) -> ValRes {
        let base = self.field_base(self.clif_val(obj)?, kind);
        let (addr, imm) = self.offset_addr(base, offset);
        Ok(self.load_t(repr_to_clif(repr, self.ptr_ty), addr, imm))
    }
    pub(super) fn lower_store_field(
        &mut self,
        obj: ValueId,
        kind: FieldKind,
        offset: u32,
        val: ValueId,
        barrier: bool,
    ) -> OptVal {
        let (owner, stored) = (self.clif_val(obj)?, self.clif_val(val)?);
        let base = self.field_base(owner, kind);
        let (addr, imm) = self.offset_addr(base, offset);
        self.store_wb(owner, stored, addr, imm, barrier);
        Ok(None)
    }
    pub(super) fn lower_load_element(&mut self, obj: ValueId, idx: ValueId) -> ValRes {
        let addr = self.element_addr(obj, idx, 3)?;
        Ok(self.load_t(I64, addr, ELEMENTS_DATA_I32))
    }
    pub(super) fn lower_store_element(
        &mut self,
        obj: ValueId,
        idx: ValueId,
        val: ValueId,
        barrier: bool,
    ) -> OptVal {
        let (owner, stored, addr) = (
            self.clif_val(obj)?,
            self.clif_val(val)?,
            self.element_addr(obj, idx, 3)?,
        );
        self.store_wb(owner, stored, addr, ELEMENTS_DATA_I32, barrier);
        Ok(None)
    }
    fn store_wb(&mut self, owner: Value, val: Value, addr: Value, imm: i32, wb: bool) {
        self.store_t(val, addr, imm);
        if wb {
            self.emit_write_barrier(owner, val);
        }
    }
    pub(super) fn lower_load_typed_element(
        &mut self,
        obj: ValueId,
        idx: ValueId,
        kind: TypedArrayKind,
    ) -> ValRes {
        let (shift, raw_ty) = typed_elem_layout(kind);
        let addr = self.element_addr(obj, idx, shift)?;
        let raw = self.load_t(raw_ty, addr, 0);
        Ok(match kind {
            TypedArrayKind::Int8 | TypedArrayKind::Int16 => self.b.ins().sextend(I32, raw),
            TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped | TypedArrayKind::Uint16 => {
                self.b.ins().uextend(I32, raw)
            }
            TypedArrayKind::Uint32 => self.b.ins().fcvt_from_uint(F64, raw),
            TypedArrayKind::Float32 => self.b.ins().fpromote(F64, raw),
            TypedArrayKind::Int32
            | TypedArrayKind::Float64
            | TypedArrayKind::BigInt64
            | TypedArrayKind::BigUint64 => raw,
        })
    }
    pub(super) fn lower_store_typed_element(
        &mut self,
        obj: ValueId,
        idx: ValueId,
        val: ValueId,
        kind: TypedArrayKind,
    ) -> OptVal {
        let (shift, _) = typed_elem_layout(kind);
        let addr = self.element_addr(obj, idx, shift)?;
        let v = self.clif_val(val)?;
        let to_store = match kind {
            TypedArrayKind::Int8 | TypedArrayKind::Uint8 => self.b.ins().ireduce(I8, v),
            TypedArrayKind::Uint8Clamped => {
                let (zero, max) = (self.b.ins().iconst(I32, 0), self.b.ins().iconst(I32, 255));
                let lo = self.b.ins().smax(v, zero);
                let clamped = self.b.ins().smin(lo, max);
                self.b.ins().ireduce(I8, clamped)
            }
            TypedArrayKind::Int16 | TypedArrayKind::Uint16 => self.b.ins().ireduce(I16, v),
            TypedArrayKind::Int32
            | TypedArrayKind::Float64
            | TypedArrayKind::BigInt64
            | TypedArrayKind::BigUint64 => v,
            TypedArrayKind::Uint32 => self.b.ins().fcvt_to_uint_sat(I32, v),
            TypedArrayKind::Float32 => self.b.ins().fdemote(F32, v),
        };
        self.store_t(to_store, addr, 0);
        Ok(None)
    }

    pub(super) fn lower_allocate(&mut self, shape: HeapRef, words: u16, fs: FsId) -> ValRes {
        let bytes = i64::from(words.max(1)) * 8;
        let cursor = self.load_jcx_ptr(jit_context_offsets::CURSOR);
        let limit = self.load_jcx_ptr(jit_context_offsets::LIMIT);
        let next = self.b.ins().iadd_imm_s(cursor, bytes);
        let ok1 = self
            .b
            .ins()
            .icmp(IntCC::UnsignedGreaterThanOrEqual, next, cursor);
        let ok2 = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, next, limit);
        let fast_ok = self.b.ins().band(ok1, ok2);

        let (fast_bb, slow_bb, done_bb) = (
            self.b.create_block(),
            self.cold_block(),
            self.b.create_block(),
        );
        self.b.append_block_param(done_bb, I64);
        self.b.ins().brif(fast_ok, fast_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(fast_bb);
        self.store_t(next, self.jcx, jcx_offset(jit_context_offsets::CURSOR));
        let shape_word = self.load_heap_ref(shape)?;
        self.store_t(shape_word, cursor, 0);
        let tag = self.iconst64(OBJECT_TAG);
        let tagged = self.b.ins().bor(cursor, tag);
        self.b.ins().jump(done_bb, &[BlockArg::Value(tagged)]);

        self.b.switch_to_block(slow_bb);
        let bytes_arg = self.b.ins().iconst(I64, bytes);
        let slow_res = self.emit_runtime_call_raw(RuntimeFn::AllocSlow, &[bytes_arg], fs)?;
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    fn field_base(&mut self, obj: Value, kind: FieldKind) -> Value {
        let ptr = self.untag_pointer(obj);
        match kind {
            FieldKind::Fixed | FieldKind::Context => ptr,
            FieldKind::Dynamic => {
                let slots = self.load_t(I64, ptr, OBJECT_SLOTS_OFFSET);
                self.untag_pointer(slots)
            }
        }
    }

    fn offset_addr(&mut self, base: Value, offset: u32) -> (Value, i32) {
        if let Ok(imm) = i32::try_from(offset) {
            (base, imm)
        } else {
            let off_val = self.b.ins().iconst(I64, i64::from(offset));
            (self.b.ins().iadd(base, off_val), 0)
        }
    }

    fn element_addr(&mut self, obj: ValueId, idx: ValueId, shift: i64) -> ValRes {
        let base = self.untag_pointer(self.clif_val(obj)?);
        let idx_val = self.clif_val(idx)?;
        let idx64 = self.b.ins().sextend(I64, idx_val);
        let off = if shift == 0 {
            idx64
        } else {
            self.b.ins().ishl_imm_s(idx64, shift)
        };
        Ok(self.b.ins().iadd(base, off))
    }
}

const fn typed_elem_layout(kind: TypedArrayKind) -> (i64, Type) {
    match kind {
        TypedArrayKind::Int8 | TypedArrayKind::Uint8 | TypedArrayKind::Uint8Clamped => (0, I8),
        TypedArrayKind::Int16 | TypedArrayKind::Uint16 => (1, I16),
        TypedArrayKind::Int32 | TypedArrayKind::Uint32 => (2, I32),
        TypedArrayKind::Float32 => (2, F32),
        TypedArrayKind::Float64 => (3, F64),
        TypedArrayKind::BigInt64 | TypedArrayKind::BigUint64 => (3, I64),
    }
}
