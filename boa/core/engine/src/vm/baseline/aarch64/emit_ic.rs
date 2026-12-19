//! Inline IC site codegen for `AArch64` T1 baseline functions (JIT v2 J6-6).
//!
//! Dispatches `GetPropertyByName`, `GetLengthProperty`, `GetPropertyByNameWithThis`,
//! `GetPropertyByValue`, `SetPropertyByName`, and `SetPropertyByValue` directly against the
//! live `FeedbackVector` stub chain in `X21` (`REG_FB`), walking `CacheIrStub` cells in
//! callee-saved `X22` (`REG_IC_STUB`) and invoking shared compiled `CacheIR` native stubs via
//! AAPCS64 `(X0 = obj, X1 = key/val, X2 = stub_ptr, X3 = val) -> X0`.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    FEEDBACK_SLOT_SIZE, FEEDBACK_SLOT_STRONG_OFFSET, FEEDBACK_VECTOR_SLOTS_OFFSET, HOLE_BITS,
    OBJECT_TAG,
};
use boa_masm::Label;
use boa_masm::aarch64::{Cond, Gpr};
use boa_masm::macro_asm::MacroAssembler;

use crate::vm::cache_ir::{STUB_JIT_ENTRY_OFFSET, STUB_NEXT_OFFSET};
use crate::vm::opcode::{IndexOperand, RegisterOperand};

use super::super::runtime::rt_store_cloned_raw;
use super::compiler::BaselineCompilerA64;
use super::{
    INT32_HI, REG_FB, REG_IC_STUB, REG_RCTX, SCRATCH_ADDR, emit_branch_if_rc_leaf, emit_cmp_tag_hi,
    emit_ldr64_disp, emit_strip_tag,
};

const OBJ_TAG_HI: u16 = (OBJECT_TAG >> 48) as u16;

#[derive(Clone, Copy)]
enum IcSiteArgs {
    GetNamed {
        obj: RegisterOperand,
    },
    SetNamed {
        obj: RegisterOperand,
        val: RegisterOperand,
    },
    GetKeyed {
        obj: RegisterOperand,
        key: RegisterOperand,
    },
    SetKeyed {
        obj: RegisterOperand,
        key: RegisterOperand,
        val: RegisterOperand,
    },
}

