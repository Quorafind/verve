//! `AArch64` (ARMv8-A A64) T1 single-pass template baseline JIT backend (JIT v2 J6-6).
//!
//! # AAPCS64 Register Roles
//! - `X19` (`REG_RCTX`): callee-saved pointer to [`T1RuntimeCtx`](super::trampoline::T1RuntimeCtx)
//! - `X20` (`REG_JS_FP`): callee-saved pointer to the active frame's `registers[0]`
//! - `X21` (`REG_FB`): callee-saved pointer to the active frame's `FeedbackVector` (or null)
//! - `X22` (`REG_IC_STUB`): callee-saved current `CacheIrStub` cell pointer while walking an IC chain
//! - `X29`/`X30` (`FP`/`LR`): standard AAPCS64 frame chain maintained by fixed prologue/epilogue
//! - `X16`/`X17`: intra-instruction scratch registers (never live across macro-ops or calls)
//! - `X0..X7`, `X9..X15`, `D0..D1`: caller-saved argument/return and template scratch registers

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

pub(crate) mod compiler;
mod emit_ic;
mod emit_ops;
pub(crate) mod ic_stubs;

#[cfg(test)]
mod tests;

use boa_jit_abi::{INT32_TAG, POINTER_MASK};
use boa_masm::aarch64::{
    AArch64, Cond, Gpr, Mem, PairMode, encode_logical_imm, try_encode_add_sub_imm,
};
use boa_masm::exec::ExecError;
use boa_masm::{AsmError, Assembler, Label};

use super::trampoline::RCTX_FB_PTR_OFFSET;

#[cfg(target_arch = "aarch64")]
pub(crate) use compiler::compile_baseline;
#[cfg(target_arch = "aarch64")]
pub(crate) use ic_stubs::IcStubCache;

/// Callee-saved register holding the current frame's `T1RuntimeCtx` pointer.
pub(crate) const REG_RCTX: Gpr = Gpr::X19;
/// Callee-saved register holding the current JS frame's `registers[0]` pointer.
pub(crate) const REG_JS_FP: Gpr = Gpr::X20;
/// Callee-saved register holding the current frame's live `FeedbackVector` pointer.
pub(crate) const REG_FB: Gpr = Gpr::X21;
/// Callee-saved register holding the active `CacheIrStub` pointer across IC stub calls.
pub(crate) const REG_IC_STUB: Gpr = Gpr::X22;
/// Intra-instruction scratch register for address formation, large immediates, and `BLR` targets.
pub(crate) const SCRATCH_ADDR: Gpr = Gpr::X16;

/// Upper 16-bit tag of `INT32_TAG` (`0x7FF9`).
pub(crate) const INT32_HI: u16 = (INT32_TAG >> 48) as u16;
/// Upper 16-bit tag of the first external RC leaf (`STRING_TAG = 0x7FFD`).
/// Tags `0x7FFD` (String), `0x7FFE` (Symbol), and `0x7FFF` (`BigInt`) satisfy `(hi - 0x7FFD) <= 2`.
pub(crate) const EXTERNAL_RC_TAG_BASE: u16 = 0x7FFD;
pub(crate) const EXTERNAL_RC_TAG_SPAN: u32 = 2;

/// Maximum single-function register count compiled by T1 (`i32` byte-displacement safety).
pub(crate) const MAX_T1_REGISTERS: u32 = 1 << 20;

/// Fixed local stack allocation inside every `AArch64` T1 function frame.
///
/// The fixed prologue emits `stp x29, x30, [sp, #-16]!; mov x29, sp` (8 bytes, 16-byte aligned)
/// and requires zero shadow space on AAPCS64.
pub(crate) const AARCH64_T1_FRAME_BYTES: u32 = 0;

/// Errors that reject a function from `AArch64` T1 compilation (falling back to T0).
#[derive(Debug)]
#[allow(dead_code)]
pub(crate) enum CompileError {
    TooLarge,
    Asm(AsmError),
    Exec(ExecError),
}

impl From<AsmError> for CompileError {
    fn from(err: AsmError) -> Self {
        Self::Asm(err)
    }
}

impl From<ExecError> for CompileError {
    fn from(err: ExecError) -> Self {
        Self::Exec(err)
    }
}

