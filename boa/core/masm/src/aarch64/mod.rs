//! `AArch64` (ARMv8-A A64) 32-bit fixed-width instruction encoder for
//! [`Assembler<AArch64>`](crate::Assembler).
//!
//! All encodings follow the ARM Architecture Reference Manual for A-profile architecture.
//! Operand order matches standard A64 assembly syntax (`dst, lhs, rhs` / `rt, mem`).

#![cfg_attr(not(test), forbid(unsafe_code))]

mod encode;
mod reg;

#[cfg(test)]
mod tests;

pub use encode::{encode_logical_imm, mov_imm64_insn_count, try_encode_add_sub_imm};
pub use reg::{AArch64, Cond, Extend, Fpr, Gpr, IndexExtend, Mem, PairMode, Shift, ShiftKind};

use crate::{Assembler, FixupKind, Label};

use encode::{
    AddSubOp, PairKind, emit_add_sub_ext, emit_add_sub_imm, emit_add_sub_reg, emit_bitfield,
    emit_cond_select, emit_dp2, emit_extr, emit_fp_1src, emit_fp_2src, emit_logical_imm,
    emit_logical_reg, emit_madd_msub, emit_mem, emit_mem_unscaled, emit_mov_imm32, emit_mov_imm64,
    emit_move_wide, emit_pair,
};

macro_rules! define_add_sub_methods {
    ($(($imm64:ident, $imm32:ident, $reg64:ident, $reg32:ident,
        $reg_sh64:ident, $reg_sh32:ident, $ext64:ident, $ext32:ident,
        $op:expr, $mnem:literal)),* $(,)?) => {
        $(
            #[doc = concat!("Emits `", $mnem, " dst, src, #imm` (64-bit, `imm12` or `imm12 << 12`).")]
            pub fn $imm64(&mut self, dst: Gpr, src: Gpr, imm: u32) {
                emit_add_sub_imm(self, true, $op, dst, src, imm);
            }

            #[doc = concat!("Emits `", $mnem, " wdst, wsrc, #imm` (32-bit, `imm12` or `imm12 << 12`).")]
            pub fn $imm32(&mut self, dst: Gpr, src: Gpr, imm: u32) {
                emit_add_sub_imm(self, false, $op, dst, src, imm);
            }

            #[doc = concat!("Emits `", $mnem, " dst, lhs, rhs` (64-bit register).")]
            pub fn $reg64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
                emit_add_sub_reg(self, true, $op, dst, lhs, rhs, Shift::NONE);
            }

            #[doc = concat!("Emits `", $mnem, " wdst, wlhs, wrhs` (32-bit register).")]
            pub fn $reg32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
                emit_add_sub_reg(self, false, $op, dst, lhs, rhs, Shift::NONE);
            }

            #[doc = concat!("Emits `", $mnem, " dst, lhs, rhs, shift` (64-bit shifted register).")]
            pub fn $reg_sh64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, shift: Shift) {
                emit_add_sub_reg(self, true, $op, dst, lhs, rhs, shift);
            }

            #[doc = concat!("Emits `", $mnem, " wdst, wlhs, wrhs, shift` (32-bit shifted register).")]
            pub fn $reg_sh32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, shift: Shift) {
                emit_add_sub_reg(self, false, $op, dst, lhs, rhs, shift);
            }

            #[doc = concat!("Emits `", $mnem, " dst, lhs, rhs, extend #shift` (64-bit extended register, SP-capable).")]
            pub fn $ext64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, extend: Extend, shift: u8) {
                emit_add_sub_ext(self, true, $op, dst, lhs, rhs, (extend, shift));
            }

            #[doc = concat!("Emits `", $mnem, " wdst, wlhs, wrhs, extend #shift` (32-bit extended register, SP-capable).")]
            pub fn $ext32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, extend: Extend, shift: u8) {
                emit_add_sub_ext(self, false, $op, dst, lhs, rhs, (extend, shift));
            }
        )*
    };
}

macro_rules! define_logical_methods {
    ($(($reg64:ident, $reg32:ident, $reg_sh64:ident, $reg_sh32:ident,
        $imm64:ident, $imm32:ident, $opc:expr, $mnem:literal)),* $(,)?) => {
        $(
            #[doc = concat!("Emits `", $mnem, " dst, lhs, rhs` (64-bit register).")]
            pub fn $reg64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
                emit_logical_reg(self, true, $opc << 1, dst, lhs, rhs, Shift::NONE);
            }

            #[doc = concat!("Emits `", $mnem, " wdst, wlhs, wrhs` (32-bit register).")]
            pub fn $reg32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
                emit_logical_reg(self, false, $opc << 1, dst, lhs, rhs, Shift::NONE);
            }

            #[doc = concat!("Emits `", $mnem, " dst, lhs, rhs, shift` (64-bit shifted register).")]
            pub fn $reg_sh64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, shift: Shift) {
                emit_logical_reg(self, true, $opc << 1, dst, lhs, rhs, shift);
            }

            #[doc = concat!("Emits `", $mnem, " wdst, wlhs, wrhs, shift` (32-bit shifted register).")]
            pub fn $reg_sh32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, shift: Shift) {
                emit_logical_reg(self, false, $opc << 1, dst, lhs, rhs, shift);
            }

            #[doc = concat!("Emits `", $mnem, " dst, src, #imm` (64-bit logical bitmask immediate).")]
            pub fn $imm64(&mut self, dst: Gpr, src: Gpr, imm: u64) {
                emit_logical_imm(self, true, $opc, dst, src, imm);
            }

            #[doc = concat!("Emits `", $mnem, " wdst, wsrc, #imm` (32-bit logical bitmask immediate).")]
            pub fn $imm32(&mut self, dst: Gpr, src: Gpr, imm: u32) {
                emit_logical_imm(self, false, $opc, dst, src, u64::from(imm));
            }
        )*
    };
}

