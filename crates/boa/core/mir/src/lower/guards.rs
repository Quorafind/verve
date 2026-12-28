//! Lowering of MIR guards, field/element memory operations, write barriers, and inline allocation.

use boa_jit_abi::{
    ARRAY_BUFFER_DATA_OFFSET, ARRAY_BUFFER_FLAG_DETACHED, ARRAY_BUFFER_FLAG_RESIZABLE,
    ARRAY_BUFFER_FLAGS_OFFSET, ARRAY_FLAGS_OFFSET, BIGINT_TAG, BOOLEAN_TAG, ELEMENTS_DATA_OFFSET,
    ELEMENTS_FLAGS_OFFSET, HEAP_SHAPE_BIT, HEAP_STRING_TAG, HOLE_BITS, InstanceType,
    JS_STRING_LEN_OFFSET, NULL_BITS, OBJECT_ELEMENTS_OFFSET, OBJECT_FLAGS_OFFSET,
    OBJECT_HASH_OFFSET, OBJECT_TAG, ObjectFlags, SHAPE_ELEMENTS_KIND_OFFSET,
    SHAPE_INSTANCE_TYPE_OFFSET, STRING_CELL_LEN_OFFSET, STRING_TAG, SYMBOL_TAG, TAG_MASK,
    TYPED_ARRAY_ARRAY_LENGTH_OFFSET, TYPED_ARRAY_BUFFER_OFFSET, TYPED_ARRAY_BYTE_OFFSET_OFFSET,
    TYPED_ARRAY_FLAGS_OFFSET, TYPED_ARRAY_KIND_OFFSET, UNDEFINED_BITS, jit_context_offsets,
};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Ieee64;
use cranelift_codegen::ir::types::{F32, F64, I8, I16, I32, I64};
use cranelift_codegen::ir::{BlockArg, InstBuilder, MemFlagsData, Type, Value};

use crate::index::{FsId, HeapRef, ProtectorId, ValueId};
use crate::ir::{
    ConstVal, Def, DeoptReason, FieldKind, IntrinsicOp, JsTypeTag, ObjKindTest, Op, Repr,
    TypedArrayKind,
};
use crate::snapshot::Dependency;

use super::{LowerError, Lowerer, OptVal, ValRes, jcx_offset, repr_to_clif};