/// Emits the shared `AArch64` T1 entry/exit trampoline bytes.
///
/// Signature:
/// `extern "C" fn(entry_fn: *const u8, resume_ptr: *const u8, rctx: *mut T1RuntimeCtx, js_fp: *mut u64) -> u32`
///
/// Saves `X29/X30` and callee-saved `X19..X22` in three 16-byte-aligned pairs, loads the T1
/// architectural registers (`X19 = rctx`, `X20 = js_fp`, `X21 = rctx.fb_ptr`), forwards
/// `resume_ptr` in `X0`, calls `entry_fn`, and restores all saved registers before returning `W0`.
pub(crate) fn emit_trampoline_bytes() -> Result<Vec<u8>, AsmError> {
    let mut asm = Assembler::<AArch64>::with_capacity(64);
    asm.stp(Gpr::X29, Gpr::X30, Gpr::Sp, -16, PairMode::PreIndex);
    asm.mov_rr(Gpr::X29, Gpr::Sp);
    asm.stp(Gpr::X19, Gpr::X20, Gpr::Sp, -16, PairMode::PreIndex);
    asm.stp(Gpr::X21, Gpr::X22, Gpr::Sp, -16, PairMode::PreIndex);

    // AAPCS64 args: X0 = entry_fn, X1 = resume_ptr, X2 = rctx, X3 = js_fp.
    asm.mov_rr(Gpr::X9, Gpr::X0);
    asm.mov_rr(Gpr::X0, Gpr::X1);
    asm.mov_rr(REG_RCTX, Gpr::X2);
    asm.mov_rr(REG_JS_FP, Gpr::X3);
    asm.ldr(REG_FB, Mem::disp(REG_RCTX, RCTX_FB_PTR_OFFSET));
    asm.blr(Gpr::X9);

    asm.ldp(Gpr::X21, Gpr::X22, Gpr::Sp, 16, PairMode::PostIndex);
    asm.ldp(Gpr::X19, Gpr::X20, Gpr::Sp, 16, PairMode::PostIndex);
    asm.ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
    asm.ret();
    asm.finish()
}

/// Emits a 64-bit load `dst = [base + disp]` safely for arbitrary `i32` displacements.
#[inline]
pub(crate) fn emit_ldr64_disp(asm: &mut Assembler<AArch64>, dst: Gpr, base: Gpr, disp: i32) {
    debug_assert!(!base.is_sp() || (disp >= 0 && disp % 8 == 0 && disp <= 4095 * 8));
    if (disp >= 0 && disp % 8 == 0 && disp <= 4095 * 8) || (-256..=255).contains(&disp) {
        asm.ldr(dst, Mem::disp(base, disp));
    } else {
        asm.mov_imm64(SCRATCH_ADDR, i64::from(disp).cast_unsigned());
        asm.add_reg(SCRATCH_ADDR, base, SCRATCH_ADDR);
        asm.ldr(dst, Mem::base(SCRATCH_ADDR));
    }
}

/// Emits a 64-bit store `[base + disp] = src` safely for arbitrary `i32` displacements.
#[inline]
pub(crate) fn emit_str64_disp(asm: &mut Assembler<AArch64>, src: Gpr, base: Gpr, disp: i32) {
    debug_assert!(!base.is_sp() || (disp >= 0 && disp % 8 == 0 && disp <= 4095 * 8));
    if (disp >= 0 && disp % 8 == 0 && disp <= 4095 * 8) || (-256..=255).contains(&disp) {
        asm.str(src, Mem::disp(base, disp));
    } else {
        asm.mov_imm64(SCRATCH_ADDR, i64::from(disp).cast_unsigned());
        asm.add_reg(SCRATCH_ADDR, base, SCRATCH_ADDR);
        asm.str(src, Mem::base(SCRATCH_ADDR));
    }
}

/// Emits a 32-bit zero-extending load `wdst = [base + disp]` safely for arbitrary `i32` offsets.
#[inline]
pub(crate) fn emit_ldr32_disp(asm: &mut Assembler<AArch64>, dst: Gpr, base: Gpr, disp: i32) {
    debug_assert!(!base.is_sp() || (disp >= 0 && disp % 4 == 0 && disp <= 4095 * 4));
    if (disp >= 0 && disp % 4 == 0 && disp <= 4095 * 4) || (-256..=255).contains(&disp) {
        asm.ldr32(dst, Mem::disp(base, disp));
    } else {
        asm.mov_imm64(SCRATCH_ADDR, i64::from(disp).cast_unsigned());
        asm.add_reg(SCRATCH_ADDR, base, SCRATCH_ADDR);
        asm.ldr32(dst, Mem::base(SCRATCH_ADDR));
    }
}

