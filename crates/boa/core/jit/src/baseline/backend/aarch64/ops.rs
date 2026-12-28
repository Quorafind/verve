//! Inline `AArch64` templates for arithmetic, bitwise, unary, comparison, branch, and `JumpLoop`
//! opcodes (JIT v2 J6-6).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    CANONICAL_NAN, FALSE_BITS, NULL_BITS, STRING_CELL_DATA_OFFSET, STRING_CELL_FLAG_UTF16,
    STRING_CELL_FLAGS_OFFSET, STRING_CELL_LEN_OFFSET, TRUE_BITS, UNDEFINED_BITS, compare_bits,
    type_bits,
};
use boa_masm::Label;
use boa_masm::aarch64::{Cond, Fpr, Gpr, Mem};

use boa_core::vm::opcode::RegisterOperand;

use super::super::super::compiler::StrictEqJump;
use super::super::super::ops::{
    ArithOp, BOOL_TAG_HI, BUDGET_OFFSET, BinOpSite, BitOp, CmpJumpSite, CmpOp, HEAP_STRING_TAG_HI,
    INT32_TAG_HI, NON_FLOAT_TAG_BASE, NON_FLOAT_TAG_SPAN, NullishJumpKind, UnaryIntOp,
};
use super::super::super::trampoline::{
    RCTX_ARGC_OFFSET, RCTX_ARGS_PTR_OFFSET, RCTX_IS_CONSTRUCT_OFFSET, RCTX_LOOP_LIMIT_OFFSET,
    RCTX_RET_VAL_PTR_OFFSET,
};
use super::{
    AArch64Backend, REG_FB, REG_RCTX, SCRATCH_ADDR, emit_box_int32, emit_branch_if_rc_leaf,
    emit_cmp_tag_hi, emit_cmp32_imm_any, emit_ldr32_disp, emit_ldr64_disp, emit_ldrb_disp,
    emit_orr32_mask, emit_str32_disp, emit_strb_disp, emit_strip_tag, emit_tst32_mask,
};

/// Signed integer (and ordered IEEE-754 `fcmp` after ruling out `Vs`/`NaN`) condition code.
const fn cmp_signed_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Lt => Cond::Lt,
        CmpOp::Le => Cond::Le,
        CmpOp::Gt => Cond::Gt,
        CmpOp::Ge => Cond::Ge,
        CmpOp::StrictEq => Cond::Eq,
        CmpOp::StrictNe => Cond::Ne,
    }
}

/// Unsigned integer condition code (used for Latin-1 byte comparisons).
const fn cmp_unsigned_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Lt => Cond::LO,
        CmpOp::Le => Cond::Ls,
        CmpOp::Gt => Cond::Hi,
        CmpOp::Ge => Cond::HS,
        CmpOp::StrictEq => Cond::Eq,
        CmpOp::StrictNe => Cond::Ne,
    }
}

impl AArch64Backend {
    /// Records monotonic feedback `bits` at `fb_off` using `X21` (`FB`) if non-null.
    ///
    /// Preserves `X0..X10` and `D0..D1`; clobbers only `X11`, `SCRATCH_ADDR`, and flags.
    fn emit_or_feedback_bits(&mut self, fb_off: Option<i32>, bits: u8) {
        let Some(off) = fb_off else {
            return;
        };
        let skip = self.asm.new_label();
        self.asm.cbz(REG_FB, skip);
        emit_ldrb_disp(&mut self.asm, Gpr::X11, REG_FB, off);
        emit_orr32_mask(&mut self.asm, Gpr::X11, Gpr::X11, u32::from(bits));
        emit_strb_disp(&mut self.asm, Gpr::X11, REG_FB, off);
        let _ = self.asm.bind(skip);
    }

    /// Materializes canonical NaN-boxed `Bool` in `X0` from the current flags matching `cond`.
    #[inline]
    fn box_bool_x0(&mut self, cond: Cond) {
        self.asm.cset32(Gpr::X0, cond);
        self.asm.movk(Gpr::X0, BOOL_TAG_HI, 3);
    }

