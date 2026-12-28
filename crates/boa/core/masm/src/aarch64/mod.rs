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
pub use reg::{AArch64, Cond, Fpr, Gpr, Mem, PairMode, Shift};

use crate::{Assembler, FixupKind, Label};

use encode::{
    AddSubOp, emit_add_sub_imm, emit_add_sub_reg, emit_bitfield, emit_cond_select, emit_dp2,
    emit_fp_2src, emit_logical_imm, emit_logical_reg, emit_madd_msub, emit_mem, emit_mem_unscaled,
    emit_mov_imm32, emit_mov_imm64, emit_move_wide, emit_pair_gpr64,
};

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
            emit_logical_reg(self, true, 0b01 << 1, dst, Gpr::Xzr, src);
        }
    }

    /// Emits `mov wdst, wsrc` (32-bit register copy, zero-extending into the upper 32 bits of `dst`).
    pub fn mov32_rr(&mut self, dst: Gpr, src: Gpr) {
        if dst.is_sp() || src.is_sp() {
            emit_add_sub_imm(self, false, AddSubOp::Add, dst, src, 0);
        } else {
            emit_logical_reg(self, false, 0b01 << 1, dst, Gpr::Xzr, src);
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

    /// Emits `movk dst, #imm16, lsl #(hw * 16)` (64-bit move wide with keep, `hw` in `0..=3`).
    pub fn movk(&mut self, dst: Gpr, imm16: u16, hw: u8) {
        emit_move_wide(self, true, 0b11, dst, imm16, hw);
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

    /// Emits `add dst, src, #imm` (64-bit, `imm12` or `imm12 << 12`).
    pub fn add_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        emit_add_sub_imm(self, true, AddSubOp::Add, dst, src, imm);
    }

    /// Emits `add wdst, wsrc, #imm` (32-bit, `imm12` or `imm12 << 12`).
    pub fn add32_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        emit_add_sub_imm(self, false, AddSubOp::Add, dst, src, imm);
    }

    /// Emits `add dst, lhs, rhs` (64-bit register).
    pub fn add_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_add_sub_reg(self, true, AddSubOp::Add, dst, lhs, rhs, Shift::NONE);
    }

    /// Emits `add dst, lhs, rhs, shift` (64-bit shifted register).
    pub fn add_reg_shifted(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, shift: Shift) {
        emit_add_sub_reg(self, true, AddSubOp::Add, dst, lhs, rhs, shift);
    }

    /// Emits `adds wdst, wsrc, #imm` (32-bit, setting flags).
    pub fn adds32_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        emit_add_sub_imm(self, false, AddSubOp::Adds, dst, src, imm);
    }

    /// Emits `adds wdst, wlhs, wrhs` (32-bit register, setting flags).
    pub fn adds32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_add_sub_reg(self, false, AddSubOp::Adds, dst, lhs, rhs, Shift::NONE);
    }

    /// Emits `sub dst, src, #imm` (64-bit, `imm12` or `imm12 << 12`).
    pub fn sub_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        emit_add_sub_imm(self, true, AddSubOp::Sub, dst, src, imm);
    }

    /// Emits `sub wdst, wsrc, #imm` (32-bit, `imm12` or `imm12 << 12`).
    pub fn sub32_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        emit_add_sub_imm(self, false, AddSubOp::Sub, dst, src, imm);
    }

    /// Emits `sub dst, lhs, rhs` (64-bit register).
    pub fn sub_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_add_sub_reg(self, true, AddSubOp::Sub, dst, lhs, rhs, Shift::NONE);
    }

    /// Emits `sub wdst, wlhs, wrhs` (32-bit register).
    pub fn sub32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_add_sub_reg(self, false, AddSubOp::Sub, dst, lhs, rhs, Shift::NONE);
    }

    /// Emits `subs wdst, wsrc, #imm` (32-bit, setting flags).
    pub fn subs32_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        emit_add_sub_imm(self, false, AddSubOp::Subs, dst, src, imm);
    }

    /// Emits `subs dst, lhs, rhs` (64-bit register, setting flags).
    pub fn subs_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_add_sub_reg(self, true, AddSubOp::Subs, dst, lhs, rhs, Shift::NONE);
    }

    /// Emits `subs wdst, wlhs, wrhs` (32-bit register, setting flags).
    pub fn subs32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_add_sub_reg(self, false, AddSubOp::Subs, dst, lhs, rhs, Shift::NONE);
    }

    /// Emits `negs wdst, wsrc` (32-bit negation setting flags).
    pub fn negs32(&mut self, dst: Gpr, src: Gpr) {
        self.subs32_reg(dst, Gpr::Xzr, src);
    }

    /// Emits `mvn wdst, wsrc` (32-bit bitwise NOT).
    pub fn mvn32(&mut self, dst: Gpr, src: Gpr) {
        emit_logical_reg(self, false, (0b01 << 1) | 1, dst, Gpr::Xzr, src);
    }

    /// Emits `and wdst, wlhs, wrhs` (32-bit register).
    pub fn and32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_logical_reg(self, false, 0b00 << 1, dst, lhs, rhs);
    }

    /// Emits `and dst, src, #imm` (64-bit logical bitmask immediate).
    pub fn and_imm(&mut self, dst: Gpr, src: Gpr, imm: u64) {
        emit_logical_imm(self, true, 0b00, dst, src, imm);
    }

    /// Emits `and wdst, wsrc, #imm` (32-bit logical bitmask immediate).
    pub fn and32_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        emit_logical_imm(self, false, 0b00, dst, src, u64::from(imm));
    }

    /// Emits `orr wdst, wlhs, wrhs` (32-bit register).
    pub fn orr32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_logical_reg(self, false, 0b01 << 1, dst, lhs, rhs);
    }

    /// Emits `orr wdst, wsrc, #imm` (32-bit logical bitmask immediate).
    pub fn orr32_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        emit_logical_imm(self, false, 0b01, dst, src, u64::from(imm));
    }

    /// Emits `eor wdst, wlhs, wrhs` (32-bit register).
    pub fn eor32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_logical_reg(self, false, 0b10 << 1, dst, lhs, rhs);
    }

    /// Emits `eor dst, src, #imm` (64-bit logical bitmask immediate).
    pub fn eor_imm(&mut self, dst: Gpr, src: Gpr, imm: u64) {
        emit_logical_imm(self, true, 0b10, dst, src, imm);
    }

    // ------------------------------------------------------------------------
    // Multiply, divide, shifts, bitfields, comparisons, and conditional select
    // ------------------------------------------------------------------------

    /// Emits `msub wdst, wrn, wrm, wra` (`wdst = wra - wrn * wrm`, 32-bit).
    pub fn msub32(&mut self, dst: Gpr, rn: Gpr, rm: Gpr, ra: Gpr) {
        emit_madd_msub(self, false, true, dst, rn, rm, ra);
    }

    /// Emits `smull xdst, wlhs, wrhs` (signed 32x32 -> 64-bit multiply, alias for `SMADDL`).
    pub fn smull(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        let word = 0x9B20_7C00 | (rhs.code_zr() << 16) | (lhs.code_zr() << 5) | dst.code_zr();
        self.emit_u32(word);
    }

    /// Emits `sdiv wdst, wlhs, wrhs` (32-bit signed division).
    pub fn sdiv32(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_dp2(self, false, 0b00_0011, dst, lhs, rhs);
    }

    /// Emits `lsl wdst, wlhs, wrhs` (32-bit variable logical shift left).
    pub fn lsl32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_dp2(self, false, 0b00_1000, dst, lhs, rhs);
    }

    /// Emits `lsr dst, lhs, rhs` (64-bit variable logical shift right).
    pub fn lsr_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_dp2(self, true, 0b00_1001, dst, lhs, rhs);
    }

    /// Emits `lsr wdst, wlhs, wrhs` (32-bit variable logical shift right).
    pub fn lsr32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_dp2(self, false, 0b00_1001, dst, lhs, rhs);
    }

    /// Emits `asr wdst, wlhs, wrhs` (32-bit variable arithmetic shift right).
    pub fn asr32_reg(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr) {
        emit_dp2(self, false, 0b00_1010, dst, lhs, rhs);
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

    /// Emits `sxtw xdst, wsrc` (sign-extends low 32 bits to 64 bits).
    pub fn sxtw(&mut self, dst: Gpr, src: Gpr) {
        emit_bitfield(self, true, 0b00, dst, src, 0, 31);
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
        emit_add_sub_imm(self, true, AddSubOp::Subs, Gpr::Xzr, lhs, imm);
    }

    /// Emits `cmp wlhs, #imm` (32-bit immediate compare).
    pub fn cmp32_imm(&mut self, lhs: Gpr, imm: u32) {
        self.subs32_imm(Gpr::Xzr, lhs, imm);
    }

    /// Emits `cmn lhs, #imm` (64-bit immediate compare negative, alias for `ADDS XZR, lhs, #imm`).
    pub fn cmn_imm(&mut self, lhs: Gpr, imm: u32) {
        emit_add_sub_imm(self, true, AddSubOp::Adds, Gpr::Xzr, lhs, imm);
    }

    /// Emits `tst wlhs, wrhs` (32-bit bitwise test).
    pub fn tst32_reg(&mut self, lhs: Gpr, rhs: Gpr) {
        emit_logical_reg(self, false, 0b11 << 1, Gpr::Xzr, lhs, rhs);
    }

    /// Emits `tst lhs, #imm` (64-bit bitmask test, alias for `ANDS XZR, lhs, #imm`).
    pub fn tst_imm(&mut self, lhs: Gpr, imm: u64) {
        emit_logical_imm(self, true, 0b11, Gpr::Xzr, lhs, imm);
    }

    /// Emits `tst wlhs, #imm` (32-bit bitmask test).
    pub fn tst32_imm(&mut self, lhs: Gpr, imm: u32) {
        emit_logical_imm(self, false, 0b11, Gpr::Xzr, lhs, u64::from(imm));
    }

    /// Emits `csel dst, lhs, rhs, cond` (64-bit conditional select).
    pub fn csel(&mut self, dst: Gpr, lhs: Gpr, rhs: Gpr, cond: Cond) {
        emit_cond_select(self, true, 0b00, dst, lhs, rhs, cond);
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
        emit_cond_select(self, false, 0b01, dst, Gpr::Xzr, Gpr::Xzr, cond.invert());
    }

    // ------------------------------------------------------------------------
    // Memory loads and stores (scalar, unscaled, indexed, and pair)
    // ------------------------------------------------------------------------

    /// Emits 64-bit load `ldr dst, mem` (selecting unsigned offset, `ldur`, or register-index).
    pub fn ldr(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 3, 0b01, dst.code_zr(), mem);
    }

    /// Emits 64-bit store `str src, mem` (selecting unsigned offset, `stur`, or register-index).
    pub fn str(&mut self, src: Gpr, mem: Mem) {
        emit_mem(self, 3, 0b00, src.code_zr(), mem);
    }

    /// Emits 32-bit zero-extending load `ldr wdst, mem`.
    pub fn ldr32(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 2, 0b01, dst.code_zr(), mem);
    }

    /// Emits 32-bit store `str wsrc, mem`.
    pub fn str32(&mut self, src: Gpr, mem: Mem) {
        emit_mem(self, 2, 0b00, src.code_zr(), mem);
    }

    /// Emits 16-bit zero-extending load `ldrh wdst, mem`.
    pub fn ldrh(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 1, 0b01, dst.code_zr(), mem);
    }

    /// Emits 8-bit zero-extending load `ldrb wdst, mem`.
    pub fn ldrb(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 0, 0b01, dst.code_zr(), mem);
    }

    /// Emits 8-bit store `strb wsrc, mem`.
    pub fn strb(&mut self, src: Gpr, mem: Mem) {
        emit_mem(self, 0, 0b00, src.code_zr(), mem);
    }

    /// Emits 32-bit sign-extending load `ldrsw xdst, mem`.
    pub fn ldrsw(&mut self, dst: Gpr, mem: Mem) {
        emit_mem(self, 2, 0b10, dst.code_zr(), mem);
    }

    /// Emits unscaled 64-bit load `ldur dst, [base, #simm9]` (`-256..=255`).
    pub fn ldur(&mut self, dst: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 3, 0b01, dst.code_zr(), base, offset);
    }

    /// Emits unscaled 64-bit store `stur src, [base, #simm9]` (`-256..=255`).
    pub fn stur(&mut self, src: Gpr, base: Gpr, offset: i32) {
        emit_mem_unscaled(self, 3, 0b00, src.code_zr(), base, offset);
    }

    /// Emits 64-bit pair store `stp rt1, rt2, ...` (`offset` multiple of 8 in `-512..=504`).
    pub fn stp(&mut self, rt1: Gpr, rt2: Gpr, base: Gpr, offset: i32, mode: PairMode) {
        emit_pair_gpr64(self, false, (rt1, rt2), base, offset, mode);
    }

    /// Emits 64-bit pair load `ldp rt1, rt2, ...` (`offset` multiple of 8 in `-512..=504`).
    pub fn ldp(&mut self, rt1: Gpr, rt2: Gpr, base: Gpr, offset: i32, mode: PairMode) {
        emit_pair_gpr64(self, true, (rt1, rt2), base, offset, mode);
    }

    // ------------------------------------------------------------------------
    // Control flow
    // ------------------------------------------------------------------------

    /// Emits `b target` (unconditional PC-relative branch within `±128 MiB`).
    pub fn b(&mut self, target: Label) {
        self.emit_a64_branch(0x1400_0000, target, FixupKind::Arm64B26);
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

    /// Emits `cbnz wreg, target` (32-bit compare and branch on non-zero within `±1 MiB`).
    pub fn cbnz32(&mut self, reg: Gpr, target: Label) {
        self.emit_a64_branch(0x3500_0000 | reg.code_zr(), target, FixupKind::Arm64Cond19);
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
        self.emit_u32(0xD65F_0000 | (Gpr::X30.code_zr() << 5));
    }

    // ------------------------------------------------------------------------
    // Scalar double-precision floating-point (f64)
    // ------------------------------------------------------------------------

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

    /// Emits `fcmp lhs, rhs` (scalar `f64` comparison updating `NZCV`).
    pub fn fcmp(&mut self, lhs: Fpr, rhs: Fpr) {
        self.emit_u32(0x1E60_2000 | (rhs.code() << 16) | (lhs.code() << 5));
    }

    /// Emits `scvtf dst, wsrc` (signed 32-bit integer to `f64`).
    pub fn scvtf_32(&mut self, dst: Fpr, src: Gpr) {
        self.emit_u32(0x1E62_0000 | (src.code_zr() << 5) | dst.code());
    }
}
