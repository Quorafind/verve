//! Low-level x86-64 instruction encoding primitives per Intel SDM Vol. 2A.

use crate::Assembler;

use super::reg::{Gpr, Mem, X64};

/// Standard two-operand integer ALU opcode family index (`0..=7`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AluOp {
    Add = 0,
    Or = 1,
    And = 4,
    Sub = 5,
    Xor = 6,
    Cmp = 7,
}

impl AluOp {
    const fn ext(self) -> u8 {
        self as u8
    }

    const fn op_mr(self) -> u8 {
        (self.ext() << 3) | 0x01
    }

    const fn op_rm(self) -> u8 {
        (self.ext() << 3) | 0x03
    }
}

/// Bitwise shift and rotate opcode extension in `/ext` of `D1`/`C1`/`D3`.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShiftOp {
    Ror = 1,
    Shl = 4,
    Shr = 5,
    Sar = 7,
}

impl ShiftOp {
    const fn ext(self) -> u8 {
        self as u8
    }
}

/// Compact builder for an optional x86-64 `REX` prefix byte (`0100 W R X B`).
///
/// Bit 7 (`FORCE_BIT`) marks that even an empty `0x40` prefix must be emitted
/// (needed for `spl`, `bpl`, `sil`, and `dil` byte operands).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Rex(u8);

impl Rex {
    const FORCE_BIT: u8 = 0x80;
    const BASE: u8 = 0x40;

    pub(super) const EMPTY: Self = Self(Self::BASE);

    pub(super) const fn with_w(self, w: bool) -> Self {
        Self(self.0 | if w { 0x08 } else { 0 })
    }

    pub(super) const fn with_r(self, r: bool) -> Self {
        Self(self.0 | if r { 0x04 } else { 0 })
    }

    pub(super) const fn with_x(self, x: bool) -> Self {
        Self(self.0 | if x { 0x02 } else { 0 })
    }

    pub(super) const fn with_b(self, b: bool) -> Self {
        Self(self.0 | if b { 0x01 } else { 0 })
    }

    pub(super) const fn with_force(self, force: bool) -> Self {
        Self(self.0 | if force { Self::FORCE_BIT } else { 0 })
    }

    /// Emits the `REX` byte if any extension bit or the force flag is set.
    pub(super) fn emit(self, asm: &mut Assembler<X64>) {
        let byte = self.0 & !Self::FORCE_BIT;
        if (self.0 & Self::FORCE_BIT) != 0 || byte != Self::BASE {
            asm.emit_u8(byte);
        }
    }
}

const fn modrm(mode: u8, reg: u8, rm: u8) -> u8 {
    ((mode & 0b11) << 6) | ((reg & 0b111) << 3) | (rm & 0b111)
}

const fn sib(scale: u8, index: u8, base: u8) -> u8 {
    ((scale & 0b11) << 6) | ((index & 0b111) << 3) | (base & 0b111)
}