    /// Converts a NaN-boxed value in `src` (`Int32` or `Float64`) into `dst_fpr`, branching to
    /// `slow` for any non-numeric tag. Clobbers `scratch` and `SCRATCH_ADDR`.
    fn emit_to_f64(&mut self, src: Gpr, dst_fpr: Fpr, scratch: Gpr, slow: Label) {
        let is_int = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.lsr_imm(scratch, src, 48);
        emit_cmp_tag_hi(&mut self.asm, scratch, INT32_TAG_HI);
        self.asm.b_cond(Cond::Eq, is_int);
        emit_cmp_tag_hi(&mut self.asm, scratch, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Eq, slow);
        // Any upper-16-bit tag in `0x7FF9..=0x7FFF` is non-float; everything else is IEEE-754 f64.
        self.asm.movz32(SCRATCH_ADDR, NON_FLOAT_TAG_BASE, 0);
        self.asm.sub32_reg(scratch, scratch, SCRATCH_ADDR);
        self.asm.cmp32_imm(scratch, NON_FLOAT_TAG_SPAN);
        self.asm.b_cond(Cond::Ls, slow);
        self.asm.fmov_dg(dst_fpr, src);
        self.asm.b(done);

        let _ = self.asm.bind(is_int);
        self.asm.scvtf_32(dst_fpr, src);
        let _ = self.asm.bind(done);
    }

    /// Canonicalizes `D0` (`NaN -> CANONICAL_NAN`) into `X0`.
    fn emit_box_f64_d0_to_x0(&mut self) {
        let not_nan = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.fcmp(Fpr::D0, Fpr::D0);
        self.asm.b_cond(Cond::Vc, not_nan);
        self.asm.mov_imm64(Gpr::X0, CANONICAL_NAN);
        self.asm.b(done);

        let _ = self.asm.bind(not_nan);
        self.asm.fmov_gd(Gpr::X0, Fpr::D0);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `Add`, `Sub`, `Mul`, `Div`, or `Mod` with `Int32` + `Float64` fast paths.
    pub(super) fn emit_binary_arith_impl(&mut self, op: ArithOp, site: BinOpSite) {
        self.emit_load_reg(Gpr::X0, site.lhs);
        self.emit_load_reg(Gpr::X1, site.rhs);

        if op == ArithOp::Div {
            self.emit_f64_arith_body(op, site.dst, site.fb_off, site.slow, site.done);
            return;
        }

        let try_f64 = if op == ArithOp::Mod {
            site.slow
        } else {
            self.asm.new_label()
        };

        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, try_f64);
        self.asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, try_f64);

        match op {
            ArithOp::Add => {
                self.asm.adds32_reg(Gpr::X0, Gpr::X0, Gpr::X1);
                self.asm.b_cond(Cond::Vs, site.slow);
            }
            ArithOp::Sub => {
                self.asm.subs32_reg(Gpr::X0, Gpr::X0, Gpr::X1);
                self.asm.b_cond(Cond::Vs, site.slow);
            }
            ArithOp::Mul => {
                // Save original sign bits in W9 to detect `-0.0` (`result == 0 && (lhs | rhs) < 0`).
                self.asm.orr32_reg(Gpr::X9, Gpr::X0, Gpr::X1);
                // 32x32->64 signed multiply + sign-extension check for exact 32-bit overflow.
                self.asm.smull(Gpr::X10, Gpr::X0, Gpr::X1);
                self.asm.sxtw(Gpr::X11, Gpr::X10);
                self.asm.cmp_reg(Gpr::X10, Gpr::X11);
                self.asm.b_cond(Cond::Ne, site.slow);
                self.asm.mov32_rr(Gpr::X0, Gpr::X10);
                let mul_ok = self.asm.new_label();
                self.asm.cbnz32(Gpr::X0, mul_ok);
                self.asm.cmp32_imm(Gpr::X9, 0);
                self.asm.b_cond(Cond::Lt, site.slow);
                let _ = self.asm.bind(mul_ok);
            }
            ArithOp::Mod => {
                // Fast positive Int32 `%`: `lhs >= 0 && rhs > 0` avoids `-0.0` and `INT32_MIN % -1`.
                self.asm.cmp32_imm(Gpr::X0, 0);
                self.asm.b_cond(Cond::Lt, site.slow);
                self.asm.cmp32_imm(Gpr::X1, 0);
                self.asm.b_cond(Cond::Le, site.slow);
                self.asm.sdiv32(Gpr::X9, Gpr::X0, Gpr::X1);
                self.asm.msub32(Gpr::X0, Gpr::X9, Gpr::X1, Gpr::X0);
            }
            ArithOp::Div => {}
        }

