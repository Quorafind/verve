//! Lowering of scalar MIR operations: constants, conversions, arithmetic, comparisons, and intrinsics.

use boa_jit_abi::{
    CANONICAL_NAN, HEAP_STRING_TAG, HOLE_BITS, INT32_TAG, JS_STRING_KIND_LATIN1_SEQ,
    JS_STRING_KIND_OFFSET, JS_STRING_LEN_OFFSET, JS_STRING_SEQ_DATA_OFFSET, NULL_BITS, OBJECT_TAG,
    POINTER_MASK, RuntimeFn, STRING_CELL_DATA_OFFSET, STRING_CELL_FLAG_UTF16,
    STRING_CELL_FLAGS_OFFSET, STRING_CELL_LEN_OFFSET, STRING_TAG, TAG_MASK, UNDEFINED_BITS,
    jit_context_offsets,
};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::immediates::Ieee64;
use cranelift_codegen::ir::types::{F64, I8, I16, I32, I64};
use cranelift_codegen::ir::{BlockArg, InstBuilder, MemFlagsData, Value};

use crate::index::{FsId, InstId, ValueId};
use crate::ir::{
    BitOp, ConstVal, DeoptReason, FloatCmp, IntCmp, IntrinsicOp, OnOverflow, Op, TypeSet,
};

use super::{EntryMode, LowerError, Lowerer, ValRes, jcx_offset};

/// Byte offset of `ArrayObject::length` (`u32`) after the 4-word `ObjectHeader`.
const ARRAY_LENGTH_OFFSET: i32 = 32;
/// Byte offset of `ArrayObject::array_flags` (`u32`) immediately after `length`.
const ARRAY_FLAGS_OFFSET: i32 = 36;
/// Writable-length bit stored in `ArrayObject::array_flags`.
const ARRAY_LENGTH_WRITABLE: i64 = 1;
/// Byte offset of `JsStringVTable::len` (`usize`) from a raw `JsString` pointer (5 fn ptrs = 40).
const STRING_LENGTH_OFFSET: i32 = JS_STRING_LEN_OFFSET as i32;

#[derive(Clone, Copy)]
enum I32Bin {
    Add,
    Sub,
    Mul,
}

#[derive(Clone, Copy)]
enum F64Bin {
    Add,
    Sub,
    Mul,
    Div,
}

#[derive(Clone, Copy)]
enum ConvKind {
    UnboxI32,
    BoxI32,
    I32ToF64,
    U32ToF64,
}