/// Emits a 32-bit store `[base + disp] = wsrc` safely for arbitrary `i32` displacements.
#[inline]
pub(crate) fn emit_str32_disp(asm: &mut Assembler<AArch64>, src: Gpr, base: Gpr, disp: i32) {
    debug_assert!(!base.is_sp() || (disp >= 0 && disp % 4 == 0 && disp <= 4095 * 4));
    if (disp >= 0 && disp % 4 == 0 && disp <= 4095 * 4) || (-256..=255).contains(&disp) {
        asm.str32(src, Mem::disp(base, disp));
    } else {
        asm.mov_imm64(SCRATCH_ADDR, i64::from(disp).cast_unsigned());
        asm.add_reg(SCRATCH_ADDR, base, SCRATCH_ADDR);
        asm.str32(src, Mem::base(SCRATCH_ADDR));
    }
}

/// Emits an 8-bit zero-extending load `wdst = [base + disp]` safely for arbitrary `i32` offsets.
#[inline]
pub(crate) fn emit_ldrb_disp(asm: &mut Assembler<AArch64>, dst: Gpr, base: Gpr, disp: i32) {
    debug_assert!(!base.is_sp() || (0..=4095).contains(&disp));
    if (0..=4095).contains(&disp) || (-256..=255).contains(&disp) {
        asm.ldrb(dst, Mem::disp(base, disp));
    } else {
        asm.mov_imm64(SCRATCH_ADDR, i64::from(disp).cast_unsigned());
        asm.add_reg(SCRATCH_ADDR, base, SCRATCH_ADDR);
        asm.ldrb(dst, Mem::base(SCRATCH_ADDR));
    }
}

/// Emits an 8-bit store `[base + disp] = wsrc` safely for arbitrary `i32` displacements.
#[inline]
pub(crate) fn emit_strb_disp(asm: &mut Assembler<AArch64>, src: Gpr, base: Gpr, disp: i32) {
    debug_assert!(!base.is_sp() || (0..=4095).contains(&disp));
    if (0..=4095).contains(&disp) || (-256..=255).contains(&disp) {
        asm.strb(src, Mem::disp(base, disp));
    } else {
        asm.mov_imm64(SCRATCH_ADDR, i64::from(disp).cast_unsigned());
        asm.add_reg(SCRATCH_ADDR, base, SCRATCH_ADDR);
        asm.strb(src, Mem::base(SCRATCH_ADDR));
    }
}

/// Emits `dst = [base + const_off + idx * 8]` where `idx` is a zero-extended 64-bit index.
#[inline]
pub(crate) fn emit_ldr64_indexed_disp(
    asm: &mut Assembler<AArch64>,
    dst: Gpr,
    base: Gpr,
    idx: Gpr,
    const_off: usize,
) {
    if const_off == 0 {
        asm.ldr(dst, Mem::indexed(base, idx, true));
    } else {
        let off = const_off as u32;
        debug_assert!(try_encode_add_sub_imm(off).is_some());
        asm.add_imm(SCRATCH_ADDR, base, off);
        asm.ldr(dst, Mem::indexed(SCRATCH_ADDR, idx, true));
    }
}

/// Emits `[base + const_off + idx * 8] = src` where `idx` is a zero-extended 64-bit index.
#[inline]
pub(crate) fn emit_str64_indexed_disp(
    asm: &mut Assembler<AArch64>,
    src: Gpr,
    base: Gpr,
    idx: Gpr,
    const_off: usize,
) {
    if const_off == 0 {
        asm.str(src, Mem::indexed(base, idx, true));
    } else {
        let off = const_off as u32;
        debug_assert!(try_encode_add_sub_imm(off).is_some());
        asm.add_imm(SCRATCH_ADDR, base, off);
        asm.str(src, Mem::indexed(SCRATCH_ADDR, idx, true));
    }
}