        emit_box_int32(&mut self.asm, Gpr::X0);
        self.emit_or_feedback_bits(site.fb_off, type_bits::INT32);
        self.emit_store_non_rc_x0(site.dst);
        self.asm.b(site.done);

        if op == ArithOp::Mod {
            let _ = self.asm.bind(site.done);
        } else {
            let _ = self.asm.bind(try_f64);
            self.emit_f64_arith_body(op, site.dst, site.fb_off, site.slow, site.done);
        }
    }

    fn emit_f64_arith_body(
        &mut self,
        op: ArithOp,
        dst: RegisterOperand,
        fb_off: Option<i32>,
        slow: Label,
        done: Label,
    ) {
        self.emit_to_f64(Gpr::X0, Fpr::D0, Gpr::X9, slow);
        self.emit_to_f64(Gpr::X1, Fpr::D1, Gpr::X10, slow);
        match op {
            ArithOp::Add => self.asm.fadd(Fpr::D0, Fpr::D0, Fpr::D1),
            ArithOp::Sub => self.asm.fsub(Fpr::D0, Fpr::D0, Fpr::D1),
            ArithOp::Mul => self.asm.fmul(Fpr::D0, Fpr::D0, Fpr::D1),
            ArithOp::Div => self.asm.fdiv(Fpr::D0, Fpr::D0, Fpr::D1),
            ArithOp::Mod => {}
        }
        self.emit_box_f64_d0_to_x0();
        self.emit_or_feedback_bits(fb_off, type_bits::DOUBLE);
        self.emit_store_non_rc_x0(dst);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `Int32` bitwise `&`, `|`, `^`, `<<`, `>>`, `>>>`.
    pub(super) fn emit_binary_bitwise_impl(&mut self, op: BitOp, site: BinOpSite) {
        self.emit_load_reg(Gpr::X0, site.lhs);
        self.emit_load_reg(Gpr::X1, site.rhs);
        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, site.slow);
        self.asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, site.slow);

        match op {
            BitOp::And => self.asm.and32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Or => self.asm.orr32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Xor => self.asm.eor32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Shl => self.asm.lsl32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Sar => self.asm.asr32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Shr => {
                self.asm.lsr32_reg(Gpr::X0, Gpr::X0, Gpr::X1);
                // Unsigned results >= 2^31 must become Float64 via slow path.
                self.asm.cmp32_imm(Gpr::X0, 0);
                self.asm.b_cond(Cond::Lt, site.slow);
            }
        }

        emit_box_int32(&mut self.asm, Gpr::X0);
        self.emit_or_feedback_bits(site.fb_off, type_bits::INT32);
        self.emit_store_non_rc_x0(site.dst);
        let _ = self.asm.bind(site.done);
    }

    /// Emits inline `Inc` (`+1`) or `Dec` (`-1`) on an `Int32` operand.
    pub(super) fn emit_inc_dec_impl(
        &mut self,
        is_inc: bool,
        dst: RegisterOperand,
        src: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.emit_load_reg(Gpr::X0, src);
        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, slow);
        if is_inc {
            self.asm.adds32_imm(Gpr::X0, Gpr::X0, 1);
        } else {
            self.asm.subs32_imm(Gpr::X0, Gpr::X0, 1);
        }
        self.asm.b_cond(Cond::Vs, slow);
        emit_box_int32(&mut self.asm, Gpr::X0);
        self.emit_store_non_rc_x0(dst);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `Neg` (non-zero `Int32`), `BitNot` (`Int32`), or `LogicalNot` (`Bool`).
    pub(super) fn emit_unary_int_impl(
        &mut self,
        op: UnaryIntOp,
        value: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.emit_load_reg(Gpr::X0, value);
        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        match op {
            UnaryIntOp::Neg => {
                // Neg: reject 0 (-0.0) and i32::MIN (overflow).
                emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
                self.asm.b_cond(Cond::Ne, slow);
                self.asm.cbz32(Gpr::X0, slow);
                self.asm.negs32(Gpr::X0, Gpr::X0);
                self.asm.b_cond(Cond::Vs, slow);
                emit_box_int32(&mut self.asm, Gpr::X0);
            }
            UnaryIntOp::BitNot => {
                // BitNot: `~i32`.
                emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
                self.asm.b_cond(Cond::Ne, slow);
                self.asm.mvn32(Gpr::X0, Gpr::X0);
                emit_box_int32(&mut self.asm, Gpr::X0);
            }
            UnaryIntOp::LogicalNot => {
                // LogicalNot: fast path for Bool (64-bit EOR preserves upper `BOOLEAN_TAG`).
                emit_cmp_tag_hi(&mut self.asm, Gpr::X9, BOOL_TAG_HI);
                self.asm.b_cond(Cond::Ne, slow);
                self.asm.eor_imm(Gpr::X0, Gpr::X0, 1);
            }
        }
        self.emit_store_non_rc_x0(value);
        let _ = self.asm.bind(done);
    }

    /// Emits inline comparison producing a NaN-boxed `Bool` into `site.dst`.
    pub(super) fn emit_compare_impl(&mut self, op: CmpOp, site: BinOpSite) {
        let try_f64 = self.asm.new_label();
        let try_str = self.asm.new_label();

        self.emit_load_reg(Gpr::X0, site.lhs);
        self.emit_load_reg(Gpr::X1, site.rhs);
        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, try_str);
        self.asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, try_f64);

        self.asm.cmp32_reg(Gpr::X0, Gpr::X1);
        self.box_bool_x0(cmp_signed_cond(op));
        self.emit_or_feedback_bits(site.fb_off, compare_bits::INT32);
        self.emit_store_non_rc_x0(site.dst);
        self.asm.b(site.done);

        // Fast path for Latin-1 `HeapString` comparisons (`c === 'M'`, `c >= '0'`, `c <= '9'`).
        let _ = self.asm.bind(try_str);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Ne, try_f64);
        self.asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Ne, site.slow);
        if matches!(op, CmpOp::StrictEq | CmpOp::StrictNe) {
            let not_same = self.asm.new_label();
            self.asm.cmp_reg(Gpr::X0, Gpr::X1);
            self.asm.b_cond(Cond::Ne, not_same);
            self.asm.mov_imm64(
                Gpr::X0,
                if op == CmpOp::StrictEq {
                    TRUE_BITS
                } else {
                    FALSE_BITS
                },
            );
            self.emit_or_feedback_bits(site.fb_off, compare_bits::STRING);
            self.emit_store_non_rc_x0(site.dst);
            self.asm.b(site.done);
            let _ = self.asm.bind(not_same);
        }
        // Single-byte Latin-1 `StringCell` comparison (`len == 1 && !UTF16`).
        emit_strip_tag(&mut self.asm, Gpr::X0);
        emit_strip_tag(&mut self.asm, Gpr::X1);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X0,
            STRING_CELL_LEN_OFFSET as i32,
        );
        self.asm.cmp32_imm(Gpr::X9, 1);
        self.asm.b_cond(Cond::Ne, site.slow);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X10,
            Gpr::X1,
            STRING_CELL_LEN_OFFSET as i32,
        );
        self.asm.cmp32_imm(Gpr::X10, 1);
        self.asm.b_cond(Cond::Ne, site.slow);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X0,
            STRING_CELL_FLAGS_OFFSET as i32,
        );
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X10,
            Gpr::X1,
            STRING_CELL_FLAGS_OFFSET as i32,
        );
        self.asm.orr32_reg(Gpr::X9, Gpr::X9, Gpr::X10);
        emit_tst32_mask(&mut self.asm, Gpr::X9, STRING_CELL_FLAG_UTF16);
        self.asm.b_cond(Cond::Ne, site.slow);
        emit_ldrb_disp(
            &mut self.asm,
            Gpr::X0,
            Gpr::X0,
            STRING_CELL_DATA_OFFSET as i32,
        );
        emit_ldrb_disp(
            &mut self.asm,
            Gpr::X1,
            Gpr::X1,
            STRING_CELL_DATA_OFFSET as i32,
        );
        self.asm.cmp32_reg(Gpr::X0, Gpr::X1);
        self.box_bool_x0(cmp_unsigned_cond(op));
        self.emit_or_feedback_bits(site.fb_off, compare_bits::STRING);
        self.emit_store_non_rc_x0(site.dst);
        self.asm.b(site.done);

        let _ = self.asm.bind(try_f64);
        self.emit_to_f64(Gpr::X0, Fpr::D0, Gpr::X9, site.slow);
        self.emit_to_f64(Gpr::X1, Fpr::D1, Gpr::X10, site.slow);
        self.emit_f64_compare_to_bool(op);
        self.emit_or_feedback_bits(site.fb_off, compare_bits::NUMBER);
        self.emit_store_non_rc_x0(site.dst);
        let _ = self.asm.bind(site.done);
    }

    fn emit_f64_compare_to_bool(&mut self, op: CmpOp) {
        let on_nan = self.asm.new_label();
        let boxed = self.asm.new_label();
        self.asm.fcmp(Fpr::D0, Fpr::D1);
        self.asm.b_cond(Cond::Vs, on_nan);
        // With `V == 0` (ordered), A64 `Lt`/`Le`/`Gt`/`Ge`/`Eq`/`Ne` match IEEE-754 exactly.
        self.box_bool_x0(cmp_signed_cond(op));
        self.asm.b(boxed);

        let _ = self.asm.bind(on_nan);
        self.asm.mov_imm64(
            Gpr::X0,
            if op == CmpOp::StrictNe {
                TRUE_BITS
            } else {
                FALSE_BITS
            },
        );
        let _ = self.asm.bind(boxed);
    }

    /// Emits fused relational comparison + jump.
    pub(super) fn emit_fused_cmp_jump_impl(&mut self, op: CmpOp, site: CmpJumpSite) {
        let try_f64 = self.asm.new_label();
        let try_str = self.asm.new_label();

        self.emit_load_reg(Gpr::X0, site.lhs);
        self.emit_load_reg(Gpr::X1, site.rhs);
        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, try_str);
        self.asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, try_f64);

        self.emit_or_feedback_bits(site.fb_off, compare_bits::INT32);
        self.asm.cmp32_reg(Gpr::X0, Gpr::X1);
        self.asm.b_cond(cmp_signed_cond(op).invert(), site.target);
        self.asm.b(site.done);

        // Single-byte Latin-1 `HeapString` relational comparison + jump (`c >= '0'`, `c <= '9'`).
        let _ = self.asm.bind(try_str);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Ne, try_f64);
        self.asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Ne, site.slow);
        emit_strip_tag(&mut self.asm, Gpr::X0);
        emit_strip_tag(&mut self.asm, Gpr::X1);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X0,
            STRING_CELL_LEN_OFFSET as i32,
        );
        self.asm.cmp32_imm(Gpr::X9, 1);
        self.asm.b_cond(Cond::Ne, site.slow);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X10,
            Gpr::X1,
            STRING_CELL_LEN_OFFSET as i32,
        );
        self.asm.cmp32_imm(Gpr::X10, 1);
        self.asm.b_cond(Cond::Ne, site.slow);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X0,
            STRING_CELL_FLAGS_OFFSET as i32,
        );
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X10,
            Gpr::X1,
            STRING_CELL_FLAGS_OFFSET as i32,
        );
        self.asm.orr32_reg(Gpr::X9, Gpr::X9, Gpr::X10);
        emit_tst32_mask(&mut self.asm, Gpr::X9, STRING_CELL_FLAG_UTF16);
        self.asm.b_cond(Cond::Ne, site.slow);
        self.emit_or_feedback_bits(site.fb_off, compare_bits::STRING);
        emit_ldrb_disp(
            &mut self.asm,
            Gpr::X0,
            Gpr::X0,
            STRING_CELL_DATA_OFFSET as i32,
        );
        emit_ldrb_disp(
            &mut self.asm,
            Gpr::X1,
            Gpr::X1,
            STRING_CELL_DATA_OFFSET as i32,
        );
        self.asm.cmp32_reg(Gpr::X0, Gpr::X1);
        self.asm.b_cond(cmp_unsigned_cond(op).invert(), site.target);
        self.asm.b(site.done);

        let _ = self.asm.bind(try_f64);
        self.emit_to_f64(Gpr::X0, Fpr::D0, Gpr::X9, site.slow);
        self.emit_to_f64(Gpr::X1, Fpr::D1, Gpr::X10, site.slow);
        self.emit_or_feedback_bits(site.fb_off, compare_bits::NUMBER);
        self.asm.fcmp(Fpr::D0, Fpr::D1);
        // Any NaN makes `<, <=, >, >=` false, so `!(lhs op rhs)` MUST jump to `target`.
        self.asm.b_cond(Cond::Vs, site.target);
        self.asm.b_cond(cmp_signed_cond(op).invert(), site.target);
        let _ = self.asm.bind(site.done);
    }

    /// Emits inline `JumpIfTrue` or `JumpIfFalse` with fast paths for `Bool`, `Int32`, `Null`,
    /// and `Undefined`.
    pub(super) fn emit_jump_if_truthy_impl(
        &mut self,
        jump_on_true: bool,
        target: Label,
        value: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        let check_int = self.asm.new_label();
        let check_nullish = self.asm.new_label();

        self.emit_load_reg(Gpr::X0, value);
        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);

        // Bool fast path (`TRUE_BITS` / `FALSE_BITS`).
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, BOOL_TAG_HI);
        self.asm.b_cond(Cond::Ne, check_int);
        self.asm.tst32_imm(Gpr::X0, 1);
        self.asm
            .b_cond(if jump_on_true { Cond::Ne } else { Cond::Eq }, target);
        self.asm.b(done);

        // Int32 fast path (`w0 != 0`).
        let _ = self.asm.bind(check_int);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, check_nullish);
        if jump_on_true {
            self.asm.cbnz32(Gpr::X0, target);
        } else {
            self.asm.cbz32(Gpr::X0, target);
        }
        self.asm.b(done);

        // Null / Undefined fast path (always falsy).
        let _ = self.asm.bind(check_nullish);
        self.asm.and_imm(Gpr::X0, Gpr::X0, !1_u64);
        self.asm.mov_imm64(Gpr::X10, NULL_BITS);
        self.asm.cmp_reg(Gpr::X0, Gpr::X10);
        self.asm.b_cond(Cond::Ne, slow);
        if !jump_on_true {
            self.asm.b(target);
        }
        let _ = self.asm.bind(done);
    }

    /// Emits inline `JumpIfNotUndefined`, `JumpIfNullOrUndefined`, or `Coalesce`.
    pub(super) fn emit_jump_if_nullish_impl(
        &mut self,
        kind: NullishJumpKind,
        target: Label,
        value: RegisterOperand,
    ) {
        self.emit_load_reg(Gpr::X0, value);
        match kind {
            NullishJumpKind::NotUndefined => {
                self.asm.mov_imm64(Gpr::X9, UNDEFINED_BITS);
                self.asm.cmp_reg(Gpr::X0, Gpr::X9);
                self.asm.b_cond(Cond::Ne, target);
            }
            NullishJumpKind::NullOrUndefined => {
                self.asm.and_imm(Gpr::X0, Gpr::X0, !1_u64);
                self.asm.mov_imm64(Gpr::X9, NULL_BITS);
                self.asm.cmp_reg(Gpr::X0, Gpr::X9);
                self.asm.b_cond(Cond::Eq, target);
            }
            NullishJumpKind::NotNullOrUndefined => {
                self.asm.and_imm(Gpr::X0, Gpr::X0, !1_u64);
                self.asm.mov_imm64(Gpr::X9, NULL_BITS);
                self.asm.cmp_reg(Gpr::X0, Gpr::X9);
                self.asm.b_cond(Cond::Ne, target);
            }
        }
    }

    /// Emits `Case` or `JumpIfNotEqual`, omitting the string template for integer cases.
    pub(super) fn emit_strict_eq_jump_impl(
        &mut self,
        kind: StrictEqJump,
        target: Label,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        let jump_on_eq = kind != StrictEqJump::NotEqual;
        let check_heap_str = if kind == StrictEqJump::IntegerCase {
            slow
        } else {
            self.asm.new_label()
        };
        let on_eq = if jump_on_eq { target } else { done };
        let on_ne = if jump_on_eq { done } else { target };

        self.emit_load_reg(Gpr::X0, lhs);
        self.emit_load_reg(Gpr::X1, rhs);
        self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        self.asm.lsr_imm(Gpr::X10, Gpr::X1, 48);

        // Int32 fast path: both `INT32_TAG` -> direct 32-bit compare.
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, check_heap_str);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, INT32_TAG_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.cmp32_reg(Gpr::X0, Gpr::X1);
        self.asm.b_cond(Cond::Eq, on_eq);
        if kind == StrictEqJump::IntegerCase {
            let _ = self.asm.bind(done);
            return;
        }
        self.asm.b(on_ne);

        // HeapString fast path: bit equality -> equal; different len or 1-byte Latin-1 -> exact.
        let _ = self.asm.bind(check_heap_str);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Ne, slow);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X10, HEAP_STRING_TAG_HI);
        self.asm.b_cond(Cond::Ne, slow);
        self.asm.cmp_reg(Gpr::X0, Gpr::X1);
        self.asm.b_cond(Cond::Eq, on_eq);

        emit_strip_tag(&mut self.asm, Gpr::X0);
        emit_strip_tag(&mut self.asm, Gpr::X1);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X0,
            STRING_CELL_LEN_OFFSET as i32,
        );
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X10,
            Gpr::X1,
            STRING_CELL_LEN_OFFSET as i32,
        );
        self.asm.cmp32_reg(Gpr::X9, Gpr::X10);
        self.asm.b_cond(Cond::Ne, on_ne);
        self.asm.cmp32_imm(Gpr::X9, 1);
        self.asm.b_cond(Cond::Ne, slow);
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X9,
            Gpr::X0,
            STRING_CELL_FLAGS_OFFSET as i32,
        );
        emit_ldr32_disp(
            &mut self.asm,
            Gpr::X10,
            Gpr::X1,
            STRING_CELL_FLAGS_OFFSET as i32,
        );
        self.asm.orr32_reg(Gpr::X9, Gpr::X9, Gpr::X10);
        emit_tst32_mask(&mut self.asm, Gpr::X9, STRING_CELL_FLAG_UTF16);
        self.asm.b_cond(Cond::Ne, slow);
        emit_ldrb_disp(
            &mut self.asm,
            Gpr::X0,
            Gpr::X0,
            STRING_CELL_DATA_OFFSET as i32,
        );
        emit_ldrb_disp(
            &mut self.asm,
            Gpr::X1,
            Gpr::X1,
            STRING_CELL_DATA_OFFSET as i32,
        );
        self.asm.cmp32_reg(Gpr::X0, Gpr::X1);
        self.asm.b_cond(Cond::Eq, on_eq);
        if !jump_on_eq {
            self.asm.b(target);
        }
        let _ = self.asm.bind(done);
    }

    /// Emits inline `JumpLoop` deducting `FeedbackVector::budget` directly.
    pub(super) fn emit_jump_loop_impl(
        &mut self,
        target: Label,
        back_dist: u32,
        done: Label,
        slow: Label,
    ) {
        emit_ldrb_disp(&mut self.asm, Gpr::X9, REG_RCTX, RCTX_LOOP_LIMIT_OFFSET);
        self.asm.cbnz32(Gpr::X9, slow);
        self.asm.cbz(REG_FB, slow);

        emit_ldr32_disp(&mut self.asm, Gpr::X9, REG_FB, BUDGET_OFFSET);
        self.asm.subs32_imm(Gpr::X9, Gpr::X9, back_dist);
        emit_str32_disp(&mut self.asm, Gpr::X9, REG_FB, BUDGET_OFFSET);
        self.asm.b_cond(Cond::Le, slow);
        self.asm.b(target);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `GetArgument { index, dst }` reading non-RC arguments directly from
    /// `rctx.args_ptr`, or storing `undefined` when `index >= rctx.argc`.
    pub(super) fn emit_get_argument_impl(
        &mut self,
        idx: u32,
        byte_disp: i32,
        dst: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        let out_of_bounds = self.asm.new_label();
        let store = self.asm.new_label();

        emit_ldr32_disp(&mut self.asm, Gpr::X9, REG_RCTX, RCTX_ARGC_OFFSET);
        emit_cmp32_imm_any(&mut self.asm, Gpr::X9, idx);
        self.asm.b_cond(Cond::Ls, out_of_bounds);
        emit_ldr64_disp(&mut self.asm, Gpr::X9, REG_RCTX, RCTX_ARGS_PTR_OFFSET);
        emit_ldr64_disp(&mut self.asm, Gpr::X0, Gpr::X9, byte_disp);
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X0, Gpr::X10, slow);
        self.asm.b(store);

        let _ = self.asm.bind(out_of_bounds);
        self.asm.mov_imm64(Gpr::X0, UNDEFINED_BITS);
        let _ = self.asm.bind(store);
        self.emit_store_non_rc_x0(dst);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `SetAccumulator { src }` writing non-RC values straight to `vm.return_value`.
    pub(super) fn emit_set_accumulator_impl(
        &mut self,
        src: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.emit_load_reg(Gpr::X0, src);
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X0, Gpr::X10, slow);

        emit_ldr64_disp(&mut self.asm, Gpr::X9, REG_RCTX, RCTX_RET_VAL_PTR_OFFSET);
        self.asm.ldr(Gpr::X1, Mem::base(Gpr::X9));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X1, Gpr::X10, slow);
        self.asm.str(Gpr::X0, Mem::base(Gpr::X9));
        let _ = self.asm.bind(done);
    }

    /// Emits inline `SetRegisterFromAccumulator { dst }` for non-RC return values.
    pub(super) fn emit_get_accumulator_impl(
        &mut self,
        dst: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        emit_ldr64_disp(&mut self.asm, Gpr::X9, REG_RCTX, RCTX_RET_VAL_PTR_OFFSET);
        self.asm.ldr(Gpr::X0, Mem::base(Gpr::X9));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X0, Gpr::X10, slow);
        self.emit_store_non_rc_x0(dst);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `CheckReturn` skipping the helper completely for non-constructor frames.
    pub(super) fn emit_check_return_impl(&mut self, done: Label, slow: Label) {
        emit_ldrb_disp(&mut self.asm, Gpr::X9, REG_RCTX, RCTX_IS_CONSTRUCT_OFFSET);
        self.asm.cbnz32(Gpr::X9, slow);
        let _ = self.asm.bind(done);
    }
}
