//! Low-level `AArch64` (ARMv8-A A64) 32-bit instruction encoding primitives.

use crate::Assembler;

use super::reg::{AArch64, Cond, Fpr, Gpr, Mem, PairMode, Shift};

/// Add/subtract operation selector `(is_sub, set_flags)` encoded in bits `[30:29]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AddSubOp {
    Add,
    Adds,
    Sub,
    Subs,
}

impl AddSubOp {
    const fn op_bits(self) -> u32 {
        match self {
            Self::Add => 0b00,
            Self::Adds => 0b01,
            Self::Sub => 0b10,
            Self::Subs => 0b11,
        }
    }

    const fn sets_flags(self) -> bool {
        matches!(self, Self::Adds | Self::Subs)
    }
}

/// Encodes an `AArch64` logical bitmask immediate as a 13-bit `(N << 12) | (immr << 6) | imms` field.
///
/// Returns `None` if `value` is not representable as an A64 bitmask immediate (including all-zeros,
/// all-ones, non-repeating patterns, or values exceeding `u32::MAX` when `is_64` is `false`).
#[must_use]
pub const fn encode_logical_imm(is_64: bool, value: u64) -> Option<u32> {
    if !is_64 && value > u32::MAX as u64 {
        return None;
    }
    let full_mask = if is_64 { u64::MAX } else { u32::MAX as u64 };
    if value == 0 || value == full_mask {
        return None;
    }

    let mut size: u32 = if is_64 { 64 } else { 32 };
    let mut elem = value;
    while size > 2 {
        let half = size / 2;
        let half_mask = (1_u64 << half) - 1;
        if (elem & half_mask) == ((elem >> half) & half_mask) {
            elem &= half_mask;
            size = half;
        } else {
            break;
        }
    }

    let size_mask = if size == 64 {
        u64::MAX
    } else {
        (1_u64 << size) - 1
    };

    let (ones, rot) = if (elem & 1) != 0 && ((elem >> (size - 1)) & 1) != 0 {
        // The single run of 1-bits wraps across bit `size - 1` -> bit `0`.
        let inv = (!elem) & size_mask;
        let low_ones = inv.trailing_zeros();
        let inv_shifted = inv >> low_ones;
        if (inv_shifted & (inv_shifted + 1)) != 0 {
            return None;
        }
        let zeros = inv_shifted.count_ones();
        let ones = size - zeros;
        (ones, ones - low_ones)
    } else {
        let tz = elem.trailing_zeros();
        let shifted = elem >> tz;
        if (shifted & (shifted + 1)) != 0 {
            return None;
        }
        let ones = shifted.count_ones();
        let rot = if tz == 0 { 0 } else { size - tz };
        (ones, rot)
    };

    let n = if size == 64 { 1_u32 } else { 0_u32 };
    let size_field = ((!(size * 2 - 1)) & 0x3F) | (ones - 1);
    Some((n << 12) | (rot << 6) | size_field)
}

/// Encodes an unsigned byte immediate for `ADD`/`SUB (immediate)` as `(imm12, shift12)`.
///
/// Accepts `0..=4095` (`shift12 = false`) or multiples of `4096` up to `4095 * 4096`
/// (`shift12 = true`).
#[must_use]
pub const fn try_encode_add_sub_imm(imm: u32) -> Option<(u32, bool)> {
    if imm <= 0xFFF {
        Some((imm, false))
    } else if imm.trailing_zeros() >= 12 && (imm >> 12) <= 0xFFF {
        Some((imm >> 12, true))
    } else {
        None
    }
}

/// Returns the number of 32-bit instructions emitted by [`Assembler::mov_imm64`] for `imm`.
#[must_use]
pub const fn mov_imm64_insn_count(imm: u64) -> usize {
    #[allow(clippy::cast_possible_truncation)]
    let chunks = [
        imm as u16,
        (imm >> 16) as u16,
        (imm >> 32) as u16,
        (imm >> 48) as u16,
    ];
    let mut zeros = 0_usize;
    let mut ones = 0_usize;
    let mut i = 0;
    while i < 4 {
        if chunks[i] == 0 {
            zeros += 1;
        } else if chunks[i] == u16::MAX {
            ones += 1;
        }
        i += 1;
    }
    if zeros >= 3 || ones >= 3 || encode_logical_imm(true, imm).is_some() {
        return 1;
    }
    if ones > zeros { 4 - ones } else { 4 - zeros }
}

