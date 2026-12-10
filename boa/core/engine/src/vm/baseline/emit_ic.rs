//! Inline IC site codegen for T1 baseline functions (JIT v2 J6-3).
//!
//! Dispatches `GetPropertyByName`, `GetLengthProperty`, `GetPropertyByNameWithThis`,
//! `GetPropertyByValue`, `SetPropertyByName`, and `SetPropertyByValue` directly against the
//! live `FeedbackVector` stub chain in `R14`, invoking shared compiled `CacheIR` machine-code
//! stubs with zero Rust transitions on monomorphic and polymorphic hits.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    FEEDBACK_SLOT_SIZE, FEEDBACK_SLOT_STRONG_OFFSET, FEEDBACK_VECTOR_SLOTS_OFFSET, HOLE_BITS,
};
use boa_masm::Label;
use boa_masm::macro_asm::{MacroAssembler, X64Regs};
use boa_masm::x64::{Cond, Gpr, Mem};

use crate::vm::cache_ir::{STUB_JIT_ENTRY_OFFSET, STUB_NEXT_OFFSET};
use crate::vm::opcode::{IndexOperand, RegisterOperand};

use super::compiler::{
    BaselineCompiler, EXTERNAL_RC_TAG_BASE, EXTERNAL_RC_TAG_SPAN, REG_FB, REG_RCTX, reg_mem,
};
use super::runtime::rt_store_cloned_raw;

const OBJ_TAG_HI: i32 = 0x7FFC;
const INT32_TAG_HI: i32 = 0x7FF9;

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

impl BaselineCompiler<'_> {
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
            let asm = self.masm.asm_mut();
            asm.mov_rm(Gpr::Rax, reg_mem(a));
            asm.cmp_rm(Gpr::Rax, reg_mem(b));
            asm.jcc(Cond::Ne, slow);
        }
        if let IcSiteArgs::GetKeyed { key, .. } | IcSiteArgs::SetKeyed { key, .. } = args {
            let asm = self.masm.asm_mut();
            asm.mov_rm(Gpr::Rax, reg_mem(key));
            asm.mov_rr(Gpr::R10, Gpr::Rax);
            asm.shr_imm(Gpr::R10, 48);
            asm.cmp32_ri(Gpr::R10, INT32_TAG_HI);
            asm.jcc(Cond::Ne, slow);
            asm.test32_rr(Gpr::Rax, Gpr::Rax);
            asm.jcc(Cond::S, slow);
        }

        // Load IC stub chain head from `[R14 + 56 + slot * 24]`.
        let asm = self.masm.asm_mut();
        asm.test_rr(REG_FB, REG_FB);
        asm.jcc(Cond::E, slow);
        asm.mov_rm(Gpr::R8, Mem::disp(REG_FB, slot_disp));
        asm.mov_rr(Gpr::R10, Gpr::R8);
        asm.shr_imm(Gpr::R10, 48);
        asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
        asm.jcc(Cond::Ne, slow);
        asm.shl_imm(Gpr::R8, 16);
        asm.shr_imm(Gpr::R8, 16);

        let _ = self.masm.bind(loop_lbl);
        self.emit_ic_chain_step(args, hit, loop_lbl, slow);

        let _ = self.masm.bind(hit);
        if let Some(dst_reg) = dst {
            self.emit_store_ic_result(dst_reg, done);
        }
        let _ = self.masm.bind(done);
    }

    fn emit_ic_chain_step(&mut self, args: IcSiteArgs, hit: Label, loop_lbl: Label, slow: Label) {
        let asm = self.masm.asm_mut();
        asm.mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_JIT_ENTRY_OFFSET as i32));
        asm.test_rr(Gpr::R10, Gpr::R10);
        asm.jcc(Cond::E, slow);
        match args {
            IcSiteArgs::GetNamed { obj } => {
                asm.mov_rm(Gpr::Rcx, reg_mem(obj));
            }
            IcSiteArgs::SetNamed { obj, val } => {
                asm.mov_rm(Gpr::Rcx, reg_mem(obj));
                asm.mov_rm(Gpr::Rdx, reg_mem(val));
            }
            IcSiteArgs::GetKeyed { obj, key } => {
                asm.mov_rm(Gpr::Rcx, reg_mem(obj));
                asm.mov_rm(Gpr::Rdx, reg_mem(key));
            }
            IcSiteArgs::SetKeyed { obj, key, val } => {
                asm.mov_rm(Gpr::Rcx, reg_mem(obj));
                asm.mov_rm(Gpr::Rdx, reg_mem(key));
                asm.mov_rm(Gpr::R9, reg_mem(val));
            }
        }
        asm.call_r(Gpr::R10);
        asm.mov_ri64(Gpr::R11, HOLE_BITS);
        asm.cmp_rr(Gpr::Rax, Gpr::R11);
        asm.jcc(Cond::Ne, hit);

        // Advance `R8` to `stub.next` if it holds another `OBJECT_TAG` cell.
        asm.mov_rm(Gpr::R8, Mem::disp(Gpr::R8, STUB_NEXT_OFFSET as i32));
        asm.mov_rr(Gpr::R10, Gpr::R8);
        asm.shr_imm(Gpr::R10, 48);
        asm.cmp32_ri(Gpr::R10, OBJ_TAG_HI);
        asm.jcc(Cond::Ne, slow);
        asm.shl_imm(Gpr::R8, 16);
        asm.shr_imm(Gpr::R8, 16);
        asm.jmp(loop_lbl);
    }

    /// Writes an IC load result in `RAX` into `dst`, handling external RC leaves via
    /// `rt_store_cloned_raw` without GC.
    fn emit_store_ic_result(&mut self, dst: RegisterOperand, done: Label) {
        let rc_val = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.mov_rr(Gpr::R11, Gpr::Rax);
        asm.shr_imm(Gpr::R11, 48);
        asm.sub32_ri(Gpr::R11, EXTERNAL_RC_TAG_BASE);
        asm.cmp32_ri(Gpr::R11, EXTERNAL_RC_TAG_SPAN);
        asm.jcc(Cond::Be, rc_val);
        self.emit_store_non_rc_rax(dst);
        self.masm.jump(done);

        let _ = self.masm.bind(rc_val);
        let asm = self.masm.asm_mut();
        asm.mov_rr(X64Regs::ARG0, REG_RCTX);
        asm.mov32_ri(X64Regs::ARG1, u32::from(dst));
        asm.mov_rr(X64Regs::ARG2, Gpr::Rax);
        asm.mov_ri64(Gpr::R10, rt_store_cloned_raw as *const () as usize as u64);
        asm.call_r(Gpr::R10);
    }
}

#[inline]
fn ic_slot_strong_disp(slot: IndexOperand) -> Option<i32> {
    let off = usize::from(slot)
        .checked_mul(FEEDBACK_SLOT_SIZE)?
        .checked_add(FEEDBACK_VECTOR_SLOTS_OFFSET + FEEDBACK_SLOT_STRONG_OFFSET)?;
    i32::try_from(off).ok()
}