impl BaselineCompilerA64<'_> {
    /// Emits an inline IC dispatch for `GetPropertyByName` or `GetLengthProperty`.
    pub(crate) fn emit_ic_get_named(
        &mut self,
        dst: RegisterOperand,
        obj: RegisterOperand,
        fb_slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        self.emit_ic_site(
            IcSiteArgs::GetNamed { obj },
            Some(dst),
            None,
            fb_slot,
            pc,
            next_pc,
        );
    }

    /// Emits an inline IC dispatch for `GetPropertyByNameWithThis` when `receiver == value`.
    pub(crate) fn emit_ic_get_named_with_this(
        &mut self,
        dst: RegisterOperand,
        receiver: RegisterOperand,
        obj: RegisterOperand,
        fb_slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let same_check = (u32::from(receiver) != u32::from(obj)).then_some((receiver, obj));
        self.emit_ic_site(
            IcSiteArgs::GetNamed { obj },
            Some(dst),
            same_check,
            fb_slot,
            pc,
            next_pc,
        );
    }

    /// Emits an inline IC dispatch for `GetPropertyByValue` (non-negative `Int32` index).
    pub(crate) fn emit_ic_get_keyed(
        &mut self,
        dst: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        obj: RegisterOperand,
        fb_slot: IndexOperand,
        span: (u32, u32),
    ) {
        let same_check = (u32::from(receiver) != u32::from(obj)).then_some((receiver, obj));
        self.emit_ic_site(
            IcSiteArgs::GetKeyed { obj, key },
            Some(dst),
            same_check,
            fb_slot,
            span.0,
            span.1,
        );
    }

    /// Emits an inline IC dispatch for `SetPropertyByName`.
    pub(crate) fn emit_ic_set_named(
        &mut self,
        val: RegisterOperand,
        obj: RegisterOperand,
        fb_slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        self.emit_ic_site(
            IcSiteArgs::SetNamed { obj, val },
            None,
            None,
            fb_slot,
            pc,
            next_pc,
        );
    }

    /// Emits an inline IC dispatch for `SetPropertyByValue` (non-negative `Int32` index).
    pub(crate) fn emit_ic_set_keyed(
        &mut self,
        val: RegisterOperand,
        key: RegisterOperand,
        receiver: RegisterOperand,
        obj: RegisterOperand,
        fb_slot: IndexOperand,
        span: (u32, u32),
    ) {
        let same_check = (u32::from(receiver) != u32::from(obj)).then_some((receiver, obj));
        self.emit_ic_site(
            IcSiteArgs::SetKeyed { obj, key, val },
            None,
            same_check,
            fb_slot,
            span.0,
            span.1,
        );
    }

    fn emit_ic_site(
        &mut self,
        args: IcSiteArgs,
        dst: Option<RegisterOperand>,
        same_check: Option<(RegisterOperand, RegisterOperand)>,
        fb_slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        if !self.has_feedback {
            self.emit_rt_exec_opcode(pc, next_pc);
            return;
        }
        let Some(slot_disp) = ic_slot_strong_disp(fb_slot) else {
            self.emit_rt_exec_opcode(pc, next_pc);
            return;
        };

        let done = self.masm.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        let loop_lbl = self.masm.new_label();
        let hit = self.masm.new_label();

        if let Some((a, b)) = same_check {
            self.emit_load_reg(Gpr::X0, a);
            self.emit_load_reg(Gpr::X1, b);
            let asm = self.masm.asm_mut();
            asm.cmp_reg(Gpr::X0, Gpr::X1);
            asm.b_cond(Cond::Ne, slow);
        }
        if let IcSiteArgs::GetKeyed { key, .. } | IcSiteArgs::SetKeyed { key, .. } = args {
            self.emit_load_reg(Gpr::X0, key);
            let asm = self.masm.asm_mut();
            asm.lsr_imm(Gpr::X9, Gpr::X0, 48);
            emit_cmp_tag_hi(asm, Gpr::X9, INT32_HI);
            asm.b_cond(Cond::Ne, slow);
            asm.cmp32_imm(Gpr::X0, 0);
            asm.b_cond(Cond::Lt, slow);
        }

        // Load IC stub chain head from `[X21 + 56 + slot * 24]` into callee-saved `X22`.
        let asm = self.masm.asm_mut();
        asm.cbz(REG_FB, slow);
        emit_ldr64_disp(asm, REG_IC_STUB, REG_FB, slot_disp);
        asm.lsr_imm(Gpr::X9, REG_IC_STUB, 48);
        emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, slow);
        emit_strip_tag(asm, REG_IC_STUB);

        let _ = self.masm.bind(loop_lbl);
        self.emit_ic_chain_step(args, hit, loop_lbl, slow);

        let _ = self.masm.bind(hit);
        if let Some(dst_reg) = dst {
            self.emit_store_ic_result(dst_reg, done);
        }
        let _ = self.masm.bind(done);
    }

    fn emit_ic_chain_step(&mut self, args: IcSiteArgs, hit: Label, loop_lbl: Label, slow: Label) {
        // Hold `stub.jit_entry` in `X9` across operand loads (`emit_load_reg` may touch `X16`).
        let asm = self.masm.asm_mut();
        emit_ldr64_disp(asm, Gpr::X9, REG_IC_STUB, STUB_JIT_ENTRY_OFFSET as i32);
        asm.cbz(Gpr::X9, slow);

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
        let asm = self.masm.asm_mut();
        asm.mov_rr(Gpr::X2, REG_IC_STUB);
        asm.blr(Gpr::X9);

        asm.mov_imm64(Gpr::X10, HOLE_BITS);
        asm.cmp_reg(Gpr::X0, Gpr::X10);
        asm.b_cond(Cond::Ne, hit);

        // Advance `X22` (`REG_IC_STUB`) to `stub.next` if it holds another `OBJECT_TAG` cell.
        emit_ldr64_disp(asm, REG_IC_STUB, REG_IC_STUB, STUB_NEXT_OFFSET as i32);
        asm.lsr_imm(Gpr::X9, REG_IC_STUB, 48);
        emit_cmp_tag_hi(asm, Gpr::X9, OBJ_TAG_HI);
        asm.b_cond(Cond::Ne, slow);
        emit_strip_tag(asm, REG_IC_STUB);
        asm.b(loop_lbl);
    }

    /// Writes an IC load result in `X0` into `dst`, handling external RC leaves via
    /// `rt_store_cloned_raw` without GC.
    fn emit_store_ic_result(&mut self, dst: RegisterOperand, done: Label) {
        let rc_val = self.masm.new_label();
        emit_branch_if_rc_leaf(self.masm.asm_mut(), Gpr::X0, Gpr::X10, rc_val);
        self.emit_store_non_rc_x0(dst);
        self.masm.jump(done);

        let _ = self.masm.bind(rc_val);
        let asm = self.masm.asm_mut();
        // Order matters: save `X0` (`raw_value`) into `X2` before setting `X0 = REG_RCTX`.
        asm.mov_rr(Gpr::X2, Gpr::X0);
        asm.mov_rr(Gpr::X0, REG_RCTX);
        asm.mov_imm32(Gpr::X1, u32::from(dst));
        asm.mov_imm64(
            SCRATCH_ADDR,
            rt_store_cloned_raw as *const () as usize as u64,
        );
        asm.blr(SCRATCH_ADDR);
    }
}

#[inline]
fn ic_slot_strong_disp(slot: IndexOperand) -> Option<i32> {
    let off = usize::from(slot)
        .checked_mul(FEEDBACK_SLOT_SIZE)?
        .checked_add(FEEDBACK_VECTOR_SLOTS_OFFSET + FEEDBACK_SLOT_STRONG_OFFSET)?;
    i32::try_from(off).ok()
}
