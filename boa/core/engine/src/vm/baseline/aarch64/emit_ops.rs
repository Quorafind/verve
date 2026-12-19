//! Inline `AArch64` templates for arithmetic, bitwise, unary, comparison, branch, and `JumpLoop`
//! opcodes (JIT v2 J6-6).
//!
//! All slow paths (overflow, string concat, non-numeric operands, expired loop budgets) jump
//! out-of-line to cold stubs emitted at the end of the function so hot loops stay dense in icache.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    BOOLEAN_TAG, CANONICAL_NAN, FALSE_BITS, FEEDBACK_SLOT_BITS_OFFSET, FEEDBACK_SLOT_SIZE,
    FEEDBACK_VECTOR_BUDGET_OFFSET, FEEDBACK_VECTOR_SLOTS_OFFSET, HEAP_STRING_TAG, NULL_BITS,
    STRING_CELL_DATA_OFFSET, STRING_CELL_FLAG_UTF16, STRING_CELL_FLAGS_OFFSET,
    STRING_CELL_LEN_OFFSET, TRUE_BITS, UNDEFINED_BITS, compare_bits, type_bits,
};
use boa_masm::Label;
use boa_masm::aarch64::{Cond, Fpr, Gpr, Mem};
use boa_masm::macro_asm::MacroAssembler;

use crate::vm::opcode::{Address, IndexOperand, RegisterOperand};

use super::super::trampoline::{
    RCTX_ARGC_OFFSET, RCTX_ARGS_PTR_OFFSET, RCTX_IS_CONSTRUCT_OFFSET, RCTX_LOOP_LIMIT_OFFSET,
    RCTX_RET_VAL_PTR_OFFSET,
};
use super::compiler::BaselineCompilerA64;
use super::{
    INT32_HI, REG_FB, REG_RCTX, SCRATCH_ADDR, emit_box_int32, emit_branch_if_rc_leaf,
    emit_cmp_tag_hi, emit_cmp32_imm_any, emit_ldr32_disp, emit_ldr64_disp, emit_ldrb_disp,
    emit_orr32_mask, emit_str32_disp, emit_strb_disp, emit_strip_tag, emit_tst32_mask,
};