/// Byte offset of `ObjectHeader::slots` (`Member<SlotArray>`) in an object cell.
const OBJECT_SLOTS_OFFSET: i32 = 8;
/// Byte offset of `ShapeCell::prototype` (`Cell<RawValue>`) verified in `shape/v2.rs`.
const SHAPE_PROTOTYPE_OFFSET: i32 = 16;
/// Byte offset of `ElementsCell` data payload (`ELEMENTS_DATA_OFFSET`).
const ELEMENTS_DATA_I32: i32 = 16;
const _: () = assert!(ELEMENTS_DATA_OFFSET == 16);
const FORBIDDEN_STORE_FLAGS: i64 = (ObjectFlags::NOT_EXTENSIBLE.bits()
    | ObjectFlags::IS_PROTOTYPE.bits()
    | ObjectFlags::WATCHED.bits()) as i64;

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

    /// Checks whether `top16` represents an IEEE-754 `Float64` or `Int32` (non-numeric tags occupy
    /// `0x7FF7` (`HeapString`) and `0x7FFA..=0x7FFF`).
    fn is_number_top16(&mut self, top16: Value) -> Value {
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        let diff = self.b.ins().iadd_imm_s(top16, -0x7FFA);
        let not_high = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, diff, 5);
        let not_hs = self.b.ins().icmp_imm_s(IntCC::NotEqual, top16, hs_hi);
        self.b.ins().band(not_high, not_hs)
    }

    /// Checks whether `val` is any string (`STRING_TAG` or `HEAP_STRING_TAG`).
    pub(super) fn lower_guard_string(&mut self, val: ValueId, fs: FsId) -> OptVal {
        let v = self.clif_val(val)?;
        let top16 = self.b.ins().ushr_imm_s(v, 48);
        #[allow(clippy::cast_possible_truncation)]
        let (str_hi, hs_hi) = (
            i64::from((STRING_TAG >> 48) as u16),
            i64::from((HEAP_STRING_TAG >> 48) as u16),
        );
        let is_ext = self.b.ins().icmp_imm_s(IntCC::Equal, top16, str_hi);
        let is_heap = self.b.ins().icmp_imm_s(IntCC::Equal, top16, hs_hi);
        let ok = self.b.ins().bor(is_ext, is_heap);
        self.emit_guard_check(ok, fs, DeoptReason::TypeMismatch)?;
        Ok(None)
    }

    /// Checks whether `val` is `Int32` or `Float64`.
    pub(super) fn lower_guard_number(&mut self, val: ValueId, fs: FsId) -> OptVal {
        let v = self.clif_val(val)?;
        let top16 = self.b.ins().ushr_imm_s(v, 48);
        let ok = self.is_number_top16(top16);
        self.emit_guard_check(ok, fs, DeoptReason::TypeMismatch)?;
        Ok(None)
    }

    pub(super) fn lower_guard_not_hole(&mut self, val: ValueId, fs: FsId) -> OptVal {
        let (v, hole) = (self.clif_val(val)?, self.iconst64(HOLE_BITS));
        let ok = self.b.ins().icmp(IntCC::NotEqual, v, hole);
        self.emit_guard_check(ok, fs, DeoptReason::HoleCheck)?;
        Ok(None)
    }

    /// Checks that `val` is not an external refcounted leaf (`String`/`Symbol`/`BigInt` = `0x7FFD..=0x7FFF`).
    pub(super) fn lower_test_not_rc(&mut self, val: ValueId) -> ValRes {
        let v = self.clif_val(val)?;
        let top16 = self.b.ins().ushr_imm_s(v, 48);
        let diff = self.b.ins().iadd_imm_s(top16, -0x7FFD);
        Ok(self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, diff, 2))
    }

    /// Checks that `val` is not an external refcounted leaf (`String`/`Symbol`/`BigInt` = `0x7FFD..=0x7FFF`).
    pub(super) fn lower_guard_not_rc(&mut self, val: ValueId, fs: FsId) -> OptVal {
        let ok = self.lower_test_not_rc(val)?;
        self.emit_guard_check(ok, fs, DeoptReason::TypeMismatch)?;
        Ok(None)
    }

    /// Branchless NaN-box tag predicate returning `I8` (`0` or `1`).
    pub(super) fn lower_test_type_tag(&mut self, val: ValueId, tag: JsTypeTag) -> ValRes {
        let v = self.clif_val(val)?;
        if matches!(tag, JsTypeTag::Undefined) {
            let undef = self.iconst64(UNDEFINED_BITS);
            return Ok(self.b.ins().icmp(IntCC::Equal, v, undef));
        }
        let top16 = self.b.ins().ushr_imm_s(v, 48);
        #[allow(clippy::cast_possible_truncation)]
        let hi = |t: u64| i64::from((t >> 48) as u16);
        Ok(match tag {
            JsTypeTag::Number => self.is_number_top16(top16),
            JsTypeTag::String => {
                let is_ext = self.b.ins().icmp_imm_s(IntCC::Equal, top16, hi(STRING_TAG));
                let is_heap = self
                    .b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, top16, hi(HEAP_STRING_TAG));
                self.b.ins().bor(is_ext, is_heap)
            }
            JsTypeTag::Boolean => self
                .b
                .ins()
                .icmp_imm_s(IntCC::Equal, top16, hi(BOOLEAN_TAG)),
            JsTypeTag::Symbol => self.b.ins().icmp_imm_s(IntCC::Equal, top16, hi(SYMBOL_TAG)),
            JsTypeTag::BigInt => self.b.ins().icmp_imm_s(IntCC::Equal, top16, hi(BIGINT_TAG)),
            JsTypeTag::Undefined => unreachable!(),
        })
    }

    /// Tests a value's object `InstanceType`, returning `I32`: `0` (false), `1` (true), or
    /// `2` (encountered `Proxy`/`Host`/`Boxed` object requiring runtime fallback).
    pub(super) fn lower_test_obj_kind(&mut self, val: ValueId, kind: ObjKindTest) -> ValRes {
        let v = self.clif_val(val)?;
        let (chk_shape, non_obj_bb, done_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.append_block_param(done_bb, I32);
        let is_obj = self.is_object_tag(v);
        self.b.ins().brif(is_obj, chk_shape, &[], non_obj_bb, &[]);

        self.b.switch_to_block(chk_shape);
        let ptr = self.untag_pointer(v);
        let raw_hdr = self.load_t(I64, ptr, 0);
        let shape = self.b.ins().band_imm_s(raw_hdr, -8);
        let itype = self.load_t(I8, shape, jcx_offset(SHAPE_INSTANCE_TYPE_OFFSET));
        let is_slow = self.b.ins().icmp_imm_s(
            IntCC::UnsignedGreaterThanOrEqual,
            itype,
            i64::from(InstanceType::Proxy as u8),
        );
        let zero = self.b.ins().iconst(I32, 0);
        let one = self.b.ins().iconst(I32, 1);
        let two = self.b.ins().iconst(I32, 2);
        let fast = match kind {
            ObjKindTest::TypeOfObject | ObjKindTest::TypeOfFunction => {
                let is_fn = self.b.ins().icmp_imm_s(
                    IntCC::Equal,
                    itype,
                    i64::from(InstanceType::Function as u8),
                );
                let is_bound = self.b.ins().icmp_imm_s(
                    IntCC::Equal,
                    itype,
                    i64::from(InstanceType::BoundFunction as u8),
                );
                let callable = self.b.ins().bor(is_fn, is_bound);
                if matches!(kind, ObjKindTest::TypeOfFunction) {
                    self.b.ins().select(callable, one, zero)
                } else {
                    self.b.ins().select(callable, zero, one)
                }
            }
            ObjKindTest::TypeOfUndefined => zero,
            ObjKindTest::IsArray => {
                let is_arr = self.b.ins().icmp_imm_s(
                    IntCC::Equal,
                    itype,
                    i64::from(InstanceType::Array as u8),
                );
                self.b.ins().select(is_arr, one, zero)
            }
        };
        let obj_res = self.b.ins().select(is_slow, two, fast);
        self.b.ins().jump(done_bb, &[BlockArg::Value(obj_res)]);

        self.b.switch_to_block(non_obj_bb);
        let non_obj_res = match kind {
            ObjKindTest::TypeOfObject => {
                let null_c = self.iconst64(NULL_BITS);
                let is_null = self.b.ins().icmp(IntCC::Equal, v, null_c);
                let z = self.b.ins().iconst(I32, 0);
                let o = self.b.ins().iconst(I32, 1);
                self.b.ins().select(is_null, o, z)
            }
            ObjKindTest::TypeOfUndefined => {
                let undef_c = self.iconst64(UNDEFINED_BITS);
                let is_undef = self.b.ins().icmp(IntCC::Equal, v, undef_c);
                let z = self.b.ins().iconst(I32, 0);
                let o = self.b.ins().iconst(I32, 1);
                self.b.ins().select(is_undef, o, z)
            }
            ObjKindTest::TypeOfFunction | ObjKindTest::IsArray => self.b.ins().iconst(I32, 0),
        };
        self.b.ins().jump(done_bb, &[BlockArg::Value(non_obj_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    pub(super) fn lower_test_dense_array(&mut self, obj: ValueId, proto_ref: HeapRef) -> ValRes {
        let v = self.clif_val(obj)?;
        let expected_proto = self.load_heap_ref(proto_ref)?;
        let (chk_shape, false_bb, done_bb) = (
            self.b.create_block(),
            self.cold_block(),
            self.b.create_block(),
        );
        self.b.append_block_param(done_bb, I8);
        let is_obj = self.is_object_tag(v);
        self.b.ins().brif(is_obj, chk_shape, &[], false_bb, &[]);

        self.b.switch_to_block(chk_shape);
        let ptr = self.untag_pointer(v);
        let raw_hdr = self.load_t(I64, ptr, 0);
        let shape = self.b.ins().band_imm_s(raw_hdr, -8);
        let itype = self.load_t(I8, shape, jcx_offset(SHAPE_INSTANCE_TYPE_OFFSET));
        let is_arr =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, itype, i64::from(InstanceType::Array as u8));
        let ekind = self.load_t(I8, shape, jcx_offset(SHAPE_ELEMENTS_KIND_OFFSET));
        let ekind32 = self.b.ins().uextend(I32, ekind);
        let shifted = self.b.ins().iadd_imm_s(ekind32, -1);
        let is_dense = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, shifted, 5);
        let proto = self.load_t(I64, shape, SHAPE_PROTOTYPE_OFFSET);
        let proto_ok = self.b.ins().icmp(IntCC::Equal, proto, expected_proto);
        let ok1 = self.b.ins().band(is_arr, is_dense);
        let ok = self.b.ins().band(ok1, proto_ok);
        self.b.ins().jump(done_bb, &[BlockArg::Value(ok)]);

        self.b.switch_to_block(false_bb);
        let z = self.b.ins().iconst(I8, 0);
        self.b.ins().jump(done_bb, &[BlockArg::Value(z)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    /// Branchless single-block dense store compatibility test specialized by static `val` type.
    fn compute_dense_store_ok(
        &mut self,
        obj: ValueId,
        elems: ValueId,
        val: ValueId,
        check_len_writable: bool,
    ) -> ValRes {
        let (ov, ev, vv) = (
            self.clif_val(obj)?,
            self.clif_val(elems)?,
            self.clif_val(val)?,
        );
        let (optr, eptr) = (self.untag_pointer(ov), self.untag_pointer(ev));
        let oflags = self.load_t(I32, optr, jcx_offset(OBJECT_FLAGS_OFFSET));
        let eflags = self.load_t(I32, eptr, jcx_offset(ELEMENTS_FLAGS_OFFSET));
        let bad_o = self.b.ins().band_imm_s(oflags, FORBIDDEN_STORE_FLAGS);
        let bad_e = self.b.ins().band_imm_s(eflags, 1);
        let bad_any = self.b.ins().bor(bad_o, bad_e);
        let mut ok = self.b.ins().icmp_imm_s(IntCC::Equal, bad_any, 0);
        if check_len_writable {
            let aflags = self.load_t(I32, optr, jcx_offset(ARRAY_FLAGS_OFFSET));
            let len_writable = self.b.ins().band_imm_s(aflags, 1);
            let len_ok = self.b.ins().icmp_imm_s(IntCC::NotEqual, len_writable, 0);
            ok = self.b.ins().band(ok, len_ok);
        }
        let val_ty = self.func.values[val].ty;
        if val_ty == crate::ir::TypeSet::INT32 {
            // `Int32` fits in every dense `ElementsKind` (`1..=6`) and is never an RC leaf.
            return Ok(ok);
        }
        let raw_hdr = self.load_t(I64, optr, 0);
        let shape = self.b.ins().band_imm_s(raw_hdr, -8);
        let ek_raw = self.load_t(I8, shape, jcx_offset(SHAPE_ELEMENTS_KIND_OFFSET));
        let ek = self.b.ins().uextend(I32, ek_raw);
        let k = self.b.ins().iadd_imm_s(ek, -1);
        if val_ty == crate::ir::TypeSet::DOUBLE {
            let accepts_num = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, k, 2);
            return Ok(self.b.ins().band(ok, accepts_num));
        }
        if !val_ty.is_empty()
            && !val_ty.intersects(
                crate::ir::TypeSet::INT32
                    | crate::ir::TypeSet::DOUBLE
                    | crate::ir::TypeSet::STRING
                    | crate::ir::TypeSet::SYMBOL
                    | crate::ir::TypeSet::BIGINT,
            )
        {
            // Known non-number, non-RC value (`Object`/`Bool`/`Null`/`Undefined`): needs `PackedAny`/`HoleyAny`.
            let is_tagged = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, k, 4);
            return Ok(self.b.ins().band(ok, is_tagged));
        }
        let top16 = self.b.ins().ushr_imm_s(vv, 48);
        let rc_diff = self.b.ins().iadd_imm_s(top16, -0x7FFD);
        let not_rc = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThan, rc_diff, 2);
        let is_tagged = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, k, 4);
        let is_double = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, k, 2);
        let is_num = self.is_number_top16(top16);
        let is_i32 = self.b.ins().icmp_imm_s(IntCC::Equal, top16, 0x7FF9);
        let double_ok = self.b.ins().band(is_double, is_num);
        let kind_ok1 = self.b.ins().bor(is_tagged, double_ok);
        let kind_ok = self.b.ins().bor(kind_ok1, is_i32);
        let ok1 = self.b.ins().band(ok, not_rc);
        Ok(self.b.ins().band(ok1, kind_ok))
    }

    pub(super) fn lower_test_dense_store(
        &mut self,
        obj: ValueId,
        elems: ValueId,
        val: ValueId,
    ) -> ValRes {
        self.compute_dense_store_ok(obj, elems, val, true)
    }

    pub(super) fn lower_guard_dense_array(&mut self, obj: ValueId, fs: FsId) -> OptVal {
        let v = self.clif_val(obj)?;
        let deopt_bb = self.register_deopt(fs, DeoptReason::ShapeMismatch)?;
        let (chk_shape, cont_bb) = (self.b.create_block(), self.b.create_block());
        let is_obj = self.is_object_tag(v);
        self.b.ins().brif(is_obj, chk_shape, &[], deopt_bb, &[]);

        self.b.switch_to_block(chk_shape);
        let ptr = self.untag_pointer(v);
        let raw_hdr = self.load_t(I64, ptr, 0);
        let shape = self.b.ins().band_imm_s(raw_hdr, -8);
        let itype = self.load_t(I8, shape, jcx_offset(SHAPE_INSTANCE_TYPE_OFFSET));
        let is_arr =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, itype, i64::from(InstanceType::Array as u8));
        let ekind = self.load_t(I8, shape, jcx_offset(SHAPE_ELEMENTS_KIND_OFFSET));
        let ekind32 = self.b.ins().uextend(I32, ekind);
        let is_dense = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, ekind32, 6);
        let ok = self.b.ins().band(is_arr, is_dense);
        self.b.ins().brif(ok, cont_bb, &[], deopt_bb, &[]);
        self.b.switch_to_block(cont_bb);
        Ok(None)
    }

    pub(super) fn lower_guard_dense_store(
        &mut self,
        obj: ValueId,
        elems: ValueId,
        val: ValueId,
        fs: FsId,
    ) -> OptVal {
        let ok = self.compute_dense_store_ok(obj, elems, val, false)?;
        self.emit_guard_check(ok, fs, DeoptReason::GuardFail)?;
        Ok(None)
    }

    pub(super) fn lower_load_typed_data(
        &mut self,
        obj: ValueId,
        kind: TypedArrayKind,
        fs: FsId,
    ) -> ValRes {
        let v = self.clif_val(obj)?;
        let deopt_bb = self.register_deopt(fs, DeoptReason::ShapeMismatch)?;
        let (chk_ta, chk_buf, cont_bb) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let is_obj = self.is_object_tag(v);
        self.b.ins().brif(is_obj, chk_ta, &[], deopt_bb, &[]);

        self.b.switch_to_block(chk_ta);
        let ptr = self.untag_pointer(v);
        let raw_hdr = self.load_t(I64, ptr, 0);
        let shape = self.b.ins().band_imm_s(raw_hdr, -8);
        let itype = self.load_t(I8, shape, jcx_offset(SHAPE_INSTANCE_TYPE_OFFSET));
        let is_ta = self.b.ins().icmp_imm_s(
            IntCC::Equal,
            itype,
            i64::from(InstanceType::TypedArray as u8),
        );
        let kbyte = self.load_t(I8, ptr, jcx_offset(TYPED_ARRAY_KIND_OFFSET));
        let is_kind = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, kbyte, i64::from(kind.abi_tag()));
        let tflags = self.load_t(I8, ptr, jcx_offset(TYPED_ARRAY_FLAGS_OFFSET));
        let plain_flags = self.b.ins().icmp_imm_s(IntCC::Equal, tflags, 0);
        let buf_raw = self.load_t(I64, ptr, jcx_offset(TYPED_ARRAY_BUFFER_OFFSET));
        let buf_is_obj = self.is_object_tag(buf_raw);
        let ok1 = self.b.ins().band(is_ta, is_kind);
        let ok2 = self.b.ins().band(plain_flags, buf_is_obj);
        let ta_ok = self.b.ins().band(ok1, ok2);
        self.b.ins().brif(ta_ok, chk_buf, &[], deopt_bb, &[]);

        self.b.switch_to_block(chk_buf);
        let buf_ptr = self.untag_pointer(buf_raw);
        let ab_flags = self.load_t(I32, buf_ptr, jcx_offset(ARRAY_BUFFER_FLAGS_OFFSET));
        let bad_buf = self.b.ins().band_imm_s(
            ab_flags,
            i64::from(ARRAY_BUFFER_FLAG_DETACHED | ARRAY_BUFFER_FLAG_RESIZABLE),
        );
        let live_buf = self.b.ins().icmp_imm_s(IntCC::Equal, bad_buf, 0);
        self.b.ins().brif(live_buf, cont_bb, &[], deopt_bb, &[]);

        self.b.switch_to_block(cont_bb);
        let data_ptr = self.load_t(self.ptr_ty, buf_ptr, jcx_offset(ARRAY_BUFFER_DATA_OFFSET));
        let byte_off = self.load_t(I64, ptr, jcx_offset(TYPED_ARRAY_BYTE_OFFSET_OFFSET));
        Ok(self.b.ins().iadd(data_ptr, byte_off))
    }

    pub(super) fn lower_load_typed_length(&mut self, obj: ValueId, fs: FsId) -> ValRes {
        let ptr = self.untag_pointer(self.clif_val(obj)?);
        let len64 = self.load_t(I64, ptr, jcx_offset(TYPED_ARRAY_ARRAY_LENGTH_OFFSET));
        let max_i32 = self.iconst64(i32::MAX as u64);
        let fits = self
            .b
            .ins()
            .icmp(IntCC::UnsignedLessThanOrEqual, len64, max_i32);
        self.emit_guard_check(fits, fs, DeoptReason::Overflow)?;
        Ok(self.b.ins().ireduce(I32, len64))
    }

    pub(super) fn is_object_tag(&mut self, v: Value) -> Value {
        let top16 = self.b.ins().ushr_imm_s(v, 48);
        #[allow(clippy::cast_possible_truncation)]
        let tag_hi = i64::from((OBJECT_TAG >> 48) as u16);
        self.b.ins().icmp_imm_s(IntCC::Equal, top16, tag_hi)
    }

    pub(super) fn is_gc_cell_tag(&mut self, v: Value) -> Value {
        let top16 = self.b.ins().ushr_imm_s(v, 48);
        #[allow(clippy::cast_possible_truncation)]
        let (obj_hi, hs_hi) = (
            i64::from((OBJECT_TAG >> 48) as u16),
            i64::from((HEAP_STRING_TAG >> 48) as u16),
        );
        let is_obj = self.b.ins().icmp_imm_s(IntCC::Equal, top16, obj_hi);
        let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, top16, hs_hi);
        self.b.ins().bor(is_obj, is_hs)
    }

    pub(super) fn lower_guard_bounds(&mut self, idx: ValueId, len: ValueId, fs: FsId) -> OptVal {
        let (i, l) = (self.clif_val(idx)?, self.clif_val(len)?);
        let len_non_neg = matches!(
            self.func.values[len].def,
            Def::Inst(iid)
                if matches!(
                    self.func.insts[iid].op,
                    Op::Intrinsic(IntrinsicOp::ArrayLength(_) | IntrinsicOp::StringLength(_))
                        | Op::LoadTypedLength(_)
                ) || matches!(self.func.insts[iid].op, Op::Const(ConstVal::Int32(k)) if k >= 0)
        );
        let ok = if len_non_neg {
            self.b.ins().icmp(IntCC::UnsignedLessThan, i, l)
        } else {
            let ge0 = self
                .b
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, i, 0);
            let lt = self.b.ins().icmp(IntCC::SignedLessThan, i, l);
            self.b.ins().band(ge0, lt)
        };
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

    pub(super) fn lower_test_shape(&mut self, obj: ValueId, expected_shape: HeapRef) -> ValRes {
        let v = self.clif_val(obj)?;
        let (chk_hdr, done_bb) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(done_bb, I8);
        let is_obj = self.is_object_tag(v);
        let zero = self.b.ins().iconst(I8, 0);
        self.b
            .ins()
            .brif(is_obj, chk_hdr, &[], done_bb, &[BlockArg::Value(zero)]);

        self.b.switch_to_block(chk_hdr);
        let ptr = self.untag_pointer(v);
        let raw_hdr = self.load_t(I64, ptr, 0);
        let actual = self.b.ins().band_imm_s(raw_hdr, -8);
        let exp_raw = self.load_heap_ref(expected_shape)?;
        let exp = self.untag_pointer(exp_raw);
        let ok = self.b.ins().icmp(IntCC::Equal, actual, exp);
        self.b.ins().jump(done_bb, &[BlockArg::Value(ok)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    pub(super) fn lower_test_shape_dynamic(
        &mut self,
        obj: ValueId,
        expected_shape: ValueId,
    ) -> ValRes {
        let v = self.clif_val(obj)?;
        let exp_raw = self.clif_val(expected_shape)?;
        let (chk_hdr, done_bb) = (self.b.create_block(), self.b.create_block());
        self.b.append_block_param(done_bb, I8);
        let is_obj = self.is_object_tag(v);
        let zero = self.b.ins().iconst(I8, 0);
        self.b
            .ins()
            .brif(is_obj, chk_hdr, &[], done_bb, &[BlockArg::Value(zero)]);

        self.b.switch_to_block(chk_hdr);
        let ptr = self.untag_pointer(v);
        let raw_hdr = self.load_t(I64, ptr, 0);
        let actual = self.b.ins().band_imm_s(raw_hdr, -8);
        let exp = self.untag_pointer(exp_raw);
        let ok = self.b.ins().icmp(IntCC::Equal, actual, exp);
        self.b.ins().jump(done_bb, &[BlockArg::Value(ok)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    /// Fast-path `ToBoolean` covering `Bool`, `Null`/`Undefined`, `Int32`, `Float64`, `Symbol`,
    /// and non-host JS objects (`InstanceType < Host`, excluding Annex B `IsHTMLDDA`).
    pub(super) fn lower_to_bool(&mut self, val: ValueId, fs: FsId) -> ValRes {
        let v = self.clif_val(val)?;
        if self.func.values[val].ty == crate::TypeSet::BOOL {
            let low1 = self.b.ins().band_imm_s(v, 1);
            return Ok(self.b.ins().ireduce(I8, low1));
        }
        let top16 = self.b.ins().ushr_imm_s(v, 48);
        let deopt_bb = self.register_deopt(fs, DeoptReason::TypeMismatch)?;
        let done_bb = self.b.create_block();
        self.b.append_block_param(done_bb, I8);

        let (chk_bool, chk_other, chk_obj, chk_sym, chk_int, chk_float) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let zero_i8 = self.b.ins().iconst(I8, 0);
        let one_i8 = self.b.ins().iconst(I8, 1);

        // Most common branches first: Bool (0x7FFA), Other/null/undef (0x7FFB), Object (0x7FFC).
        let is_bool = self.b.ins().icmp_imm_s(IntCC::Equal, top16, 0x7FFA);
        self.b.ins().brif(is_bool, chk_bool, &[], chk_other, &[]);

        self.b.switch_to_block(chk_bool);
        let low1 = self.b.ins().band_imm_s(v, 1);
        let b_res = self.b.ins().ireduce(I8, low1);
        self.b.ins().jump(done_bb, &[BlockArg::Value(b_res)]);

        self.b.switch_to_block(chk_other);
        let is_other = self.b.ins().icmp_imm_s(IntCC::Equal, top16, 0x7FFB);
        let chk_hole = self.b.create_block();
        self.b.ins().brif(is_other, chk_hole, &[], chk_obj, &[]);

        self.b.switch_to_block(chk_hole);
        let hole = self.iconst64(HOLE_BITS);
        let not_hole = self.b.ins().icmp(IntCC::NotEqual, v, hole);
        self.b.ins().brif(
            not_hole,
            done_bb,
            &[BlockArg::Value(zero_i8)],
            deopt_bb,
            &[],
        );

        self.b.switch_to_block(chk_obj);
        let is_obj = self.b.ins().icmp_imm_s(IntCC::Equal, top16, 0x7FFC);
        let chk_itype = self.b.create_block();
        self.b.ins().brif(is_obj, chk_itype, &[], chk_int, &[]);

        self.b.switch_to_block(chk_itype);
        let ptr = self.untag_pointer(v);
        let raw_hdr = self.load_t(I64, ptr, 0);
        let shape = self.b.ins().band_imm_s(raw_hdr, -8);
        let itype = self.load_t(I8, shape, jcx_offset(SHAPE_INSTANCE_TYPE_OFFSET));
        let non_host = self.b.ins().icmp_imm_s(
            IntCC::UnsignedLessThan,
            itype,
            i64::from(InstanceType::Host as u8),
        );
        self.b
            .ins()
            .brif(non_host, done_bb, &[BlockArg::Value(one_i8)], deopt_bb, &[]);

        self.b.switch_to_block(chk_int);
        let is_int = self.b.ins().icmp_imm_s(IntCC::Equal, top16, 0x7FF9);
        let do_int = self.b.create_block();
        self.b.ins().brif(is_int, do_int, &[], chk_sym, &[]);

        self.b.switch_to_block(do_int);
        let n = self.b.ins().ireduce(I32, v);
        let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, n, 0);
        self.b.ins().jump(done_bb, &[BlockArg::Value(nz)]);

        self.b.switch_to_block(chk_sym);
        let is_sym = self.b.ins().icmp_imm_s(IntCC::Equal, top16, 0x7FFE);
        let chk_rc = self.b.create_block();
        self.b
            .ins()
            .brif(is_sym, done_bb, &[BlockArg::Value(one_i8)], chk_rc, &[]);

        self.b.switch_to_block(chk_rc);
        // Handle HeapString (`0x7FF7`) inline by testing `len != 0`.
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, top16, hs_hi);
        let (do_hs, chk_ext_rc) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(is_hs, do_hs, &[], chk_ext_rc, &[]);

        self.b.switch_to_block(do_hs);
        let hs_ptr = self.untag_pointer(v);
        let hs_len = self.load_t(I32, hs_ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let hs_nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, hs_len, 0);
        self.b.ins().jump(done_bb, &[BlockArg::Value(hs_nz)]);

        self.b.switch_to_block(chk_ext_rc);
        // Handle external String (`0x7FFD`) inline by testing `JsStringVTable::len != 0`.
        let is_str = self.b.ins().icmp_imm_s(IntCC::Equal, top16, 0x7FFD);
        let (do_str, chk_bigint) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(is_str, do_str, &[], chk_bigint, &[]);

        self.b.switch_to_block(do_str);
        let str_ptr = self.untag_pointer(v);
        let str_len = self.load_t(I64, str_ptr, jcx_offset(JS_STRING_LEN_OFFSET));
        let str_nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, str_len, 0);
        self.b.ins().jump(done_bb, &[BlockArg::Value(str_nz)]);

        self.b.switch_to_block(chk_bigint);
        // Reject BigInt (`0x7FFF`); all remaining top16 values are IEEE-754 f64.
        let is_bigint = self.b.ins().icmp_imm_s(IntCC::Equal, top16, 0x7FFF);
        self.b.ins().brif(is_bigint, deopt_bb, &[], chk_float, &[]);

        self.b.switch_to_block(chk_float);
        let f = self.b.ins().bitcast(F64, MemFlagsData::new(), v);
        let fzero = self.b.ins().f64const(Ieee64::with_bits(0.0f64.to_bits()));
        let f_truthy = self.b.ins().fcmp(FloatCC::OrderedNotEqual, f, fzero);
        self.b.ins().jump(done_bb, &[BlockArg::Value(f_truthy)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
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
        let val_known_gc = self.func.values[val].ty == crate::ir::TypeSet::OBJECT;
        self.store_wb(owner, stored, addr, imm, barrier, val_known_gc);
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
        let val_known_gc = self.func.values[val].ty == crate::ir::TypeSet::OBJECT;
        self.store_wb(
            owner,
            stored,
            addr,
            ELEMENTS_DATA_I32,
            barrier,
            val_known_gc,
        );
        Ok(None)
    }
    fn store_wb(
        &mut self,
        owner: Value,
        val: Value,
        addr: Value,
        imm: i32,
        wb: bool,
        val_known_gc: bool,
    ) {
        self.store_t(val, addr, imm);
        if wb {
            self.emit_write_barrier(owner, val, val_known_gc);
        }
    }
    pub(super) fn lower_load_typed_element(
        &mut self,
        obj: ValueId,
        idx: ValueId,
        kind: TypedArrayKind,
        tagged_base: bool,
    ) -> ValRes {
        let (shift, raw_ty) = typed_elem_layout(kind);
        let (addr, disp) = self.typed_addr_and_disp(obj, idx, shift, tagged_base)?;
        let raw = self.load_t(raw_ty, addr, disp);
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
        tagged_base: bool,
    ) -> OptVal {
        let (shift, _) = typed_elem_layout(kind);
        let (addr, disp) = self.typed_addr_and_disp(obj, idx, shift, tagged_base)?;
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
        self.store_t(to_store, addr, disp);
        Ok(None)
    }
}

/// Scans the remaining instructions of the same basic block after `Op::Allocate(s, words)` and
/// returns a bitmask of inline property slots (`bit k` = word `4 + k`, byte offset `32 + k * 8`)
/// that are unconditionally overwritten by `Op::StoreField(obj, FieldKind::Fixed, off, val, _)`
/// before any safepoint (`can_gc` / `can_throw` / `can_deopt`) or any other read/escape of `obj`.
///
/// Skipping `UNDEFINED_BITS` pre-initialization for those slots on the TLAB fast path is sound
/// because neither GC nor deoptimization nor JS can observe `obj` before the stores complete.
pub(super) fn compute_skip_init_mask(
    func: &crate::Func,
    obj: ValueId,
    words: u16,
    tail: &[crate::InstId],
) -> u64 {
    if words <= 4 {
        return 0;
    }
    let mut mask = 0u64;
    for &iid in tail {
        let op = &func.insts[iid].op;
        if let Op::StoreField(target, FieldKind::Fixed, off, val, _) = *op
            && target == obj
            && val != obj
        {
            if off >= 32 && off.is_multiple_of(8) {
                let w = off / 8;
                if w < u32::from(words) {
                    let bit = w - 4;
                    if bit < 64 {
                        mask |= 1u64 << bit;
                    }
                }
            }
            continue;
        }
        let eff = op.effects();
        if eff.can_gc || eff.can_throw || eff.can_deopt {
            break;
        }
        let mut touches_obj = false;
        op.visit_operands(|v| {
            if v == obj {
                touches_obj = true;
            }
        });
        if touches_obj {
            break;
        }
    }
    mask
}

impl Lowerer<'_, '_> {
    pub(super) fn lower_allocate(
        &mut self,
        shape: HeapRef,
        words: u16,
        skip_init_mask: u64,
    ) -> ValRes {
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
        let shape_raw = self.load_heap_ref(shape)?;
        let shape_addr = self.untag_pointer(shape_raw);
        let heap_bit = self.iconst64(HEAP_SHAPE_BIT as u64);
        let header_word = self.b.ins().bor(shape_addr, heap_bit);
        self.store_t(header_word, cursor, 0);
        if words >= 2 {
            let null_bits = self.iconst64(NULL_BITS);
            self.store_t(null_bits, cursor, OBJECT_SLOTS_OFFSET);
            if words >= 3 {
                self.store_t(null_bits, cursor, jcx_offset(OBJECT_ELEMENTS_OFFSET));
            }
        }
        if words >= 4 {
            let zero = self.b.ins().iconst(I64, 0);
            self.store_t(zero, cursor, jcx_offset(OBJECT_HASH_OFFSET));
        }
        if words > 4 {
            let mut undef = None;
            for w in 4..words {
                let bit = usize::from(w - 4);
                if bit < 64 && (skip_init_mask & (1u64 << bit)) != 0 {
                    continue;
                }
                let u = *undef.get_or_insert_with(|| self.iconst64(UNDEFINED_BITS));
                self.store_t(u, cursor, i32::from(w) * 8);
            }
        }
        let tag = self.iconst64(OBJECT_TAG);
        let tagged = self.b.ins().bor(cursor, tag);
        self.b.ins().jump(done_bb, &[BlockArg::Value(tagged)]);

        self.b.switch_to_block(slow_bb);
        let slow_shape = self.load_heap_ref(shape)?;
        let bytes_arg = self.b.ins().iconst(I64, bytes);
        let slow_res = self.emit_alloc_slow_call(&[slow_shape, bytes_arg]);
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    pub(super) fn lower_alloc_elements(&mut self, shape_word: ValueId, cap: u16) -> ValRes {
        let sw = self.clif_val(shape_word)?;
        let bytes = 16 + i64::from(cap) * 8;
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
        self.store_t(sw, cursor, 0);
        // Low 32 bits = `capacity`, high 32 bits = `flags` (`0`).
        let cap_and_flags = self.iconst64(u64::from(cap));
        self.store_t(cap_and_flags, cursor, 8);
        let hole = self.iconst64(HOLE_BITS);
        for i in 0..cap {
            self.store_t(hole, cursor, 16 + i32::from(i) * 8);
        }
        let tag = self.iconst64(OBJECT_TAG);
        let tagged = self.b.ins().bor(cursor, tag);
        self.b.ins().jump(done_bb, &[BlockArg::Value(tagged)]);

        self.b.switch_to_block(slow_bb);
        // Sentinel `shape_bits == 0` instructs `rt_t2_alloc_slow` to allocate `Elements::alloc_in(cap)`.
        let zero_shape = self.b.ins().iconst(I64, 0);
        let cap_arg = self.b.ins().iconst(I64, i64::from(cap));
        let slow_res = self.emit_alloc_slow_call(&[zero_shape, cap_arg]);
        self.b.ins().jump(done_bb, &[BlockArg::Value(slow_res)]);

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    pub(super) fn lower_store_header_shape(&mut self, obj: ValueId, shape: HeapRef) -> OptVal {
        let ov = self.clif_val(obj)?;
        let ptr = self.untag_pointer(ov);
        let shape_raw = self.load_heap_ref(shape)?;
        let shape_addr = self.untag_pointer(shape_raw);
        let heap_bit = self.iconst64(HEAP_SHAPE_BIT as u64);
        let header_word = self.b.ins().bor(shape_addr, heap_bit);
        self.store_t(header_word, ptr, 0);
        self.emit_write_barrier(ov, shape_raw, true);
        Ok(None)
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

    fn typed_addr_and_disp(
        &mut self,
        obj: ValueId,
        idx: ValueId,
        shift: i64,
        tagged_base: bool,
    ) -> Result<(Value, i32), LowerError> {
        if !tagged_base && let Def::Inst(iid) = self.func.values[idx].def {
            let fold = match self.func.insts[iid].op {
                Op::AddI32(lhs, rhs, crate::OnOverflow::Deopt | crate::OnOverflow::NoOverflow) => {
                    if let Some(k) = self.const_i32(rhs) {
                        Some((lhs, i64::from(k)))
                    } else {
                        self.const_i32(lhs).map(|k| (rhs, i64::from(k)))
                    }
                }
                Op::SubI32(lhs, rhs, crate::OnOverflow::Deopt | crate::OnOverflow::NoOverflow) => {
                    self.const_i32(rhs).map(|k| (lhs, -i64::from(k)))
                }
                _ => None,
            };
            if let Some((base_idx, delta)) = fold
                && self.values[base_idx.index()].is_some()
                && let Ok(sh) = u32::try_from(shift)
                && sh <= 3
                && let Some(byte_disp) = delta.checked_mul(1i64 << sh)
                && let Ok(disp) = i32::try_from(byte_disp)
            {
                let addr = self.element_addr_raw(obj, base_idx, shift, false)?;
                return Ok((addr, disp));
            }
        }
        Ok((self.element_addr_raw(obj, idx, shift, tagged_base)?, 0))
    }

    fn const_i32(&self, v: ValueId) -> Option<i32> {
        match self.func.values[v].def {
            Def::Inst(iid) => match self.func.insts[iid].op {
                Op::Const(ConstVal::Int32(k)) => Some(k),
                _ => None,
            },
            Def::Param(..) => None,
        }
    }

    fn element_addr(&mut self, obj: ValueId, idx: ValueId, shift: i64) -> ValRes {
        self.element_addr_raw(obj, idx, shift, true)
    }

    fn element_addr_raw(
        &mut self,
        obj: ValueId,
        idx: ValueId,
        shift: i64,
        tagged_base: bool,
    ) -> ValRes {
        let raw_base = self.clif_val(obj)?;
        let base = if tagged_base {
            self.untag_pointer(raw_base)
        } else {
            raw_base
        };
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
