//! x86-64 T1 baseline compiler backend, entry trampoline, and inline IC dispatch (JIT v2 J6).
//!
//! Operates directly on [`Assembler<X64>`] and the shared fixed-address `JsStack` register file
//! (`R13 = JS_FP`): values are never kept live in native registers across bytecode boundaries, so
//! Moving GC scans the JS stack with zero stack maps and OSR / exception resume needs zero state
//! translation.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod ops;
mod stubs;

pub(crate) use stubs::X64StubBackend;

use boa_jit_abi::HOLE_BITS;
use boa_masm::x64::{Cond, Gpr, Mem, X64};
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

/// Fixed local stack allocation in every x86-64 T1 function frame (32B Win64 shadow space).
pub(crate) const T1_FRAME_BYTES: u32 = 32;

/// Callee-saved register holding the current JS frame's `registers[0]` pointer.
pub(super) const REG_JS_FP: Gpr = Gpr::R13;
/// Callee-saved register holding the current frame's `T1RuntimeCtx` pointer.
pub(super) const REG_RCTX: Gpr = Gpr::R12;
/// Callee-saved register holding the current frame's live `FeedbackVector` pointer.
pub(super) const REG_FB: Gpr = Gpr::R14;

/// Host C ABI integer argument registers (`RCX, RDX, R8` on Win64; `RDI, RSI, RDX` on SysV).
#[cfg(windows)]
pub(super) const ARG0: Gpr = Gpr::Rcx;
#[cfg(windows)]
pub(super) const ARG1: Gpr = Gpr::Rdx;
#[cfg(windows)]
pub(super) const ARG2: Gpr = Gpr::R8;
#[cfg(not(windows))]
pub(super) const ARG0: Gpr = Gpr::Rdi;
#[cfg(not(windows))]
pub(super) const ARG1: Gpr = Gpr::Rsi;
#[cfg(not(windows))]
pub(super) const ARG2: Gpr = Gpr::Rdx;

/// Returns the `[R13 + reg * 8]` memory operand for bytecode register `reg`.
#[inline]
pub(super) fn reg_mem(reg: RegisterOperand) -> Mem {
    let idx = u32::from(reg);
    debug_assert!(idx < MAX_T1_REGISTERS);
    Mem::disp(REG_JS_FP, (idx * 8).cast_signed())
}

/// Branches to `slow` if the 64-bit NaN-boxed value in `reg` is an external RC leaf
/// (`String` / `Symbol` / `BigInt`), clobbering `scratch`.
#[inline]
pub(super) fn emit_branch_if_rc_leaf(
    asm: &mut Assembler<X64>,
    reg: Gpr,
    scratch: Gpr,
    slow: Label,
) {
    asm.mov_rr(scratch, reg);
    asm.shr_imm(scratch, 48);
    asm.sub32_ri(scratch, i32::from(EXTERNAL_RC_TAG_BASE));
    asm.cmp32_ri(scratch, EXTERNAL_RC_TAG_SPAN.cast_signed());
    asm.jcc(Cond::Be, slow);
}

/// Emits the shared x86-64 T1 entry/exit trampoline bytes.
pub(crate) fn emit_trampoline_bytes() -> Result<Vec<u8>, AsmError> {
    let mut asm = Assembler::<X64>::with_capacity(64);
    // Standard fixed frame + callee-saved R12/R13/R14 + 40-byte stack alignment + Win64 shadow:
    // Entry RSP % 16 == 8 -> push rbp (0) -> push r12 (8) -> push r13 (0) -> push r14 (8)
    // -> sub rsp, 40 (0, >= 32 bytes shadow space).
    asm.push_r(Gpr::Rbp);
    asm.mov_rr(Gpr::Rbp, Gpr::Rsp);
    asm.push_r(Gpr::R12);
    asm.push_r(Gpr::R13);
    asm.push_r(Gpr::R14);
    asm.sub_ri(Gpr::Rsp, 40);

    #[cfg(windows)]
    {
        // Win64 args: RCX = entry_fn, RDX = resume_ptr, R8 = rctx, R9 = js_fp.
        asm.mov_rr(Gpr::R10, Gpr::Rcx); // entry_fn
        asm.mov_rr(Gpr::Rcx, Gpr::Rdx); // resume_ptr -> arg0 of T1 function
        asm.mov_rr(Gpr::R12, Gpr::R8); // JCX = rctx
        asm.mov_rr(Gpr::R13, Gpr::R9); // JS_FP = js_fp
    }
    #[cfg(not(windows))]
    {
        // SysV args: RDI = entry_fn, RSI = resume_ptr, RDX = rctx, RCX = js_fp.
        // Save `RCX` (`js_fp`) into `R13` before overwriting `RCX` with `resume_ptr`.
        asm.mov_rr(Gpr::R10, Gpr::Rdi); // entry_fn
        asm.mov_rr(Gpr::R13, Gpr::Rcx); // JS_FP = js_fp
        asm.mov_rr(Gpr::Rcx, Gpr::Rsi); // resume_ptr -> RCX convention for T1 function
        asm.mov_rr(Gpr::R12, Gpr::Rdx); // JCX = rctx
    }

    // Load R14 (FB) = [R12 + RCTX_FB_PTR_OFFSET].
    asm.mov_rm(Gpr::R14, Mem::disp(Gpr::R12, RCTX_FB_PTR_OFFSET));
    asm.call_r(Gpr::R10);

    asm.add_ri(Gpr::Rsp, 40);
    asm.pop_r(Gpr::R14);
    asm.pop_r(Gpr::R13);
    asm.pop_r(Gpr::R12);
    asm.pop_r(Gpr::Rbp);
    asm.ret();

    asm.finish()
}