macro_rules! define_dp2_methods {
    ($(($name64:ident, $name32:ident, $op2:expr, $mnem:literal)),* $(,)?) => {
        $(
            #[doc = concat!("Emits `", $mnem, " dst, lhs, rhs` (64-bit).")]
            pub fn $name64(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
                emit_dp2(self, true, $op2, dst, lhs, rhs);
            }

            #[doc = concat!("Emits `", $mnem, " wdst, wlhs, wrhs` (32-bit).")]
            pub fn $name32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
                emit_dp2(self, false, $op2, dst, lhs, rhs);
            }
        )*
    };
}

impl Assembler<AArch64> {
    // ------------------------------------------------------------------------
    // Register moves, immediate construction, and PC-relative addressing
    // ------------------------------------------------------------------------

    /// Emits `mov dst, src` (64-bit register copy; uses `ADD dst, src, #0` when either operand is `SP`,
    /// otherwise `ORR dst, XZR, src`).
    pub fn mov_rr(&mut self, dst: Gpr, src: Gpr) {
        if dst.is_sp() || src.is_sp() {
            emit_add_sub_imm(self, true, AddSubOp::Add, dst, src, 0);
        } else {
            emit_logical_reg(self, true, 0b01 << 1, dst, Gpr::Xzr, src, Shift::NONE);
        }
    }

    /// Emits `mov wdst, wsrc` (32-bit register copy, zero-extending into the upper 32 bits of `dst`).
    pub fn mov32_rr(&mut self, dst: Gpr, src: Gpr) {
        if dst.is_sp() || src.is_sp() {
            emit_add_sub_imm(self, false, AddSubOp::Add, dst, src, 0);
        } else {
            emit_logical_reg(self, false, 0b01 << 1, dst, Gpr::Xzr, src, Shift::NONE);
        }
    }

    /// Emits `movz dst, #imm16, lsl #(hw * 16)` (64-bit move wide with zero, `hw` in `0..=3`).
    pub fn movz(&mut self, dst: Gpr, imm16: u16, hw: u8) {
        emit_move_wide(self, true, 0b10, dst, imm16, hw);
    }

    /// Emits `movz wdst, #imm16, lsl #(hw * 16)` (32-bit move wide with zero, `hw` in `0..=1`).
    pub fn movz32(&mut self, dst: Gpr, imm16: u16, hw: u8) {
        emit_move_wide(self, false, 0b10, dst, imm16, hw);
    }

    /// Emits `movn dst, #imm16, lsl #(hw * 16)` (64-bit move wide with NOT, `hw` in `0..=3`).
    pub fn movn(&mut self, dst: Gpr, imm16: u16, hw: u8) {
        emit_move_wide(self, true, 0b00, dst, imm16, hw);
    }

    /// Emits `movn wdst, #imm16, lsl #(hw * 16)` (32-bit move wide with NOT, `hw` in `0..=1`).
    pub fn movn32(&mut self, dst: Gpr, imm16: u16, hw: u8) {
        emit_move_wide(self, false, 0b00, dst, imm16, hw);
    }

    /// Emits `movk dst, #imm16, lsl #(hw * 16)` (64-bit move wide with keep, `hw` in `0..=3`).
    pub fn movk(&mut self, dst: Gpr, imm16: u16, hw: u8) {
        emit_move_wide(self, true, 0b11, dst, imm16, hw);
    }

    /// Emits `movk wdst, #imm16, lsl #(hw * 16)` (32-bit move wide with keep, `hw` in `0..=1`).
    pub fn movk32(&mut self, dst: Gpr, imm16: u16, hw: u8) {
        emit_move_wide(self, false, 0b11, dst, imm16, hw);
    }

    /// Materializes an arbitrary 64-bit constant into `dst` using the shortest valid A64 sequence
    /// (1 to 4 instructions via `MOVZ`, `MOVN`, bitmask `ORR`, and `MOVK`).
    pub fn mov_imm64(&mut self, dst: Gpr, imm: u64) {
        emit_mov_imm64(self, dst, imm);
    }

    /// Materializes an arbitrary 32-bit constant into `wdst` (zero-extended to 64 bits) using
    /// 1 or 2 instructions.
    pub fn mov_imm32(&mut self, dst: Gpr, imm: u32) {
        emit_mov_imm32(self, dst, imm);
    }

    /// Emits `adr dst, target` (PC-relative address within `±1 MiB`).
    pub fn adr(&mut self, dst: Gpr, target: Label) {
        let base = 0x1000_0000 | dst.code_zr();
        self.emit_a64_branch(base, target, FixupKind::Arm64Adr21);
    }

    // ------------------------------------------------------------------------
    // Integer arithmetic and logical instructions
    // ------------------------------------------------------------------------

    define_add_sub_methods!(
        (
            add_imm,
            add32_imm,
            add_reg,
            add32_reg,
            add_reg_shifted,
            add32_reg_shifted,
            add_ext,
            add32_ext,
            AddSubOp::Add,
            "add"
        ),
        (
            adds_imm,
            adds32_imm,
            adds_reg,
            adds32_reg,
            adds_reg_shifted,
            adds32_reg_shifted,
            adds_ext,
            adds32_ext,
            AddSubOp::Adds,
            "adds"
        ),
        (
            sub_imm,
            sub32_imm,
            sub_reg,
            sub32_reg,
            sub_reg_shifted,
            sub32_reg_shifted,
            sub_ext,
            sub32_ext,
            AddSubOp::Sub,
            "sub"
        ),
        (
            subs_imm,
            subs32_imm,
            subs_reg,
            subs32_reg,
            subs_reg_shifted,
            subs32_reg_shifted,
            subs_ext,
            subs32_ext,
            AddSubOp::Subs,
            "subs"
        ),
    );

    /// Emits `neg dst, src` (64-bit two's-complement negation, alias for `SUB dst, XZR, src`).
    pub fn neg(&mut self, dst: Gpr, src: Gpr) {
        self.sub_reg(dst, Gpr::Xzr, src);
    }

