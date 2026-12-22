//! x86-64 instruction encoder for [`Assembler<X64>`](crate::Assembler).
//!
//! All encodings follow the Intel 64 and IA-32 Architectures Software Developer's Manual
//! (Vol. 2A–2C). Operand ordering matches Intel syntax (`dst, src`) across all methods.

#![cfg_attr(not(test), forbid(unsafe_code))]

mod encode;
mod reg;

#[cfg(test)]
mod tests;

pub use reg::{Cond, Gpr, Mem, Scale, X64, Xmm};

use crate::{Assembler, Label};

use encode::{
    AluOp, Rex, ShiftOp, emit_alu_ri, emit_alu_rm, emit_alu_rr, emit_ext_r, emit_rm, emit_rr,
    emit_shift_cl, emit_shift_imm, emit_sse_rm, emit_sse_rr,
};

impl Assembler<X64> {
    // ------------------------------------------------------------------------
    // Data movement and zero/sign extension
    // ------------------------------------------------------------------------

    /// Emits `mov dst, src` (64-bit register-to-register).
    pub fn mov_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_rr(self, true, &[0x89], src.code(), dst.code(), false);
    }

    /// Emits `mov dst, qword ptr [src]` (64-bit memory load).
    pub fn mov_rm(&mut self, dst: Gpr, src: Mem) {
        emit_rm(self, true, &[0x8B], dst.code(), src, false);
    }

    /// Emits `mov qword ptr [dst], src` (64-bit memory store).
    pub fn mov_mr(&mut self, dst: Mem, src: Gpr) {
        emit_rm(self, true, &[0x89], src.code(), dst, false);
    }

    /// Emits `movabs dst, imm64` (64-bit immediate load).
    pub fn mov_ri64(&mut self, dst: Gpr, imm: u64) {
        Rex::EMPTY.with_w(true).with_b(dst.needs_rex()).emit(self);
        self.emit_u8(0xB8 + dst.low3());
        self.emit_u64(imm);
    }

    /// Emits `mov dst, imm32` (sign-extended 32-bit immediate to 64-bit register).
    pub fn mov_ri32(&mut self, dst: Gpr, imm: i32) {
        emit_ext_r(self, true, &[0xC7], 0, dst.code(), false);
        self.emit_i32(imm);
    }

    /// Emits `mov dst32, src32` (32-bit move, zero-extending into the upper 32 bits of `dst`).
    pub fn mov32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_rr(self, false, &[0x89], src.code(), dst.code(), false);
    }

    /// Emits `mov dst32, dword ptr [src]` (32-bit load, zero-extending to 64 bits).
    pub fn mov32_rm(&mut self, dst: Gpr, src: Mem) {
        emit_rm(self, false, &[0x8B], dst.code(), src, false);
    }

    /// Emits `mov dword ptr [dst], src32` (32-bit memory store).
    pub fn mov32_mr(&mut self, dst: Mem, src: Gpr) {
        emit_rm(self, false, &[0x89], src.code(), dst, false);
    }

    /// Emits `mov dst32, imm32` (32-bit immediate load, zero-extending to 64 bits).
    pub fn mov32_ri(&mut self, dst: Gpr, imm: u32) {
        Rex::EMPTY.with_b(dst.needs_rex()).emit(self);
        self.emit_u8(0xB8 + dst.low3());
        self.emit_u32(imm);
    }

    /// Emits `mov byte ptr [dst], src8` (low 8-bit register store, emitting a bare `REX` for `spl`/`bpl`/`sil`/`dil`).
    pub fn mov8_mr(&mut self, dst: Mem, src: Gpr) {
        emit_rm(
            self,
            false,
            &[0x88],
            src.code(),
            dst,
            src.needs_rex_for_byte(),
        );
    }

    /// Emits `movzx dst32, byte ptr [src]` (zero-extending 8-bit load to 64 bits).
    pub fn movzx_rm8(&mut self, dst: Gpr, src: Mem) {
        emit_rm(self, false, &[0x0F, 0xB6], dst.code(), src, false);
    }

    /// Emits `movzx dst32, word ptr [src]` (zero-extending 16-bit load to 64 bits).
    pub fn movzx_rm16(&mut self, dst: Gpr, src: Mem) {
        emit_rm(self, false, &[0x0F, 0xB7], dst.code(), src, false);
    }

    /// Emits `movsxd dst, dword ptr [src]` (sign-extending 32-bit memory load to 64 bits).
    pub fn movsxd_rm(&mut self, dst: Gpr, src: Mem) {
        emit_rm(self, true, &[0x63], dst.code(), src, false);
    }

    /// Emits `lea dst, [src]` (64-bit load effective address).
    pub fn lea(&mut self, dst: Gpr, src: Mem) {
        emit_rm(self, true, &[0x8D], dst.code(), src, false);
    }

    /// Emits `lea dst, [rip + rel32]` targeting `label`.
    pub fn lea_rip(&mut self, dst: Gpr, target: Label) {
        Rex::EMPTY.with_w(true).with_r(dst.needs_rex()).emit(self);
        self.emit_u8(0x8D);
        self.emit_u8((dst.low3() << 3) | 0b101);
        self.emit_rel32(target);
    }

    /// Emits `push src` (64-bit stack push).
    pub fn push_r(&mut self, src: Gpr) {
        Rex::EMPTY.with_b(src.needs_rex()).emit(self);
        self.emit_u8(0x50 + src.low3());
    }

    /// Emits `pop dst` (64-bit stack pop).
    pub fn pop_r(&mut self, dst: Gpr) {
        Rex::EMPTY.with_b(dst.needs_rex()).emit(self);
        self.emit_u8(0x58 + dst.low3());
    }

    // ------------------------------------------------------------------------
    // 64-bit and 32-bit integer ALU (add, sub, and, or, xor, cmp)
    // ------------------------------------------------------------------------

    /// Emits `add dst, src` (64-bit).
    pub fn add_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Add, true, dst, src);
    }

    /// Emits `add dst, imm` (64-bit, `imm8` short form when in range).
    pub fn add_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::Add, true, dst, imm);
    }

    /// Emits `add dst32, src32` (32-bit).
    pub fn add32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Add, false, dst, src);
    }

    /// Emits `add dst32, imm` (32-bit, `imm8` short form when in range).
    pub fn add32_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::Add, false, dst, imm);
    }

    /// Emits `sub dst, src` (64-bit).
    pub fn sub_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Sub, true, dst, src);
    }

    /// Emits `sub dst, imm` (64-bit, `imm8` short form when in range).
    pub fn sub_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::Sub, true, dst, imm);
    }

    /// Emits `sub dst32, src32` (32-bit).
    pub fn sub32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Sub, false, dst, src);
    }

    /// Emits `sub dst32, imm` (32-bit, `imm8` short form when in range).
    pub fn sub32_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::Sub, false, dst, imm);
    }

    /// Emits `and dst, src` (64-bit).
    pub fn and_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::And, true, dst, src);
    }

    /// Emits `and dst, imm` (64-bit, `imm8` short form when in range).
    pub fn and_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::And, true, dst, imm);
    }

    /// Emits `and dst32, src32` (32-bit).
    pub fn and32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::And, false, dst, src);
    }

    /// Emits `and dst32, imm` (32-bit, `imm8` short form when in range).
    pub fn and32_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::And, false, dst, imm);
    }

    /// Emits `or dst, src` (64-bit).
    pub fn or_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Or, true, dst, src);
    }

    /// Emits `or dst32, src32` (32-bit).
    pub fn or32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Or, false, dst, src);
    }

    /// Emits `or dst32, imm` (32-bit, `imm8` short form when in range).
    pub fn or32_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::Or, false, dst, imm);
    }

    /// Emits `xor dst, imm` (64-bit, `imm8` short form when in range).
    pub fn xor_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::Xor, true, dst, imm);
    }

    /// Emits `xor dst32, src32` (32-bit).
    pub fn xor32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Xor, false, dst, src);
    }

    /// Emits `cmp dst, src` (64-bit).
    pub fn cmp_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Cmp, true, dst, src);
    }

    /// Emits `cmp dst, qword ptr [src]` (64-bit).
    pub fn cmp_rm(&mut self, dst: Gpr, src: Mem) {
        emit_alu_rm(self, AluOp::Cmp, true, dst, src);
    }

    /// Emits `cmp dst, imm` (64-bit, `imm8` short form when in range).
    pub fn cmp_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::Cmp, true, dst, imm);
    }

    /// Emits `cmp dst32, src32` (32-bit).
    pub fn cmp32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_alu_rr(self, AluOp::Cmp, false, dst, src);
    }

    /// Emits `cmp dst32, dword ptr [src]` (32-bit).
    pub fn cmp32_rm(&mut self, dst: Gpr, src: Mem) {
        emit_alu_rm(self, AluOp::Cmp, false, dst, src);
    }

    /// Emits `cmp dst32, imm` (32-bit, `imm8` short form when in range).
    pub fn cmp32_ri(&mut self, dst: Gpr, imm: i32) {
        emit_alu_ri(self, AluOp::Cmp, false, dst, imm);
    }

    // ------------------------------------------------------------------------
    // Test, multiply, unary, shifts, divide, conditional moves/sets
    // ------------------------------------------------------------------------

    /// Emits `test lhs, rhs` (64-bit bitwise AND setting flags).
    pub fn test_rr(&mut self, lhs: Gpr, rhs: Gpr) {
        emit_rr(self, true, &[0x85], rhs.code(), lhs.code(), false);
    }

    /// Emits `test lhs32, rhs32` (32-bit bitwise AND setting flags).
    pub fn test32_rr(&mut self, lhs: Gpr, rhs: Gpr) {
        emit_rr(self, false, &[0x85], rhs.code(), lhs.code(), false);
    }

    /// Emits `test lhs32, imm32` (32-bit bitwise AND with 32-bit immediate mask).
    pub fn test32_ri(&mut self, lhs: Gpr, imm: u32) {
        emit_ext_r(self, false, &[0xF7], 0, lhs.code(), false);
        self.emit_u32(imm);
    }

    /// Emits `imul dst32, src32` (32-bit signed multiply, zero-extending result to 64 bits).
    pub fn imul32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_rr(self, false, &[0x0F, 0xAF], dst.code(), src.code(), false);
    }

    /// Emits `neg dst32` (32-bit two's-complement negation).
    pub fn neg32(&mut self, dst: Gpr) {
        emit_ext_r(self, false, &[0xF7], 3, dst.code(), false);
    }

    /// Emits `not dst32` (32-bit bitwise NOT).
    pub fn not32(&mut self, dst: Gpr) {
        emit_ext_r(self, false, &[0xF7], 2, dst.code(), false);
    }

    /// Emits `shl dst, imm8` (64-bit).
    pub fn shl_imm(&mut self, dst: Gpr, imm: u8) {
        emit_shift_imm(self, ShiftOp::Shl, true, dst, imm);
    }

    /// Emits `shl dst32, cl` (32-bit).
    pub fn shl32_cl(&mut self, dst: Gpr) {
        emit_shift_cl(self, ShiftOp::Shl, false, dst);
    }

    /// Emits `shr dst, cl` (64-bit).
    pub fn shr_cl(&mut self, dst: Gpr) {
        emit_shift_cl(self, ShiftOp::Shr, true, dst);
    }

    /// Emits `shr dst, imm8` (64-bit).
    pub fn shr_imm(&mut self, dst: Gpr, imm: u8) {
        emit_shift_imm(self, ShiftOp::Shr, true, dst, imm);
    }

    /// Emits `shr dst32, cl` (32-bit).
    pub fn shr32_cl(&mut self, dst: Gpr) {
        emit_shift_cl(self, ShiftOp::Shr, false, dst);
    }

    /// Emits `sar dst32, cl` (32-bit).
    pub fn sar32_cl(&mut self, dst: Gpr) {
        emit_shift_cl(self, ShiftOp::Sar, false, dst);
    }

    /// Emits `cdq` (sign-extends `eax` into `edx:eax`).
    pub fn cdq(&mut self) {
        self.emit_u8(0x99);
    }

    /// Emits `idiv divisor32` (signed 64-by-32 division of `edx:eax` by `divisor32`).
    pub fn idiv32_r(&mut self, divisor: Gpr) {
        emit_ext_r(self, false, &[0xF7], 7, divisor.code(), false);
    }

    /// Emits `cmovcc dst, src` (64-bit conditional register move).
    pub fn cmovcc_rr(&mut self, cond: Cond, dst: Gpr, src: Gpr) {
        emit_rr(
            self,
            true,
            &[0x0F, 0x40 + cond.code()],
            dst.code(),
            src.code(),
            false,
        );
    }

    /// Emits `setcc dst8` (sets low byte of `dst` to `1` if `cond` holds, else `0`,
    /// emitting a bare `REX` byte for `spl`/`bpl`/`sil`/`dil`).
    pub fn setcc_r(&mut self, cond: Cond, dst: Gpr) {
        emit_ext_r(
            self,
            false,
            &[0x0F, 0x90 + cond.code()],
            0,
            dst.code(),
            dst.needs_rex_for_byte(),
        );
    }

    // ------------------------------------------------------------------------
    // Control flow
    // ------------------------------------------------------------------------

    /// Emits `jmp rel32` to `target`.
    pub fn jmp(&mut self, target: Label) {
        self.emit_u8(0xE9);
        self.emit_rel32(target);
    }

    /// Emits `jcc rel32` to `target`.
    pub fn jcc(&mut self, cond: Cond, target: Label) {
        self.emit_slice(&[0x0F, 0x80 + cond.code()]);
        self.emit_rel32(target);
    }

    /// Emits `jmp target` (indirect jump through a 64-bit register).
    pub fn jmp_r(&mut self, target: Gpr) {
        emit_ext_r(self, false, &[0xFF], 4, target.code(), false);
    }

    /// Emits `call target` (indirect call through a 64-bit register).
    pub fn call_r(&mut self, target: Gpr) {
        emit_ext_r(self, false, &[0xFF], 2, target.code(), false);
    }

    /// Emits `ret` (near return).
    pub fn ret(&mut self) {
        self.emit_u8(0xC3);
    }

    // ------------------------------------------------------------------------
    // SSE2 scalar double-precision floating-point & packed byte search
    // ------------------------------------------------------------------------

    /// Emits `movq dst, src` (raw 64-bit transfer `GPR <- XMM`).
    pub fn movq_gx(&mut self, dst: Gpr, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x7E], true, src.code(), dst.code());
    }

    /// Emits `movq dst, src` (raw 64-bit transfer `XMM <- GPR`).
    pub fn movq_xg(&mut self, dst: Xmm, src: Gpr) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x6E], true, dst.code(), src.code());
    }

    /// Emits `addsd dst, src` (scalar `f64` addition).
    pub fn addsd(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x58], false, dst.code(), src.code());
    }

    /// Emits `subsd dst, src` (scalar `f64` subtraction).
    pub fn subsd(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x5C], false, dst.code(), src.code());
    }

    /// Emits `mulsd dst, src` (scalar `f64` multiplication).
    pub fn mulsd(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x59], false, dst.code(), src.code());
    }

    /// Emits `divsd dst, src` (scalar `f64` division).
    pub fn divsd(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x5E], false, dst.code(), src.code());
    }

    /// Emits `ucomisd lhs, rhs` (unordered scalar `f64` comparison setting `ZF`/`PF`/`CF`).
    pub fn ucomisd(&mut self, lhs: Xmm, rhs: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x2E], false, lhs.code(), rhs.code());
    }

    /// Emits `cvtsi2sd dst, src32` (signed 32-bit integer to `f64`).
    pub fn cvtsi2sd_32(&mut self, dst: Xmm, src: Gpr) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x2A], false, dst.code(), src.code());
    }

    /// Emits `punpcklqdq dst, src` (unpack and interleave low 64-bit lanes into `dst`).
    pub fn punpcklqdq(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x6C], false, dst.code(), src.code());
    }

    /// Emits `movdqu dst, xmmword ptr [src]` (unaligned 128-bit vector load into `XMM`).
    pub fn movdqu_rm(&mut self, dst: Xmm, src: Mem) {
        emit_sse_rm(self, 0xF3, &[0x0F, 0x6F], false, dst.code(), src);
    }

    /// Emits `movdqa dst, src` (128-bit XMM register-to-register move).
    pub fn movdqa_rr(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x6F], false, dst.code(), src.code());
    }

    /// Emits `por dst, src` (bitwise OR of 128-bit XMM registers).
    pub fn por(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0xEB], false, dst.code(), src.code());
    }

    /// Emits `pcmpeqb dst, src` (compare packed bytes for equality, setting matching lanes to `0xFF`).
    pub fn pcmpeqb(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x74], false, dst.code(), src.code());
    }

    /// Emits `pmovmskb dst32, src` (extract MSB of each of the 16 byte lanes into `dst`).
    pub fn pmovmskb(&mut self, dst: Gpr, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0xD7], false, dst.code(), src.code());
    }

    /// Emits `bsf dst32, src32` (bit scan forward: index of least-significant set bit in `src`).
    pub fn bsf32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_rr(self, false, &[0x0F, 0xBC], dst.code(), src.code(), false);
    }
}