const fn sf_bit(is_64: bool) -> u32 {
    if is_64 { 1 << 31 } else { 0 }
}

pub(super) fn emit_move_wide(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    opc: u32,
    dst: Gpr,
    imm16: u16,
    hw: u8,
) {
    let max_hw = if is_64 { 3 } else { 1 };
    assert!(
        hw <= max_hw,
        "move-wide shift chunk hw={hw} out of range (max {max_hw})"
    );
    let word = sf_bit(is_64)
        | (opc << 29)
        | (0b10_0101 << 23)
        | (u32::from(hw) << 21)
        | (u32::from(imm16) << 5)
        | dst.code_zr();
    asm.emit_u32(word);
}

pub(super) fn emit_mov_imm64(asm: &mut Assembler<AArch64>, dst: Gpr, imm: u64) {
    assert!(!dst.is_sp(), "mov_imm64 cannot target SP");
    #[allow(clippy::cast_possible_truncation)]
    let chunks = [
        imm as u16,
        (imm >> 16) as u16,
        (imm >> 32) as u16,
        (imm >> 48) as u16,
    ];
    let zeros = chunks.iter().filter(|&&c| c == 0).count();
    let ones = chunks.iter().filter(|&&c| c == u16::MAX).count();

    if zeros == 4 {
        emit_move_wide(asm, true, 0b10, dst, 0, 0);
        return;
    }
    if zeros == 3 {
        for (i, &c) in chunks.iter().enumerate() {
            if c != 0 {
                #[allow(clippy::cast_possible_truncation)]
                emit_move_wide(asm, true, 0b10, dst, c, i as u8);
                return;
            }
        }
    }
    if ones == 4 {
        emit_move_wide(asm, true, 0b00, dst, 0, 0);
        return;
    }
    if ones == 3 {
        for (i, &c) in chunks.iter().enumerate() {
            if c != u16::MAX {
                #[allow(clippy::cast_possible_truncation)]
                emit_move_wide(asm, true, 0b00, dst, !c, i as u8);
                return;
            }
        }
    }
    if let Some(encoded) = encode_logical_imm(true, imm) {
        // ORR Xd, XZR, #imm (disassembles as `mov xd, #imm`).
        emit_logical_imm_raw(asm, true, 0b01, dst, Gpr::Xzr, encoded);
        return;
    }

    let mut first = true;
    if ones > zeros {
        for (i, &c) in chunks.iter().enumerate() {
            if c != u16::MAX {
                #[allow(clippy::cast_possible_truncation)]
                let hw = i as u8;
                if first {
                    emit_move_wide(asm, true, 0b00, dst, !c, hw);
                    first = false;
                } else {
                    emit_move_wide(asm, true, 0b11, dst, c, hw);
                }
            }
        }
    } else {
        for (i, &c) in chunks.iter().enumerate() {
            if c != 0 {
                #[allow(clippy::cast_possible_truncation)]
                let hw = i as u8;
                if first {
                    emit_move_wide(asm, true, 0b10, dst, c, hw);
                    first = false;
                } else {
                    emit_move_wide(asm, true, 0b11, dst, c, hw);
                }
            }
        }
    }
}

pub(super) fn emit_mov_imm32(asm: &mut Assembler<AArch64>, dst: Gpr, imm: u32) {
    assert!(!dst.is_sp(), "mov_imm32 cannot target SP");
    #[allow(clippy::cast_possible_truncation)]
    let lo = imm as u16;
    let hi = (imm >> 16) as u16;
    if hi == 0 {
        emit_move_wide(asm, false, 0b10, dst, lo, 0);
    } else if lo == 0 {
        emit_move_wide(asm, false, 0b10, dst, hi, 1);
    } else if hi == u16::MAX {
        emit_move_wide(asm, false, 0b00, dst, !lo, 0);
    } else if lo == u16::MAX {
        emit_move_wide(asm, false, 0b00, dst, !hi, 1);
    } else if let Some(encoded) = encode_logical_imm(false, u64::from(imm)) {
        emit_logical_imm_raw(asm, false, 0b01, dst, Gpr::Xzr, encoded);
    } else {
        emit_move_wide(asm, false, 0b10, dst, lo, 0);
        emit_move_wide(asm, false, 0b11, dst, hi, 1);
    }
}

