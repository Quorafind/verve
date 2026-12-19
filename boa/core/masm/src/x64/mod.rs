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
    AluOp, Rex, ShiftOp, emit_alu_mr, emit_alu_ri, emit_alu_rm, emit_alu_rr, emit_ext_r, emit_rm,
    emit_rr, emit_shift_cl, emit_shift_imm, emit_sse_rm, emit_sse_rr,
};

macro_rules! define_alu_methods {
    ($(($name64:ident, $name32:ident, $op:expr, $mnem:literal)),* $(,)?) => {
        $(
            #[doc = concat!("Emits `", $mnem, " dst, src` (64-bit).")]
            pub fn $name64(&mut self, dst: Gpr, src: Gpr) {
                emit_alu_rr(self, $op, true, dst, src);
            }

            #[doc = concat!("Emits `", $mnem, " dst32, src32` (32-bit).")]
            pub fn $name32(&mut self, dst: Gpr, src: Gpr) {
                emit_alu_rr(self, $op, false, dst, src);
            }
        )*
    };
}

macro_rules! define_alu_family {
    ($(($rr64:ident, $rm64:ident, $mr64:ident, $ri64:ident,
        $rr32:ident, $rm32:ident, $mr32:ident, $ri32:ident,
        $op:expr, $mnem:literal)),* $(,)?) => {
        $(
            define_alu_methods!(($rr64, $rr32, $op, $mnem));

            #[doc = concat!("Emits `", $mnem, " dst, qword ptr [src]` (64-bit).")]
            pub fn $rm64(&mut self, dst: Gpr, src: Mem) {
                emit_alu_rm(self, $op, true, dst, src);
            }

            #[doc = concat!("Emits `", $mnem, " qword ptr [dst], src` (64-bit).")]
            pub fn $mr64(&mut self, dst: Mem, src: Gpr) {
                emit_alu_mr(self, $op, true, dst, src);
            }

            #[doc = concat!("Emits `", $mnem, " dst, imm` (64-bit, `imm8` short form when in range).")]
            pub fn $ri64(&mut self, dst: Gpr, imm: i32) {
                emit_alu_ri(self, $op, true, dst, imm);
            }

            #[doc = concat!("Emits `", $mnem, " dst32, dword ptr [src]` (32-bit).")]
            pub fn $rm32(&mut self, dst: Gpr, src: Mem) {
                emit_alu_rm(self, $op, false, dst, src);
            }

            #[doc = concat!("Emits `", $mnem, " dword ptr [dst], src32` (32-bit).")]
            pub fn $mr32(&mut self, dst: Mem, src: Gpr) {
                emit_alu_mr(self, $op, false, dst, src);
            }

            #[doc = concat!("Emits `", $mnem, " dst32, imm` (32-bit, `imm8` short form when in range).")]
            pub fn $ri32(&mut self, dst: Gpr, imm: i32) {
                emit_alu_ri(self, $op, false, dst, imm);
            }
        )*
    };
}

macro_rules! define_shift_family {
    ($(($cl64:ident, $imm64:ident, $cl32:ident, $imm32:ident, $op:expr, $mnem:literal)),* $(,)?) => {
        $(
            #[doc = concat!("Emits `", $mnem, " dst, cl` (64-bit).")]
            pub fn $cl64(&mut self, dst: Gpr) {
                emit_shift_cl(self, $op, true, dst);
            }

            #[doc = concat!("Emits `", $mnem, " dst, imm8` (64-bit).")]
            pub fn $imm64(&mut self, dst: Gpr, imm: u8) {
                emit_shift_imm(self, $op, true, dst, imm);
            }

            #[doc = concat!("Emits `", $mnem, " dst32, cl` (32-bit).")]
            pub fn $cl32(&mut self, dst: Gpr) {
                emit_shift_cl(self, $op, false, dst);
            }

            #[doc = concat!("Emits `", $mnem, " dst32, imm8` (32-bit).")]
            pub fn $imm32(&mut self, dst: Gpr, imm: u8) {
                emit_shift_imm(self, $op, false, dst, imm);
            }
        )*
    };
}

impl Assembler<X64> {
    // ------------------------------------------------------------------------
    // Data movement and sign/zero extension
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

    /// Emits `movsx dst, byte ptr [src]` (sign-extending 8-bit load to 64 bits).
    pub fn movsx_rm8(&mut self, dst: Gpr, src: Mem) {
        emit_rm(self, true, &[0x0F, 0xBE], dst.code(), src, false);
    }

    /// Emits `movsx dst, word ptr [src]` (sign-extending 16-bit load to 64 bits).
    pub fn movsx_rm16(&mut self, dst: Gpr, src: Mem) {
        emit_rm(self, true, &[0x0F, 0xBF], dst.code(), src, false);
    }