    /// Emits `neg wdst, wsrc` (32-bit two's-complement negation).
    pub fn neg32(&mut self, dst: Gpr, src: Gpr) {
        self.sub32_reg(dst, Gpr::Xzr, src);
    }

    /// Emits `negs dst, src` (64-bit negation setting flags, alias for `SUBS dst, XZR, src`).
    pub fn negs(&mut self, dst: Gpr, src: Gpr) {
        self.subs_reg(dst, Gpr::Xzr, src);
    }

    /// Emits `negs wdst, wsrc` (32-bit negation setting flags).
    pub fn negs32(&mut self, dst: Gpr, src: Gpr) {
        self.subs32_reg(dst, Gpr::Xzr, src);
    }

    /// Emits `mvn dst, src` (64-bit bitwise NOT, alias for `ORN dst, XZR, src`).
    pub fn mvn(&mut self, dst: Gpr, src: Gpr) {
        emit_logical_reg(self, true, (0b01 << 1) | 1, dst, Gpr::Xzr, src, Shift::NONE);
    }

    /// Emits `mvn wdst, wsrc` (32-bit bitwise NOT).
    pub fn mvn32(&mut self, dst: Gpr, src: Gpr) {
        emit_logical_reg(
            self,
            false,
            (0b01 << 1) | 1,
            dst,
            Gpr::Xzr,
            src,
            Shift::NONE,
        );
    }

    define_logical_methods!(
        (
            and_reg,
            and32_reg,
            and_reg_shifted,
            and32_reg_shifted,
            and_imm,
            and32_imm,
            0b00,
            "and"
        ),
        (
            orr_reg,
            orr32_reg,
            orr_reg_shifted,
            orr32_reg_shifted,
            orr_imm,
            orr32_imm,
            0b01,
            "orr"
        ),
        (
            eor_reg,
            eor32_reg,
            eor_reg_shifted,
            eor32_reg_shifted,
            eor_imm,
            eor32_imm,
            0b10,
            "eor"
        ),
        (
            ands_reg,
            ands32_reg,
            ands_reg_shifted,
            ands32_reg_shifted,
            ands_imm,
            ands32_imm,
            0b11,
            "ands"
        ),
    );

    // ------------------------------------------------------------------------
    // Multiply, divide, shifts, bitfields, comparisons, and conditional select
    // ------------------------------------------------------------------------

    /// Emits `mul dst, lhs, rhs` (64-bit multiply, alias for `MADD dst, lhs, rhs, XZR`).
    pub fn mul(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_madd_msub(self, true, false, dst, lhs, rhs, Gpr::Xzr);
    }