pub(super) fn emit_add_sub_imm(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    op: AddSubOp,
    dst: Gpr,
    src: Gpr,
    imm: u32,
) {
    let (imm12, shift12) = try_encode_add_sub_imm(imm)
        .expect("ADD/SUB immediate must fit in 12-bit unsigned (optionally shifted left by 12)");
    let rd = if op.sets_flags() {
        dst.code_zr()
    } else {
        dst.code_sp()
    };
    let word = sf_bit(is_64)
        | (op.op_bits() << 29)
        | (0b10_0010 << 23)
        | (u32::from(shift12) << 22)
        | (imm12 << 10)
        | (src.code_sp() << 5)
        | rd;
    asm.emit_u32(word);
}

pub(super) fn emit_add_sub_reg(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    op: AddSubOp,
    dst: Gpr,
    lhs: Gpr,
    rhs: Gpr,
    shift: Shift,
) {
    let max_shift = if is_64 { 63 } else { 31 };
    assert!(
        shift.amount <= max_shift,
        "shift amount {} out of range (max {max_shift})",
        shift.amount
    );
    let word = sf_bit(is_64)
        | (op.op_bits() << 29)
        | (0b01011 << 24)
        | (rhs.code_zr() << 16)
        | (u32::from(shift.amount) << 10)
        | (lhs.code_zr() << 5)
        | dst.code_zr();
    asm.emit_u32(word);
}

pub(super) fn emit_logical_reg(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    opc_and_n: u32,
    dst: Gpr,
    lhs: Gpr,
    rhs: Gpr,
) {
    let opc = (opc_and_n >> 1) & 0b11;
    let invert_rhs = opc_and_n & 1;
    let word = sf_bit(is_64)
        | (opc << 29)
        | (0b01010 << 24)
        | (invert_rhs << 21)
        | (rhs.code_zr() << 16)
        | (lhs.code_zr() << 5)
        | dst.code_zr();
    asm.emit_u32(word);
}

pub(super) fn emit_logical_imm(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    opc: u32,
    dst: Gpr,
    src: Gpr,
    imm: u64,
) {
    let encoded = encode_logical_imm(is_64, imm)
        .expect("immediate is not representable as an AArch64 logical bitmask");
    emit_logical_imm_raw(asm, is_64, opc, dst, src, encoded);
}

fn emit_logical_imm_raw(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    opc: u32,
    dst: Gpr,
    src: Gpr,
    encoded: u32,
) {
    // `ANDS` (`opc == 0b11`) writes `XZR` for encoding 31; `AND`/`ORR`/`EOR` write `SP`.
    let rd = if opc == 0b11 {
        dst.code_zr()
    } else {
        dst.code_sp()
    };
    let word = sf_bit(is_64)
        | (opc << 29)
        | (0b10_0100 << 23)
        | (encoded << 10)
        | (src.code_zr() << 5)
        | rd;
    asm.emit_u32(word);
}

pub(super) fn emit_madd_msub(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    is_sub: bool,
    dst: Gpr,
    rn: Gpr,
    rm: Gpr,
    ra: Gpr,
) {
    let word = sf_bit(is_64)
        | (0b00_1101_1000 << 21)
        | (rm.code_zr() << 16)
        | (u32::from(is_sub) << 15)
        | (ra.code_zr() << 10)
        | (rn.code_zr() << 5)
        | dst.code_zr();
    asm.emit_u32(word);
}

pub(super) fn emit_dp2(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    opcode2: u32,
    dst: Gpr,
    lhs: Gpr,
    rhs: Gpr,
) {
    let word = sf_bit(is_64)
        | (0b00_1101_0110 << 21)
        | (rhs.code_zr() << 16)
        | (opcode2 << 10)
        | (lhs.code_zr() << 5)
        | dst.code_zr();
    asm.emit_u32(word);
}

