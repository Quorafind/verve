//! Inline x86-64 templates for arithmetic, bitwise, unary, comparison, branch, and `JumpLoop`
//! opcodes (JIT v2 J6-2).
//!
//! All slow paths (overflow, string concat, non-numeric operands, expired loop budgets) jump
//! out-of-line to cold stubs emitted at the end of the function so hot loops stay dense in icache.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    BOOLEAN_TAG, CANONICAL_NAN, FALSE_BITS, FEEDBACK_SLOT_BITS_OFFSET, FEEDBACK_SLOT_SIZE,
    FEEDBACK_VECTOR_BUDGET_OFFSET, FEEDBACK_VECTOR_SLOTS_OFFSET, INT32_TAG, NULL_BITS,
    STRING_CELL_DATA_OFFSET, STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET,
    STRING_CELL_LEN_OFFSET, TRUE_BITS, UNDEFINED_BITS, compare_bits, type_bits,
};
use boa_masm::Label;
use boa_masm::macro_asm::MacroAssembler;
use boa_masm::x64::{Cond, Gpr, Mem, Xmm};

use crate::vm::opcode::{Address, IndexOperand, RegisterOperand};

use super::compiler::{BaselineCompiler, REG_FB, reg_mem};

const INT32_HI: i32 = (INT32_TAG >> 48) as i32;
const BOOL_HI: i32 = (BOOLEAN_TAG >> 48) as i32;
const HEAP_STRING_HI: i32 = (boa_jit_abi::HEAP_STRING_TAG >> 48) as i32;
/// `0x7FF9..=0x7FFF` are the 7 non-float NaN-boxing tag upper-16-bit prefixes.
const NON_FLOAT_TAG_BASE: i32 = INT32_HI;
const NON_FLOAT_TAG_SPAN: i32 = 6;
const BUDGET_OFFSET: i32 = FEEDBACK_VECTOR_BUDGET_OFFSET as i32;

/// Binary arithmetic operation emitted inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

/// Binary bitwise operation emitted inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BitOp {
    And,
    Or,
    Xor,
    Shl,
    Sar,
    Shr,
}

/// Relational or equality comparison emitted inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    StrictEq,
    StrictNe,
}

impl CmpOp {
    const fn int_cond(self) -> Cond {
        match self {
            Self::Lt => Cond::L,
            Self::Le => Cond::Le,
            Self::Gt => Cond::G,
            Self::Ge => Cond::Ge,
            Self::StrictEq => Cond::E,
            Self::StrictNe => Cond::Ne,
        }
    }
}

/// Computes the byte offset of `FeedbackSlotEntry::bits` inside `FeedbackVector`.
#[inline]
fn fb_bits_offset(slot: IndexOperand) -> Option<i32> {
    let idx = u32::from(slot) as usize;
    let off = FEEDBACK_VECTOR_SLOTS_OFFSET
        .checked_add(idx.checked_mul(FEEDBACK_SLOT_SIZE)?)?
        .checked_add(FEEDBACK_SLOT_BITS_OFFSET)?;
    i32::try_from(off).ok()
}

/// Nullish jump condition for `JumpIfNotUndefined`, `JumpIfNullOrUndefined`, and `Coalesce`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NullishJumpKind {
    NotUndefined,
    NullOrUndefined,
    NotNullOrUndefined,
}