const BOOL_HI: u16 = (BOOLEAN_TAG >> 48) as u16;
const HEAP_STRING_HI: u16 = (HEAP_STRING_TAG >> 48) as u16;
/// `0x7FF9..=0x7FFF` are the 7 non-float NaN-boxing tag upper-16-bit prefixes.
const NON_FLOAT_TAG_BASE: u16 = INT32_HI;
const NON_FLOAT_TAG_SPAN: u32 = 6;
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
    /// Signed integer (and ordered IEEE-754 `fcmp` after ruling out `Vs`/`NaN`) condition code.
    const fn signed_cond(self) -> Cond {
        match self {
            Self::Lt => Cond::Lt,
            Self::Le => Cond::Le,
            Self::Gt => Cond::Gt,
            Self::Ge => Cond::Ge,
            Self::StrictEq => Cond::Eq,
            Self::StrictNe => Cond::Ne,
        }
    }

    /// Unsigned integer condition code (used for Latin-1 byte comparisons).
    const fn unsigned_cond(self) -> Cond {
        match self {
            Self::Lt => Cond::LO,
            Self::Le => Cond::Ls,
            Self::Gt => Cond::Hi,
            Self::Ge => Cond::HS,
            Self::StrictEq => Cond::Eq,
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
    Nullish,
    NotNullish,
}

impl BaselineCompilerA64<'_> {
    /// Records monotonic feedback `bits` at `slot` using `X21` (`FB`) if non-null.
    ///
    /// Preserves `X0..X10` and `D0..D1`; clobbers only `X11`, `SCRATCH_ADDR`, and flags.
    pub(crate) fn emit_or_feedback_bits(&mut self, slot: IndexOperand, bits: u8) {
        if !self.has_feedback {
            return;
        }
        let Some(off) = fb_bits_offset(slot) else {
            return;
        };
        let skip = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.cbz(REG_FB, skip);
        emit_ldrb_disp(asm, Gpr::X11, REG_FB, off);
        emit_orr32_mask(asm, Gpr::X11, Gpr::X11, u32::from(bits));
        emit_strb_disp(asm, Gpr::X11, REG_FB, off);
        let _ = self.masm.bind(skip);
    }

    /// Materializes canonical NaN-boxed `Bool` in `X0` from the current flags matching `cond`.
    #[inline]
    fn box_bool_x0(&mut self, cond: Cond) {
        let asm = self.masm.asm_mut();
        asm.cset32(Gpr::X0, cond);
        asm.movk(Gpr::X0, BOOL_HI, 3);
    }

    /// Converts a NaN-boxed value in `src` (`Int32` or `Float64`) into `dst_fpr`, branching to
    /// `slow` for any non-numeric tag. Clobbers `scratch` and `SCRATCH_ADDR`.
    fn emit_to_f64(&mut self, src: Gpr, dst_fpr: Fpr, scratch: Gpr, slow: Label) {
        let is_int = self.masm.new_label();
        let done = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.lsr_imm(scratch, src, 48);
        emit_cmp_tag_hi(asm, scratch, INT32_HI);
        asm.b_cond(Cond::Eq, is_int);
        emit_cmp_tag_hi(asm, scratch, HEAP_STRING_HI);
        asm.b_cond(Cond::Eq, slow);
        // Any upper-16-bit tag in `0x7FF9..=0x7FFF` is non-float; everything else is IEEE-754 f64.
        asm.movz32(SCRATCH_ADDR, NON_FLOAT_TAG_BASE, 0);
        asm.sub32_reg(scratch, scratch, SCRATCH_ADDR);
        asm.cmp32_imm(scratch, NON_FLOAT_TAG_SPAN);
        asm.b_cond(Cond::Ls, slow);
        asm.fmov_dg(dst_fpr, src);
        asm.b(done);

        let _ = self.masm.bind(is_int);
        self.masm.asm_mut().scvtf_32(dst_fpr, src);
        let _ = self.masm.bind(done);
    }

    /// Canonicalizes `D0` (`NaN -> CANONICAL_NAN`) into `X0`.
    fn emit_box_f64_d0_to_x0(&mut self) {
        let not_nan = self.masm.new_label();
        let done = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.fcmp(Fpr::D0, Fpr::D0);
        asm.b_cond(Cond::Vc, not_nan);
        asm.mov_imm64(Gpr::X0, CANONICAL_NAN);
        asm.b(done);

        let _ = self.masm.bind(not_nan);
        self.masm.asm_mut().fmov_gd(Gpr::X0, Fpr::D0);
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

        self.emit_load_reg(Gpr::X0, lhs);
        self.emit_load_reg(Gpr::X1, rhs);

        if op == ArithOp::Div {
            self.emit_f64_arith_body(op, dst, fb_slot, slow, done);
            return;
        }

        let try_f64 = if op == ArithOp::Mod {
            slow
        } else {
            self.masm.new_label()
        };

        let asm = self.masm.asm_mut();
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
        asm.b_cond(Cond::Ne, try_f64);
        asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, INT32_HI);
        asm.b_cond(Cond::Ne, try_f64);

        match op {
            ArithOp::Add => {
                asm.adds32_reg(Gpr::X0, Gpr::X0, Gpr::X1);
                asm.b_cond(Cond::Vs, slow);
            }
            ArithOp::Sub => {
                asm.subs32_reg(Gpr::X0, Gpr::X0, Gpr::X1);
                asm.b_cond(Cond::Vs, slow);
            }
            ArithOp::Mul => {
                // Save original sign bits in W9 to detect `-0.0` (`result == 0 && (lhs | rhs) < 0`).
                asm.orr32_reg(Gpr::X9, Gpr::X0, Gpr::X1);
                // 32x32->64 signed multiply + sign-extension check for exact 32-bit overflow.
                asm.smull(Gpr::X10, Gpr::X0, Gpr::X1);
                asm.sxtw(Gpr::X11, Gpr::X10);
                asm.cmp_reg(Gpr::X10, Gpr::X11);
                asm.b_cond(Cond::Ne, slow);
                asm.mov32_rr(Gpr::X0, Gpr::X10);
                let mul_ok = self.masm.new_label();
                let asm = self.masm.asm_mut();
                asm.cbnz32(Gpr::X0, mul_ok);
                asm.cmp32_imm(Gpr::X9, 0);
                asm.b_cond(Cond::Lt, slow);
                let _ = self.masm.bind(mul_ok);
            }
            ArithOp::Mod => {
                // Fast positive Int32 `%`: `lhs >= 0 && rhs > 0` avoids `-0.0` and `INT32_MIN % -1`.
                asm.cmp32_imm(Gpr::X0, 0);
                asm.b_cond(Cond::Lt, slow);
                asm.cmp32_imm(Gpr::X1, 0);
                asm.b_cond(Cond::Le, slow);
                asm.sdiv32(Gpr::X9, Gpr::X0, Gpr::X1);
                asm.msub32(Gpr::X0, Gpr::X9, Gpr::X1, Gpr::X0);
            }
            ArithOp::Div => {}
        }

        emit_box_int32(self.masm.asm_mut(), Gpr::X0);
        self.emit_or_feedback_bits(fb_slot, type_bits::INT32);
        self.emit_store_non_rc_x0(dst);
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
        self.emit_to_f64(Gpr::X0, Fpr::D0, Gpr::X9, slow);
        self.emit_to_f64(Gpr::X1, Fpr::D1, Gpr::X10, slow);
        let asm = self.masm.asm_mut();
        match op {
            ArithOp::Add => asm.fadd(Fpr::D0, Fpr::D0, Fpr::D1),
            ArithOp::Sub => asm.fsub(Fpr::D0, Fpr::D0, Fpr::D1),
            ArithOp::Mul => asm.fmul(Fpr::D0, Fpr::D0, Fpr::D1),
            ArithOp::Div => asm.fdiv(Fpr::D0, Fpr::D0, Fpr::D1),
            ArithOp::Mod => {}
        }
        self.emit_box_f64_d0_to_x0();
        self.emit_or_feedback_bits(fb_slot, type_bits::DOUBLE);
        self.emit_store_non_rc_x0(dst);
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

        self.emit_load_reg(Gpr::X0, lhs);
        self.emit_load_reg(Gpr::X1, rhs);
        let asm = self.masm.asm_mut();
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
        asm.b_cond(Cond::Ne, slow);
        asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, INT32_HI);
        asm.b_cond(Cond::Ne, slow);

        match op {
            BitOp::And => asm.and32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Or => asm.orr32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Xor => asm.eor32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Shl => asm.lsl32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Sar => asm.asr32_reg(Gpr::X0, Gpr::X0, Gpr::X1),
            BitOp::Shr => {
                asm.lsr32_reg(Gpr::X0, Gpr::X0, Gpr::X1);
                // Unsigned results >= 2^31 must become Float64 via slow path.
                asm.cmp32_imm(Gpr::X0, 0);
                asm.b_cond(Cond::Lt, slow);
            }
        }

        emit_box_int32(self.masm.asm_mut(), Gpr::X0);
        self.emit_or_feedback_bits(fb_slot, type_bits::INT32);
        self.emit_store_non_rc_x0(dst);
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
        self.emit_load_reg(Gpr::X0, src);
        let asm = self.masm.asm_mut();
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
        asm.b_cond(Cond::Ne, slow);
        if is_inc {
            asm.adds32_imm(Gpr::X0, Gpr::X0, 1);
        } else {
            asm.subs32_imm(Gpr::X0, Gpr::X0, 1);
        }
        asm.b_cond(Cond::Vs, slow);
        emit_box_int32(asm, Gpr::X0);
        self.emit_store_non_rc_x0(dst);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `Neg` (non-zero `Int32`), `BitNot` (`Int32`), or `LogicalNot` (`Bool`).
    pub(crate) fn emit_unary_int(
        &mut self,
        kind: u8,
        value: RegisterOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        self.emit_load_reg(Gpr::X0, value);
        let asm = self.masm.asm_mut();
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        match kind {
            0 => {
                // Neg: reject 0 (-0.0) and i32::MIN (overflow).
                emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
                asm.b_cond(Cond::Ne, slow);
                asm.cbz32(Gpr::X0, slow);
                asm.negs32(Gpr::X0, Gpr::X0);
                asm.b_cond(Cond::Vs, slow);
                emit_box_int32(asm, Gpr::X0);
            }
            1 => {
                // BitNot: `~i32`.
                emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
                asm.b_cond(Cond::Ne, slow);
                asm.mvn32(Gpr::X0, Gpr::X0);
                emit_box_int32(asm, Gpr::X0);
            }
            _ => {
                // LogicalNot: fast path for Bool (64-bit EOR preserves upper `BOOLEAN_TAG`).
                emit_cmp_tag_hi(asm, Gpr::X9, BOOL_HI);
                asm.b_cond(Cond::Ne, slow);
                asm.eor_imm(Gpr::X0, Gpr::X0, 1);
            }
        }
        self.emit_store_non_rc_x0(value);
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

        self.emit_load_reg(Gpr::X0, lhs);
        self.emit_load_reg(Gpr::X1, rhs);
        let asm = self.masm.asm_mut();
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
        asm.b_cond(Cond::Ne, try_str);
        asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, INT32_HI);
        asm.b_cond(Cond::Ne, try_f64);

        asm.cmp32_reg(Gpr::X0, Gpr::X1);
        self.box_bool_x0(op.signed_cond());
        self.emit_or_feedback_bits(fb_slot, compare_bits::INT32);
        self.emit_store_non_rc_x0(dst);
        self.masm.jump(done);

        // Fast path for Latin-1 `HeapString` comparisons (`c === 'M'`, `c >= '0'`, `c <= '9'`).
        let _ = self.masm.bind(try_str);
        let asm = self.masm.asm_mut();
        emit_cmp_tag_hi(asm, Gpr::X9, HEAP_STRING_HI);
        asm.b_cond(Cond::Ne, try_f64);
        asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, HEAP_STRING_HI);
        asm.b_cond(Cond::Ne, slow);
        if matches!(op, CmpOp::StrictEq | CmpOp::StrictNe) {
            let not_same = self.masm.new_label();
            let asm = self.masm.asm_mut();
            asm.cmp_reg(Gpr::X0, Gpr::X1);
            asm.b_cond(Cond::Ne, not_same);
            self.masm.load_imm64(
                Gpr::X0,
                if op == CmpOp::StrictEq {
                    TRUE_BITS
                } else {
                    FALSE_BITS
                },
            );
            self.emit_or_feedback_bits(fb_slot, compare_bits::STRING);
            self.emit_store_non_rc_x0(dst);
            self.masm.jump(done);
            let _ = self.masm.bind(not_same);
        }
        // Single-byte Latin-1 `StringCell` comparison (`len == 1 && !UTF16`).
        let asm = self.masm.asm_mut();
        emit_strip_tag(asm, Gpr::X0);
        emit_strip_tag(asm, Gpr::X1);
        emit_ldr32_disp(asm, Gpr::X9, Gpr::X0, STRING_CELL_LEN_OFFSET as i32);
        asm.cmp32_imm(Gpr::X9, 1);
        asm.b_cond(Cond::Ne, slow);
        emit_ldr32_disp(asm, Gpr::X10, Gpr::X1, STRING_CELL_LEN_OFFSET as i32);
        asm.cmp32_imm(Gpr::X10, 1);
        asm.b_cond(Cond::Ne, slow);
        emit_ldr32_disp(asm, Gpr::X9, Gpr::X0, STRING_CELL_FLAGS_OFFSET as i32);
        emit_ldr32_disp(asm, Gpr::X10, Gpr::X1, STRING_CELL_FLAGS_OFFSET as i32);
        asm.orr32_reg(Gpr::X9, Gpr::X9, Gpr::X10);
        emit_tst32_mask(asm, Gpr::X9, STRING_CELL_FLAG_UTF16);
        asm.b_cond(Cond::Ne, slow);
        emit_ldrb_disp(asm, Gpr::X0, Gpr::X0, STRING_CELL_DATA_OFFSET as i32);
        emit_ldrb_disp(asm, Gpr::X1, Gpr::X1, STRING_CELL_DATA_OFFSET as i32);
        asm.cmp32_reg(Gpr::X0, Gpr::X1);
        self.box_bool_x0(op.unsigned_cond());
        self.emit_or_feedback_bits(fb_slot, compare_bits::STRING);
        self.emit_store_non_rc_x0(dst);
        self.masm.jump(done);

        let _ = self.masm.bind(try_f64);
        self.emit_to_f64(Gpr::X0, Fpr::D0, Gpr::X9, slow);
        self.emit_to_f64(Gpr::X1, Fpr::D1, Gpr::X10, slow);
        self.emit_f64_compare_to_bool(op);
        self.emit_or_feedback_bits(fb_slot, compare_bits::NUMBER);
        self.emit_store_non_rc_x0(dst);
        let _ = self.masm.bind(done);
    }

    fn emit_f64_compare_to_bool(&mut self, op: CmpOp) {
        let on_nan = self.masm.new_label();
        let boxed = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.fcmp(Fpr::D0, Fpr::D1);
        asm.b_cond(Cond::Vs, on_nan);
        // With `V == 0` (ordered), A64 `Lt`/`Le`/`Gt`/`Ge`/`Eq`/`Ne` match IEEE-754 exactly.
        self.box_bool_x0(op.signed_cond());
        self.masm.jump(boxed);

        let _ = self.masm.bind(on_nan);
        self.masm.load_imm64(
            Gpr::X0,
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

        self.emit_load_reg(Gpr::X0, lhs);
        self.emit_load_reg(Gpr::X1, rhs);
        let asm = self.masm.asm_mut();
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
        asm.b_cond(Cond::Ne, try_str);
        asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, INT32_HI);
        asm.b_cond(Cond::Ne, try_f64);

        self.emit_or_feedback_bits(fb_slot, compare_bits::INT32);
        let asm = self.masm.asm_mut();
        asm.cmp32_reg(Gpr::X0, Gpr::X1);
        asm.b_cond(op.signed_cond().invert(), target);
        asm.b(done);

        // Single-byte Latin-1 `HeapString` relational comparison + jump (`c >= '0'`, `c <= '9'`).
        let _ = self.masm.bind(try_str);
        let asm = self.masm.asm_mut();
        emit_cmp_tag_hi(asm, Gpr::X9, HEAP_STRING_HI);
        asm.b_cond(Cond::Ne, try_f64);
        asm.lsr_imm(Gpr::X10, Gpr::X1, 48);
        emit_cmp_tag_hi(asm, Gpr::X10, HEAP_STRING_HI);
        asm.b_cond(Cond::Ne, slow);
        emit_strip_tag(asm, Gpr::X0);
        emit_strip_tag(asm, Gpr::X1);
        emit_ldr32_disp(asm, Gpr::X9, Gpr::X0, STRING_CELL_LEN_OFFSET as i32);
        asm.cmp32_imm(Gpr::X9, 1);
        asm.b_cond(Cond::Ne, slow);
        emit_ldr32_disp(asm, Gpr::X10, Gpr::X1, STRING_CELL_LEN_OFFSET as i32);
        asm.cmp32_imm(Gpr::X10, 1);
        asm.b_cond(Cond::Ne, slow);
        emit_ldr32_disp(asm, Gpr::X9, Gpr::X0, STRING_CELL_FLAGS_OFFSET as i32);
        emit_ldr32_disp(asm, Gpr::X10, Gpr::X1, STRING_CELL_FLAGS_OFFSET as i32);
        asm.orr32_reg(Gpr::X9, Gpr::X9, Gpr::X10);
        emit_tst32_mask(asm, Gpr::X9, STRING_CELL_FLAG_UTF16);
        asm.b_cond(Cond::Ne, slow);
        self.emit_or_feedback_bits(fb_slot, compare_bits::STRING);
        let asm = self.masm.asm_mut();
        emit_ldrb_disp(asm, Gpr::X0, Gpr::X0, STRING_CELL_DATA_OFFSET as i32);
        emit_ldrb_disp(asm, Gpr::X1, Gpr::X1, STRING_CELL_DATA_OFFSET as i32);
        asm.cmp32_reg(Gpr::X0, Gpr::X1);
        asm.b_cond(op.unsigned_cond().invert(), target);
        asm.b(done);

        let _ = self.masm.bind(try_f64);
        self.emit_to_f64(Gpr::X0, Fpr::D0, Gpr::X9, slow);
        self.emit_to_f64(Gpr::X1, Fpr::D1, Gpr::X10, slow);
        self.emit_or_feedback_bits(fb_slot, compare_bits::NUMBER);
        let asm = self.masm.asm_mut();
        asm.fcmp(Fpr::D0, Fpr::D1);
        // Any NaN makes `<, <=, >, >=` false, so `!(lhs op rhs)` MUST jump to `target`.
        asm.b_cond(Cond::Vs, target);
        asm.b_cond(op.signed_cond().invert(), target);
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

        self.emit_load_reg(Gpr::X0, value);
        let asm = self.masm.asm_mut();
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);

        // Bool fast path (`TRUE_BITS` / `FALSE_BITS`).
        emit_cmp_tag_hi(asm, Gpr::X9, BOOL_HI);
        asm.b_cond(Cond::Ne, check_int);
        asm.tst32_imm(Gpr::X0, 1);
        asm.b_cond(if jump_on_true { Cond::Ne } else { Cond::Eq }, target);
        asm.b(done);

        // Int32 fast path (`w0 != 0`).
        let _ = self.masm.bind(check_int);
        let asm = self.masm.asm_mut();
        emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
        asm.b_cond(Cond::Ne, check_nullish);
        if jump_on_true {
            asm.cbnz32(Gpr::X0, target);
        } else {
            asm.cbz32(Gpr::X0, target);
        }
        asm.b(done);

        // Null / Undefined fast path (always falsy).
        let _ = self.masm.bind(check_nullish);
        let asm = self.masm.asm_mut();
        asm.and_imm(Gpr::X0, Gpr::X0, !1_u64);
        asm.mov_imm64(Gpr::X10, NULL_BITS);
        asm.cmp_reg(Gpr::X0, Gpr::X10);
        asm.b_cond(Cond::Ne, slow);
        if !jump_on_true {
            asm.b(target);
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
        self.emit_load_reg(Gpr::X0, value);
        let asm = self.masm.asm_mut();
        match kind {
            NullishJumpKind::NotUndefined => {
                asm.mov_imm64(Gpr::X9, UNDEFINED_BITS);
                asm.cmp_reg(Gpr::X0, Gpr::X9);
                asm.b_cond(Cond::Ne, target);
            }
            NullishJumpKind::Nullish => {
                asm.and_imm(Gpr::X0, Gpr::X0, !1_u64);
                asm.mov_imm64(Gpr::X9, NULL_BITS);
                asm.cmp_reg(Gpr::X0, Gpr::X9);
                asm.b_cond(Cond::Eq, target);
            }
            NullishJumpKind::NotNullish => {
                asm.and_imm(Gpr::X0, Gpr::X0, !1_u64);
                asm.mov_imm64(Gpr::X9, NULL_BITS);
                asm.cmp_reg(Gpr::X0, Gpr::X9);
                asm.b_cond(Cond::Ne, target);
            }
        }
    }

    /// Emits inline `Case` (`if value === condition { goto target }`) for `Int32` and `HeapString`.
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

    /// Emits inline `JumpIfNotEqual` (`if lhs != rhs { goto target }`) for `Int32` and `HeapString`.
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

        self.emit_load_reg(Gpr::X0, lhs);
        self.emit_load_reg(Gpr::X1, rhs);
        let asm = self.masm.asm_mut();
        asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
        asm.lsr_imm(Gpr::X10, Gpr::X1, 48);

        // Int32 fast path: both `INT32_TAG` -> direct 32-bit compare.
        emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
        asm.b_cond(Cond::Ne, check_heap_str);
        emit_cmp_tag_hi(asm, Gpr::X10, INT32_HI);
        asm.b_cond(Cond::Ne, slow);
        asm.cmp32_reg(Gpr::X0, Gpr::X1);
        asm.b_cond(Cond::Eq, on_eq);
        asm.b(on_ne);

        // HeapString fast path: bit equality -> equal; different len or 1-byte Latin-1 -> exact.
        let _ = self.masm.bind(check_heap_str);
        let asm = self.masm.asm_mut();
        emit_cmp_tag_hi(asm, Gpr::X9, HEAP_STRING_HI);
        asm.b_cond(Cond::Ne, slow);
        emit_cmp_tag_hi(asm, Gpr::X10, HEAP_STRING_HI);
        asm.b_cond(Cond::Ne, slow);
        asm.cmp_reg(Gpr::X0, Gpr::X1);
        asm.b_cond(Cond::Eq, on_eq);

        emit_strip_tag(asm, Gpr::X0);
        emit_strip_tag(asm, Gpr::X1);
        emit_ldr32_disp(asm, Gpr::X9, Gpr::X0, STRING_CELL_LEN_OFFSET as i32);
        emit_ldr32_disp(asm, Gpr::X10, Gpr::X1, STRING_CELL_LEN_OFFSET as i32);
        asm.cmp32_reg(Gpr::X9, Gpr::X10);
        asm.b_cond(Cond::Ne, on_ne);
        asm.cmp32_imm(Gpr::X9, 1);
        asm.b_cond(Cond::Ne, slow);
        emit_ldr32_disp(asm, Gpr::X9, Gpr::X0, STRING_CELL_FLAGS_OFFSET as i32);
        emit_ldr32_disp(asm, Gpr::X10, Gpr::X1, STRING_CELL_FLAGS_OFFSET as i32);
        asm.orr32_reg(Gpr::X9, Gpr::X9, Gpr::X10);
        emit_tst32_mask(asm, Gpr::X9, STRING_CELL_FLAG_UTF16);
        asm.b_cond(Cond::Ne, slow);
        emit_ldrb_disp(asm, Gpr::X0, Gpr::X0, STRING_CELL_DATA_OFFSET as i32);
        emit_ldrb_disp(asm, Gpr::X1, Gpr::X1, STRING_CELL_DATA_OFFSET as i32);
        asm.cmp32_reg(Gpr::X0, Gpr::X1);
        asm.b_cond(Cond::Eq, on_eq);
        if !jump_on_eq {
            asm.b(target);
        }
        let _ = self.masm.bind(done);
    }

    /// Emits inline `JumpLoop` deducting `FeedbackVector::budget` directly and jumping back with
    /// zero Rust calls while budget > 0.
    pub(crate) fn emit_jump_loop(&mut self, address: Address, pc: u32, next_pc: u32) {
        let target_u32 = u32::from(address);
        let target = self.label_for_pc(target_u32);
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let back_dist = next_pc.saturating_sub(target_u32).clamp(1, 256);

        let asm = self.masm.asm_mut();
        emit_ldrb_disp(asm, Gpr::X9, REG_RCTX, RCTX_LOOP_LIMIT_OFFSET);
        asm.cbnz32(Gpr::X9, slow);
        asm.cbz(REG_FB, slow);

        emit_ldr32_disp(asm, Gpr::X9, REG_FB, BUDGET_OFFSET);
        asm.subs32_imm(Gpr::X9, Gpr::X9, back_dist);
        emit_str32_disp(asm, Gpr::X9, REG_FB, BUDGET_OFFSET);
        asm.b_cond(Cond::Le, slow);
        asm.b(target);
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
        emit_ldr32_disp(asm, Gpr::X9, REG_RCTX, RCTX_ARGC_OFFSET);
        emit_cmp32_imm_any(asm, Gpr::X9, idx);
        asm.b_cond(Cond::Ls, out_of_bounds);
        emit_ldr64_disp(asm, Gpr::X9, REG_RCTX, RCTX_ARGS_PTR_OFFSET);
        emit_ldr64_disp(asm, Gpr::X0, Gpr::X9, byte_disp);
        emit_branch_if_rc_leaf(asm, Gpr::X0, Gpr::X10, slow);
        asm.b(store);

        let _ = self.masm.bind(out_of_bounds);
        self.masm.load_imm64(Gpr::X0, UNDEFINED_BITS);
        let _ = self.masm.bind(store);
        self.emit_store_non_rc_x0(dst);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `SetAccumulator { src }` writing non-RC values straight to `vm.return_value`.
    pub(crate) fn emit_set_accumulator(&mut self, src: RegisterOperand, pc: u32, next_pc: u32) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        self.emit_load_reg(Gpr::X0, src);
        let asm = self.masm.asm_mut();
        emit_branch_if_rc_leaf(asm, Gpr::X0, Gpr::X10, slow);

        emit_ldr64_disp(asm, Gpr::X9, REG_RCTX, RCTX_RET_VAL_PTR_OFFSET);
        asm.ldr(Gpr::X1, Mem::base(Gpr::X9));
        emit_branch_if_rc_leaf(asm, Gpr::X1, Gpr::X10, slow);
        asm.str(Gpr::X0, Mem::base(Gpr::X9));
        let _ = self.masm.bind(done);
    }

    /// Emits inline `SetRegisterFromAccumulator { dst }` for non-RC return values.
    pub(crate) fn emit_get_accumulator(&mut self, dst: RegisterOperand, pc: u32, next_pc: u32) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let asm = self.masm.asm_mut();
        emit_ldr64_disp(asm, Gpr::X9, REG_RCTX, RCTX_RET_VAL_PTR_OFFSET);
        asm.ldr(Gpr::X0, Mem::base(Gpr::X9));
        emit_branch_if_rc_leaf(asm, Gpr::X0, Gpr::X10, slow);
        self.emit_store_non_rc_x0(dst);
        let _ = self.masm.bind(done);
    }

    /// Emits inline `CheckReturn` skipping the helper completely for non-constructor frames.
    pub(crate) fn emit_check_return(&mut self, pc: u32, next_pc: u32) {
        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let asm = self.masm.asm_mut();
        emit_ldrb_disp(asm, Gpr::X9, REG_RCTX, RCTX_IS_CONSTRUCT_OFFSET);
        asm.cbnz32(Gpr::X9, slow);
        let _ = self.masm.bind(done);
    }
}