pub(super) fn emit_bitfield(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    opc: u32,
    dst: Gpr,
    src: Gpr,
    rot: u8,
    size_field: u8,
) {
    let max = if is_64 { 63 } else { 31 };
    assert!(
        rot <= max && size_field <= max,
        "bitfield immr={rot} / imms={size_field} out of range (max {max})"
    );
    let n = u32::from(is_64);
    let word = sf_bit(is_64)
        | (opc << 29)
        | (0b10_0110 << 23)
        | (n << 22)
        | (u32::from(rot) << 16)
        | (u32::from(size_field) << 10)
        | (src.code_zr() << 5)
        | dst.code_zr();
    asm.emit_u32(word);
}

pub(super) fn emit_cond_select(
    asm: &mut Assembler<AArch64>,
    is_64: bool,
    op2: u32,
    dst: Gpr,
    lhs: Gpr,
    rhs: Gpr,
    cond: Cond,
) {
    let word = sf_bit(is_64)
        | (0b1101_0100 << 21)
        | (rhs.code_zr() << 16)
        | (cond.code() << 12)
        | (op2 << 10)
        | (lhs.code_zr() << 5)
        | dst.code_zr();
    asm.emit_u32(word);
}

pub(super) fn emit_mem(
    asm: &mut Assembler<AArch64>,
    size_log2: u32,
    opc: u32,
    rt_code: u32,
    mem: Mem,
) {
    match mem {
        Mem::Offset { base, offset } => {
            let align = 1_i32 << size_log2;
            if offset >= 0 && (offset & (align - 1)) == 0 && (offset >> size_log2) < 4096 {
                #[allow(clippy::cast_sign_loss)]
                let imm12 = (offset >> size_log2) as u32;
                let word = (size_log2 << 30)
                    | (0b111 << 27)
                    | (0b01 << 24)
                    | (opc << 22)
                    | (imm12 << 10)
                    | (base.code_sp() << 5)
                    | rt_code;
                asm.emit_u32(word);
            } else {
                emit_mem_unscaled(asm, size_log2, opc, rt_code, base, offset);
            }
        }
        Mem::RegIndex {
            base,
            index,
            scaled,
        } => {
            // `option = 0b011` selects 64-bit `LSL` index scaling.
            let word = (size_log2 << 30)
                | (0b111 << 27)
                | (opc << 22)
                | (1 << 21)
                | (index.code_zr() << 16)
                | (0b011 << 13)
                | (u32::from(scaled) << 12)
                | (0b10 << 10)
                | (base.code_sp() << 5)
                | rt_code;
            asm.emit_u32(word);
        }
    }
}

pub(super) fn emit_mem_unscaled(
    asm: &mut Assembler<AArch64>,
    size_log2: u32,
    opc: u32,
    rt_code: u32,
    base: Gpr,
    offset: i32,
) {
    assert!(
        (-256..=255).contains(&offset),
        "AArch64 unscaled memory offset {offset} out of signed 9-bit range [-256, 255]"
    );
    #[allow(clippy::cast_sign_loss)]
    let imm9 = (offset as u32) & 0x1FF;
    let word = (size_log2 << 30)
        | (0b111 << 27)
        | (opc << 22)
        | (imm9 << 12)
        | (base.code_sp() << 5)
        | rt_code;
    asm.emit_u32(word);
}

pub(super) fn emit_pair_gpr64(
    asm: &mut Assembler<AArch64>,
    is_load: bool,
    regs: (Gpr, Gpr),
    base: Gpr,
    offset: i32,
    mode: PairMode,
) {
    assert!(
        offset % 8 == 0,
        "AArch64 64-bit pair offset {offset} must be a multiple of 8"
    );
    let scaled = offset >> 3;
    assert!(
        (-64..=63).contains(&scaled),
        "AArch64 pair offset {offset} out of signed 7-bit scaled range"
    );
    #[allow(clippy::cast_sign_loss)]
    let imm7 = (scaled as u32) & 0x7F;
    let word = (0b10 << 30)
        | (0b101 << 27)
        | (mode.bits() << 23)
        | (u32::from(is_load) << 22)
        | (imm7 << 15)
        | (regs.1.code_zr() << 10)
        | (base.code_sp() << 5)
        | regs.0.code_zr();
    asm.emit_u32(word);
}

pub(super) fn emit_fp_2src(
    asm: &mut Assembler<AArch64>,
    base_op: u32,
    dst: Fpr,
    lhs: Fpr,
    rhs: Fpr,
) {
    asm.emit_u32(base_op | (rhs.code() << 16) | (lhs.code() << 5) | dst.code());
}