impl Lowerer<'_, '_> {
    pub(super) fn lower_inst(&mut self, iid: InstId, tail: &[InstId]) -> Result<(), LowerError> {
        let inst = &self.func.insts[iid];
        let fs = inst.fs;
        let out = match &inst.op {
            Op::Const(c) => Some(self.lower_const(*c)?),
            Op::Param(i) => Some(match self.mode {
                EntryMode::Standard => self.load_t(I64, self.args_ptr, i32::from(*i) * 8),
                EntryMode::FastReg {
                    extra, reg_params, ..
                } => match *i {
                    0 => reg_params[0],
                    1 if extra != super::FastRegExtra::EnvAndThis => reg_params[1],
                    2 if extra == super::FastRegExtra::None => reg_params[2],
                    14 if extra == super::FastRegExtra::Env => reg_params[2],
                    14 if extra == super::FastRegExtra::EnvAndThis => reg_params[1],
                    15 if matches!(
                        extra,
                        super::FastRegExtra::This | super::FastRegExtra::EnvAndThis
                    ) =>
                    {
                        reg_params[2]
                    }
                    _ => return Err(LowerError::UnsupportedOp("FastReg Param out of range")),
                },
            }),
            Op::LoadFrameReg(r) => Some(self.load_t(I64, self.args_ptr, i32::from(r.raw()) * 8)),
            Op::GuardShape(o, s) => self.lower_guard_shape(*o, *s, req_fs(fs)?)?,
            Op::TestShape(o, s) => Some(self.lower_test_shape(*o, *s)?),
            Op::TestShapeDynamic(o, s) => Some(self.lower_test_shape_dynamic(*o, *s)?),
            Op::ToBool(v) => Some(self.lower_to_bool(*v, req_fs(fs)?)?),
            Op::GuardInt32(v) => self.lower_guard_tag(*v, INT32_TAG, req_fs(fs)?)?,
            Op::GuardNumber(v) => self.lower_guard_number(*v, req_fs(fs)?)?,
            Op::GuardString(v) => self.lower_guard_string(*v, req_fs(fs)?)?,
            Op::GuardObject(v) => self.lower_guard_tag(*v, OBJECT_TAG, req_fs(fs)?)?,
            Op::GuardBounds(i, l) => self.lower_guard_bounds(*i, *l, req_fs(fs)?)?,
            Op::GuardNotHole(v) => self.lower_guard_not_hole(*v, req_fs(fs)?)?,
            Op::GuardNotRc(v) => self.lower_guard_not_rc(*v, req_fs(fs)?)?,
            Op::TestNotRc(v) => Some(self.lower_test_not_rc(*v)?),
            Op::GuardDenseArray(o) => self.lower_guard_dense_array(*o, req_fs(fs)?)?,
            Op::TestDenseArray(o, p) => Some(self.lower_test_dense_array(*o, *p)?),
            Op::GuardDenseStore(o, e, v) => {
                self.lower_guard_dense_store(*o, *e, *v, req_fs(fs)?)?
            }
            Op::TestDenseStore(o, e, v) => Some(self.lower_test_dense_store(*o, *e, *v)?),
            Op::GuardFunction(c, e) => self.lower_guard_function(*c, *e, req_fs(fs)?)?,
            Op::GuardValidity(c) => self.lower_guard_validity(*c, req_fs(fs)?)?,
            Op::GuardProtector(p) => self.lower_guard_protector(*p, req_fs(fs)?)?,
            Op::UnboxInt32(v) => Some(self.lower_conv(*v, ConvKind::UnboxI32)?),
            Op::UnboxFloat64(v) => Some(self.lower_unbox_f64(*v)?),
            Op::BoxInt32(v) => Some(self.lower_conv(*v, ConvKind::BoxI32)?),
            Op::BoxFloat64(v) => Some(self.lower_box_f64(*v)?),
            Op::Int32ToFloat64(v) => Some(self.lower_conv(*v, ConvKind::I32ToF64)?),
            Op::Uint32ToFloat64(v) => Some(self.lower_conv(*v, ConvKind::U32ToF64)?),
            Op::TruncateToInt32(v) => Some(self.lower_trunc_to_i32(*v)?),
            Op::AddI32(a, b, o) => Some(self.lower_i32_bin(I32Bin::Add, *a, *b, *o, fs)?),
            Op::SubI32(a, b, o) => Some(self.lower_i32_bin(I32Bin::Sub, *a, *b, *o, fs)?),
            Op::MulI32(a, b, o) => Some(self.lower_i32_bin(I32Bin::Mul, *a, *b, *o, fs)?),
            Op::DivI32(a, b, o) => Some(self.lower_i32_divmod(false, *a, *b, *o, fs)?),
            Op::ModI32(a, b, o) => Some(self.lower_i32_divmod(true, *a, *b, *o, fs)?),
            Op::BitOpI32(op, a, b) => Some(self.lower_bit_op(*op, *a, *b)?),
            Op::AddF64(a, b) => Some(self.lower_f64_bin(F64Bin::Add, *a, *b)?),
            Op::SubF64(a, b) => Some(self.lower_f64_bin(F64Bin::Sub, *a, *b)?),
            Op::MulF64(a, b) => Some(self.lower_f64_bin(F64Bin::Mul, *a, *b)?),
            Op::DivF64(a, b) => Some(self.lower_f64_bin(F64Bin::Div, *a, *b)?),
            Op::CmpI32(op, a, b) => Some(self.lower_cmp_i32(*op, *a, *b)?),
            Op::CmpF64(op, a, b) => Some(self.lower_cmp_f64(*op, *a, *b)?),
            Op::CmpTaggedIdentity(a, b) => Some(self.lower_cmp_id(*a, *b)?),
            Op::LoadField(o, k, off, r) => Some(self.lower_load_field(*o, *k, *off, *r)?),
            Op::StoreField(o, k, off, v, wb) => self.lower_store_field(*o, *k, *off, *v, *wb)?,
            Op::StoreFieldRc(o, off, v) => self.lower_store_field_rc(*o, *off, *v)?,
            Op::StoreFieldChecked(o, off, v, wb, cv) => {
                self.lower_store_field_checked(*o, *off, *v, *wb, *cv)?
            }
            Op::LoadElement(o, i) => Some(self.lower_load_element(*o, *i)?),
            Op::StoreElement(o, i, v, wb) => self.lower_store_element(*o, *i, *v, *wb)?,
            Op::LoadTypedElement(o, i, k) => Some(self.lower_load_typed_element(*o, *i, *k, true)?),
            Op::StoreTypedElement(o, i, v, k) => {
                self.lower_store_typed_element(*o, *i, *v, *k, true)?
            }
            Op::LoadTypedData(o, k) => Some(self.lower_load_typed_data(*o, *k, req_fs(fs)?)?),
            Op::LoadTypedLength(o) => Some(self.lower_load_typed_length(*o, req_fs(fs)?)?),
            Op::LoadTypedRaw(p, i, k) => Some(self.lower_load_typed_element(*p, *i, *k, false)?),
            Op::StoreTypedRaw(p, i, v, k) => {
                self.lower_store_typed_element(*p, *i, *v, *k, false)?
            }
            Op::Allocate(s, w) => {
                let skip_mask = inst.result.map_or(0, |obj| {
                    super::guards::compute_skip_init_mask(self.func, obj, *w, tail)
                });
                Some(self.lower_allocate(*s, *w, skip_mask)?)
            }
            Op::AllocElements(sw, cap) => Some(self.lower_alloc_elements(*sw, *cap)?),
            Op::StoreHeaderShape(o, s) => self.lower_store_header_shape(*o, *s)?,
            Op::CallSelf(a) => Some(self.lower_call_self(a, req_fs(fs)?)?),
            Op::CallJs(t, r, a) => Some(self.lower_call_js(*t, *r, a, req_fs(fs)?)?),
            Op::CallRuntime(f, a) => Some(
                if matches!(
                    f,
                    RuntimeFn::TypeOf
                        | RuntimeFn::StrictEq
                        | RuntimeFn::GetActualArgc
                        | RuntimeFn::GetActualArg
                ) {
                    self.lower_pure_runtime_call(*f, a)?
                } else {
                    self.lower_call_runtime(*f, a, req_fs(fs)?)?
                },
            ),
            Op::CallNative(b, r, a) => Some(self.lower_call_native(*b, *r, a, req_fs(fs)?)?),
            Op::Intrinsic(op) => Some(self.lower_intrinsic(*op, fs)?),
        };
        if let (Some(vid), Some(val)) = (inst.result, out) {
            self.bind_value(vid, val);
        }
        Ok(())
    }

