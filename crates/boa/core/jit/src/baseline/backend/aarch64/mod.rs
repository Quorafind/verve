//! `AArch64` (ARMv8-A A64) T1 single-pass template baseline JIT backend (JIT v2 J6-6).
//!
//! # AAPCS64 Register Roles
//! - `X19` (`REG_RCTX`): callee-saved pointer to [`T1RuntimeCtx`]
//! - `X20` (`REG_JS_FP`): callee-saved pointer to the active frame's `registers[0]`
//! - `X21` (`REG_FB`): callee-saved pointer to the active frame's `FeedbackVector` (or null)
//! - `X22` (`REG_IC_STUB`): callee-saved current `CacheIrStub` cell pointer while walking an IC chain
//! - `X29`/`X30` (`FP`/`LR`): standard AAPCS64 frame chain maintained by fixed prologue/epilogue
//! - `X16`/`X17`: intra-instruction scratch registers (never live across macro-ops or calls)
//! - `X0..X7`, `X9..X15`, `D0..D1`: caller-saved argument/return and template scratch registers

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod ops;
mod stubs;
#[cfg(test)]
mod tests;

pub(crate) use stubs::AArch64StubBackend;

use boa_jit_abi::{HOLE_BITS, POINTER_MASK};
use boa_masm::aarch64::{
    AArch64, Cond, Gpr, Mem, PairMode, encode_logical_imm, try_encode_add_sub_imm,
};
use boa_masm::{AsmError, Assembler, Label};

use boa_core::vm::cache_ir::{STUB_JIT_ENTRY_OFFSET, STUB_NEXT_OFFSET};
use boa_core::vm::opcode::RegisterOperand;

use super::super::compiler::{BaselineBackend, StrictEqJump};
use super::super::ops::{
    ArithOp, BinOpSite, BitOp, CmpJumpSite, CmpOp, EXTERNAL_RC_TAG_BASE, EXTERNAL_RC_TAG_SPAN,
    INT32_TAG_HI, IcSite, IcSiteArgs, MAX_T1_REGISTERS, NullishJumpKind, OBJ_TAG_HI,
    RuntimeHelperFn, UnaryIntOp,
};
use super::super::runtime::{rt_move_slot, rt_store_cloned_raw, rt_store_non_rc_slot};
use super::super::trampoline::{RCTX_FB_PTR_OFFSET, RCTX_JS_FP_OFFSET, T1Exit};

/// Callee-saved register holding the current frame's `T1RuntimeCtx` pointer.
pub(super) const REG_RCTX: Gpr = Gpr::X19;
/// Callee-saved register holding the current JS frame's `registers[0]` pointer.
pub(super) const REG_JS_FP: Gpr = Gpr::X20;
/// Callee-saved register holding the current frame's live `FeedbackVector` pointer.
pub(super) const REG_FB: Gpr = Gpr::X21;
/// Callee-saved register holding the active `CacheIrStub` pointer across IC stub calls.
const REG_IC_STUB: Gpr = Gpr::X22;
/// Intra-instruction scratch register for address formation, large immediates, and `BLR` targets.
pub(super) const SCRATCH_ADDR: Gpr = Gpr::X16;

/// Fixed local stack allocation inside every `AArch64` T1 function frame.
///
/// The fixed prologue emits `stp x29, x30, [sp, #-16]!; mov x29, sp` (8 bytes, 16-byte aligned)
/// and requires zero shadow space on AAPCS64.
pub(crate) const AARCH64_T1_FRAME_BYTES: u32 = 0;