/// x86-64 [`BaselineBackend`] backed directly by [`Assembler<X64>`].
pub(crate) struct X64Backend {
    pub(super) asm: Assembler<X64>,
}

impl X64Backend {
    /// Writes a non-RC `RawValue` in `Gpr::Rax` into `dst`, invoking `rt_store_non_rc_slot` only
    /// when the overwritten slot currently holds a `String` / `Symbol` / `BigInt`.
    pub(super) fn emit_store_non_rc_rax(&mut self, dst: RegisterOperand) {
        let slow = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.mov_rm(Gpr::R10, reg_mem(dst));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::R10, Gpr::R11, slow);
        self.asm.mov_mr(reg_mem(dst), Gpr::Rax);
        self.asm.jmp(done);

        let _ = self.asm.bind(slow);
        self.asm.mov_rr(ARG0, REG_RCTX);
        self.asm.mov32_ri(ARG1, u32::from(dst));
        self.asm.mov_rr(ARG2, Gpr::Rax);
        self.asm
            .mov_ri64(Gpr::R10, rt_store_non_rc_slot as *const () as usize as u64);
        self.asm.call_r(Gpr::R10);
        let _ = self.asm.bind(done);
    }

    fn emit_ic_chain_step(&mut self, args: IcSiteArgs, hit: Label, loop_lbl: Label, slow: Label) {
        self.asm
            .mov_rm(Gpr::R10, Mem::disp(Gpr::R8, STUB_JIT_ENTRY_OFFSET as i32));
        self.asm.test_rr(Gpr::R10, Gpr::R10);
        self.asm.jcc(Cond::E, slow);
        match args {
            IcSiteArgs::GetNamed { obj } => {
                self.asm.mov_rm(Gpr::Rcx, reg_mem(obj));
            }
            IcSiteArgs::SetNamed { obj, val } => {
                self.asm.mov_rm(Gpr::Rcx, reg_mem(obj));
                self.asm.mov_rm(Gpr::Rdx, reg_mem(val));
            }
            IcSiteArgs::GetKeyed { obj, key } => {
                self.asm.mov_rm(Gpr::Rcx, reg_mem(obj));
                self.asm.mov_rm(Gpr::Rdx, reg_mem(key));
            }
            IcSiteArgs::SetKeyed { obj, key, val } => {
                self.asm.mov_rm(Gpr::Rcx, reg_mem(obj));
                self.asm.mov_rm(Gpr::Rdx, reg_mem(key));
                self.asm.mov_rm(Gpr::R9, reg_mem(val));
            }
        }
        self.asm.call_r(Gpr::R10);
        self.asm.mov_ri64(Gpr::R11, HOLE_BITS);
        self.asm.cmp_rr(Gpr::Rax, Gpr::R11);
        self.asm.jcc(Cond::Ne, hit);

        // Advance `R8` to `stub.next` if it holds another `OBJECT_TAG` cell.
        self.asm
            .mov_rm(Gpr::R8, Mem::disp(Gpr::R8, STUB_NEXT_OFFSET as i32));
        self.asm.mov_rr(Gpr::R10, Gpr::R8);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(OBJ_TAG_HI));
        self.asm.jcc(Cond::Ne, slow);
        self.asm.shl_imm(Gpr::R8, 16);
        self.asm.shr_imm(Gpr::R8, 16);
        self.asm.jmp(loop_lbl);
    }

    /// Writes an IC load result in `RAX` into `dst`, handling external RC leaves via
    /// `rt_store_cloned_raw` without GC.
    fn emit_store_ic_result(&mut self, dst: RegisterOperand, done: Label) {
        let rc_val = self.asm.new_label();
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rax, Gpr::R11, rc_val);
        self.emit_store_non_rc_rax(dst);
        self.asm.jmp(done);

        let _ = self.asm.bind(rc_val);
        self.asm.mov_rr(ARG0, REG_RCTX);
        self.asm.mov32_ri(ARG1, u32::from(dst));
        self.asm.mov_rr(ARG2, Gpr::Rax);
        self.asm
            .mov_ri64(Gpr::R10, rt_store_cloned_raw as *const () as usize as u64);
        self.asm.call_r(Gpr::R10);
    }
}

