//! Inline x86-64 templates for arithmetic, bitwise, unary, comparison, branch, and `JumpLoop`
//! opcodes (JIT v2 J6-2).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    BOOLEAN_TAG, CANONICAL_NAN, FALSE_BITS, INT32_TAG, NULL_BITS, STRING_CELL_DATA_OFFSET,
    STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET, STRING_CELL_LEN_OFFSET, TRUE_BITS,
    UNDEFINED_BITS, compare_bits, type_bits,
};
use boa_masm::Label;
use boa_masm::x64::{Cond, Gpr, Mem, Xmm};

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
use super::{REG_FB, REG_RCTX, X64Backend, emit_branch_if_rc_leaf, reg_mem};

const fn cmp_int_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Lt => Cond::L,
        CmpOp::Le => Cond::Le,
        CmpOp::Gt => Cond::G,
        CmpOp::Ge => Cond::Ge,
        CmpOp::StrictEq => Cond::E,
        CmpOp::StrictNe => Cond::Ne,
    }
}

const fn cmp_unsigned_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Lt => Cond::B,
        CmpOp::Le => Cond::Be,
        CmpOp::Gt => Cond::A,
        CmpOp::Ge => Cond::Ae,
        CmpOp::StrictEq => Cond::E,
        CmpOp::StrictNe => Cond::Ne,
    }
}

const fn cmp_not_unsigned_cond(op: CmpOp) -> Cond {
    match op {
        CmpOp::Lt => Cond::Ae,
        CmpOp::Le => Cond::A,
        CmpOp::Gt => Cond::Be,
        CmpOp::Ge => Cond::B,
        CmpOp::StrictEq => Cond::Ne,
        CmpOp::StrictNe => Cond::E,
    }
}

impl X64Backend {
    /// Records monotonic feedback `bits` at `fb_off` using `R14` (`FB`) if non-null.
    fn emit_or_feedback_bits(&mut self, fb_off: Option<i32>, bits: u8) {
        let Some(off) = fb_off else {
            return;
        };
        let skip = self.asm.new_label();
        self.asm.test_rr(REG_FB, REG_FB);
        self.asm.jcc(Cond::E, skip);
        self.asm.movzx_rm8(Gpr::R11, Mem::disp(REG_FB, off));
        self.asm.or32_ri(Gpr::R11, i32::from(bits));
        self.asm.mov8_mr(Mem::disp(REG_FB, off), Gpr::R11);
        let _ = self.asm.bind(skip);
    }

    /// Boxes signed 32-bit integer in `eax` into canonical NaN-boxed `Int32` in `rax`.
    #[inline]
    fn box_int32_rax(&mut self) {
        self.asm.mov32_rr(Gpr::Rax, Gpr::Rax);
        self.asm.mov_ri64(Gpr::R10, INT32_TAG);
        self.asm.or_rr(Gpr::Rax, Gpr::R10);
    }

    /// Converts a NaN-boxed value in `src` (`Int32` or `Float64`) into `dst_xmm`, branching to
    /// `slow` for any non-numeric tag. Clobbers `scratch`.
    fn emit_to_f64(&mut self, src: Gpr, dst_xmm: Xmm, scratch: Gpr, slow: Label) {
        let is_int = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.mov_rr(scratch, src);
        self.asm.shr_imm(scratch, 48);
        self.asm.cmp32_ri(scratch, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::E, is_int);
        self.asm.cmp32_ri(scratch, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::E, slow);
        // Any upper-16-bit tag in `0x7FF9..=0x7FFF` is non-float; everything else is IEEE-754 f64.
        self.asm.sub32_ri(scratch, i32::from(NON_FLOAT_TAG_BASE));
        self.asm.cmp32_ri(scratch, NON_FLOAT_TAG_SPAN.cast_signed());
        self.asm.jcc(Cond::Be, slow);
        self.asm.movq_xg(dst_xmm, src);
        self.asm.jmp(done);

        let _ = self.asm.bind(is_int);
        self.asm.cvtsi2sd_32(dst_xmm, src);
        let _ = self.asm.bind(done);
    }