    fn lower_const(&mut self, c: ConstVal) -> ValRes {
        Ok(match c {
            ConstVal::Undefined => self.iconst64(UNDEFINED_BITS),
            ConstVal::Null => self.iconst64(NULL_BITS),
            ConstVal::Hole => self.iconst64(HOLE_BITS),
            ConstVal::Bool(b) => self.b.ins().iconst(I8, i64::from(b)),
            ConstVal::Int32(n) => self.b.ins().iconst(I32, i64::from(n)),
            ConstVal::Float64(bits) => self.b.ins().f64const(Ieee64::with_bits(bits)),
            ConstVal::Word(w) => self.iconst64(w),
            ConstVal::Heap(href) => self.load_heap_ref(href)?,
            ConstVal::Raw(raw) => self.iconst64(raw.to_bits()),
        })
    }

    fn lower_conv(&mut self, v: ValueId, kind: ConvKind) -> ValRes {
        let x = self.clif_val(v)?;
        Ok(match kind {
            ConvKind::UnboxI32 => self.b.ins().ireduce(I32, x),
            ConvKind::BoxI32 => {
                let wide = self.b.ins().uextend(I64, x);
                let tag = self.iconst64(INT32_TAG);
                self.b.ins().bor(wide, tag)
            }
            ConvKind::I32ToF64 => self.b.ins().fcvt_from_sint(F64, x),
            ConvKind::U32ToF64 => self.b.ins().fcvt_from_uint(F64, x),
        })
    }

    fn lower_unbox_f64(&mut self, v: ValueId) -> ValRes {
        let raw = self.clif_val(v)?;
        let ty = self.func.values[v].ty;
        if !ty.is_empty() && ty.difference(TypeSet::DOUBLE).is_empty() {
            return Ok(self.b.ins().bitcast(F64, MemFlagsData::new(), raw));
        }
        let (mask, int_tag) = (self.iconst64(TAG_MASK), self.iconst64(INT32_TAG));
        let tag = self.b.ins().band(raw, mask);
        let is_int = self.b.ins().icmp(IntCC::Equal, tag, int_tag);
        let i32_val = self.b.ins().ireduce(I32, raw);
        let from_int = self.b.ins().fcvt_from_sint(F64, i32_val);
        let as_f64 = self.b.ins().bitcast(F64, MemFlagsData::new(), raw);
        Ok(self.b.ins().select(is_int, from_int, as_f64))
    }

    fn lower_box_f64(&mut self, v: ValueId) -> ValRes {
        let f = self.clif_val(v)?;
        let raw = self.b.ins().bitcast(I64, MemFlagsData::new(), f);
        let is_nan = self.b.ins().fcmp(FloatCC::Unordered, f, f);
        let nan = self.iconst64(CANONICAL_NAN);
        Ok(self.b.ins().select(is_nan, nan, raw))
    }

    fn lower_trunc_to_i32(&mut self, v: ValueId) -> ValRes {
        let f = self.clif_val(v)?;
        let (mag, inf) = (self.b.ins().fabs(f), self.b.ins().f64const(f64::INFINITY));
        let is_finite = self.b.ins().fcmp(FloatCC::LessThan, mag, inf);
        let wide = self.b.ins().fcvt_to_sint_sat(I64, f);
        let (low, zero) = (self.b.ins().ireduce(I32, wide), self.b.ins().iconst(I32, 0));
        Ok(self.b.ins().select(is_finite, low, zero))
    }