impl BaselineBackend for X64Backend {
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
        self.asm.jmp(target);
    }

    /// Emits fixed Win64-SEH-compatible prologue plus optional OSR/catch resume jump in `RCX`.
    fn emit_prologue(&mut self) {
        self.asm.push_r(Gpr::Rbp);
        self.asm.mov_rr(Gpr::Rbp, Gpr::Rsp);
        self.asm.sub_ri(Gpr::Rsp, T1_FRAME_BYTES.cast_signed());
        let body_start = self.asm.new_label();
        self.asm.test_rr(Gpr::Rcx, Gpr::Rcx);
        self.asm.jcc(Cond::E, body_start);
        self.asm.jmp_r(Gpr::Rcx);
        let _ = self.asm.bind(body_start);
    }

    fn emit_direct_helper(
        &mut self,
        helper: RuntimeHelperFn,
        pc: u32,
        next_pc: u32,
        epilogue: Label,
    ) {
        self.asm.mov_rr(ARG0, REG_RCTX);
        self.asm.mov32_ri(ARG1, pc);
        self.asm.mov32_ri(ARG2, next_pc);
        self.asm
            .mov_ri64(Gpr::Rax, helper as *const () as usize as u64);
        self.asm.call_r(Gpr::Rax);
        self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
        self.asm.jcc(Cond::Ne, epilogue);
        self.asm
            .mov_rm(REG_FB, Mem::disp(REG_RCTX, RCTX_FB_PTR_OFFSET));
        self.asm
            .mov_rm(REG_JS_FP, Mem::disp(REG_RCTX, RCTX_JS_FP_OFFSET));
    }

    fn emit_fallthrough_exit(&mut self, epilogue: Label) {
        self.asm.mov32_ri(Gpr::Rax, T1Exit::FrameExited as u32);
        self.asm.jmp(epilogue);
    }

    fn emit_epilogue(&mut self, epilogue: Label) -> Result<(), AsmError> {
        self.asm.bind(epilogue)?;
        self.asm.add_ri(Gpr::Rsp, T1_FRAME_BYTES.cast_signed());
        self.asm.pop_r(Gpr::Rbp);
        self.asm.ret();
        Ok(())
    }

    fn finish(self) -> Result<Vec<u8>, AsmError> {
        self.asm.finish()
    }

    fn emit_move_guarded(&mut self, dst: RegisterOperand, src: RegisterOperand) {
        let slow = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.mov_rm(Gpr::Rax, reg_mem(src));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::Rax, Gpr::R11, slow);
        self.asm.mov_rm(Gpr::R10, reg_mem(dst));
        emit_branch_if_rc_leaf(&mut self.asm, Gpr::R10, Gpr::R11, slow);
        self.asm.mov_mr(reg_mem(dst), Gpr::Rax);
        self.asm.jmp(done);

        let _ = self.asm.bind(slow);
        self.asm.mov_rr(ARG0, REG_RCTX);
        self.asm.mov32_ri(ARG1, u32::from(dst));
        self.asm.mov32_ri(ARG2, u32::from(src));
        self.asm
            .mov_ri64(Gpr::R10, rt_move_slot as *const () as usize as u64);
        self.asm.call_r(Gpr::R10);
        let _ = self.asm.bind(done);
    }

    fn emit_store_imm64(&mut self, dst: RegisterOperand, bits: u64) {
        self.asm.mov_ri64(Gpr::Rax, bits);
        self.emit_store_non_rc_rax(dst);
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
            self.asm.mov_rm(Gpr::Rax, reg_mem(a));
            self.asm.cmp_rm(Gpr::Rax, reg_mem(b));
            self.asm.jcc(Cond::Ne, site.slow);
        }
        if let IcSiteArgs::GetKeyed { key, .. } | IcSiteArgs::SetKeyed { key, .. } = site.args {
            self.asm.mov_rm(Gpr::Rax, reg_mem(key));
            self.asm.mov_rr(Gpr::R10, Gpr::Rax);
            self.asm.shr_imm(Gpr::R10, 48);
            self.asm.cmp32_ri(Gpr::R10, i32::from(INT32_TAG_HI));
            self.asm.jcc(Cond::Ne, site.slow);
            self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
            self.asm.jcc(Cond::S, site.slow);
        }

        // Load IC stub chain head from `[R14 + 56 + slot * 24]`.
        self.asm.test_rr(REG_FB, REG_FB);
        self.asm.jcc(Cond::E, site.slow);
        self.asm.mov_rm(Gpr::R8, Mem::disp(REG_FB, site.slot_disp));
        self.asm.mov_rr(Gpr::R10, Gpr::R8);
        self.asm.shr_imm(Gpr::R10, 48);
        self.asm.cmp32_ri(Gpr::R10, i32::from(OBJ_TAG_HI));
        self.asm.jcc(Cond::Ne, site.slow);
        self.asm.shl_imm(Gpr::R8, 16);
        self.asm.shr_imm(Gpr::R8, 16);

        let _ = self.asm.bind(loop_lbl);
        self.emit_ic_chain_step(site.args, hit, loop_lbl, site.slow);

        let _ = self.asm.bind(hit);
        if let Some(dst_reg) = site.dst {
            self.emit_store_ic_result(dst_reg, site.done);
        }
        let _ = self.asm.bind(site.done);
    }
}