/// Emits the shared `AArch64` T1 entry/exit trampoline bytes.
///
/// Signature:
/// `extern "C" fn(entry_fn: *const u8, resume_ptr: *const u8, rctx: *mut T1RuntimeCtx, js_fp: *mut u64) -> u32`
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
pub(super) fn emit_ldr64_disp(asm: &mut Assembler<AArch64>, dst: Gpr, base: Gpr, disp: i32) {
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
pub(super) fn emit_str64_disp(asm: &mut Assembler<AArch64>, src: Gpr, base: Gpr, disp: i32) {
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
pub(super) fn emit_ldr32_disp(asm: &mut Assembler<AArch64>, dst: Gpr, base: Gpr, disp: i32) {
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
pub(super) fn emit_str32_disp(asm: &mut Assembler<AArch64>, src: Gpr, base: Gpr, disp: i32) {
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
pub(super) fn emit_ldrb_disp(asm: &mut Assembler<AArch64>, dst: Gpr, base: Gpr, disp: i32) {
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
pub(super) fn emit_strb_disp(asm: &mut Assembler<AArch64>, src: Gpr, base: Gpr, disp: i32) {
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
pub(super) fn emit_ldr64_indexed_disp(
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
pub(super) fn emit_str64_indexed_disp(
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
pub(super) fn emit_ldrb_indexed_disp(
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
pub(super) fn emit_cmp_tag_hi(asm: &mut Assembler<AArch64>, tag_reg: Gpr, tag_hi: u16) {
    asm.movz32(SCRATCH_ADDR, tag_hi, 0);
    asm.cmp32_reg(tag_reg, SCRATCH_ADDR);
}

/// Compares `reg` against an arbitrary 32-bit immediate, using `cmp32_imm` when encodable.
#[inline]
pub(super) fn emit_cmp32_imm_any(asm: &mut Assembler<AArch64>, reg: Gpr, imm: u32) {
    if try_encode_add_sub_imm(imm).is_some() {
        asm.cmp32_imm(reg, imm);
    } else {
        asm.mov_imm32(SCRATCH_ADDR, imm);
        asm.cmp32_reg(reg, SCRATCH_ADDR);
    }
}

/// Tests `wreg & mask` using `tst32_imm` when `mask` is an A64 bitmask immediate, else scratch.
#[inline]
pub(super) fn emit_tst32_mask(asm: &mut Assembler<AArch64>, reg: Gpr, mask: u32) {
    if encode_logical_imm(false, u64::from(mask)).is_some() {
        asm.tst32_imm(reg, mask);
    } else {
        asm.mov_imm32(SCRATCH_ADDR, mask);
        asm.tst32_reg(reg, SCRATCH_ADDR);
    }
}

/// Computes `wdst = wsrc | mask` using `orr32_imm` when encodable, else via `SCRATCH_ADDR`.
#[inline]
pub(super) fn emit_orr32_mask(asm: &mut Assembler<AArch64>, dst: Gpr, src: Gpr, mask: u32) {
    if encode_logical_imm(false, u64::from(mask)).is_some() {
        asm.orr32_imm(dst, src, mask);
    } else {
        asm.mov_imm32(SCRATCH_ADDR, mask);
        asm.orr32_reg(dst, src, SCRATCH_ADDR);
    }
}

/// Strips the upper 16-bit NaN-boxing tag from `reg` in place (`reg &= POINTER_MASK`).
#[inline]
pub(super) fn emit_strip_tag(asm: &mut Assembler<AArch64>, reg: Gpr) {
    asm.and_imm(reg, reg, POINTER_MASK);
}

/// Boxes a signed 32-bit integer in `wreg` into canonical NaN-boxed `Int32` in `xreg`.
#[inline]
pub(super) fn emit_box_int32(asm: &mut Assembler<AArch64>, reg: Gpr) {
    asm.mov32_rr(reg, reg);
    asm.movk(reg, INT32_TAG_HI, 3);
}

/// Branches to `target` if the 64-bit NaN-boxed value in `val` is an external RC leaf
/// (`String` / `Symbol` / `BigInt`), clobbering `scratch` and `SCRATCH_ADDR`.
#[inline]
pub(super) fn emit_branch_if_rc_leaf(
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

/// `AArch64` [`BaselineBackend`] backed directly by [`Assembler<AArch64>`].
pub(crate) struct AArch64Backend {
    pub(super) asm: Assembler<AArch64>,
}

impl AArch64Backend {
    #[inline]
    fn reg_disp(reg: RegisterOperand) -> i32 {
        let idx = u32::from(reg);
        debug_assert!(idx < MAX_T1_REGISTERS);
        (idx * 8).cast_signed()
    }

    /// Loads bytecode register `reg` into `dst` (handles arbitrarily large register indices).
    #[inline]
    pub(super) fn emit_load_reg(&mut self, dst: Gpr, reg: RegisterOperand) {
        emit_ldr64_disp(&mut self.asm, dst, REG_JS_FP, Self::reg_disp(reg));
    }

    /// Stores `src` into bytecode register `reg` (handles arbitrarily large register indices).
    #[inline]
    pub(super) fn emit_store_reg(&mut self, reg: RegisterOperand, src: Gpr) {
        emit_str64_disp(&mut self.asm, src, REG_JS_FP, Self::reg_disp(reg));
    }

    /// Writes a non-RC `RawValue` in `X0` into `dst`, invoking `rt_store_non_rc_slot` only when
    /// the overwritten slot currently holds a `String` / `Symbol` / `BigInt`.
    pub(super) fn emit_store_non_rc_x0(&mut self, dst: RegisterOperand) {
        let slow = self.asm.new_label();
        let done = self.asm.new_label();
        self.emit_load_reg(Gpr::X9, dst);
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X9, Gpr::X10, slow);
        self.emit_store_reg(dst, Gpr::X0);
        self.asm.b(done);

        let _ = self.asm.bind(slow);
        // Order matters: save `X0` (`raw_value`) into `X2` before setting `X0 = REG_RCTX`.
        self.asm.mov_rr(Gpr::X2, Gpr::X0);
        self.asm.mov_rr(Gpr::X0, REG_RCTX);
        self.asm.mov_imm32(Gpr::X1, u32::from(dst));
        self.asm.mov_imm64(
            SCRATCH_ADDR,
            rt_store_non_rc_slot as *const () as usize as u64,
        );
        self.asm.blr(SCRATCH_ADDR);
        let _ = self.asm.bind(done);
    }

    fn emit_ic_chain_step(&mut self, args: IcSiteArgs, hit: Label, loop_lbl: Label, slow: Label) {
        // Hold `stub.jit_entry` in `X9` across operand loads (`emit_load_reg` may touch `X16`).
        emit_ldr64_disp(
            &mut self.asm,
            Gpr::X9,
            REG_IC_STUB,
            STUB_JIT_ENTRY_OFFSET as i32,
        );
        self.asm.cbz(Gpr::X9, slow);

        match args {
            IcSiteArgs::GetNamed { obj } => {
                self.emit_load_reg(Gpr::X0, obj);
            }
            IcSiteArgs::SetNamed { obj, val } => {
                self.emit_load_reg(Gpr::X0, obj);
                self.emit_load_reg(Gpr::X1, val);
            }
            IcSiteArgs::GetKeyed { obj, key } => {
                self.emit_load_reg(Gpr::X0, obj);
                self.emit_load_reg(Gpr::X1, key);
            }
            IcSiteArgs::SetKeyed { obj, key, val } => {
                self.emit_load_reg(Gpr::X0, obj);
                self.emit_load_reg(Gpr::X1, key);
                self.emit_load_reg(Gpr::X3, val);
            }
        }
        self.asm.mov_rr(Gpr::X2, REG_IC_STUB);
        self.asm.blr(Gpr::X9);

        self.asm.mov_imm64(Gpr::X10, HOLE_BITS);
        self.asm.cmp_reg(Gpr::X0, Gpr::X10);
        self.asm.b_cond(Cond::Ne, hit);

        // Advance `X22` (`REG_IC_STUB`) to `stub.next` if it holds another `OBJECT_TAG` cell.
        emit_ldr64_disp(
            &mut self.asm,
            REG_IC_STUB,
            REG_IC_STUB,
            STUB_NEXT_OFFSET as i32,
        );
        self.asm.lsr_imm(Gpr::X9, REG_IC_STUB, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, OBJ_TAG_HI);
        self.asm.b_cond(Cond::Ne, slow);
        emit_strip_tag(&mut self.asm, REG_IC_STUB);
        self.asm.b(loop_lbl);
    }

    /// Writes an IC load result in `X0` into `dst`, handling external RC leaves via
    /// `rt_store_cloned_raw` without GC.
    fn emit_store_ic_result(&mut self, dst: RegisterOperand, done: Label) {
        let rc_val = self.asm.new_label();
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X0, Gpr::X10, rc_val);
        self.emit_store_non_rc_x0(dst);
        self.asm.b(done);

        let _ = self.asm.bind(rc_val);
        // Order matters: save `X0` (`raw_value`) into `X2` before setting `X0 = REG_RCTX`.
        self.asm.mov_rr(Gpr::X2, Gpr::X0);
        self.asm.mov_rr(Gpr::X0, REG_RCTX);
        self.asm.mov_imm32(Gpr::X1, u32::from(dst));
        self.asm.mov_imm64(
            SCRATCH_ADDR,
            rt_store_cloned_raw as *const () as usize as u64,
        );
        self.asm.blr(SCRATCH_ADDR);
    }
}

impl BaselineBackend for AArch64Backend {
    fn new() -> Self {
        Self {
            asm: Assembler::new(),
        }
    }

    fn new_label(&mut self) -> Label {
        self.asm.new_label()
    }

    fn bind(&mut self, label: Label) -> Result<(), AsmError> {
        self.asm.bind(label)
    }

    fn offset(&self) -> usize {
        self.asm.offset()
    }

    fn emit_jump(&mut self, target: Label) {
        self.asm.b(target);
    }

    /// Emits fixed AAPCS64 frame prologue plus optional OSR/catch resume jump in `X0`.
    fn emit_prologue(&mut self) {
        self.asm
            .stp(Gpr::X29, Gpr::X30, Gpr::Sp, -16, PairMode::PreIndex);
        self.asm.mov_rr(Gpr::X29, Gpr::Sp);
        let body_start = self.asm.new_label();
        self.asm.cbz(Gpr::X0, body_start);
        self.asm.br(Gpr::X0);
        let _ = self.asm.bind(body_start);
    }

    fn emit_direct_helper(
        &mut self,
        helper: RuntimeHelperFn,
        pc: u32,
        next_pc: u32,
        epilogue: Label,
    ) {
        self.asm.mov_rr(Gpr::X0, REG_RCTX);
        self.asm.mov_imm32(Gpr::X1, pc);
        self.asm.mov_imm32(Gpr::X2, next_pc);
        self.asm
            .mov_imm64(SCRATCH_ADDR, helper as *const () as usize as u64);
        self.asm.blr(SCRATCH_ADDR);
        self.asm.cbnz32(Gpr::X0, epilogue);
        emit_ldr64_disp(&mut self.asm, REG_FB, REG_RCTX, RCTX_FB_PTR_OFFSET);
        emit_ldr64_disp(&mut self.asm, REG_JS_FP, REG_RCTX, RCTX_JS_FP_OFFSET);
    }

    fn emit_fallthrough_exit(&mut self, epilogue: Label) {
        self.asm.mov_imm32(Gpr::X0, T1Exit::FrameExited as u32);
        self.asm.b(epilogue);
    }

    fn emit_epilogue(&mut self, epilogue: Label) -> Result<(), AsmError> {
        self.asm.bind(epilogue)?;
        self.asm
            .ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
        self.asm.ret();
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>, AsmError> {
        self.asm.finish()
    }

    fn emit_move_guarded(&mut self, dst: RegisterOperand, src: RegisterOperand) {
        let slow = self.asm.new_label();
        let done = self.asm.new_label();
        self.emit_load_reg(Gpr::X0, src);
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X0, Gpr::X10, slow);
        self.emit_load_reg(Gpr::X9, dst);
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::X9, Gpr::X10, slow);
        self.emit_store_reg(dst, Gpr::X0);
        self.asm.b(done);

        let _ = self.asm.bind(slow);
        self.asm.mov_rr(Gpr::X0, REG_RCTX);
        self.asm.mov_imm32(Gpr::X1, u32::from(dst));
        self.asm.mov_imm32(Gpr::X2, u32::from(src));
        self.asm
            .mov_imm64(SCRATCH_ADDR, rt_move_slot as *const () as usize as u64);
        self.asm.blr(SCRATCH_ADDR);
        let _ = self.asm.bind(done);
    }

    fn emit_store_imm64(&mut self, dst: RegisterOperand, bits: u64) {
        self.asm.mov_imm64(Gpr::X0, bits);
        self.emit_store_non_rc_x0(dst);
    }

    fn emit_binary_arith(&mut self, op: ArithOp, site: BinOpSite) {
        self.emit_binary_arith_impl(op, site);
    }

    fn emit_binary_bitwise(&mut self, op: BitOp, site: BinOpSite) {
        self.emit_binary_bitwise_impl(op, site);
    }

    fn emit_inc_dec(
        &mut self,
        is_inc: bool,
        dst: RegisterOperand,
        src: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.emit_inc_dec_impl(is_inc, dst, src, done, slow);
    }

    fn emit_unary_int(&mut self, op: UnaryIntOp, value: RegisterOperand, done: Label, slow: Label) {
        self.emit_unary_int_impl(op, value, done, slow);
    }

    fn emit_compare(&mut self, op: CmpOp, site: BinOpSite) {
        self.emit_compare_impl(op, site);
    }

    fn emit_fused_cmp_jump(&mut self, op: CmpOp, site: CmpJumpSite) {
        self.emit_fused_cmp_jump_impl(op, site);
    }

    fn emit_jump_if_truthy(
        &mut self,
        jump_on_true: bool,
        target: Label,
        value: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.emit_jump_if_truthy_impl(jump_on_true, target, value, done, slow);
    }

    fn emit_jump_if_nullish(
        &mut self,
        kind: NullishJumpKind,
        target: Label,
        value: RegisterOperand,
    ) {
        self.emit_jump_if_nullish_impl(kind, target, value);
    }

    fn emit_strict_eq_jump(
        &mut self,
        kind: StrictEqJump,
        target: Label,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.emit_strict_eq_jump_impl(kind, target, lhs, rhs, done, slow);
    }

    fn emit_jump_loop(&mut self, target: Label, back_dist: u32, done: Label, slow: Label) {
        self.emit_jump_loop_impl(target, back_dist, done, slow);
    }

    fn emit_get_argument(
        &mut self,
        idx: u32,
        byte_disp: i32,
        dst: RegisterOperand,
        done: Label,
        slow: Label,
    ) {
        self.emit_get_argument_impl(idx, byte_disp, dst, done, slow);
    }

    fn emit_set_accumulator(&mut self, src: RegisterOperand, done: Label, slow: Label) {
        self.emit_set_accumulator_impl(src, done, slow);
    }

    fn emit_get_accumulator(&mut self, dst: RegisterOperand, done: Label, slow: Label) {
        self.emit_get_accumulator_impl(dst, done, slow);
    }

    fn emit_check_return(&mut self, done: Label, slow: Label) {
        self.emit_check_return_impl(done, slow);
    }

    fn emit_ic_site(&mut self, site: IcSite) {
        let loop_lbl = self.asm.new_label();
        let hit = self.asm.new_label();

        if let Some((a, b)) = site.same_check {
            self.emit_load_reg(Gpr::X0, a);
            self.emit_load_reg(Gpr::X1, b);
            self.asm.cmp_reg(Gpr::X0, Gpr::X1);
            self.asm.b_cond(Cond::Ne, site.slow);
        }
        if let IcSiteArgs::GetKeyed { key, .. } | IcSiteArgs::SetKeyed { key, .. } = site.args {
            self.emit_load_reg(Gpr::X0, key);
            self.asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
            emit_cmp_tag_hi(&mut self.asm, Gpr::X9, INT32_TAG_HI);
            self.asm.b_cond(Cond::Ne, site.slow);
            self.asm.cmp32_imm(Gpr::X0, 0);
            self.asm.b_cond(Cond::Lt, site.slow);
        }

        // Load IC stub chain head from `[X21 + 56 + slot * 24]` into callee-saved `X22`.
        self.asm.cbz(REG_FB, site.slow);
        emit_ldr64_disp(&mut self.asm, REG_IC_STUB, REG_FB, site.slot_disp);
        self.asm.lsr_imm(Gpr::X9, REG_IC_STUB, 48);
        emit_cmp_tag_hi(&mut self.asm, Gpr::X9, OBJ_TAG_HI);
        self.asm.b_cond(Cond::Ne, site.slow);
        emit_strip_tag(&mut self.asm, REG_IC_STUB);

        let _ = self.asm.bind(loop_lbl);
        self.emit_ic_chain_step(site.args, hit, loop_lbl, site.slow);

        let _ = self.asm.bind(hit);
        if let Some(dst_reg) = site.dst {
            self.emit_store_ic_result(dst_reg, site.done);
        }
        let _ = self.asm.bind(site.done);
    }
}