/// Emits `wdst = u8[base + const_off + idx]` where `idx` is a zero-extended 64-bit index.
#[inline]
pub(crate) fn emit_ldrb_indexed_disp(
    asm: &mut Assembler<AArch64>,
    dst: Gpr,
    base: Gpr,
    idx: Gpr,
    const_off: usize,
) {
    if const_off == 0 {
        asm.ldrb(dst, Mem::indexed(base, idx, false));
    } else {
        let off = const_off as u32;
        debug_assert!(try_encode_add_sub_imm(off).is_some());
        asm.add_imm(SCRATCH_ADDR, base, off);
        asm.ldrb(dst, Mem::indexed(SCRATCH_ADDR, idx, false));
    }
}

/// Compares the upper 16-bit tag in `tag_reg` against `tag_hi`, clobbering `SCRATCH_ADDR`.
#[inline]
pub(crate) fn emit_cmp_tag_hi(asm: &mut Assembler<AArch64>, tag_reg: Gpr, tag_hi: u16) {
    asm.movz32(SCRATCH_ADDR, tag_hi, 0);
    asm.cmp32_reg(tag_reg, SCRATCH_ADDR);
}

/// Compares `reg` against an arbitrary 32-bit immediate, using `cmp32_imm` when encodable.
#[inline]
pub(crate) fn emit_cmp32_imm_any(asm: &mut Assembler<AArch64>, reg: Gpr, imm: u32) {
    if try_encode_add_sub_imm(imm).is_some() {
        asm.cmp32_imm(reg, imm);
    } else {
        asm.mov_imm32(SCRATCH_ADDR, imm);
        asm.cmp32_reg(reg, SCRATCH_ADDR);
    }
}

/// Tests `wreg & mask` using `tst32_imm` when `mask` is an A64 bitmask immediate, else scratch.
#[inline]
pub(crate) fn emit_tst32_mask(asm: &mut Assembler<AArch64>, reg: Gpr, mask: u32) {
    if encode_logical_imm(false, u64::from(mask)).is_some() {
        asm.tst32_imm(reg, mask);
    } else {
        asm.mov_imm32(SCRATCH_ADDR, mask);
        asm.tst32_reg(reg, SCRATCH_ADDR);
    }
}

/// Computes `wdst = wsrc | mask` using `orr32_imm` when encodable, else via `SCRATCH_ADDR`.
#[inline]
pub(crate) fn emit_orr32_mask(asm: &mut Assembler<AArch64>, dst: Gpr, src: Gpr, mask: u32) {
    if encode_logical_imm(false, u64::from(mask)).is_some() {
        asm.orr32_imm(dst, src, mask);
    } else {
        asm.mov_imm32(SCRATCH_ADDR, mask);
        asm.orr32_reg(dst, src, SCRATCH_ADDR);
    }
}

/// Strips the upper 16-bit NaN-boxing tag from `reg` in place (`reg &= POINTER_MASK`).
#[inline]
pub(crate) fn emit_strip_tag(asm: &mut Assembler<AArch64>, reg: Gpr) {
    asm.and_imm(reg, reg, POINTER_MASK);
}

/// Boxes a signed 32-bit integer in `wreg` into canonical NaN-boxed `Int32` in `xreg`.
#[inline]
pub(crate) fn emit_box_int32(asm: &mut Assembler<AArch64>, reg: Gpr) {
    asm.mov32_rr(reg, reg);
    asm.movk(reg, INT32_HI, 3);
}

/// Branches to `target` if the 64-bit NaN-boxed value in `val` is an external RC leaf
/// (`String` / `Symbol` / `BigInt`), clobbering `scratch` and `SCRATCH_ADDR`.
#[inline]
pub(crate) fn emit_branch_if_rc_leaf(
    asm: &mut Assembler<AArch64>,
    val: Gpr,
    scratch: Gpr,
    target: Label,
) {
    asm.lsr_imm(scratch, val, 48);
    asm.movz32(SCRATCH_ADDR, EXTERNAL_RC_TAG_BASE, 0);
    asm.sub32_reg(scratch, scratch, SCRATCH_ADDR);
    asm.cmp32_imm(scratch, EXTERNAL_RC_TAG_SPAN);
    asm.b_cond(Cond::Ls, target);
}