    /// Emits `movsxd dst, src32` (sign-extending 32-bit register to 64 bits).
    pub fn movsxd_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_rr(self, true, &[0x63], dst.code(), src.code(), false);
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

    /// Emits `xchg dst, src` (64-bit register exchange).
    pub fn xchg_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_rr(self, true, &[0x87], src.code(), dst.code(), false);
    }

    // ------------------------------------------------------------------------
    // 64-bit and 32-bit integer ALU (add, sub, and, or, xor, cmp)
    // ------------------------------------------------------------------------

    define_alu_family!(
        (
            add_rr,
            add_rm,
            add_mr,
            add_ri,
            add32_rr,
            add32_rm,
            add32_mr,
            add32_ri,
            AluOp::Add,
            "add"
        ),
        (
            sub_rr,
            sub_rm,
            sub_mr,
            sub_ri,
            sub32_rr,
            sub32_rm,
            sub32_mr,
            sub32_ri,
            AluOp::Sub,
            "sub"
        ),
        (
            and_rr,
            and_rm,
            and_mr,
            and_ri,
            and32_rr,
            and32_rm,
            and32_mr,
            and32_ri,
            AluOp::And,
            "and"
        ),
        (
            or_rr,
            or_rm,
            or_mr,
            or_ri,
            or32_rr,
            or32_rm,
            or32_mr,
            or32_ri,
            AluOp::Or,
            "or"
        ),
        (
            xor_rr,
            xor_rm,
            xor_mr,
            xor_ri,
            xor32_rr,
            xor32_rm,
            xor32_mr,
            xor32_ri,
            AluOp::Xor,
            "xor"
        ),
        (
            cmp_rr,
            cmp_rm,
            cmp_mr,
            cmp_ri,
            cmp32_rr,
            cmp32_rm,
            cmp32_mr,
            cmp32_ri,
            AluOp::Cmp,
            "cmp"
        ),
    );

    // ------------------------------------------------------------------------
    // Test, multiply, unary, shifts, divide, conditional moves/sets
    // ------------------------------------------------------------------------

    /// Emits `test lhs, rhs` (64-bit bitwise AND setting flags).
    pub fn test_rr(&mut self, lhs: Gpr, rhs: Gpr) {
        emit_rr(self, true, &[0x85], rhs.code(), lhs.code(), false);
    }

    /// Emits `test lhs, imm32` (64-bit bitwise AND with sign-extended 32-bit immediate).
    pub fn test_ri(&mut self, lhs: Gpr, imm: i32) {
        emit_ext_r(self, true, &[0xF7], 0, lhs.code(), false);
        self.emit_i32(imm);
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

    /// Emits `imul dst, src` (64-bit signed multiply).
    pub fn imul_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_rr(self, true, &[0x0F, 0xAF], dst.code(), src.code(), false);
    }

    /// Emits `imul dst, src, imm` (64-bit signed multiply by immediate, using `imm8` when possible).
    pub fn imul_rri(&mut self, dst: Gpr, src: Gpr, imm: i32) {
        if let Ok(imm8) = i8::try_from(imm) {
            emit_rr(self, true, &[0x6B], dst.code(), src.code(), false);
            self.emit_u8(imm8.to_le_bytes()[0]);
        } else {
            emit_rr(self, true, &[0x69], dst.code(), src.code(), false);
            self.emit_i32(imm);
        }
    }

    /// Emits `imul dst32, src32` (32-bit signed multiply, zero-extending result to 64 bits).
    pub fn imul32_rr(&mut self, dst: Gpr, src: Gpr) {
        emit_rr(self, false, &[0x0F, 0xAF], dst.code(), src.code(), false);
    }

    /// Emits `neg dst` (64-bit two's-complement negation).
    pub fn neg(&mut self, dst: Gpr) {
        emit_ext_r(self, true, &[0xF7], 3, dst.code(), false);
    }

    /// Emits `neg dst32` (32-bit two's-complement negation).
    pub fn neg32(&mut self, dst: Gpr) {
        emit_ext_r(self, false, &[0xF7], 3, dst.code(), false);
    }

    /// Emits `not dst` (64-bit bitwise NOT).
    pub fn not(&mut self, dst: Gpr) {
        emit_ext_r(self, true, &[0xF7], 2, dst.code(), false);
    }

    /// Emits `not dst32` (32-bit bitwise NOT).
    pub fn not32(&mut self, dst: Gpr) {
        emit_ext_r(self, false, &[0xF7], 2, dst.code(), false);
    }

    define_shift_family!(
        (ror_cl, ror_imm, ror32_cl, ror32_imm, ShiftOp::Ror, "ror"),
        (shl_cl, shl_imm, shl32_cl, shl32_imm, ShiftOp::Shl, "shl"),
        (shr_cl, shr_imm, shr32_cl, shr32_imm, ShiftOp::Shr, "shr"),
        (sar_cl, sar_imm, sar32_cl, sar32_imm, ShiftOp::Sar, "sar"),
    );

    /// Emits `cdq` (sign-extends `eax` into `edx:eax`).
    pub fn cdq(&mut self) {
        self.emit_u8(0x99);
    }

    /// Emits `cqo` (sign-extends `rax` into `rdx:rax`).
    pub fn cqo(&mut self) {
        self.emit_slice(&[0x48, 0x99]);
    }

    /// Emits `idiv divisor` (signed 128-by-64 division of `rdx:rax` by `divisor`).
    pub fn idiv_r(&mut self, divisor: Gpr) {
        emit_ext_r(self, true, &[0xF7], 7, divisor.code(), false);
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

    /// Emits `call rel32` to `target`.
    pub fn call_rel(&mut self, target: Label) {
        self.emit_u8(0xE8);
        self.emit_rel32(target);
    }

    /// Emits `ret` (near return).
    pub fn ret(&mut self) {
        self.emit_u8(0xC3);
    }

    /// Emits `nop` (single-byte no-op).
    pub fn nop(&mut self) {
        self.emit_u8(0x90);
    }

    /// Emits `int3` (software breakpoint trap).
    pub fn int3(&mut self) {
        self.emit_u8(0xCC);
    }

    /// Emits `ud2` (guaranteed undefined instruction trap).
    pub fn ud2(&mut self) {
        self.emit_slice(&[0x0F, 0x0B]);
    }

    // ------------------------------------------------------------------------
    // SSE2 scalar double-precision floating-point
    // ------------------------------------------------------------------------

    /// Emits `movsd dst, src` (scalar `f64` register-to-register move).
    pub fn movsd_rr(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x10], false, dst.code(), src.code());
    }

    /// Emits `movsd dst, qword ptr [src]` (scalar `f64` load from memory).
    pub fn movsd_rm(&mut self, dst: Xmm, src: Mem) {
        emit_sse_rm(self, 0xF2, &[0x0F, 0x10], false, dst.code(), src);
    }

    /// Emits `movsd qword ptr [dst], src` (scalar `f64` store to memory).
    pub fn movsd_mr(&mut self, dst: Mem, src: Xmm) {
        emit_sse_rm(self, 0xF2, &[0x0F, 0x11], false, src.code(), dst);
    }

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

    /// Emits `sqrtsd dst, src` (scalar `f64` square root).
    pub fn sqrtsd(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x51], false, dst.code(), src.code());
    }

    /// Emits `ucomisd lhs, rhs` (unordered scalar `f64` comparison setting `ZF`/`PF`/`CF`).
    pub fn ucomisd(&mut self, lhs: Xmm, rhs: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x2E], false, lhs.code(), rhs.code());
    }

    /// Emits `cvtsi2sd dst, src32` (signed 32-bit integer to `f64`).
    pub fn cvtsi2sd_32(&mut self, dst: Xmm, src: Gpr) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x2A], false, dst.code(), src.code());
    }

    /// Emits `cvtsi2sd dst, src64` (signed 64-bit integer to `f64`).
    pub fn cvtsi2sd_64(&mut self, dst: Xmm, src: Gpr) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x2A], true, dst.code(), src.code());
    }

    /// Emits `cvttsd2si dst32, src` (truncating `f64` to signed 32-bit integer).
    pub fn cvttsd2si_32(&mut self, dst: Gpr, src: Xmm) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x2C], false, dst.code(), src.code());
    }

    /// Emits `cvttsd2si dst64, src` (truncating `f64` to signed 64-bit integer).
    pub fn cvttsd2si_64(&mut self, dst: Gpr, src: Xmm) {
        emit_sse_rr(self, 0xF2, &[0x0F, 0x2C], true, dst.code(), src.code());
    }

    /// Emits `xorpd dst, src` (bitwise XOR of 128-bit `XMM` registers).
    pub fn xorpd(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x57], false, dst.code(), src.code());
    }

    /// Emits `andpd dst, src` (bitwise AND of 128-bit `XMM` registers).
    pub fn andpd(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x54], false, dst.code(), src.code());
    }

    /// Emits `punpcklqdq dst, src` (unpack and interleave low 64-bit lanes into `dst`).
    pub fn punpcklqdq(&mut self, dst: Xmm, src: Xmm) {
        emit_sse_rr(self, 0x66, &[0x0F, 0x6C], false, dst.code(), src.code());
    }

    /// Emits `movdqu dst, xmmword ptr [src]` (unaligned 128-bit vector load into `XMM`).
    pub fn movdqu_rm(&mut self, dst: Xmm, src: Mem) {
        emit_sse_rm(self, 0xF3, &[0x0F, 0x6F], false, dst.code(), src);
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