/// Emits a register-direct `ModR/M` byte (`mod = 11`).
pub(super) fn emit_modrm_rr(asm: &mut Assembler<X64>, reg_field: u8, rm_code: u8) {
    asm.emit_u8(modrm(0b11, reg_field, rm_code));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispWidth {
    None,
    Disp8,
    Disp32,
}

/// Emits `ModR/M`, optional `SIB`, and displacement bytes for a memory operand.
pub(super) fn emit_modrm_mem(asm: &mut Assembler<X64>, reg_field: u8, mem: Mem) {
    let base = mem.base_reg();
    let disp = mem.displacement();

    let (mode, disp_width) = if disp == 0 && !base.is_rbp_or_r13() {
        (0b00, DispWidth::None)
    } else if i8::try_from(disp).is_ok() {
        (0b01, DispWidth::Disp8)
    } else {
        (0b10, DispWidth::Disp32)
    };

    if let Some((index, scale)) = mem.index_reg() {
        asm.emit_u8(modrm(mode, reg_field, 0b100));
        asm.emit_u8(sib(scale.bits(), index.low3(), base.low3()));
    } else if base.is_rsp_or_r12() {
        asm.emit_u8(modrm(mode, reg_field, 0b100));
        asm.emit_u8(0x24);
    } else {
        asm.emit_u8(modrm(mode, reg_field, base.low3()));
    }

    match disp_width {
        DispWidth::None => {}
        DispWidth::Disp8 => asm.emit_u8(disp.to_le_bytes()[0]),
        DispWidth::Disp32 => asm.emit_i32(disp),
    }
}

/// Emits `[REX] opcodes ModR/M(11, reg, rm)`.
pub(super) fn emit_rr(
    asm: &mut Assembler<X64>,
    rex_w: bool,
    opcodes: &[u8],
    reg_code: u8,
    rm_code: u8,
    force_rex: bool,
) {
    Rex::EMPTY
        .with_w(rex_w)
        .with_r(reg_code >= 8)
        .with_b(rm_code >= 8)
        .with_force(force_rex)
        .emit(asm);
    asm.emit_slice(opcodes);
    emit_modrm_rr(asm, reg_code, rm_code);
}

/// Emits `[REX] opcodes ModR/M+SIB+disp` for a register and memory operand.
pub(super) fn emit_rm(
    asm: &mut Assembler<X64>,
    rex_w: bool,
    opcodes: &[u8],
    reg_code: u8,
    mem: Mem,
    force_rex: bool,
) {
    Rex::EMPTY
        .with_w(rex_w)
        .with_r(reg_code >= 8)
        .with_x(mem.rex_x())
        .with_b(mem.rex_b())
        .with_force(force_rex)
        .emit(asm);
    asm.emit_slice(opcodes);
    emit_modrm_mem(asm, reg_code, mem);
}

/// Emits `[REX] opcodes ModR/M(11, /ext, rm)` for single-register instructions.
pub(super) fn emit_ext_r(
    asm: &mut Assembler<X64>,
    rex_w: bool,
    opcodes: &[u8],
    ext: u8,
    rm_code: u8,
    force_rex: bool,
) {
    Rex::EMPTY
        .with_w(rex_w)
        .with_b(rm_code >= 8)
        .with_force(force_rex)
        .emit(asm);
    asm.emit_slice(opcodes);
    emit_modrm_rr(asm, ext, rm_code);
}

pub(super) fn emit_alu_rr(asm: &mut Assembler<X64>, op: AluOp, rex_w: bool, dst: Gpr, src: Gpr) {
    emit_rr(asm, rex_w, &[op.op_mr()], src.code(), dst.code(), false);
}

pub(super) fn emit_alu_rm(asm: &mut Assembler<X64>, op: AluOp, rex_w: bool, dst: Gpr, src: Mem) {
    emit_rm(asm, rex_w, &[op.op_rm()], dst.code(), src, false);
}

pub(super) fn emit_alu_mr(asm: &mut Assembler<X64>, op: AluOp, rex_w: bool, dst: Mem, src: Gpr) {
    emit_rm(asm, rex_w, &[op.op_mr()], src.code(), dst, false);
}

pub(super) fn emit_alu_ri(asm: &mut Assembler<X64>, op: AluOp, rex_w: bool, dst: Gpr, imm: i32) {
    if let Ok(imm8) = i8::try_from(imm) {
        emit_ext_r(asm, rex_w, &[0x83], op.ext(), dst.code(), false);
        asm.emit_u8(imm8.to_le_bytes()[0]);
    } else {
        emit_ext_r(asm, rex_w, &[0x81], op.ext(), dst.code(), false);
        asm.emit_i32(imm);
    }
}

pub(super) fn emit_shift_cl(asm: &mut Assembler<X64>, op: ShiftOp, rex_w: bool, dst: Gpr) {
    emit_ext_r(asm, rex_w, &[0xD3], op.ext(), dst.code(), false);
}

pub(super) fn emit_shift_imm(
    asm: &mut Assembler<X64>,
    op: ShiftOp,
    rex_w: bool,
    dst: Gpr,
    imm: u8,
) {
    if imm == 1 {
        emit_ext_r(asm, rex_w, &[0xD1], op.ext(), dst.code(), false);
    } else {
        emit_ext_r(asm, rex_w, &[0xC1], op.ext(), dst.code(), false);
        asm.emit_u8(imm);
    }
}

/// Emits a mandatory-prefix `SSE2` register-to-register instruction (`prefix [REX] opcodes ModR/M`).
pub(super) fn emit_sse_rr(
    asm: &mut Assembler<X64>,
    prefix: u8,
    opcodes: &[u8],
    rex_w: bool,
    reg_code: u8,
    rm_code: u8,
) {
    asm.emit_u8(prefix);
    emit_rr(asm, rex_w, opcodes, reg_code, rm_code, false);
}

/// Emits a mandatory-prefix `SSE2` register/memory instruction (`prefix [REX] opcodes ModR/M+SIB+disp`).
pub(super) fn emit_sse_rm(
    asm: &mut Assembler<X64>,
    prefix: u8,
    opcodes: &[u8],
    rex_w: bool,
    reg_code: u8,
    mem: Mem,
) {
    asm.emit_u8(prefix);
    emit_rm(asm, rex_w, opcodes, reg_code, mem, false);
}