    /// Canonicalizes `xmm0` (`NaN -> CANONICAL_NAN`) into `rax`.
    fn emit_box_f64_xmm0_to_rax(&mut self) {
        let not_nan = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.ucomisd(Xmm::Xmm0, Xmm::Xmm0);
        self.asm.jcc(Cond::Np, not_nan);
        self.asm.mov_ri64(Gpr::Rax, CANONICAL_NAN);
        self.asm.jmp(done);

        let _ = self.asm.bind(not_nan);
        self.asm.movq_gx(Gpr::Rax, Xmm::Xmm0);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `Add`, `Sub`, `Mul`, `Div`, or `Mod` with `Int32` + `Float64` fast paths.
    pub(super) fn emit_binary_arith_impl(&mut self, op: ArithOp, site: BinOpSite) {
        self.asm.mov_rm(Gpr::Rax, reg_mem(site.lhs));
        self.asm.mov_rm(Gpr::Rdx, reg_mem(site.rhs));

        if op == ArithOp::Div {
            self.emit_f64_arith_body(op, site.dst, site.fb_off, site.slow, site.done);
            return;
        }

        let try_f64 = if op == ArithOp::Mod {
            site.slow
        } else {
            self.asm.new_label()
        };

        // Fast Int32 check on both operands.
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, try_f64);
        self.asm.mov_rr(Gpr::R11, Gpr::Rdx);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R11, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, try_f64);

        match op {
            ArithOp::Add => {
                self.asm.add32_rr(Gpr::Rax, Gpr::Rdx);
                self.asm.jcc(Cond::O, site.slow);
            }
            ArithOp::Sub => {
                self.asm.sub32_rr(Gpr::Rax, Gpr::Rdx);
                self.asm.jcc(Cond::O, site.slow);
            }
            ArithOp::Mul => {
                // Save original signs in R8d to detect `-0.0` (`result == 0 && (lhs | rhs) < 0`).
                self.asm.mov32_rr(Gpr::R8, Gpr::Rax);
                self.asm.or32_rr(Gpr::R8, Gpr::Rdx);
                self.asm.imul32_rr(Gpr::Rax, Gpr::Rdx);
                self.asm.jcc(Cond::O, site.slow);
                let mul_ok = self.asm.new_label();
                self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
                self.asm.jcc(Cond::Ne, mul_ok);
                self.asm.test32_rr(Gpr::R8, Gpr::R8);
                self.asm.jcc(Cond::S, site.slow);
                let _ = self.asm.bind(mul_ok);
            }
            ArithOp::Mod => {
                // Fast positive Int32 `%`: `lhs >= 0 && rhs > 0` avoids `-0.0` and `INT32_MIN % -1`.
                self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
                self.asm.jcc(Cond::S, site.slow);
                self.asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
                self.asm.jcc(Cond::Le, site.slow);
                self.asm.mov32_rr(Gpr::Rcx, Gpr::Rdx);
                self.asm.cdq();
                self.asm.idiv32_r(Gpr::Rcx);
                self.asm.mov32_rr(Gpr::Rax, Gpr::Rdx);
            }
            ArithOp::Div => {}
        }