    /// Emits `mul wdst, wlhs, wrhs` (32-bit multiply).
    pub fn mul32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_madd_msub(self, false, false, dst, lhs, rhs, Gpr::Xzr);
    }

    /// Emits `madd dst, rn, rm, ra` (`dst = ra + rn * rm`, 64-bit).
    pub fn madd(&mut self, dst: Gpr, rn: Gpr, rm: Gpr, ra: Gpr) {
        emit_madd_msub(self, true, false, dst, rn, rm, ra);
    }

    /// Emits `madd wdst, wrn, wrm, wra` (`wdst = wra + wrn * wrm`, 32-bit).
    pub fn madd32(&mut self, dst: Gpr, rn: Gpr, rm: Gpr, ra: Gpr) {
        emit_madd_msub(self, false, false, dst, rn, rm, ra);
    }

    /// Emits `msub dst, rn, rm, ra` (`dst = ra - rn * rm`, 64-bit).
    pub fn msub(&mut self, dst: Gpr, rn: Gpr, rm: Gpr, ra: Gpr) {
        emit_madd_msub(self, true, true, dst, rn, rm, ra);
    }

    /// Emits `msub wdst, wrn, wrm, wra` (`wdst = wra - wrn * wrm`, 32-bit).
    pub fn msub32(&mut self, dst: Gpr, rn: Gpr, rm: Gpr, ra: Gpr) {
        emit_madd_msub(self, false, true, dst, rn, rm, ra);
    }

    /// Emits `smull xdst, wlhs, wrhs` (signed 32x32 -> 64-bit multiply, alias for `SMADDL`).
    pub fn smull(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        let word = 0x9B20_7C00 | (rhs.code_zr() << 16) | (lhs.code_zr() << 5) | dst.code_zr();
        self.emit_u32(word);
    }

    define_dp2_methods!(
        (udiv, udiv32, 0b00_0010, "udiv"),
        (sdiv, sdiv32, 0b00_0011, "sdiv"),
        (lsl_reg, lsl32_reg, 0b00_1000, "lsl"),
        (lsr_reg, lsr32_reg, 0b00_1001, "lsr"),
        (asr_reg, asr32_reg, 0b00_1010, "asr"),
        (ror_reg, ror32_reg, 0b00_1011, "ror"),
    );

    /// Emits `lsl dst, src, #shift` (64-bit logical shift left, `shift` in `0..64`).
    ///
    /// # Panics
    ///
    /// Panics if `shift >= 64`.
    pub fn lsl_imm(&mut self, dst: Gpr, src: Gpr, shift: u8) {
        assert!(shift < 64, "64-bit LSL shift {shift} out of range");
        if shift == 0 {
            self.mov_rr(dst, src);
        } else {
            emit_bitfield(self, true, 0b10, dst, src, 64 - shift, 63 - shift);
        }
    }

    /// Emits `lsl wdst, wsrc, #shift` (32-bit logical shift left, `shift` in `0..32`).
    ///
    /// # Panics
    ///
    /// Panics if `shift >= 32`.
    pub fn lsl32_imm(&mut self, dst: Gpr, src: Gpr, shift: u8) {
        assert!(shift < 32, "32-bit LSL shift {shift} out of range");
        if shift == 0 {
            self.mov32_rr(dst, src);
        } else {
            emit_bitfield(self, false, 0b10, dst, src, 32 - shift, 31 - shift);
        }
    }

    /// Emits `lsr dst, src, #shift` (64-bit logical shift right, `shift` in `0..64`).
    ///
    /// # Panics
    ///
    /// Panics if `shift >= 64`.
    pub fn lsr_imm(&mut self, dst: Gpr, src: Gpr, shift: u8) {
        assert!(shift < 64, "64-bit LSR shift {shift} out of range");
        emit_bitfield(self, true, 0b10, dst, src, shift, 63);
    }

    /// Emits `lsr wdst, wsrc, #shift` (32-bit logical shift right, `shift` in `0..32`).
    ///
    /// # Panics
    ///
    /// Panics if `shift >= 32`.
    pub fn lsr32_imm(&mut self, dst: Gpr, src: Gpr, shift: u8) {
        assert!(shift < 32, "32-bit LSR shift {shift} out of range");
        emit_bitfield(self, false, 0b10, dst, src, shift, 31);
    }

    /// Emits `asr dst, src, #shift` (64-bit arithmetic shift right, `shift` in `0..64`).
    ///
    /// # Panics
    ///
    /// Panics if `shift >= 64`.
    pub fn asr_imm(&mut self, dst: Gpr, src: Gpr, shift: u8) {
        assert!(shift < 64, "64-bit ASR shift {shift} out of range");
        emit_bitfield(self, true, 0b00, dst, src, shift, 63);
    }

    /// Emits `asr wdst, wsrc, #shift` (32-bit arithmetic shift right, `shift` in `0..32`).
    ///
    /// # Panics
    ///
    /// Panics if `shift >= 32`.
    pub fn asr32_imm(&mut self, dst: Gpr, src: Gpr, shift: u8) {
        assert!(shift < 32, "32-bit ASR shift {shift} out of range");
        emit_bitfield(self, false, 0b00, dst, src, shift, 31);
    }

    /// Emits `ror dst, src, #shift` (64-bit rotate right via `EXTR`, `shift` in `0..64`).
    pub fn ror_imm(&mut self, dst: Gpr, src: Gpr, shift: u8) {
        emit_extr(self, true, dst, src, src, shift);
    }

    /// Emits `ror wdst, wsrc, #shift` (32-bit rotate right via `EXTR`, `shift` in `0..32`).
    pub fn ror32_imm(&mut self, dst: Gpr, src: Gpr, shift: u8) {
        emit_extr(self, false, dst, src, src, shift);
    }

    /// Emits `uxtb wdst, wsrc` (zero-extends low 8 bits to 64 bits).
    pub fn uxtb(&mut self, dst: Gpr, src: Gpr) {
        emit_bitfield(self, false, 0b10, dst, src, 0, 7);
    }

    /// Emits `uxth wdst, wsrc` (zero-extends low 16 bits to 64 bits).
    pub fn uxth(&mut self, dst: Gpr, src: Gpr) {
        emit_bitfield(self, false, 0b10, dst, src, 0, 15);
    }

    /// Emits `sxtb xdst, wsrc` (sign-extends low 8 bits to 64 bits).
    pub fn sxtb(&mut self, dst: Gpr, src: Gpr) {
        emit_bitfield(self, true, 0b00, dst, src, 0, 7);
    }

    /// Emits `sxth xdst, wsrc` (sign-extends low 16 bits to 64 bits).
    pub fn sxth(&mut self, dst: Gpr, src: Gpr) {
        emit_bitfield(self, true, 0b00, dst, src, 0, 15);
    }

    /// Emits `sxtw xdst, wsrc` (sign-extends low 32 bits to 64 bits).
    pub fn sxtw(&mut self, dst: Gpr, src: Gpr) {
        emit_bitfield(self, true, 0b00, dst, src, 0, 31);
    }

    /// Emits `ubfx dst, src, #lsb, #width` (64-bit unsigned bitfield extract).
    ///
    /// # Panics
    ///
    /// Panics if `width == 0` or `lsb + width > 64`.
    pub fn ubfx(&mut self, dst: Gpr, src: Gpr, lsb: u8, width: u8) {
        assert!(
            width >= 1 && u16::from(lsb) + u16::from(width) <= 64,
            "64-bit UBFX lsb={lsb}, width={width} out of range"
        );
        emit_bitfield(self, true, 0b10, dst, src, lsb, lsb + width - 1);
    }

    /// Emits `ubfx wdst, wsrc, #lsb, #width` (32-bit unsigned bitfield extract).
    ///
    /// # Panics
    ///
    /// Panics if `width == 0` or `lsb + width > 32`.
    pub fn ubfx32(&mut self, dst: Gpr, src: Gpr, lsb: u8, width: u8) {
        assert!(
            width >= 1 && u16::from(lsb) + u16::from(width) <= 32,
            "32-bit UBFX lsb={lsb}, width={width} out of range"
        );
        emit_bitfield(self, false, 0b10, dst, src, lsb, lsb + width - 1);
    }

    /// Emits `sbfx dst, src, #lsb, #width` (64-bit signed bitfield extract).
    ///
    /// # Panics
    ///
    /// Panics if `width == 0` or `lsb + width > 64`.
    pub fn sbfx(&mut self, dst: Gpr, src: Gpr, lsb: u8, width: u8) {
        assert!(
            width >= 1 && u16::from(lsb) + u16::from(width) <= 64,
            "64-bit SBFX lsb={lsb}, width={width} out of range"
        );
        emit_bitfield(self, true, 0b00, dst, src, lsb, lsb + width - 1);
    }

    /// Emits `sbfx wdst, wsrc, #lsb, #width` (32-bit signed bitfield extract).
    ///
    /// # Panics
    ///
    /// Panics if `width == 0` or `lsb + width > 32`.
    pub fn sbfx32(&mut self, dst: Gpr, src: Gpr, lsb: u8, width: u8) {
        assert!(
            width >= 1 && u16::from(lsb) + u16::from(width) <= 32,
            "32-bit SBFX lsb={lsb}, width={width} out of range"
        );
        emit_bitfield(self, false, 0b00, dst, src, lsb, lsb + width - 1);
    }

    /// Emits `cmp lhs, rhs` (64-bit register compare, alias for `SUBS XZR, lhs, rhs`).
    pub fn cmp_reg(&mut self, lhs: Gpr, rhs: Gpr) {
        self.subs_reg(Gpr::Xzr, lhs, rhs);
    }

    /// Emits `cmp wlhs, wrhs` (32-bit register compare).
    pub fn cmp32_reg(&mut self, lhs: Gpr, rhs: Gpr) {
        self.subs32_reg(Gpr::Xzr, lhs, rhs);
    }

    /// Emits `cmp lhs, #imm` (64-bit immediate compare, alias for `SUBS XZR, lhs, #imm`).
    pub fn cmp_imm(&mut self, lhs: Gpr, imm: u32) {
        self.subs_imm(Gpr::Xzr, lhs, imm);
    }

    /// Emits `cmp wlhs, #imm` (32-bit immediate compare).
    pub fn cmp32_imm(&mut self, lhs: Gpr, imm: u32) {
        self.subs32_imm(Gpr::Xzr, lhs, imm);
    }

    /// Emits `cmn lhs, rhs` (64-bit compare negative, alias for `ADDS XZR, lhs, rhs`).
    pub fn cmn_reg(&mut self, lhs: Gpr, rhs: Gpr) {
        self.adds_reg(Gpr::Xzr, lhs, rhs);
    }

    /// Emits `cmn wlhs, wrhs` (32-bit compare negative).
    pub fn cmn32_reg(&mut self, lhs: Gpr, rhs: Gpr) {
        self.adds32_reg(Gpr::Xzr, lhs, rhs);
    }

    /// Emits `cmn lhs, #imm` (64-bit immediate compare negative, alias for `ADDS XZR, lhs, #imm`).
    pub fn cmn_imm(&mut self, lhs: Gpr, imm: u32) {
        self.adds_imm(Gpr::Xzr, lhs, imm);
    }

    /// Emits `cmn wlhs, #imm` (32-bit immediate compare negative).
    pub fn cmn32_imm(&mut self, lhs: Gpr, imm: u32) {
        self.adds32_imm(Gpr::Xzr, lhs, imm);
    }

    /// Emits `tst lhs, rhs` (64-bit bitwise test, alias for `ANDS XZR, lhs, rhs`).
    pub fn tst_reg(&mut self, lhs: Gpr, rhs: Gpr) {
        self.ands_reg(Gpr::Xzr, lhs, rhs);
    }

    /// Emits `tst wlhs, wrhs` (32-bit bitwise test).
    pub fn tst32_reg(&mut self, lhs: Gpr, rhs: Gpr) {
        self.ands32_reg(Gpr::Xzr, lhs, rhs);
    }

    /// Emits `tst lhs, #imm` (64-bit bitmask test, alias for `ANDS XZR, lhs, #imm`).
    pub fn tst_imm(&mut self, lhs: Gpr, imm: u64) {
        self.ands_imm(Gpr::Xzr, lhs, imm);
    }

    /// Emits `tst wlhs, #imm` (32-bit bitmask test).
    pub fn tst32_imm(&mut self, lhs: Gpr, imm: u32) {
        self.ands32_imm(Gpr::Xzr, lhs, imm);
    }

    /// Emits `csel dst, lhs, rhs, cond` (64-bit conditional select).
    pub fn csel(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, cond: Cond) {
        emit_cond_select(self, true, 0b00, dst, lhs, rhs, cond);
    }

    /// Emits `csel wdst, wlhs, wrhs, cond` (32-bit conditional select).
    pub fn csel32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, cond: Cond) {
        emit_cond_select(self, false, 0b00, dst, lhs, rhs, cond);
    }

    /// Emits `csinc dst, lhs, rhs, cond` (64-bit conditional select increment).
    pub fn csinc(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, cond: Cond) {
        emit_cond_select(self, true, 0b01, dst, lhs, rhs, cond);
    }

    /// Emits `csinc wdst, wlhs, wrhs, cond` (32-bit conditional select increment).
    pub fn csinc32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, cond: Cond) {
        emit_cond_select(self, false, 0b01, dst, lhs, rhs, cond);
    }

    /// Emits `cset dst, cond` (64-bit conditional set to 1 or 0, alias for `CSINC dst, XZR, XZR, !cond`).
    ///
    /// # Panics
    ///
    /// Panics if `cond` is [`Cond::Al`] or [`Cond::Nv`].
    pub fn cset(&mut self, dst: Gpr, cond: Cond) {
        assert!(
            !matches!(cond, Cond::Al | Cond::Nv),
            "CSET condition must not be AL or NV"
        );
        self.csinc(dst, Gpr::Xzr, Gpr::Xzr, cond.invert());
    }

    /// Emits `cset wdst, cond` (32-bit conditional set to 1 or 0).
    ///
    /// # Panics
    ///
    /// Panics if `cond` is [`Cond::Al`] or [`Cond::Nv`].
    pub fn cset32(&mut self, dst: Gpr, cond: Cond) {
        assert!(
            !matches!(cond, Cond::Al | Cond::Nv),
            "CSET condition must not be AL or NV"
        );
        self.csinc32(dst, Gpr::Xzr, Gpr::Xzr, cond.invert());
    }

    // ------------------------------------------------------------------------
    // Memory loads and stores (scalar, unscaled, indexed, and pair)
    // ------------------------------------------------------------------------

    /// Emits 64-bit load `ldr dst, mem` (selecting unsigned offset, `ldur`, or register-index).
    pub fn ldr(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 3, false, 0b01, dst.code_zr(), mem);
    }

    /// Emits 64-bit store `str src, mem` (selecting unsigned offset, `stur`, or register-index).
    pub fn str(&mut self, src: Gpr, mem: Mem) {
        emit_mem(self, 3, false, 0b00, src.code_zr(), mem);
    }

    /// Emits 32-bit zero-extending load `ldr wdst, mem`.
    pub fn ldr32(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 2, false, 0b01, dst.code_zr(), mem);
    }

    /// Emits 32-bit store `str wsrc, mem`.
    pub fn str32(&mut self, src: Gpr, mem: Mem) {
        emit_mem(self, 2, false, 0b00, src.code_zr(), mem);
    }

    /// Emits 16-bit zero-extending load `ldrh wdst, mem`.
    pub fn ldrh(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 1, false, 0b01, dst.code_zr(), mem);
    }

    /// Emits 16-bit store `strh wsrc, mem`.
    pub fn strh(&mut self, src: Gpr, mem: Mem) {
        emit_mem(self, 1, false, 0b00, src.code_zr(), mem);
    }

    /// Emits 8-bit zero-extending load `ldrb wdst, mem`.
    pub fn ldrb(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 0, false, 0b01, dst.code_zr(), mem);
    }

    /// Emits 8-bit store `strb wsrc, mem`.
    pub fn strb(&mut self, src: Gpr, mem: Mem) {
        emit_mem(self, 0, false, 0b00, src.code_zr(), mem);
    }

    /// Emits 32-bit sign-extending load `ldrsw xdst, mem`.
    pub fn ldrsw(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 2, false, 0b10, dst.code_zr(), mem);
    }

    /// Emits 16-bit sign-extending load `ldrsh xdst, mem`.
    pub fn ldrsh(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 1, false, 0b10, dst.code_zr(), mem);
    }

    /// Emits 8-bit sign-extending load `ldrsb xdst, mem`.
    pub fn ldrsb(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 0, false, 0b10, dst.code_zr(), mem);
    }

    /// Emits scalar `f64` load `ldr ddst, mem`.
    pub fn ldr_f64(&mut self, dst: Fpr, mem: Mem) {
        emit_mem(self, 3, true, 0b01, dst.code(), mem);
    }

    /// Emits scalar `f64` store `str dsrc, mem`.
    pub fn str_f64(&mut self, src: Fpr, mem: Mem) {
        emit_mem(self, 3, true, 0b00, src.code(), mem);
    }

    /// Emits unscaled 64-bit load `ldur dst, [base, #simm9]` (`-256..=255`).
    pub fn ldur(&mut self, dst: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 3, false, 0b01, dst.code_zr(), base, offset);
    }

    /// Emits unscaled 64-bit store `stur src, [base, #simm9]` (`-256..=255`).
    pub fn stur(&mut self, src: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 3, false, 0b00, src.code_zr(), base, offset);
    }

    /// Emits unscaled 32-bit load `ldur wdst, [base, #simm9]` (`-256..=255`).
    pub fn ldur32(&mut self, dst: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 2, false, 0b01, dst.code_zr(), base, offset);
    }

    /// Emits unscaled 32-bit store `stur wsrc, [base, #simm9]` (`-256..=255`).
    pub fn stur32(&mut self, src: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 2, false, 0b00, src.code_zr(), base, offset);
    }

    /// Emits unscaled 16-bit load `ldurh wdst, [base, #simm9]` (`-256..=255`).
    pub fn ldurh(&mut self, dst: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 1, false, 0b01, dst.code_zr(), base, offset);
    }

    /// Emits unscaled 16-bit store `sturh wsrc, [base, #simm9]` (`-256..=255`).
    pub fn sturh(&mut self, src: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 1, false, 0b00, src.code_zr(), base, offset);
    }

    /// Emits unscaled 8-bit load `ldurb wdst, [base, #simm9]` (`-256..=255`).
    pub fn ldurb(&mut self, dst: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 0, false, 0b01, dst.code_zr(), base, offset);
    }

    /// Emits unscaled 8-bit store `sturb wsrc, [base, #simm9]` (`-256..=255`).
    pub fn sturb(&mut self, src: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 0, false, 0b00, src.code_zr(), base, offset);
    }

    /// Emits unscaled sign-extending 32-bit load `ldursw xdst, [base, #simm9]`.
    pub fn ldursw(&mut self, dst: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 2, false, 0b10, dst.code_zr(), base, offset);
    }

    /// Emits unscaled sign-extending 8-bit load `ldursb xdst, [base, #simm9]`.
    pub fn ldursb(&mut self, dst: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 0, false, 0b10, dst.code_zr(), base, offset);
    }

    /// Emits unscaled scalar `f64` load `ldur ddst, [base, #simm9]`.
    pub fn ldur_f64(&mut self, dst: Fpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 3, true, 0b01, dst.code(), base, offset);
    }

    /// Emits unscaled scalar `f64` store `stur dsrc, [base, #simm9]`.
    pub fn stur_f64(&mut self, src: Fpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 3, true, 0b00, src.code(), base, offset);
    }

    /// Emits 64-bit pair store `stp rt1, rt2, ...` (`offset` multiple of 8 in `-512..=504`).
    pub fn stp(&mut self, rt1: Gpr, rt2: Gpr, base: Gpr, offset: i32, mode: PairMode) {
        emit_pair(
            self,
            PairKind::Gpr64,
            false,
            (rt1.code_zr(), rt2.code_zr()),
            base,
            offset,
            mode,
        );
    }

    /// Emits 64-bit pair load `ldp rt1, rt2, ...` (`offset` multiple of 8 in `-512..=504`).
    pub fn ldp(&mut self, rt1: Gpr, rt2: Gpr, base: Gpr, offset: i32, mode: PairMode) {
        emit_pair(
            self,
            PairKind::Gpr64,
            true,
            (rt1.code_zr(), rt2.code_zr()),
            base,
            offset,
            mode,
        );
    }

    /// Emits 32-bit pair store `stp wrt1, wrt2, ...` (`offset` multiple of 4 in `-256..=252`).
    pub fn stp32(&mut self, rt1: Gpr, rt2: Gpr, base: Gpr, offset: i32, mode: PairMode) {
        emit_pair(
            self,
            PairKind::Gpr32,
            false,
            (rt1.code_zr(), rt2.code_zr()),
            base,
            offset,
            mode,
        );
    }

    /// Emits 32-bit pair load `ldp wrt1, wrt2, ...` (`offset` multiple of 4 in `-256..=252`).
    pub fn ldp32(&mut self, rt1: Gpr, rt2: Gpr, base: Gpr, offset: i32, mode: PairMode) {
        emit_pair(
            self,
            PairKind::Gpr32,
            true,
            (rt1.code_zr(), rt2.code_zr()),
            base,
            offset,
            mode,
        );
    }

    /// Emits `f64` pair store `stp dt1, dt2, ...` (`offset` multiple of 8 in `-512..=504`).
    pub fn stp_f64(&mut self, rt1: Fpr, rt2: Fpr, base: Gpr, offset: i32, mode: PairMode) {
        emit_pair(
            self,
            PairKind::Fpr64,
            false,
            (rt1.code(), rt2.code()),
            base,
            offset,
            mode,
        );
    }

    /// Emits `f64` pair load `ldp dt1, dt2, ...` (`offset` multiple of 8 in `-512..=504`).
    pub fn ldp_f64(&mut self, rt1: Fpr, rt2: Fpr, base: Gpr, offset: i32, mode: PairMode) {
        emit_pair(
            self,
            PairKind::Fpr64,
            true,
            (rt1.code(), rt2.code()),
            base,
            offset,
            mode,
        );
    }

    // ------------------------------------------------------------------------
    // Control flow
    // ------------------------------------------------------------------------

    /// Emits `b target` (unconditional PC-relative branch within `±128 MiB`).
    pub fn b(&mut self, target: Label) {
        self.emit_a64_branch(0x1400_0000, target, FixupKind::Arm64B26);
    }

    /// Emits `bl target` (PC-relative branch with link within `±128 MiB`).
    pub fn bl(&mut self, target: Label) {
        self.emit_a64_branch(0x9400_0000, target, FixupKind::Arm64B26);
    }

    /// Emits `b.<cond> target` (conditional PC-relative branch within `±1 MiB`).
    pub fn b_cond(&mut self, cond: Cond, target: Label) {
        self.emit_a64_branch(0x5400_0000 | cond.code(), target, FixupKind::Arm64Cond19);
    }

    /// Emits `cbz reg, target` (64-bit compare and branch on zero within `±1 MiB`).
    pub fn cbz(&mut self, reg: Gpr, target: Label) {
        self.emit_a64_branch(0xB400_0000 | reg.code_zr(), target, FixupKind::Arm64Cond19);
    }

    /// Emits `cbz wreg, target` (32-bit compare and branch on zero within `±1 MiB`).
    pub fn cbz32(&mut self, reg: Gpr, target: Label) {
        self.emit_a64_branch(0x3400_0000 | reg.code_zr(), target, FixupKind::Arm64Cond19);
    }

    /// Emits `cbnz reg, target` (64-bit compare and branch on non-zero within `±1 MiB`).
    pub fn cbnz(&mut self, reg: Gpr, target: Label) {
        self.emit_a64_branch(0xB500_0000 | reg.code_zr(), target, FixupKind::Arm64Cond19);
    }

    /// Emits `cbnz wreg, target` (32-bit compare and branch on non-zero within `±1 MiB`).
    pub fn cbnz32(&mut self, reg: Gpr, target: Label) {
        self.emit_a64_branch(0x3500_0000 | reg.code_zr(), target, FixupKind::Arm64Cond19);
    }

    /// Emits `tbz reg, #bit, target` (test bit and branch if zero within `±32 KiB`, `bit < 64`).
    ///
    /// # Panics
    ///
    /// Panics if `bit >= 64`.
    pub fn tbz(&mut self, reg: Gpr, bit: u8, target: Label) {
        assert!(bit < 64, "TBZ bit index {bit} out of range");
        let b5 = u32::from(bit >> 5);
        let b40 = u32::from(bit & 0x1F);
        let base = 0x3600_0000 | (b5 << 31) | (b40 << 19) | reg.code_zr();
        self.emit_a64_branch(base, target, FixupKind::Arm64Test14);
    }

    /// Emits `tbnz reg, #bit, target` (test bit and branch if non-zero within `±32 KiB`, `bit < 64`).
    ///
    /// # Panics
    ///
    /// Panics if `bit >= 64`.
    pub fn tbnz(&mut self, reg: Gpr, bit: u8, target: Label) {
        assert!(bit < 64, "TBNZ bit index {bit} out of range");
        let b5 = u32::from(bit >> 5);
        let b40 = u32::from(bit & 0x1F);
        let base = 0x3700_0000 | (b5 << 31) | (b40 << 19) | reg.code_zr();
        self.emit_a64_branch(base, target, FixupKind::Arm64Test14);
    }

    /// Emits `br target` (indirect branch to address in `target`).
    pub fn br(&mut self, target: Gpr) {
        self.emit_u32(0xD61F_0000 | (target.code_zr() << 5));
    }

    /// Emits `blr target` (indirect call to address in `target`).
    pub fn blr(&mut self, target: Gpr) {
        self.emit_u32(0xD63F_0000 | (target.code_zr() << 5));
    }

    /// Emits `ret` (return to address in `X30`/`LR`).
    pub fn ret(&mut self) {
        self.ret_reg(Gpr::X30);
    }

    /// Emits `ret reg` (return to address in `reg`).
    pub fn ret_reg(&mut self, reg: Gpr) {
        self.emit_u32(0xD65F_0000 | (reg.code_zr() << 5));
    }

    /// Emits `brk #imm16` (software breakpoint trap).
    pub fn brk(&mut self, imm16: u16) {
        self.emit_u32(0xD420_0000 | (u32::from(imm16) << 5));
    }

    /// Emits `nop` (4-byte architectural no-op).
    pub fn nop(&mut self) {
        self.emit_u32(0xD503_201F);
    }

    // ------------------------------------------------------------------------
    // Scalar double-precision floating-point (f64)
    // ------------------------------------------------------------------------

    /// Emits `fmov dst, src` (scalar `f64` FPR-to-FPR copy).
    pub fn fmov_dd(&mut self, dst: Fpr, src: Fpr) {
        emit_fp_1src(self, 0x1E60_4000, dst, src);
    }

    /// Emits `fmov dst, src` (raw 64-bit bit transfer `FPR <- GPR`).
    pub fn fmov_dg(&mut self, dst: Fpr, src: Gpr) {
        self.emit_u32(0x9E67_0000 | (src.code_zr() << 5) | dst.code());
    }

    /// Emits `fmov dst, src` (raw 64-bit bit transfer `GPR <- FPR`).
    pub fn fmov_gd(&mut self, dst: Gpr, src: Fpr) {
        self.emit_u32(0x9E66_0000 | (src.code() << 5) | dst.code_zr());
    }

    /// Emits `fadd dst, lhs, rhs` (scalar `f64` addition).
    pub fn fadd(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        emit_fp_2src(self, 0x1E60_2800, dst, lhs, rhs);
    }

    /// Emits `fsub dst, lhs, rhs` (scalar `f64` subtraction).
    pub fn fsub(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        emit_fp_2src(self, 0x1E60_3800, dst, lhs, rhs);
    }

    /// Emits `fmul dst, lhs, rhs` (scalar `f64` multiplication).
    pub fn fmul(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        emit_fp_2src(self, 0x1E60_0800, dst, lhs, rhs);
    }

    /// Emits `fdiv dst, lhs, rhs` (scalar `f64` division).
    pub fn fdiv(&mut self, dst: Fpr, lhs: Fpr, rhs: Fpr) {
        emit_fp_2src(self, 0x1E60_1800, dst, lhs, rhs);
    }

    /// Emits `fabs dst, src` (scalar `f64` absolute value).
    pub fn fabs(&mut self, dst: Fpr, src: Fpr) {
        emit_fp_1src(self, 0x1E60_C000, dst, src);
    }

    /// Emits `fneg dst, src` (scalar `f64` negation).
    pub fn fneg(&mut self, dst: Fpr, src: Fpr) {
        emit_fp_1src(self, 0x1E61_4000, dst, src);
    }

    /// Emits `fsqrt dst, src` (scalar `f64` square root).
    pub fn fsqrt(&mut self, dst: Fpr, src: Fpr) {
        emit_fp_1src(self, 0x1E61_C000, dst, src);
    }

    /// Emits `fcmp lhs, rhs` (scalar `f64` comparison updating `NZCV`).
    pub fn fcmp(&mut self, lhs: Fpr, rhs: Fpr) {
        self.emit_u32(0x1E60_2000 | (rhs.code() << 16) | (lhs.code() << 5));
    }

    /// Emits `fcmp lhs, #0.0` (scalar `f64` comparison against `+0.0`).
    pub fn fcmp_zero(&mut self, lhs: Fpr) {
        self.emit_u32(0x1E60_2008 | (lhs.code() << 5));
    }

    /// Emits `scvtf dst, src` (signed 64-bit integer to `f64`).
    pub fn scvtf_64(&mut self, dst: Fpr, src: Gpr) {
        self.emit_u32(0x9E62_0000 | (src.code_zr() << 5) | dst.code());
    }

    /// Emits `scvtf dst, wsrc` (signed 32-bit integer to `f64`).
    pub fn scvtf_32(&mut self, dst: Fpr, src: Gpr) {
        self.emit_u32(0x1E62_0000 | (src.code_zr() << 5) | dst.code());
    }

    /// Emits `ucvtf dst, src` (unsigned 64-bit integer to `f64`).
    pub fn ucvtf_64(&mut self, dst: Fpr, src: Gpr) {
        self.emit_u32(0x9E63_0000 | (src.code_zr() << 5) | dst.code());
    }

    /// Emits `ucvtf dst, wsrc` (unsigned 32-bit integer to `f64`).
    pub fn ucvtf_32(&mut self, dst: Fpr, src: Gpr) {
        self.emit_u32(0x1E63_0000 | (src.code_zr() << 5) | dst.code());
    }

    /// Emits `fcvtzs dst, src` (truncating `f64` to signed 64-bit integer).
    pub fn fcvtzs_64(&mut self, dst: Gpr, src: Fpr) {
        self.emit_u32(0x9E78_0000 | (src.code() << 5) | dst.code_zr());
    }

    /// Emits `fcvtzs wdst, src` (truncating `f64` to signed 32-bit integer).
    pub fn fcvtzs_32(&mut self, dst: Gpr, src: Fpr) {
        self.emit_u32(0x1E78_0000 | (src.code() << 5) | dst.code_zr());
    }

    /// Emits `fcvtzu dst, src` (truncating `f64` to unsigned 64-bit integer).
    pub fn fcvtzu_64(&mut self, dst: Gpr, src: Fpr) {
        self.emit_u32(0x9E79_0000 | (src.code() << 5) | dst.code_zr());
    }

    /// Emits `fcvtzu wdst, src` (truncating `f64` to unsigned 32-bit integer).
    pub fn fcvtzu_32(&mut self, dst: Gpr, src: Fpr) {
        self.emit_u32(0x1E79_0000 | (src.code() << 5) | dst.code_zr());
    }

    /// Emits `frintp dst, src` (scalar `f64` round toward `+Inf`, i.e., `ceil`).
    pub fn frintp(&mut self, dst: Fpr, src: Fpr) {
        emit_fp_1src(self, 0x1E64_C000, dst, src);
    }

    /// Emits `frintm dst, src` (scalar `f64` round toward `-Inf`, i.e., `floor`).
    pub fn frintm(&mut self, dst: Fpr, src: Fpr) {
        emit_fp_1src(self, 0x1E65_4000, dst, src);
    }

    /// Emits `frintz dst, src` (scalar `f64` round toward zero, i.e., `trunc`).
    pub fn frintz(&mut self, dst: Fpr, src: Fpr) {
        emit_fp_1src(self, 0x1E65_C000, dst, src);
    }
}