impl BaselineCompiler<'_> {
    /// Records monotonic feedback `bits` at `slot` using `R14` (`FB`) if non-null.
    pub(crate) fn emit_or_feedback_bits(&mut self, slot: IndexOperand, bits: u8) {
        if !self.has_feedback {
            return;
        }
        let Some(off) = fb_bits_offset(slot) else {
            return;
        };
        let skip = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.test_rr(REG_FB, REG_FB);
        asm.jcc(Cond::E, skip);
        asm.movzx_rm8(Gpr::R11, Mem::disp(REG_FB, off));
        asm.or32_ri(Gpr::R11, i32::from(bits));
        asm.mov8_mr(Mem::disp(REG_FB, off), Gpr::R11);
        let _ = self.masm.bind(skip);
    }

    /// Boxes signed 32-bit integer in `eax` into canonical NaN-boxed `Int32` in `rax`.
    #[inline]
    fn box_int32_rax(&mut self) {
        let asm = self.masm.asm_mut();
        asm.mov32_rr(Gpr::Rax, Gpr::Rax);
        asm.mov_ri64(Gpr::R10, INT32_TAG);
        asm.or_rr(Gpr::Rax, Gpr::R10);
    }

    /// Converts a NaN-boxed value in `src` (`Int32` or `Float64`) into `dst_xmm`, branching to
    /// `slow` for any non-numeric tag. Clobbers `scratch`.
    fn emit_to_f64(&mut self, src: Gpr, dst_xmm: Xmm, scratch: Gpr, slow: Label) {
        let is_int = self.masm.new_label();
        let done = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.mov_rr(scratch, src);
        asm.shr_imm(scratch, 48);
        asm.cmp32_ri(scratch, INT32_HI);
        asm.jcc(Cond::E, is_int);
        asm.cmp32_ri(scratch, HEAP_STRING_HI);
        asm.jcc(Cond::E, slow);
        // Any upper-16-bit tag in `0x7FF9..=0x7FFF` is non-float; everything else is IEEE-754 f64.
        asm.sub32_ri(scratch, NON_FLOAT_TAG_BASE);
        asm.cmp32_ri(scratch, NON_FLOAT_TAG_SPAN);
        asm.jcc(Cond::Be, slow);
        asm.movq_xg(dst_xmm, src);
        asm.jmp(done);

        let _ = self.masm.bind(is_int);
        self.masm.asm_mut().cvtsi2sd_32(dst_xmm, src);
        let _ = self.masm.bind(done);
    }

    /// Canonicalizes `xmm0` (`NaN -> CANONICAL_NAN`) into `rax`.
    fn emit_box_f64_xmm0_to_rax(&mut self) {
        let not_nan = self.masm.new_label();
        let done = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.ucomisd(Xmm::Xmm0, Xmm::Xmm0);
        asm.jcc(Cond::Np, not_nan);
        asm.mov_ri64(Gpr::Rax, CANONICAL_NAN);
        asm.jmp(done);

        let _ = self.masm.bind(not_nan);
        self.masm.asm_mut().movq_gx(Gpr::Rax, Xmm::Xmm0);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `Add`, `Sub`, `Mul`, `Div`, or `Mod` with `Int32` + `Float64` fast paths.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_binary_arith(
        &mut self,
        op: ArithOp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        fb_slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);

        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(lhs));
        asm.mov_rm(Gpr::Rdx, reg_mem(rhs));

        if op == ArithOp::Div {
            // Division always produces f64 (or slow path for non-numbers).
            self.emit_f64_arith_body(op, dst, fb_slot, slow, done);
            return;
        }

        let try_f64 = if op == ArithOp::Mod {
            slow
        } else {
            self.masm.new_label()
        };
        let asm = self.masm.asm_mut();

        // Fast Int32 check on both operands.
        asm.mov_rr(Gpr::R10, Gpr::Rax);
        asm.shr_imm(Gpr::R10, 48);
        asm.cmp32_ri(Gpr::R10, INT32_HI);
        asm.jcc(Cond::Ne, try_f64);
        asm.mov_rr(Gpr::R11, Gpr::Rdx);
        asm.shr_imm(Gpr::R11, 48);
        asm.cmp32_ri(Gpr::R11, INT32_HI);
        asm.jcc(Cond::Ne, try_f64);

        match op {
            ArithOp::Add => {
                asm.add32_rr(Gpr::Rax, Gpr::Rdx);
                asm.jcc(Cond::O, slow);
            }
            ArithOp::Sub => {
                asm.sub32_rr(Gpr::Rax, Gpr::Rdx);
                asm.jcc(Cond::O, slow);
            }
            ArithOp::Mul => {
                // Save original signs in R8d to detect `-0.0` (`result == 0 && (lhs | rhs) < 0`).
                asm.mov32_rr(Gpr::R8, Gpr::Rax);
                asm.or32_rr(Gpr::R8, Gpr::Rdx);
                asm.imul32_rr(Gpr::Rax, Gpr::Rdx);
                asm.jcc(Cond::O, slow);
                let mul_ok = self.masm.new_label();
                let asm = self.masm.asm_mut();
                asm.test32_rr(Gpr::Rax, Gpr::Rax);
                asm.jcc(Cond::Ne, mul_ok);
                asm.test32_rr(Gpr::R8, Gpr::R8);
                asm.jcc(Cond::S, slow);
                let _ = self.masm.bind(mul_ok);
            }
            ArithOp::Mod => {
                // Fast positive Int32 `%`: `lhs >= 0 && rhs > 0` avoids `-0.0` and `INT32_MIN % -1`.
                asm.test32_rr(Gpr::Rax, Gpr::Rax);
                asm.jcc(Cond::S, slow);
                asm.test32_rr(Gpr::Rdx, Gpr::Rdx);
                asm.jcc(Cond::Le, slow);
                asm.mov32_rr(Gpr::Rcx, Gpr::Rdx);
                asm.cdq();
                asm.idiv32_r(Gpr::Rcx);
                asm.mov32_rr(Gpr::Rax, Gpr::Rdx);
            }
            ArithOp::Div => {}
        }

        self.box_int32_rax();
        self.emit_or_feedback_bits(fb_slot, type_bits::INT32);
        self.emit_store_non_rc_rax(dst);
        self.masm.jump(done);

        if op == ArithOp::Mod {
            let _ = self.masm.bind(done);
        } else {
            let _ = self.masm.bind(try_f64);
            self.emit_f64_arith_body(op, dst, fb_slot, slow, done);
        }
    }

    fn emit_f64_arith_body(
        &mut self,
        op: ArithOp,
        dst: RegisterOperand,
        fb_slot: IndexOperand,
        slow: Label,
        done: Label,
    ) {
        self.emit_to_f64(Gpr::Rax, Xmm::Xmm0, Gpr::R10, slow);
        self.emit_to_f64(Gpr::Rdx, Xmm::Xmm1, Gpr::R11, slow);
        let asm = self.masm.asm_mut();
        match op {
            ArithOp::Add => asm.addsd(Xmm::Xmm0, Xmm::Xmm1),
            ArithOp::Sub => asm.subsd(Xmm::Xmm0, Xmm::Xmm1),
            ArithOp::Mul => asm.mulsd(Xmm::Xmm0, Xmm::Xmm1),
            ArithOp::Div => asm.divsd(Xmm::Xmm0, Xmm::Xmm1),
            ArithOp::Mod => {}
        }
        self.emit_box_f64_xmm0_to_rax();
        self.emit_or_feedback_bits(fb_slot, type_bits::DOUBLE);
        self.emit_store_non_rc_rax(dst);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `Int32` bitwise `&`, `|`, `^`, `<<`, `>>`, `>>>`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_binary_bitwise(
        &mut self,
        op: BitOp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        fb_slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);

        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(lhs));
        asm.mov_rm(Gpr::Rdx, reg_mem(rhs));
        asm.mov_rr(Gpr::R10, Gpr::Rax);
        asm.shr_imm(Gpr::R10, 48);
        asm.cmp32_ri(Gpr::R10, INT32_HI);
        asm.jcc(Cond::Ne, slow);
        asm.mov_rr(Gpr::R11, Gpr::Rdx);
        asm.shr_imm(Gpr::R11, 48);
        asm.cmp32_ri(Gpr::R11, INT32_HI);
        asm.jcc(Cond::Ne, slow);

        match op {
            BitOp::And => asm.and32_rr(Gpr::Rax, Gpr::Rdx),
            BitOp::Or => asm.or32_rr(Gpr::Rax, Gpr::Rdx),
            BitOp::Xor => asm.xor32_rr(Gpr::Rax, Gpr::Rdx),
            BitOp::Shl => {
                asm.mov32_rr(Gpr::Rcx, Gpr::Rdx);
                asm.shl32_cl(Gpr::Rax);
            }
            BitOp::Sar => {
                asm.mov32_rr(Gpr::Rcx, Gpr::Rdx);
                asm.sar32_cl(Gpr::Rax);
            }
            BitOp::Shr => {
                asm.mov32_rr(Gpr::Rcx, Gpr::Rdx);
                asm.shr32_cl(Gpr::Rax);
                // Unsigned results >= 2^31 must become Float64 via slow path.
                asm.test32_rr(Gpr::Rax, Gpr::Rax);
                asm.jcc(Cond::S, slow);
            }
        }

        self.box_int32_rax();
        self.emit_or_feedback_bits(fb_slot, type_bits::INT32);
        self.emit_store_non_rc_rax(dst);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `Inc` (`+1`) or `Dec` (`-1`) on an `Int32` operand.
    pub(crate) fn emit_inc_dec(
        &mut self,
        is_inc: bool,
        dst: RegisterOperand,
        src: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(src));
        asm.mov_rr(Gpr::R10, Gpr::Rax);
        asm.shr_imm(Gpr::R10, 48);
        asm.cmp32_ri(Gpr::R10, INT32_HI);
        asm.jcc(Cond::Ne, slow);
        if is_inc {
            asm.add32_ri(Gpr::Rax, 1);
        } else {
            asm.sub32_ri(Gpr::Rax, 1);
        }
        asm.jcc(Cond::O, slow);
        self.box_int32_rax();
        self.emit_store_non_rc_rax(dst);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `Neg` (non-zero `Int32`), `BitNot` (`Int32`), or `LogicalNot` (`Bool`/`Int32`).
    pub(crate) fn emit_unary_int(
        &mut self,
        kind: u8,
        value: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(value));
        asm.mov_rr(Gpr::R10, Gpr::Rax);
        asm.shr_imm(Gpr::R10, 48);
        match kind {
            0 => {
                // Neg: reject 0 (-0.0) and i32::MIN (overflow).
                asm.cmp32_ri(Gpr::R10, INT32_HI);
                asm.jcc(Cond::Ne, slow);
                asm.test32_rr(Gpr::Rax, Gpr::Rax);
                asm.jcc(Cond::E, slow);
                asm.neg32(Gpr::Rax);
                asm.jcc(Cond::O, slow);
                self.box_int32_rax();
            }
            1 => {
                // BitNot: `~i32`.
                asm.cmp32_ri(Gpr::R10, INT32_HI);
                asm.jcc(Cond::Ne, slow);
                asm.not32(Gpr::Rax);
                self.box_int32_rax();
            }
            _ => {
                // LogicalNot: fast path for Bool.
                asm.cmp32_ri(Gpr::R10, BOOL_HI);
                asm.jcc(Cond::Ne, slow);
                asm.xor_ri(Gpr::Rax, 1);
            }
        }
        self.emit_store_non_rc_rax(value);
        let _ = self.masm.bind(done);
    }

    /// Emits inline comparison producing a NaN-boxed `Bool` into `dst`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_compare(
        &mut self,
        op: CmpOp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        fb_slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let try_f64 = self.masm.new_label();
        let try_str = self.masm.new_label();

        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(lhs));
        asm.mov_rm(Gpr::Rdx, reg_mem(rhs));
        asm.mov_rr(Gpr::R10, Gpr::Rax);
        asm.shr_imm(Gpr::R10, 48);
        asm.cmp32_ri(Gpr::R10, INT32_HI);
        asm.jcc(Cond::Ne, try_str);
        asm.mov_rr(Gpr::R11, Gpr::Rdx);
        asm.shr_imm(Gpr::R11, 48);
        asm.cmp32_ri(Gpr::R11, INT32_HI);
        asm.jcc(Cond::Ne, try_f64);

        asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        asm.setcc_r(op.int_cond(), Gpr::Rax);
        asm.and32_ri(Gpr::Rax, 1);
        asm.mov_ri64(Gpr::R10, BOOLEAN_TAG);
        asm.or_rr(Gpr::Rax, Gpr::R10);
        self.emit_or_feedback_bits(fb_slot, compare_bits::INT32);
        self.emit_store_non_rc_rax(dst);
        self.masm.jump(done);

        // Fast path for Latin-1 `HeapString` comparisons (`c === 'M'`, `c >= '0'`, `c <= '9'`).
        let _ = self.masm.bind(try_str);
        let asm = self.masm.asm_mut();
        asm.cmp32_ri(Gpr::R10, HEAP_STRING_HI);
        asm.jcc(Cond::Ne, try_f64);
        asm.mov_rr(Gpr::R11, Gpr::Rdx);
        asm.shr_imm(Gpr::R11, 48);
        asm.cmp32_ri(Gpr::R11, HEAP_STRING_HI);
        asm.jcc(Cond::Ne, slow);
        if matches!(op, CmpOp::StrictEq | CmpOp::StrictNe) {
            let not_same = self.masm.new_label();
            let asm = self.masm.asm_mut();
            asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
            asm.jcc(Cond::Ne, not_same);
            self.masm.load_imm64(
                Gpr::Rax,
                if op == CmpOp::StrictEq {
                    TRUE_BITS
                } else {
                    FALSE_BITS
                },
            );
            self.emit_or_feedback_bits(fb_slot, compare_bits::STRING);
            self.emit_store_non_rc_rax(dst);
            self.masm.jump(done);
            let _ = self.masm.bind(not_same);
        }
        // Single-byte Latin-1 `StringCell` comparison (`len == 1 && !UTF16`).
        let asm = self.masm.asm_mut();
        asm.shl_imm(Gpr::Rax, 16);
        asm.shr_imm(Gpr::Rax, 16);
        asm.shl_imm(Gpr::Rdx, 16);
        asm.shr_imm(Gpr::Rdx, 16);
        asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rax, STRING_CELL_LEN_OFFSET as i32));
        asm.cmp32_ri(Gpr::R10, 1);
        asm.jcc(Cond::Ne, slow);
        asm.mov32_rm(Gpr::R11, Mem::disp(Gpr::Rdx, STRING_CELL_LEN_OFFSET as i32));
        asm.cmp32_ri(Gpr::R11, 1);
        asm.jcc(Cond::Ne, slow);
        asm.mov32_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rax, STRING_CELL_FLAGS_OFFSET as i32),
        );
        asm.mov32_rm(
            Gpr::R11,
            Mem::disp(Gpr::Rdx, STRING_CELL_FLAGS_OFFSET as i32),
        );
        asm.or32_rr(Gpr::R10, Gpr::R11);
        asm.test32_ri(Gpr::R10, STRING_CELL_FLAG_UTF16);
        asm.jcc(Cond::Ne, slow);
        asm.movzx_rm8(
            Gpr::Rax,
            Mem::disp(Gpr::Rax, STRING_CELL_DATA_OFFSET as i32),
        );
        asm.movzx_rm8(
            Gpr::Rdx,
            Mem::disp(Gpr::Rdx, STRING_CELL_DATA_OFFSET as i32),
        );
        asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        let ucond = match op {
            CmpOp::Lt => Cond::B,
            CmpOp::Le => Cond::Be,
            CmpOp::Gt => Cond::A,
            CmpOp::Ge => Cond::Ae,
            CmpOp::StrictEq => Cond::E,
            CmpOp::StrictNe => Cond::Ne,
        };
        asm.setcc_r(ucond, Gpr::Rax);
        asm.and32_ri(Gpr::Rax, 1);
        asm.mov_ri64(Gpr::R10, BOOLEAN_TAG);
        asm.or_rr(Gpr::Rax, Gpr::R10);
        self.emit_or_feedback_bits(fb_slot, compare_bits::STRING);
        self.emit_store_non_rc_rax(dst);
        self.masm.jump(done);

        let _ = self.masm.bind(try_f64);
        self.emit_to_f64(Gpr::Rax, Xmm::Xmm0, Gpr::R10, slow);
        self.emit_to_f64(Gpr::Rdx, Xmm::Xmm1, Gpr::R11, slow);
        self.emit_f64_compare_to_bool(op);
        self.emit_or_feedback_bits(fb_slot, compare_bits::NUMBER);
        self.emit_store_non_rc_rax(dst);
        let _ = self.masm.bind(done);
    }

    fn emit_f64_compare_to_bool(&mut self, op: CmpOp) {
        let on_nan = self.masm.new_label();
        let boxed = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.ucomisd(Xmm::Xmm0, Xmm::Xmm1);
        asm.jcc(Cond::P, on_nan);
        let cond = match op {
            CmpOp::Lt => Cond::B,
            CmpOp::Le => Cond::Be,
            CmpOp::Gt => Cond::A,
            CmpOp::Ge => Cond::Ae,
            CmpOp::StrictEq => Cond::E,
            CmpOp::StrictNe => Cond::Ne,
        };
        asm.setcc_r(cond, Gpr::Rax);
        asm.and32_ri(Gpr::Rax, 1);
        asm.mov_ri64(Gpr::R10, BOOLEAN_TAG);
        asm.or_rr(Gpr::Rax, Gpr::R10);
        asm.jmp(boxed);

        let _ = self.masm.bind(on_nan);
        self.masm.asm_mut().mov_ri64(
            Gpr::Rax,
            if op == CmpOp::StrictNe {
                TRUE_BITS
            } else {
                FALSE_BITS
            },
        );
        let _ = self.masm.bind(boxed);
    }

    /// Emits fused relational comparison + jump (`JumpIfNotLessThan`, `JumpIfNotLessThanOrEqual`,
    /// `JumpIfNotGreaterThan`, `JumpIfNotGreaterThanOrEqual`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_fused_cmp_jump(
        &mut self,
        op: CmpOp,
        address: Address,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        fb_slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let target = self.label_for_pc(u32::from(address));
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let try_f64 = self.masm.new_label();
        let try_str = self.masm.new_label();

        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(lhs));
        asm.mov_rm(Gpr::Rdx, reg_mem(rhs));
        asm.mov_rr(Gpr::R10, Gpr::Rax);
        asm.shr_imm(Gpr::R10, 48);
        asm.cmp32_ri(Gpr::R10, INT32_HI);
        asm.jcc(Cond::Ne, try_str);
        asm.mov_rr(Gpr::R11, Gpr::Rdx);
        asm.shr_imm(Gpr::R11, 48);
        asm.cmp32_ri(Gpr::R11, INT32_HI);
        asm.jcc(Cond::Ne, try_f64);

        self.emit_or_feedback_bits(fb_slot, compare_bits::INT32);
        let asm = self.masm.asm_mut();
        asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        asm.jcc(op.int_cond().invert(), target);
        asm.jmp(done);

        // Single-byte Latin-1 `HeapString` relational comparison + jump (`c >= '0'`, `c <= '9'`).
        let _ = self.masm.bind(try_str);
        let asm = self.masm.asm_mut();
        asm.cmp32_ri(Gpr::R10, HEAP_STRING_HI);
        asm.jcc(Cond::Ne, try_f64);
        asm.mov_rr(Gpr::R11, Gpr::Rdx);
        asm.shr_imm(Gpr::R11, 48);
        asm.cmp32_ri(Gpr::R11, HEAP_STRING_HI);
        asm.jcc(Cond::Ne, slow);
        asm.shl_imm(Gpr::Rax, 16);
        asm.shr_imm(Gpr::Rax, 16);
        asm.shl_imm(Gpr::Rdx, 16);
        asm.shr_imm(Gpr::Rdx, 16);
        asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rax, STRING_CELL_LEN_OFFSET as i32));
        asm.cmp32_ri(Gpr::R10, 1);
        asm.jcc(Cond::Ne, slow);
        asm.mov32_rm(Gpr::R11, Mem::disp(Gpr::Rdx, STRING_CELL_LEN_OFFSET as i32));
        asm.cmp32_ri(Gpr::R11, 1);
        asm.jcc(Cond::Ne, slow);
        asm.mov32_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rax, STRING_CELL_FLAGS_OFFSET as i32),
        );
        asm.mov32_rm(
            Gpr::R11,
            Mem::disp(Gpr::Rdx, STRING_CELL_FLAGS_OFFSET as i32),
        );
        asm.or32_rr(Gpr::R10, Gpr::R11);
        asm.test32_ri(Gpr::R10, STRING_CELL_FLAG_UTF16);
        asm.jcc(Cond::Ne, slow);
        self.emit_or_feedback_bits(fb_slot, compare_bits::STRING);
        let asm = self.masm.asm_mut();
        asm.movzx_rm8(
            Gpr::Rax,
            Mem::disp(Gpr::Rax, STRING_CELL_DATA_OFFSET as i32),
        );
        asm.movzx_rm8(
            Gpr::Rdx,
            Mem::disp(Gpr::Rdx, STRING_CELL_DATA_OFFSET as i32),
        );
        asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        let not_ucond = match op {
            CmpOp::Lt => Cond::Ae,
            CmpOp::Le => Cond::A,
            CmpOp::Gt => Cond::Be,
            CmpOp::Ge => Cond::B,
            CmpOp::StrictEq => Cond::Ne,
            CmpOp::StrictNe => Cond::E,
        };
        asm.jcc(not_ucond, target);
        asm.jmp(done);

        let _ = self.masm.bind(try_f64);
        self.emit_to_f64(Gpr::Rax, Xmm::Xmm0, Gpr::R10, slow);
        self.emit_to_f64(Gpr::Rdx, Xmm::Xmm1, Gpr::R11, slow);
        self.emit_or_feedback_bits(fb_slot, compare_bits::NUMBER);
        let asm = self.masm.asm_mut();
        asm.ucomisd(Xmm::Xmm0, Xmm::Xmm1);
        // Any NaN makes `<, <=, >, >=` false, so `!(lhs op rhs)` MUST jump to `target`.
        asm.jcc(Cond::P, target);
        let not_cond = match op {
            CmpOp::Lt => Cond::Ae,
            CmpOp::Le => Cond::A,
            CmpOp::Gt => Cond::Be,
            CmpOp::Ge => Cond::B,
            CmpOp::StrictEq => Cond::Ne,
            CmpOp::StrictNe => Cond::E,
        };
        asm.jcc(not_cond, target);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `JumpIfTrue` or `JumpIfFalse` with fast paths for `Bool`, `Int32`, `Null`,
    /// and `Undefined`.
    pub(crate) fn emit_jump_if_truthy(
        &mut self,
        jump_on_true: bool,
        address: Address,
        value: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let target = self.label_for_pc(u32::from(address));
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let check_int = self.masm.new_label();
        let check_nullish = self.masm.new_label();

        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(value));
        asm.mov_rr(Gpr::R10, Gpr::Rax);
        asm.shr_imm(Gpr::R10, 48);

        // Bool fast path (`TRUE_BITS` / `FALSE_BITS`).
        asm.cmp32_ri(Gpr::R10, BOOL_HI);
        asm.jcc(Cond::Ne, check_int);
        asm.test32_ri(Gpr::Rax, 1);
        asm.jcc(if jump_on_true { Cond::Ne } else { Cond::E }, target);
        asm.jmp(done);

        // Int32 fast path (`eax != 0`).
        let _ = self.masm.bind(check_int);
        let asm = self.masm.asm_mut();
        asm.cmp32_ri(Gpr::R10, INT32_HI);
        asm.jcc(Cond::Ne, check_nullish);
        asm.test32_rr(Gpr::Rax, Gpr::Rax);
        asm.jcc(if jump_on_true { Cond::Ne } else { Cond::E }, target);
        asm.jmp(done);

        // Null / Undefined fast path (always falsy).
        let _ = self.masm.bind(check_nullish);
        let asm = self.masm.asm_mut();
        asm.and_ri(Gpr::Rax, !1);
        asm.mov_ri64(Gpr::R11, NULL_BITS);
        asm.cmp_rr(Gpr::Rax, Gpr::R11);
        asm.jcc(Cond::Ne, slow);
        if !jump_on_true {
            asm.jmp(target);
        }
        let _ = self.masm.bind(done);
    }

    /// Emits inline `JumpIfNotUndefined`, `JumpIfNullOrUndefined`, or `Coalesce`.
    pub(crate) fn emit_jump_if_nullish(
        &mut self,
        kind: NullishJumpKind,
        address: Address,
        value: RegisterOperand,
    ) {
        let target = self.label_for_pc(u32::from(address));
        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(value));
        match kind {
            NullishJumpKind::NotUndefined => {
                asm.mov_ri64(Gpr::R10, UNDEFINED_BITS);
                asm.cmp_rr(Gpr::Rax, Gpr::R10);
                asm.jcc(Cond::Ne, target);
            }
            NullishJumpKind::NullOrUndefined => {
                // `(raw & !1) == NULL_BITS` matches `NULL_BITS` and `UNDEFINED_BITS` exclusively.
                asm.and_ri(Gpr::Rax, !1);
                asm.mov_ri64(Gpr::R10, NULL_BITS);
                asm.cmp_rr(Gpr::Rax, Gpr::R10);
                asm.jcc(Cond::E, target);
            }
            NullishJumpKind::NotNullOrUndefined => {
                asm.and_ri(Gpr::Rax, !1);
                asm.mov_ri64(Gpr::R10, NULL_BITS);
                asm.cmp_rr(Gpr::Rax, Gpr::R10);
                asm.jcc(Cond::Ne, target);
            }
        }
    }

    /// Emits inline `Case` (`if value === condition { goto target }`) with fast paths for
    /// `Int32` and `HeapString` (including single-instruction pointer hit and 1-byte Latin-1
    /// comparison), eliminating `T1Exit::JumpPc` on `switch` statements.
    pub(crate) fn emit_case(
        &mut self,
        address: Address,
        value: RegisterOperand,
        condition: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) {
        self.emit_strict_eq_jump(true, address, value, condition, pc, next_pc);
    }

    /// Emits inline `JumpIfNotEqual` (`if lhs != rhs { goto target }`) for `Int32` and
    /// `HeapString` operands.
    pub(crate) fn emit_jump_if_not_equal(
        &mut self,
        address: Address,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) {
        self.emit_strict_eq_jump(false, address, lhs, rhs, pc, next_pc);
    }

    fn emit_strict_eq_jump(
        &mut self,
        jump_on_eq: bool,
        address: Address,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let target = self.label_for_pc(u32::from(address));
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let check_heap_str = self.masm.new_label();
        let on_eq = if jump_on_eq { target } else { done };
        let on_ne = if jump_on_eq { done } else { target };

        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(lhs));
        asm.mov_rm(Gpr::Rdx, reg_mem(rhs));
        asm.mov_rr(Gpr::R10, Gpr::Rax);
        asm.shr_imm(Gpr::R10, 48);
        asm.mov_rr(Gpr::R11, Gpr::Rdx);
        asm.shr_imm(Gpr::R11, 48);

        // Int32 fast path: both `INT32_TAG` -> direct 32-bit compare.
        asm.cmp32_ri(Gpr::R10, INT32_HI);
        asm.jcc(Cond::Ne, check_heap_str);
        asm.cmp32_ri(Gpr::R11, INT32_HI);
        asm.jcc(Cond::Ne, slow);
        asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        asm.jcc(Cond::E, on_eq);
        if !jump_on_eq {
            asm.jmp(target);
        } else {
            asm.jmp(done);
        }

        // HeapString fast path: bit equality -> equal; different len or 1-byte Latin-1 -> exact.
        let _ = self.masm.bind(check_heap_str);
        let asm = self.masm.asm_mut();
        asm.cmp32_ri(Gpr::R10, HEAP_STRING_HI);
        asm.jcc(Cond::Ne, slow);
        asm.cmp32_ri(Gpr::R11, HEAP_STRING_HI);
        asm.jcc(Cond::Ne, slow);
        asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
        asm.jcc(Cond::E, on_eq);

        asm.shl_imm(Gpr::Rax, 16);
        asm.shr_imm(Gpr::Rax, 16);
        asm.shl_imm(Gpr::Rdx, 16);
        asm.shr_imm(Gpr::Rdx, 16);
        asm.mov32_rm(Gpr::R10, Mem::disp(Gpr::Rax, STRING_CELL_LEN_OFFSET as i32));
        asm.mov32_rm(Gpr::R11, Mem::disp(Gpr::Rdx, STRING_CELL_LEN_OFFSET as i32));
        asm.cmp32_rr(Gpr::R10, Gpr::R11);
        asm.jcc(Cond::Ne, on_ne);
        asm.cmp32_ri(Gpr::R10, 1);
        asm.jcc(Cond::Ne, slow);
        asm.mov32_rm(
            Gpr::R10,
            Mem::disp(Gpr::Rax, STRING_CELL_FLAGS_OFFSET as i32),
        );
        asm.mov32_rm(
            Gpr::R11,
            Mem::disp(Gpr::Rdx, STRING_CELL_FLAGS_OFFSET as i32),
        );
        asm.or32_rr(Gpr::R10, Gpr::R11);
        asm.test32_ri(Gpr::R10, STRING_CELL_FLAG_UTF16);
        asm.jcc(Cond::Ne, slow);
        asm.movzx_rm8(
            Gpr::Rax,
            Mem::disp(Gpr::Rax, STRING_CELL_DATA_OFFSET as i32),
        );
        asm.movzx_rm8(
            Gpr::Rdx,
            Mem::disp(Gpr::Rdx, STRING_CELL_DATA_OFFSET as i32),
        );
        asm.cmp32_rr(Gpr::Rax, Gpr::Rdx);
        asm.jcc(Cond::E, on_eq);
        if !jump_on_eq {
            asm.jmp(target);
        }
        let _ = self.masm.bind(done);
    }

    /// Emits inline `JumpLoop` deducting `FeedbackVector::budget` directly and jumping back with
    /// zero Rust calls while budget > 0 (falling back when budget expires or a custom loop limit
    /// is active).
    pub(crate) fn emit_jump_loop(&mut self, address: Address, pc: u32, next_pc: u32) {
        let target_u32 = u32::from(address);
        let target = self.label_for_pc(target_u32);
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let back_dist = next_pc.saturating_sub(target_u32).clamp(1, 256) as i32;

        let asm = self.masm.asm_mut();
        // Check `rctx.loop_limit_active == 0` and `R14 (FB) != null`.
        asm.movzx_rm8(
            Gpr::R10,
            Mem::disp(
                super::compiler::REG_RCTX,
                super::trampoline::RCTX_LOOP_LIMIT_OFFSET,
            ),
        );
        asm.test32_rr(Gpr::R10, Gpr::R10);
        asm.jcc(Cond::Ne, slow);
        asm.test_rr(REG_FB, REG_FB);
        asm.jcc(Cond::E, slow);

        // Deduct `back_dist` from `FeedbackVector::budget`; jump to `slow` only on expiry (<= 0).
        asm.mov32_rm(Gpr::R10, Mem::disp(REG_FB, BUDGET_OFFSET));
        asm.sub32_ri(Gpr::R10, back_dist);
        asm.mov32_mr(Mem::disp(REG_FB, BUDGET_OFFSET), Gpr::R10);
        asm.jcc(Cond::Le, slow);
        asm.jmp(target);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `GetArgument { index, dst }` reading non-RC arguments directly from
    /// `rctx.args_ptr`, or storing `undefined` when `index >= rctx.argc`.
    pub(crate) fn emit_get_argument(
        &mut self,
        index: IndexOperand,
        dst: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let idx = u32::from(index);
        let Some(byte_disp) = idx.checked_mul(8).and_then(|v| i32::try_from(v).ok()) else {
            self.emit_rt_exec_opcode(pc, next_pc);
            return;
        };
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let out_of_bounds = self.masm.new_label();
        let store = self.masm.new_label();

        let asm = self.masm.asm_mut();
        asm.mov32_rm(
            Gpr::R10,
            Mem::disp(
                super::compiler::REG_RCTX,
                super::trampoline::RCTX_ARGC_OFFSET,
            ),
        );
        asm.cmp32_ri(Gpr::R10, idx.cast_signed());
        asm.jcc(Cond::Be, out_of_bounds);
        asm.mov_rm(
            Gpr::R10,
            Mem::disp(
                super::compiler::REG_RCTX,
                super::trampoline::RCTX_ARGS_PTR_OFFSET,
            ),
        );
        asm.mov_rm(Gpr::Rax, Mem::disp(Gpr::R10, byte_disp));
        // Fall back if the copied argument is an external RC leaf (`String`/`Symbol`/`BigInt`).
        asm.mov_rr(Gpr::R11, Gpr::Rax);
        asm.shr_imm(Gpr::R11, 48);
        asm.sub32_ri(Gpr::R11, super::compiler::EXTERNAL_RC_TAG_BASE);
        asm.cmp32_ri(Gpr::R11, super::compiler::EXTERNAL_RC_TAG_SPAN);
        asm.jcc(Cond::Be, slow);
        asm.jmp(store);

        let _ = self.masm.bind(out_of_bounds);
        self.masm.load_imm64(Gpr::Rax, UNDEFINED_BITS);
        let _ = self.masm.bind(store);
        self.emit_store_non_rc_rax(dst);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `SetAccumulator { src }` writing non-RC values straight to `vm.return_value`.
    pub(crate) fn emit_set_accumulator(&mut self, src: RegisterOperand, pc: u32, next_pc: u32) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::Rax, reg_mem(src));
        asm.mov_rr(Gpr::R11, Gpr::Rax);
        asm.shr_imm(Gpr::R11, 48);
        asm.sub32_ri(Gpr::R11, super::compiler::EXTERNAL_RC_TAG_BASE);
        asm.cmp32_ri(Gpr::R11, super::compiler::EXTERNAL_RC_TAG_SPAN);
        asm.jcc(Cond::Be, slow);

        asm.mov_rm(
            Gpr::R10,
            Mem::disp(
                super::compiler::REG_RCTX,
                super::trampoline::RCTX_RET_VAL_PTR_OFFSET,
            ),
        );
        asm.mov_rm(Gpr::Rdx, Mem::base(Gpr::R10));
        asm.mov_rr(Gpr::R11, Gpr::Rdx);
        asm.shr_imm(Gpr::R11, 48);
        asm.sub32_ri(Gpr::R11, super::compiler::EXTERNAL_RC_TAG_BASE);
        asm.cmp32_ri(Gpr::R11, super::compiler::EXTERNAL_RC_TAG_SPAN);
        asm.jcc(Cond::Be, slow);
        asm.mov_mr(Mem::base(Gpr::R10), Gpr::Rax);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `SetRegisterFromAccumulator { dst }` for non-RC return values.
    pub(crate) fn emit_get_accumulator(&mut self, dst: RegisterOperand, pc: u32, next_pc: u32) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let asm = self.masm.asm_mut();
        asm.mov_rm(
            Gpr::R10,
            Mem::disp(
                super::compiler::REG_RCTX,
                super::trampoline::RCTX_RET_VAL_PTR_OFFSET,
            ),
        );
        asm.mov_rm(Gpr::Rax, Mem::base(Gpr::R10));
        asm.mov_rr(Gpr::R11, Gpr::Rax);
        asm.shr_imm(Gpr::R11, 48);
        asm.sub32_ri(Gpr::R11, super::compiler::EXTERNAL_RC_TAG_BASE);
        asm.cmp32_ri(Gpr::R11, super::compiler::EXTERNAL_RC_TAG_SPAN);
        asm.jcc(Cond::Be, slow);
        self.emit_store_non_rc_rax(dst);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `CheckReturn` skipping the helper completely for non-constructor frames.
    pub(crate) fn emit_check_return(&mut self, pc: u32, next_pc: u32) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let asm = self.masm.asm_mut();
        asm.movzx_rm8(
            Gpr::R10,
            Mem::disp(
                super::compiler::REG_RCTX,
                super::trampoline::RCTX_IS_CONSTRUCT_OFFSET,
            ),
        );
        asm.test32_rr(Gpr::R10, Gpr::R10);
        asm.jcc(Cond::Ne, slow);
        let _ = self.masm.bind(done);
    }
}