    fn lower_i32_bin(
        &mut self,
        kind: I32Bin,
        a: ValueId,
        b: ValueId,
        overflow: OnOverflow,
        fs: Option<FsId>,
    ) -> ValRes {
        let (x, y) = (self.clif_val(a)?, self.clif_val(b)?);
        match overflow {
            OnOverflow::Wrap | OnOverflow::NoOverflow => Ok(match kind {
                I32Bin::Add => self.b.ins().iadd(x, y),
                I32Bin::Sub => self.b.ins().isub(x, y),
                I32Bin::Mul => self.b.ins().imul(x, y),
            }),
            OnOverflow::Deopt => {
                let fs_id = req_fs(fs)?;
                let (x64, y64) = (self.b.ins().sextend(I64, x), self.b.ins().sextend(I64, y));
                let res64 = match kind {
                    I32Bin::Add => self.b.ins().iadd(x64, y64),
                    I32Bin::Sub => self.b.ins().isub(x64, y64),
                    I32Bin::Mul => self.b.ins().imul(x64, y64),
                };
                let res32 = self.b.ins().ireduce(I32, res64);
                let back64 = self.b.ins().sextend(I64, res32);
                let mut ok = self.b.ins().icmp(IntCC::Equal, res64, back64);
                if matches!(kind, I32Bin::Mul) {
                    // Deoptimize on signed negative zero (`a * b == -0.0` when result is 0 and
                    // either operand is negative).
                    let is_zero = self.b.ins().icmp_imm_s(IntCC::Equal, res32, 0);
                    let or_xy = self.b.ins().bor(x, y);
                    let has_neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, or_xy, 0);
                    let neg_zero = self.b.ins().band(is_zero, has_neg);
                    let not_neg_zero = self.b.ins().icmp_imm_s(IntCC::Equal, neg_zero, 0);
                    ok = self.b.ins().band(ok, not_neg_zero);
                }
                self.emit_guard_check(ok, fs_id, DeoptReason::Overflow)?;
                Ok(res32)
            }
        }
    }

    fn lower_i32_divmod(
        &mut self,
        is_rem: bool,
        a: ValueId,
        b: ValueId,
        overflow: OnOverflow,
        fs: Option<FsId>,
    ) -> ValRes {
        let (x, y) = (self.clif_val(a)?, self.clif_val(b)?);
        let y_zero = self.b.ins().icmp_imm_s(IntCC::Equal, y, 0);
        let x_min = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, x, i64::from(i32::MIN));
        let y_neg1 = self.b.ins().icmp_imm_s(IntCC::Equal, y, -1);
        let min_neg1 = self.b.ins().band(x_min, y_neg1);
        let bad = self.b.ins().bor(y_zero, min_neg1);
        match overflow {
            OnOverflow::Deopt => {
                let safe = self.b.ins().icmp_imm_s(IntCC::Equal, bad, 0);
                self.emit_guard_check(safe, req_fs(fs)?, DeoptReason::DivisionByZero)?;
                Ok(self.emit_sdiv_or_srem(is_rem, x, y))
            }
            OnOverflow::Wrap | OnOverflow::NoOverflow => {
                let (div_bb, trap_bb, done_bb) = (
                    self.b.create_block(),
                    self.cold_block(),
                    self.b.create_block(),
                );
                self.b.append_block_param(done_bb, I32);
                self.b.ins().brif(bad, trap_bb, &[], div_bb, &[]);

                self.b.switch_to_block(div_bb);
                let res = self.emit_sdiv_or_srem(is_rem, x, y);
                self.b.ins().jump(done_bb, &[BlockArg::Value(res)]);

                self.b.switch_to_block(trap_bb);
                let zero = self.b.ins().iconst(I32, 0);
                let fb = if is_rem {
                    zero
                } else {
                    let min_val = self.b.ins().iconst(I32, i64::from(i32::MIN));
                    self.b.ins().select(min_neg1, min_val, zero)
                };
                self.b.ins().jump(done_bb, &[BlockArg::Value(fb)]);
                self.b.switch_to_block(done_bb);
                Ok(self.b.block_params(done_bb)[0])
            }
        }
    }

    fn emit_sdiv_or_srem(&mut self, is_rem: bool, x: Value, y: Value) -> Value {
        if is_rem {
            self.b.ins().srem(x, y)
        } else {
            self.b.ins().sdiv(x, y)
        }
    }

    fn lower_f64_bin(&mut self, kind: F64Bin, a: ValueId, b: ValueId) -> ValRes {
        let (x, y) = (self.clif_val(a)?, self.clif_val(b)?);
        Ok(match kind {
            F64Bin::Add => self.b.ins().fadd(x, y),
            F64Bin::Sub => self.b.ins().fsub(x, y),
            F64Bin::Mul => self.b.ins().fmul(x, y),
            F64Bin::Div => self.b.ins().fdiv(x, y),
        })
    }

    fn lower_bit_op(&mut self, op: BitOp, a: ValueId, b: ValueId) -> ValRes {
        let (x, y) = (self.clif_val(a)?, self.clif_val(b)?);
        Ok(match op {
            BitOp::And => self.b.ins().band(x, y),
            BitOp::Or => self.b.ins().bor(x, y),
            BitOp::Xor => self.b.ins().bxor(x, y),
            BitOp::Shl | BitOp::Shr | BitOp::Ushr => {
                let amt = self.b.ins().band_imm_s(y, 31);
                match op {
                    BitOp::Shl => self.b.ins().ishl(x, amt),
                    BitOp::Shr => self.b.ins().sshr(x, amt),
                    BitOp::Ushr => self.b.ins().ushr(x, amt),
                    BitOp::And | BitOp::Or | BitOp::Xor => unreachable!(),
                }
            }
        })
    }
    fn lower_cmp_i32(&mut self, op: IntCmp, a: ValueId, b: ValueId) -> ValRes {
        let (x, y) = (self.clif_val(a)?, self.clif_val(b)?);
        let cc = match op {
            IntCmp::Eq => IntCC::Equal,
            IntCmp::Ne => IntCC::NotEqual,
            IntCmp::Lt => IntCC::SignedLessThan,
            IntCmp::Le => IntCC::SignedLessThanOrEqual,
            IntCmp::Gt => IntCC::SignedGreaterThan,
            IntCmp::Ge => IntCC::SignedGreaterThanOrEqual,
            IntCmp::Ult => IntCC::UnsignedLessThan,
            IntCmp::Ule => IntCC::UnsignedLessThanOrEqual,
            IntCmp::Ugt => IntCC::UnsignedGreaterThan,
            IntCmp::Uge => IntCC::UnsignedGreaterThanOrEqual,
        };
        Ok(self.b.ins().icmp(cc, x, y))
    }
    fn lower_cmp_f64(&mut self, op: FloatCmp, a: ValueId, b: ValueId) -> ValRes {
        let (x, y) = (self.clif_val(a)?, self.clif_val(b)?);
        let cc = match op {
            FloatCmp::Eq => FloatCC::Equal,
            FloatCmp::Ne => FloatCC::NotEqual,
            FloatCmp::Lt => FloatCC::LessThan,
            FloatCmp::Le => FloatCC::LessThanOrEqual,
            FloatCmp::Gt => FloatCC::GreaterThan,
            FloatCmp::Ge => FloatCC::GreaterThanOrEqual,
        };
        Ok(self.b.ins().fcmp(cc, x, y))
    }
    fn lower_cmp_id(&mut self, a: ValueId, b: ValueId) -> ValRes {
        let (x, y) = (self.clif_val(a)?, self.clif_val(b)?);
        Ok(self.b.ins().icmp(IntCC::Equal, x, y))
    }
    fn lower_intrinsic(&mut self, op: IntrinsicOp, fs: Option<FsId>) -> ValRes {
        match op {
            IntrinsicOp::MathAbsF64(v)
            | IntrinsicOp::MathSqrtF64(v)
            | IntrinsicOp::MathFloorF64(v)
            | IntrinsicOp::MathCeilF64(v)
            | IntrinsicOp::MathTruncF64(v) => {
                let x = self.clif_val(v)?;
                Ok(match op {
                    IntrinsicOp::MathAbsF64(_) => self.b.ins().fabs(x),
                    IntrinsicOp::MathSqrtF64(_) => self.b.ins().sqrt(x),
                    IntrinsicOp::MathFloorF64(_) => self.b.ins().floor(x),
                    IntrinsicOp::MathCeilF64(_) => self.b.ins().ceil(x),
                    IntrinsicOp::MathTruncF64(_) => self.b.ins().trunc(x),
                    _ => unreachable!(),
                })
            }
            IntrinsicOp::MathImulI32(a, b) => {
                let (x, y) = (self.clif_val(a)?, self.clif_val(b)?);
                Ok(self.b.ins().imul(x, y))
            }
            IntrinsicOp::MathClz32I32(v) => {
                let x = self.clif_val(v)?;
                Ok(self.b.ins().clz(x))
            }
            IntrinsicOp::ArrayLength(o) => {
                let ptr = self.untag_pointer(self.clif_val(o)?);
                Ok(self.load_t(I32, ptr, ARRAY_LENGTH_OFFSET))
            }
            IntrinsicOp::SetArrayLength(o, new_len) => {
                let ptr = self.untag_pointer(self.clif_val(o)?);
                let len = self.clif_val(new_len)?;
                self.store_t(len, ptr, ARRAY_LENGTH_OFFSET);
                Ok(len)
            }
            IntrinsicOp::InitArrayHeader(o, init_len) => {
                let ptr = self.untag_pointer(self.clif_val(o)?);
                let len = self.clif_val(init_len)?;
                let writable = self.b.ins().iconst(I32, ARRAY_LENGTH_WRITABLE);
                self.store_t(len, ptr, ARRAY_LENGTH_OFFSET);
                self.store_t(writable, ptr, ARRAY_FLAGS_OFFSET);
                Ok(len)
            }
            IntrinsicOp::StringLength(s) => {
                let raw = self.clif_val(s)?;
                let ptr = self.untag_pointer(raw);
                let top16 = self.b.ins().ushr_imm_s(raw, 48);
                #[allow(clippy::cast_possible_truncation)]
                let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
                let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, top16, hs_hi);
                let (hs_bb, ext_bb, done_bb) = (
                    self.b.create_block(),
                    self.b.create_block(),
                    self.b.create_block(),
                );
                self.b.append_block_param(done_bb, I32);
                self.b.ins().brif(is_hs, hs_bb, &[], ext_bb, &[]);

                self.b.switch_to_block(hs_bb);
                let hs_len = self.load_t(I32, ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
                self.b.ins().jump(done_bb, &[BlockArg::Value(hs_len)]);

                self.b.switch_to_block(ext_bb);
                let ext_len = self.load_t(I32, ptr, STRING_LENGTH_OFFSET);
                self.b.ins().jump(done_bb, &[BlockArg::Value(ext_len)]);

                self.b.switch_to_block(done_bb);
                Ok(self.b.block_params(done_bb)[0])
            }
            IntrinsicOp::StringConcat(a, b) => {
                self.lower_call_runtime(RuntimeFn::AddGeneric, &[a, b], req_fs(fs)?)
            }
            IntrinsicOp::Latin1CharByte(s) => {
                let ptr = self.untag_pointer(self.clif_val(s)?);
                let byte = self.load_t(I8, ptr, jcx_offset(STRING_CELL_DATA_OFFSET));
                Ok(self.b.ins().uextend(I32, byte))
            }
            IntrinsicOp::StringChar(s, idx) => self.lower_string_char(s, idx, req_fs(fs)?),
            IntrinsicOp::StringEqShortLatin1(v, len, packed) => {
                self.lower_string_short_latin1_cmp(v, len, packed, false)
            }
            IntrinsicOp::Latin1StartsWithConst(v, len, packed) => {
                self.lower_string_short_latin1_cmp(v, len, packed, true)
            }
            IntrinsicOp::TestTypeTag(v, tag) => self.lower_test_type_tag(v, tag),
            IntrinsicOp::TestObjKind(v, kind) => self.lower_test_obj_kind(v, kind),
            IntrinsicOp::LoadIterSecondVal => Ok(self.load_t(
                I64,
                self.jcx,
                jcx_offset(jit_context_offsets::ITER_SECOND_VAL),
            )),
        }
    }

    fn lower_string_char(&mut self, s: ValueId, idx: ValueId, fs: FsId) -> ValRes {
        let raw = self.clif_val(s)?;
        let idx32 = self.clif_val(idx)?;
        let idx64 = self.b.ins().uextend(I64, idx32);
        let ptr = self.untag_pointer(raw);
        let deopt_bb = self.register_deopt(fs, DeoptReason::GuardFail)?;

        let table = self.load_jcx_ptr(jit_context_offsets::PERM_LATIN1_CHARS);
        let (
            fast_check_bb,
            hs_bb,
            hs_fast_bb,
            ext_bb,
            ext_fast_bb,
            lookup_bb,
            slow_bb,
            slow_load_bb,
            slow_call_bb,
            done_bb,
        ) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
            self.cold_block(),
            self.cold_block(),
            self.cold_block(),
            self.b.create_block(),
        );
        self.b.append_block_param(lookup_bb, I8);
        self.b.append_block_param(done_bb, I64);
        self.br_nz(table, fast_check_bb, slow_bb);

        self.b.switch_to_block(fast_check_bb);
        let top16 = self.b.ins().ushr_imm_s(raw, 48);
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, top16, hs_hi);
        self.b.ins().brif(is_hs, hs_bb, &[], ext_bb, &[]);

        self.b.switch_to_block(hs_bb);
        let flags = self.load_t(I32, ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
        let is_utf16 = self
            .b
            .ins()
            .band_imm_s(flags, i64::from(STRING_CELL_FLAG_UTF16));
        self.br_nz(is_utf16, slow_bb, hs_fast_bb);

        self.b.switch_to_block(hs_fast_bb);
        let hs_addr = self.b.ins().iadd(ptr, idx64);
        let hs_byte = self.load_t(I8, hs_addr, jcx_offset(STRING_CELL_DATA_OFFSET));
        self.b.ins().jump(lookup_bb, &[BlockArg::Value(hs_byte)]);

        self.b.switch_to_block(ext_bb);
        let kind = self.load_t(I8, ptr, jcx_offset(JS_STRING_KIND_OFFSET));
        let is_latin1_seq =
            self.b
                .ins()
                .icmp_imm_s(IntCC::Equal, kind, i64::from(JS_STRING_KIND_LATIN1_SEQ));
        self.b
            .ins()
            .brif(is_latin1_seq, ext_fast_bb, &[], slow_bb, &[]);

        self.b.switch_to_block(ext_fast_bb);
        let ext_addr = self.b.ins().iadd(ptr, idx64);
        let ext_byte = self.load_t(I8, ext_addr, jcx_offset(JS_STRING_SEQ_DATA_OFFSET));
        self.b.ins().jump(lookup_bb, &[BlockArg::Value(ext_byte)]);

        self.b.switch_to_block(lookup_bb);
        let byte = self.b.block_params(lookup_bb)[0];
        let b64 = self.b.ins().uextend(I64, byte);
        let byte_off = self.b.ins().ishl_imm_s(b64, 3);
        let entry_ptr = self.b.ins().iadd(table, byte_off);
        let ch_bits = self.load_t(I64, entry_ptr, 0);
        self.b.ins().jump(done_bb, &[BlockArg::Value(ch_bits)]);

        self.b.switch_to_block(slow_bb);
        let rt_table = self.load_jcx_ptr(jit_context_offsets::RUNTIME_TABLE);
        self.br_nz(rt_table, slow_load_bb, deopt_bb);

        self.b.switch_to_block(slow_load_bb);
        let fn_ptr = self.load_t(
            self.ptr_ty,
            rt_table,
            jcx_offset(RuntimeFn::StringChar.table_byte_offset()),
        );
        self.br_nz(fn_ptr, slow_call_bb, deopt_bb);

        self.b.switch_to_block(slow_call_bb);
        let sig = self.runtime_call_sig(2);
        let call = self
            .b
            .ins()
            .call_indirect(sig, fn_ptr, &[self.jcx, raw, idx64]);
        self.meta.call_frame_states.push(None);
        let slow_res = self.b.inst_results(call)[0];
        let hole = self.iconst64(HOLE_BITS);
        let is_hole = self.b.ins().icmp(IntCC::Equal, slow_res, hole);
        self.b.ins().brif(
            is_hole,
            deopt_bb,
            &[],
            done_bb,
            &[BlockArg::Value(slow_res)],
        );

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    fn lower_string_short_latin1_cmp(
        &mut self,
        v: ValueId,
        len: u8,
        packed: u64,
        is_prefix: bool,
    ) -> ValRes {
        let raw = self.clif_val(v)?;
        let ptr = self.untag_pointer(raw);
        let top16 = self.b.ins().ushr_imm_s(raw, 48);
        #[allow(clippy::cast_possible_truncation)]
        let hs_hi = i64::from((HEAP_STRING_TAG >> 48) as u16);
        #[allow(clippy::cast_possible_truncation)]
        let ext_hi = i64::from((STRING_TAG >> 48) as u16);
        let c0 = self.b.ins().iconst(I32, 0);
        let c1 = self.b.ins().iconst(I32, 1);
        let c2 = self.b.ins().iconst(I32, 2);
        let len_cc = if is_prefix {
            IntCC::UnsignedGreaterThanOrEqual
        } else {
            IntCC::Equal
        };
        let non_str_res = if is_prefix { c2 } else { c0 };

        let hs_bb = self.b.create_block();
        let hs_chk_bb = self.b.create_block();
        let ext_chk_bb = self.b.create_block();
        let ext_bb = self.b.create_block();
        let ext_kind_bb = self.b.create_block();
        let done_bb = self.b.create_block();
        self.b.append_block_param(done_bb, I32);

        let is_hs = self.b.ins().icmp_imm_s(IntCC::Equal, top16, hs_hi);
        self.b.ins().brif(is_hs, hs_bb, &[], ext_chk_bb, &[]);

        // Heap StringCell path.
        self.b.switch_to_block(hs_bb);
        let hs_len = self.load_t(I32, ptr, jcx_offset(STRING_CELL_LEN_OFFSET));
        let hs_len_ok = self.b.ins().icmp_imm_s(len_cc, hs_len, i64::from(len));
        self.b
            .ins()
            .brif(hs_len_ok, hs_chk_bb, &[], done_bb, &[BlockArg::Value(c0)]);

        self.b.switch_to_block(hs_chk_bb);
        if len == 0 {
            self.b.ins().jump(done_bb, &[BlockArg::Value(c1)]);
        } else {
            let hs_cmp_bb = self.b.create_block();
            let flags = self.load_t(I32, ptr, jcx_offset(STRING_CELL_FLAGS_OFFSET));
            let is_utf16 = self
                .b
                .ins()
                .band_imm_s(flags, i64::from(STRING_CELL_FLAG_UTF16));
            self.b
                .ins()
                .brif(is_utf16, done_bb, &[BlockArg::Value(c2)], hs_cmp_bb, &[]);

            self.b.switch_to_block(hs_cmp_bb);
            let eq =
                self.emit_latin1_bytes_eq(ptr, jcx_offset(STRING_CELL_DATA_OFFSET), len, packed);
            let res = self.b.ins().uextend(I32, eq);
            self.b.ins().jump(done_bb, &[BlockArg::Value(res)]);
        }

        // External JsString tag check (`startsWith` falls back to slow path on non-strings for
        // `RequireObjectCoercible` / `ToString`; `===` returns 0 immediately).
        self.b.switch_to_block(ext_chk_bb);
        let is_ext = self.b.ins().icmp_imm_s(IntCC::Equal, top16, ext_hi);
        self.b.ins().brif(
            is_ext,
            ext_bb,
            &[],
            done_bb,
            &[BlockArg::Value(non_str_res)],
        );

        self.b.switch_to_block(ext_bb);
        let ext_len = self.load_t(I64, ptr, STRING_LENGTH_OFFSET);
        let ext_len_ok = self.b.ins().icmp_imm_s(len_cc, ext_len, i64::from(len));
        self.b.ins().brif(
            ext_len_ok,
            ext_kind_bb,
            &[],
            done_bb,
            &[BlockArg::Value(c0)],
        );

        self.b.switch_to_block(ext_kind_bb);
        if len == 0 {
            self.b.ins().jump(done_bb, &[BlockArg::Value(c1)]);
        } else {
            let ext_cmp_bb = self.b.create_block();
            let kind = self.load_t(I8, ptr, jcx_offset(JS_STRING_KIND_OFFSET));
            let is_l1 =
                self.b
                    .ins()
                    .icmp_imm_s(IntCC::Equal, kind, i64::from(JS_STRING_KIND_LATIN1_SEQ));
            self.b
                .ins()
                .brif(is_l1, ext_cmp_bb, &[], done_bb, &[BlockArg::Value(c2)]);

            self.b.switch_to_block(ext_cmp_bb);
            let eq =
                self.emit_latin1_bytes_eq(ptr, jcx_offset(JS_STRING_SEQ_DATA_OFFSET), len, packed);
            let res = self.b.ins().uextend(I32, eq);
            self.b.ins().jump(done_bb, &[BlockArg::Value(res)]);
        }

        self.b.switch_to_block(done_bb);
        Ok(self.b.block_params(done_bb)[0])
    }

    /// Emits naturally-aligned inline byte comparisons for `len` in `1..=8` at `ptr + base_off`.
    fn emit_latin1_bytes_eq(&mut self, ptr: Value, base_off: i32, len: u8, packed: u64) -> Value {
        let eq_i8 = |this: &mut Self, off: i32, shift: u32| {
            let v = this.load_t(I8, ptr, base_off + off);
            this.b
                .ins()
                .icmp_imm_s(IntCC::Equal, v, ((packed >> shift) & 0xff).cast_signed())
        };
        let eq_i16 = |this: &mut Self, off: i32, shift: u32| {
            let v = this.load_t(I16, ptr, base_off + off);
            this.b
                .ins()
                .icmp_imm_s(IntCC::Equal, v, ((packed >> shift) & 0xffff).cast_signed())
        };
        let eq_i32 = |this: &mut Self, off: i32, shift: u32| {
            let v = this.load_t(I32, ptr, base_off + off);
            this.b.ins().icmp_imm_s(
                IntCC::Equal,
                v,
                ((packed >> shift) & 0xffff_ffff).cast_signed(),
            )
        };
        match len {
            1 => eq_i8(self, 0, 0),
            2 => eq_i16(self, 0, 0),
            3 => {
                let a = eq_i16(self, 0, 0);
                let b = eq_i8(self, 2, 16);
                self.b.ins().band(a, b)
            }
            4 => eq_i32(self, 0, 0),
            5 => {
                let a = eq_i32(self, 0, 0);
                let b = eq_i8(self, 4, 32);
                self.b.ins().band(a, b)
            }
            6 => {
                let a = eq_i32(self, 0, 0);
                let b = eq_i16(self, 4, 32);
                self.b.ins().band(a, b)
            }
            7 => {
                let a = eq_i32(self, 0, 0);
                let b = eq_i16(self, 4, 32);
                let c = eq_i8(self, 6, 48);
                let ab = self.b.ins().band(a, b);
                self.b.ins().band(ab, c)
            }
            _ => {
                let v = self.load_t(I64, ptr, base_off);
                let exp = self.iconst64(packed);
                self.b.ins().icmp(IntCC::Equal, v, exp)
            }
        }
    }
    pub(super) fn untag_pointer(&mut self, tagged: Value) -> Value {
        let mask = self.iconst64(POINTER_MASK);
        self.b.ins().band(tagged, mask)
    }
}

fn req_fs(fs: Option<FsId>) -> Result<FsId, LowerError> {
    fs.ok_or_else(|| {
        LowerError::Cranelift("instruction is missing required frame state".to_owned())
    })
}