        self.box_int32_rax();
        self.emit_or_feedback_bits(site.fb_off, type_bits::INT32);
        self.emit_store_non_rc_rax(site.dst);
        self.asm.jmp(site.done);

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
        self.emit_to_f64(Gpr::Rax, Xmm::Xmm0, Gpr::R10, slow);
        self.emit_to_f64(Gpr::Rdx, Xmm::Xmm1, Gpr::R11, slow);
        match op {
            ArithOp::Add => self.asm.addsd(Xmm::Xmm0, Xmm::Xmm1),
            ArithOp::Sub => self.asm.subsd(Xmm::Xmm0, Xmm::Xmm1),
            ArithOp::Mul => self.asm.mulsd(Xmm::Xmm0, Xmm::Xmm1),
            ArithOp::Div => self.asm.divsd(Xmm::Xmm0, Xmm::Xmm1),
            ArithOp::Mod => {}
        }
        self.emit_box_f64_xmm0_to_rax();
        self.emit_or_feedback_bits(fb_off, type_bits::DOUBLE);
        self.emit_store_non_rc_rax(dst);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `Int32` bitwise `&`, `|`, `^`, `<<`, `>>`, `>>>`.
    pub(super) fn emit_binary_bitwise_impl(&mut self, op: BitOp, site: BinOpSite) {
        self.asm.mov_rm(Gpr::Rax, reg_mem(site.lhs));
        self.asm.mov_rm(Gpr::Rdx, reg_mem(site.rhs));
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, site.slow);
        self.asm.mov_rr(Gpr::R11, Gpr::Rdx);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R11, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, site.slow);

        match op {
            BitOp::And => self.asm.and32_rr(Gpr::Rax, Gpr::Rdx),
            BitOp::Or => self.asm.or32_rr(Gpr::Rax, Gpr::Rdx),
            BitOp::Xor => self.asm.xor32_rr(Gpr::Rax, Gpr::Rdx),
            BitOp::Shl => {
                self.asm.mov32_rr(Gpr::Rcx, Gpr::Rdx);
                self.asm.shl32_cl(Gpr::Rax);
            }
            BitOp::Sar => {
                self.asm.mov32_rr(Gpr::Rcx, Gpr::Rdx);
                self.asm.sar32_cl(Gpr::Rax);
            }
            BitOp::Shr => {
                self.asm.mov32_rr(Gpr::Rcx, Gpr::Rdx);
                self.asm.shr32_cl(Gpr::Rax);
                // Unsigned results >= 2^31 must become Float64 via slow path.
                self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
                self.asm.jcc(Cond::S, site.slow);
            }
        }

        self.box_int32_rax();
        self.emit_or_feedback_bits(site.fb_off, type_bits::INT32);
        self.emit_store_non_rc_rax(site.dst);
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
        self.asm.mov_rm(Gpr::Rax, reg_mem(src));
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, slow);
        if is_inc {
            self.asm.add32_ri(Gpr::Rax, 1);
        } else {
            self.asm.sub32_ri(Gpr::Rax, 1);
        }
        self.asm.jcc(Cond::O, slow);
        self.box_int32_rax();
        self.emit_store_non_rc_rax(dst);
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
        self.asm.mov_rm(Gpr::Rax, reg_mem(value));
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        match op {
            UnaryIntOp::Neg => {
                // Neg: reject 0 (-0.0) and i32::MIN (overflow).
                self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
                self.asm.jcc(Cond::Ne, slow);
                self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
                self.asm.jcc(Cond::E, slow);
                self.asm.neg32(Gpr::Rax);
                self.asm.jcc(Cond::O, slow);
                self.box_int32_rax();
            }
            UnaryIntOp::BitNot => {
                // BitNot: `~i32`.
                self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
                self.asm.jcc(Cond::Ne, slow);
                self.asm.not32(Gpr::Rax);
                self.box_int32_rax();
            }
            UnaryIntOp::LogicalNot => {
                // LogicalNot: fast path for Bool.
                self.asm.cmp32_ri(Gpr::R10, i32::from(BOOL_TAG_HI));
                self.asm.jcc(Cond::Ne, slow);
                self.asm.xor_ri(Gpr::Rax, 1);
            }
        }
        self.emit_store_non_rc_rax(value);
        let _ = self.asm.bind(done);
    }

    /// Emits inline comparison producing a NaN-boxed `Bool` into `site.dst`.
    pub(super) fn emit_compare_impl(&mut self, op: CmpOp, site: BinOpSite) {
        let try_f64 = self.asm.new_label();
        let try_str = self.asm.new_label();

        self.asm.mov_rm(Gpr::Rax, reg_mem(site.lhs));
        self.asm.mov_rm(Gpr::Rdx, reg_mem(site.rhs));
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, try_str);
        self.asm.mov_rr(Gpr::R11, Gpr::Rdx);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R11, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, try_f64);

        self.asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        self.asm.setcc_r(cmp_int_cond(op), Gpr::Rax);
        self.asm.and32_ri(Gpr::Rax, 1);
        self.asm.mov_ri64(Gpr::R10, BOOLEAN_TAG);
        self.asm.or_rr(Gpr::Rax, Gpr::R10);
        self.emit_or_feedback_bits(site.fb_off, compare_bits::INT32);
        self.emit_store_non_rc_rax(site.dst);
        self.asm.jmp(site.done);

        // Fast path for Latin-1 `HeapString` comparisons (`c === 'M'`, `c >= '0'`, `c <= '9'`).
        let _ = self.asm.bind(try_str);
        self.asm.cmp32_ri(Gpr::R10, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::Ne, try_f64);
        self.asm.mov_rr(Gpr::R11, Gpr::Rdx);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R11, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::Ne, site.slow);
        if matches!(op, CmpOp::StrictEq | CmpOp::StrictNe) {
            let not_same = self.asm.new_label();
            self.asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
            self.asm.jcc(Cond::Ne, not_same);
            self.asm.mov_ri64(
                Gpr::Rax,
                if op == CmpOp::StrictEq {
                    TRUE_BITS
                } else {
                    FALSE_BITS
                },
            );
            self.emit_or_feedback_bits(site.fb_off, compare_bits::STRING);
            self.emit_store_non_rc_rax(site.dst);
            self.asm.jmp(site.done);
            let _ = self.asm.bind(not_same);
        }
        // Single-byte Latin-1 `StringCell` comparison (`len == 1 && !UTF16`).
        self.asm.shl_imm(Gpr::Rax, 16);
        self.asm.shr_imm(Gpr::Rax, 16);
        self.asm.shl_imm(Gpr::Rdx, 16);
        self.asm.shr_imm(Gpr::Rdx, 16);
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rax, STRING_CELL_LEN_OFFSET as i32));
        self.asm.cmp32_ri(Gpr::R10, 1);
        self.asm.jcc(Cond::Ne, site.slow);
        self.asm
            .mov32_rm(Gpr::R11, Mem::disp(Gpr::Rdx, STRING_CELL_LEN_OFFSET as i32));
        self.asm.cmp32_ri(Gpr::R11, 1);
        self.asm.jcc(Cond::Ne, site.slow);
        self.asm.mov32_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rax, STRING_CELL_FLAGS_OFFSET as i32),
        );
        self.asm.mov32_rm(
            Gpr::R11,
            Mem::disp(Gpr::Rdx, STRING_CELL_FLAGS_OFFSET as i32),
        );
        self.asm.or32_rr(Gpr::R10, Gpr::R11);
        self.asm.test32_ri(Gpr::R10, STRING_CELL_FLAG_UTF16);
        self.asm.jcc(Cond::Ne, site.slow);
        self.asm.movzx_rm8(
            Gpr::Rax,
            Mem::disp(Gpr::Rax, STRING_CELL_DATA_OFFSET as i32),
        );
        self.asm.movzx_rm8(
            Gpr::Rdx,
            Mem::disp(Gpr::Rdx, STRING_CELL_DATA_OFFSET as i32),
        );
        self.asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        self.asm.setcc_r(cmp_unsigned_cond(op), Gpr::Rax);
        self.asm.and32_ri(Gpr::Rax, 1);
        self.asm.mov_ri64(Gpr::R10, BOOLEAN_TAG);
        self.asm.or_rr(Gpr::Rax, Gpr::R10);
        self.emit_or_feedback_bits(site.fb_off, compare_bits::STRING);
        self.emit_store_non_rc_rax(site.dst);
        self.asm.jmp(site.done);

        let _ = self.asm.bind(try_f64);
        self.emit_to_f64(Gpr::Rax, Xmm::Xmm0, Gpr::R10, site.slow);
        self.emit_to_f64(Gpr::Rdx, Xmm::Xmm1, Gpr::R11, site.slow);
        self.emit_f64_compare_to_bool(op);
        self.emit_or_feedback_bits(site.fb_off, compare_bits::NUMBER);
        self.emit_store_non_rc_rax(site.dst);
        let _ = self.asm.bind(site.done);
    }

    fn emit_f64_compare_to_bool(&mut self, op: CmpOp) {
        let on_nan = self.asm.new_label();
        let boxed = self.asm.new_label();
        self.asm.ucomisd(Xmm::Xmm0, Xmm::Xmm1);
        self.asm.jcc(Cond::P, on_nan);
        self.asm.setcc_r(cmp_unsigned_cond(op), Gpr::Rax);
        self.asm.and32_ri(Gpr::Rax, 1);
        self.asm.mov_ri64(Gpr::R10, BOOLEAN_TAG);
        self.asm.or_rr(Gpr::Rax, Gpr::R10);
        self.asm.jmp(boxed);

        let _ = self.asm.bind(on_nan);
        self.asm.mov_ri64(
            Gpr::Rax,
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

        self.asm.mov_rm(Gpr::Rax, reg_mem(site.lhs));
        self.asm.mov_rm(Gpr::Rdx, reg_mem(site.rhs));
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, try_str);
        self.asm.mov_rr(Gpr::R11, Gpr::Rdx);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R11, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, try_f64);

        self.emit_or_feedback_bits(site.fb_off, compare_bits::INT32);
        self.asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        self.asm.jcc(cmp_int_cond(op).invert(), site.target);
        self.asm.jmp(site.done);

        // Single-byte Latin-1 `HeapString` relational comparison + jump (`c >= '0'`, `c <= '9'`).
        let _ = self.asm.bind(try_str);
        self.asm.cmp32_ri(Gpr::R10, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::Ne, try_f64);
        self.asm.mov_rr(Gpr::R11, Gpr::Rdx);
        self.asm.shr_imm(Gpr::R11, 48);
        self.asm.cmp32_ri(Gpr::R11, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::Ne, site.slow);
        self.asm.shl_imm(Gpr::Rax, 16);
        self.asm.shr_imm(Gpr::Rax, 16);
        self.asm.shl_imm(Gpr::Rdx, 16);
        self.asm.shr_imm(Gpr::Rdx, 16);
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rax, STRING_CELL_LEN_OFFSET as i32));
        self.asm.cmp32_ri(Gpr::R10, 1);
        self.asm.jcc(Cond::Ne, site.slow);
        self.asm
            .mov32_rm(Gpr::R11, Mem::disp(Gpr::Rdx, STRING_CELL_LEN_OFFSET as i32));
        self.asm.cmp32_ri(Gpr::R11, 1);
        self.asm.jcc(Cond::Ne, site.slow);
        self.asm.mov32_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rax, STRING_CELL_FLAGS_OFFSET as i32),
        );
        self.asm.mov32_rm(
            Gpr::R11,
            Mem::disp(Gpr::Rdx, STRING_CELL_FLAGS_OFFSET as i32),
        );
        self.asm.or32_rr(Gpr::R10, Gpr::R11);
        self.asm.test32_ri(Gpr::R10, STRING_CELL_FLAG_UTF16);
        self.asm.jcc(Cond::Ne, site.slow);
        self.emit_or_feedback_bits(site.fb_off, compare_bits::STRING);
        self.asm.movzx_rm8(
            Gpr::Rax,
            Mem::disp(Gpr::Rax, STRING_CELL_DATA_OFFSET as i32),
        );
        self.asm.movzx_rm8(
            Gpr::Rdx,
            Mem::disp(Gpr::Rdx, STRING_CELL_DATA_OFFSET as i32),
        );
        self.asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        self.asm.jcc(cmp_not_unsigned_cond(op), site.target);
        self.asm.jmp(site.done);

        let _ = self.asm.bind(try_f64);
        self.emit_to_f64(Gpr::Rax, Xmm::Xmm0, Gpr::R10, site.slow);
        self.emit_to_f64(Gpr::Rdx, Xmm::Xmm1, Gpr::R11, site.slow);
        self.emit_or_feedback_bits(site.fb_off, compare_bits::NUMBER);
        self.asm.ucomisd(Xmm::Xmm0, Xmm::Xmm1);
        // Any NaN makes `<, <=, >, >=` false, so `!(lhs op rhs)` MUST jump to `target`.
        self.asm.jcc(Cond::P, site.target);
        self.asm.jcc(cmp_not_unsigned_cond(op), site.target);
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

        self.asm.mov_rm(Gpr::Rax, reg_mem(value));
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);

        // Bool fast path (`TRUE_BITS` / `FALSE_BITS`).
        self.asm.cmp32_ri(Gpr::R10, i32::from(BOOL_TAG_HI));
        self.asm.jcc(Cond::Ne, check_int);
        self.asm.test32_ri(Gpr::Rax, 1);
        self.asm
            .jcc(if jump_on_true { Cond::Ne } else { Cond::E }, target);
        self.asm.jmp(done);

        // Int32 fast path (`eax != 0`).
        let _ = self.asm.bind(check_int);
        self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, check_nullish);
        self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
        self.asm
            .jcc(if jump_on_true { Cond::Ne } else { Cond::E }, target);
        self.asm.jmp(done);

        // Null / Undefined fast path (always falsy).
        let _ = self.asm.bind(check_nullish);
        self.asm.and_ri(Gpr::Rax, !1);
        self.asm.mov_ri64(Gpr::R11, NULL_BITS);
        self.asm.cmp_rr(Gpr::Rax, Gpr::R11);
        self.asm.jcc(Cond::Ne, slow);
        if !jump_on_true {
            self.asm.jmp(target);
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
        self.asm.mov_rm(Gpr::Rax, reg_mem(value));
        match kind {
            NullishJumpKind::NotUndefined => {
                self.asm.mov_ri64(Gpr::R10, UNDEFINED_BITS);
                self.asm.cmp_rr(Gpr::Rax, Gpr::R10);
                self.asm.jcc(Cond::Ne, target);
            }
            NullishJumpKind::NullOrUndefined => {
                // `(raw & !1) == NULL_BITS` matches `NULL_BITS` and `UNDEFINED_BITS` exclusively.
                self.asm.and_ri(Gpr::Rax, !1);
                self.asm.mov_ri64(Gpr::R10, NULL_BITS);
                self.asm.cmp_rr(Gpr::Rax, Gpr::R10);
                self.asm.jcc(Cond::E, target);
            }
            NullishJumpKind::NotNullOrUndefined => {
                self.asm.and_ri(Gpr::Rax, !1);
                self.asm.mov_ri64(Gpr::R10, NULL_BITS);
                self.asm.cmp_rr(Gpr::Rax, Gpr::R10);
                self.asm.jcc(Cond::Ne, target);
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

        self.asm.mov_rm(Gpr::Rax, reg_mem(lhs));
        self.asm.mov_rm(Gpr::Rdx, reg_mem(rhs));
        self.asm.mov_rr(Gpr::R10, Gpr::Rax);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.mov_rr(Gpr::R11, Gpr::Rdx);
        self.asm.shr_imm(Gpr::R11, 48);

        // Int32 fast path: both `INT32_TAG` -> direct 32-bit compare.
        self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, check_heap_str);
        self.asm.cmp32_ri(Gpr::R11, i32::from(INT32_TAG_HI));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        self.asm.jcc(Cond::E, on_eq);
        if kind == StrictEqJump::IntegerCase {
            let _ = self.asm.bind(done);
            return;
        }
        if !jump_on_eq {
            self.asm.jmp(target);
        } else {
            self.asm.jmp(done);
        }

        // HeapString fast path: bit equality -> equal; different len or 1-byte Latin-1 -> exact.
        let _ = self.asm.bind(check_heap_str);
        self.asm.cmp32_ri(Gpr::R10, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.cmp32_ri(Gpr::R11, i32::from(HEAP_STRING_TAG_HI));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
        self.asm.jcc(Cond::E, on_eq);

        self.asm.shl_imm(Gpr::Rax, 16);
        self.asm.shr_imm(Gpr::Rax, 16);
        self.asm.shl_imm(Gpr::Rdx, 16);
        self.asm.shr_imm(Gpr::Rdx, 16);
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(Gpr::Rax, STRING_CELL_LEN_OFFSET as i32));
        self.asm
            .mov32_rm(Gpr::R11, Mem::disp(Gpr::Rdx, STRING_CELL_LEN_OFFSET as i32));
        self.asm.cmp32_rr(Gpr::R10, Gpr::R11);
        self.asm.jcc(Cond::Ne, on_ne);
        self.asm.cmp32_ri(Gpr::R10, 1);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.mov32_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rax, STRING_CELL_FLAGS_OFFSET as i32),
        );
        self.asm.mov32_rm(
            Gpr::R11,
            Mem::disp(Gpr::Rdx, STRING_CELL_FLAGS_OFFSET as i32),
        );
        self.asm.or32_rr(Gpr::R10, Gpr::R11);
        self.asm.test32_ri(Gpr::R10, STRING_CELL_FLAG_UTF16);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.movzx_rm8(
            Gpr::Rax,
            Mem::disp(Gpr::Rax, STRING_CELL_DATA_OFFSET as i32),
        );
        self.asm.movzx_rm8(
            Gpr::Rdx,
            Mem::disp(Gpr::Rdx, STRING_CELL_DATA_OFFSET as i32),
        );
        self.asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        self.asm.jcc(Cond::E, on_eq);
        if !jump_on_eq {
            self.asm.jmp(target);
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
        // Check `rctx.loop_limit_active == 0` and `R14 (FB) != null`.
        self.asm
            .movzx_rm8(Gpr::R10, Mem::disp(REG_RCTX, RCTX_LOOP_LIMIT_OFFSET));
        self.asm.test32_rr(Gpr::R10, Gpr::R10);
        self.asm.jcc(Cond::Ne, slow);
        self.asm.test_rr(REG_FB, REG_FB);
        self.asm.jcc(Cond::E, slow);

        // Deduct `back_dist` from `FeedbackVector::budget`; jump to `slow` only on expiry (<= 0).
        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(REG_FB, BUDGET_OFFSET));
        self.asm.sub32_ri(Gpr::R10, back_dist.cast_signed());
        self.asm
            .mov32_mr(Mem::disp(REG_FB, BUDGET_OFFSET), Gpr::R10);
        self.asm.jcc(Cond::Le, slow);
        self.asm.jmp(target);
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

        self.asm
            .mov32_rm(Gpr::R10, Mem::disp(REG_RCTX, RCTX_ARGC_OFFSET));
        self.asm.cmp32_ri(Gpr::R10, idx.cast_signed());
        self.asm.jcc(Cond::Be, out_of_bounds);
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(REG_RCTX, RCTX_ARGS_PTR_OFFSET));
        self.asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::R10, byte_disp));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rax, Gpr::R11, slow);
        self.asm.jmp(store);

        let _ = self.asm.bind(out_of_bounds);
        self.asm.mov_ri64(Gpr::Rax, UNDEFINED_BITS);
        let _ = self.asm.bind(store);
        self.emit_store_non_rc_rax(dst);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `SetAccumulator { src }` writing non-RC values straight to `vm.return_value`.
    pub(super) fn emit_set_accumulator_impl(
        &mut self,
        src: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.asm.mov_rm(Gpr::Rax, reg_mem(src));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rax, Gpr::R11, slow);

        self.asm
            .mov_rm(Gpr::R10, Mem::disp(REG_RCTX, RCTX_RET_VAL_PTR_OFFSET));
        self.asm.mov_rm(Gpr::Rdx, Mem::base(Gpr::R10));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rdx, Gpr::R11, slow);
        self.asm.mov_mr(Mem::base(Gpr::R10), Gpr::Rax);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `SetRegisterFromAccumulator { dst }` for non-RC return values.
    pub(super) fn emit_get_accumulator_impl(
        &mut self,
        dst: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(REG_RCTX, RCTX_RET_VAL_PTR_OFFSET));
        self.asm.mov_rm(Gpr::Rax, Mem::base(Gpr::R10));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rax, Gpr::R11, slow);
        self.emit_store_non_rc_rax(dst);
        let _ = self.asm.bind(done);
    }

    /// Emits inline `CheckReturn` skipping the helper completely for non-constructor frames.
    pub(super) fn emit_check_return_impl(&mut self, done: Label, slow: Label) {
        self.asm
            .movzx_rm8(Gpr::R10, Mem::disp(REG_RCTX, RCTX_IS_CONSTRUCT_OFFSET));
        self.asm.test32_rr(Gpr::R10, Gpr::R10);
        self.asm.jcc(Cond::Ne, slow);
        let _ = self.asm.bind(done);
    }
}
