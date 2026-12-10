//! Single-pass T1 template baseline compiler (`Bytecode -> x86-64 machine code`) (JIT v2 J6-1/J6-2).
//!
//! Operates directly on the shared fixed-address `JsStack` register file (`R13 = JS_FP`):
//! values are never kept live in native registers across bytecode boundaries, so GC scans the
//! JS stack with zero stack maps and OSR / exception resume needs zero state translation.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::rc::Rc;

use boa_heap::Heap;
use boa_jit_abi::{FALSE_BITS, NULL_BITS, RawValue, TRUE_BITS, UNDEFINED_BITS};
use boa_masm::exec::{ExecError, ExecRegion, LiveCode};
use boa_masm::macro_asm::{MacroAssembler, X64MacroAssembler, X64Regs};
use boa_masm::x64::{Cond, Gpr, Mem};
use boa_masm::{AsmError, Label};
use rustc_hash::FxHashMap;

use crate::heap::HeapBox;
use crate::vm::CodeBlock;
use crate::vm::opcode::{Instruction, RegisterOperand};

use super::code_cell::{CodeCell, CodeKind};
use super::emit_ops::{ArithOp, BitOp, CmpOp, NullishJumpKind};
use super::runtime::{
    rt_call_reg_fast, rt_exec_opcode, rt_move_slot, rt_return, rt_store_non_rc_slot,
};
use super::trampoline::{RCTX_FB_PTR_OFFSET, RCTX_JS_FP_OFFSET, T1_FRAME_BYTES, t1_unwind_spec};

/// Upper 16-bit tag of the first external reference-counted leaf (`STRING_TAG = 0x7FFD`).
/// Tags `0x7FFD` (String), `0x7FFE` (Symbol), and `0x7FFF` (`BigInt`) satisfy `(hi - 0x7FFD) <= 2`.
pub(crate) const EXTERNAL_RC_TAG_BASE: i32 = 0x7FFD;
pub(crate) const EXTERNAL_RC_TAG_SPAN: i32 = 2;

/// Maximum single-function register count compiled by T1 (`u32` displacement safety).
const MAX_T1_REGISTERS: u32 = 1 << 20;

/// Errors that reject a function from T1 compilation (falling back to T0).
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

/// Callee-saved register holding the current JS frame's `registers[0]` pointer.
pub(crate) const REG_JS_FP: Gpr = Gpr::R13;
/// Callee-saved register holding the current frame's `T1RuntimeCtx` pointer.
pub(crate) const REG_RCTX: Gpr = Gpr::R12;
/// Callee-saved register holding the current frame's live `FeedbackVector` pointer.
pub(crate) const REG_FB: Gpr = Gpr::R14;

/// Returns the `[R13 + reg * 8]` memory operand for bytecode register `reg`.
#[inline]
pub(crate) fn reg_mem(reg: RegisterOperand) -> Mem {
    let idx = u32::from(reg);
    debug_assert!(idx < MAX_T1_REGISTERS);
    Mem::disp(REG_JS_FP, (idx * 8).cast_signed())
}

/// Out-of-line slow path emitted at the tail of the compiled function.
struct SlowOpcode {
    label: Label,
    pc: u32,
    next_pc: u32,
    resume: Label,
}

/// Compiles `code` in a single pass into an executable [`CodeCell`] allocated on `heap`.
pub(crate) fn compile_baseline(
    code: &CodeBlock,
    string_consts: &[Option<RawValue>],
    max_bytecode_len: usize,
    live: &Rc<LiveCode>,
    heap: &mut Heap,
) -> Result<HeapBox<CodeCell>, CompileError> {
    let bytes = &code.bytecode.bytes;
    if bytes.is_empty() || bytes.len() > max_bytecode_len || code.register_count >= MAX_T1_REGISTERS
    {
        return Err(CompileError::TooLarge);
    }

    let has_feedback = !code.feedback_metadata.is_empty();
    let mut compiler = BaselineCompiler::new(bytes.len(), has_feedback, string_consts);
    compiler.scan_targets(bytes);
    compiler.emit_prologue();
    compiler.emit_body(bytes)?;
    compiler.emit_slow_paths()?;
    compiler.emit_epilogue()?;

    let (machine_code, pc_map) = compiler.finish()?;
    let region = ExecRegion::new(&machine_code, live, Some(t1_unwind_spec()))?;
    let cell = CodeCell::new(region, pc_map, code.register_count, CodeKind::Baseline);
    Ok(HeapBox::new_in(cell, heap))
}

pub(crate) struct BaselineCompiler<'a> {
    pub(crate) masm: X64MacroAssembler,
    pub(crate) has_feedback: bool,
    string_consts: &'a [Option<RawValue>],
    labels: FxHashMap<u32, Label>,
    pc_map: Vec<(u32, u32)>,
    slow_paths: Vec<SlowOpcode>,
    epilogue: Label,
}

type CompiledBody = (Vec<u8>, Box<[(u32, u32)]>);

impl<'a> BaselineCompiler<'a> {
    fn new(bytecode_len: usize, has_feedback: bool, string_consts: &'a [Option<RawValue>]) -> Self {
        let mut masm = X64MacroAssembler::new();
        let epilogue = masm.new_label();
        Self {
            masm,
            has_feedback,
            string_consts,
            labels: FxHashMap::default(),
            pc_map: Vec::with_capacity(bytecode_len / 3 + 4),
            slow_paths: Vec::new(),
            epilogue,
        }
    }

    pub(crate) fn label_for_pc(&mut self, pc: u32) -> Label {
        *self
            .labels
            .entry(pc)
            .or_insert_with(|| self.masm.new_label())
    }

    /// Registers an out-of-line slow path invoking `rt_exec_opcode(rctx, pc, next_pc)` and jumping
    /// back to `resume` on `T1Exit::Continue`.
    pub(crate) fn push_slow_opcode(&mut self, pc: u32, next_pc: u32, resume: Label) -> Label {
        let label = self.masm.new_label();
        self.slow_paths.push(SlowOpcode {
            label,
            pc,
            next_pc,
            resume,
        });
        label
    }

    /// Pass 1: discover every internal branch target so forward jumps bind cleanly in Pass 2.
    fn scan_targets(&mut self, bytes: &[u8]) {
        let bc = crate::vm::opcode::Bytecode {
            bytes: bytes.to_vec().into_boxed_slice(),
        };
        let mut pc = 0usize;
        while pc < bytes.len() {
            let (instr, next_pc) = bc.next_instruction(pc);
            match instr {
                Instruction::Jump { address }
                | Instruction::JumpLoop { address }
                | Instruction::JumpIfTrue { address, .. }
                | Instruction::JumpIfFalse { address, .. }
                | Instruction::JumpIfNotUndefined { address, .. }
                | Instruction::JumpIfNullOrUndefined { address, .. }
                | Instruction::JumpIfNotEqual { address, .. }
                | Instruction::LogicalAnd { address, .. }
                | Instruction::LogicalOr { address, .. }
                | Instruction::Coalesce { address, .. }
                | Instruction::Case { address, .. }
                | Instruction::JumpIfNotLessThan { address, .. }
                | Instruction::JumpIfNotLessThanOrEqual { address, .. }
                | Instruction::JumpIfNotGreaterThan { address, .. }
                | Instruction::JumpIfNotGreaterThanOrEqual { address, .. } => {
                    let _ = self.label_for_pc(u32::from(address));
                }
                _ => {}
            }
            pc = next_pc;
        }
    }

    /// Emits fixed Win64-SEH-compatible prologue plus optional OSR/catch resume jump in `RCX`.
    fn emit_prologue(&mut self) {
        self.masm.emit_fixed_prologue(T1_FRAME_BYTES);
        let body_start = self.masm.new_label();
        let asm = self.masm.asm_mut();
        asm.test_rr(Gpr::Rcx, Gpr::Rcx);
        asm.jcc(Cond::E, body_start);
        asm.jmp_r(Gpr::Rcx);
        let _ = self.masm.bind(body_start);
    }

    /// Pass 2: single-pass instruction emission recording `(bytecode_pc, native_offset)`.
    fn emit_body(&mut self, bytes: &[u8]) -> Result<(), CompileError> {
        let bc = crate::vm::opcode::Bytecode {
            bytes: bytes.to_vec().into_boxed_slice(),
        };
        let mut pc = 0usize;
        while pc < bytes.len() {
            let pc_u32 = u32::try_from(pc).map_err(|_| CompileError::TooLarge)?;
            if let Some(&lbl) = self.labels.get(&pc_u32) {
                self.masm.bind(lbl)?;
            }
            let native_off =
                u32::try_from(self.masm.asm().offset()).map_err(|_| CompileError::TooLarge)?;
            self.pc_map.push((pc_u32, native_off));

            let (instr, next_pc) = bc.next_instruction(pc);
            let next_u32 = u32::try_from(next_pc).map_err(|_| CompileError::TooLarge)?;
            self.emit_instruction(&instr, pc_u32, next_u32);
            pc = next_pc;
        }
        Ok(())
    }

    fn emit_instruction(&mut self, instr: &Instruction, pc: u32, next_pc: u32) {
        match *instr {
            Instruction::Move { dst, src } => {
                if u32::from(dst) != u32::from(src) {
                    self.emit_move_guarded(dst, src);
                }
            }
            Instruction::StoreUndefined { dst } => self.emit_store_imm64(dst, UNDEFINED_BITS),
            Instruction::StoreNull { dst } => self.emit_store_imm64(dst, NULL_BITS),
            Instruction::StoreTrue { dst } => self.emit_store_imm64(dst, TRUE_BITS),
            Instruction::StoreFalse { dst } => self.emit_store_imm64(dst, FALSE_BITS),
            Instruction::StoreZero { dst } => {
                self.emit_store_imm64(dst, RawValue::from_i32(0).to_bits());
            }
            Instruction::StoreOne { dst } => {
                self.emit_store_imm64(dst, RawValue::from_i32(1).to_bits());
            }
            Instruction::StoreInt8 { dst, value } => {
                self.emit_store_imm64(dst, RawValue::from_i32(i32::from(value)).to_bits());
            }
            Instruction::StoreInt16 { dst, value } => {
                self.emit_store_imm64(dst, RawValue::from_i32(i32::from(value)).to_bits());
            }
            Instruction::StoreInt32 { dst, value } => {
                self.emit_store_imm64(dst, RawValue::from_i32(value).to_bits());
            }
            Instruction::StoreFloat { dst, value } => {
                self.emit_store_imm64(dst, RawValue::from_f64(f64::from(value)).to_bits());
            }
            Instruction::StoreDouble { dst, value } => {
                self.emit_store_imm64(dst, RawValue::from_f64(value).to_bits());
            }
            Instruction::StoreLiteral { dst, index } => {
                if let Some(raw) = self
                    .string_consts
                    .get(usize::from(index))
                    .copied()
                    .flatten()
                {
                    self.emit_store_imm64(dst, raw.to_bits());
                } else {
                    self.emit_rt_exec_opcode(pc, next_pc);
                }
            }
            Instruction::Add {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_arith(ArithOp::Add, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::Sub {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_arith(ArithOp::Sub, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::Mul {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_arith(ArithOp::Mul, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::Div {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_arith(ArithOp::Div, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::Mod {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_arith(ArithOp::Mod, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::BitAnd {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_bitwise(BitOp::And, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::BitOr {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_bitwise(BitOp::Or, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::BitXor {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_bitwise(BitOp::Xor, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::ShiftLeft {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_bitwise(BitOp::Shl, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::ShiftRight {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_bitwise(BitOp::Sar, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::UnsignedShiftRight {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_binary_bitwise(BitOp::Shr, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::Inc { dst, src } => self.emit_inc_dec(true, dst, src, pc, next_pc),
            Instruction::Dec { dst, src } => self.emit_inc_dec(false, dst, src, pc, next_pc),
            Instruction::Neg { value } => self.emit_unary_int(0, value, pc, next_pc),
            Instruction::BitNot { value } => self.emit_unary_int(1, value, pc, next_pc),
            Instruction::LogicalNot { value } => self.emit_unary_int(2, value, pc, next_pc),
            Instruction::LessThan {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_compare(CmpOp::Lt, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::LessThanOrEq {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_compare(CmpOp::Le, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::GreaterThan {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_compare(CmpOp::Gt, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::GreaterThanOrEq {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_compare(CmpOp::Ge, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::StrictEq {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_compare(CmpOp::StrictEq, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::StrictNotEq {
                dst,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_compare(CmpOp::StrictNe, dst, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::Jump { address } => {
                let target = self.label_for_pc(u32::from(address));
                self.masm.jump(target);
            }
            Instruction::JumpLoop { address } => self.emit_jump_loop(address, pc, next_pc),
            Instruction::JumpIfTrue { address, value }
            | Instruction::LogicalOr { address, value } => {
                self.emit_jump_if_truthy(true, address, value, pc, next_pc);
            }
            Instruction::JumpIfFalse { address, value }
            | Instruction::LogicalAnd { address, value } => {
                self.emit_jump_if_truthy(false, address, value, pc, next_pc);
            }
            Instruction::JumpIfNotUndefined { address, value } => {
                self.emit_jump_if_nullish(NullishJumpKind::NotUndefined, address, value);
            }
            Instruction::JumpIfNullOrUndefined { address, value } => {
                self.emit_jump_if_nullish(NullishJumpKind::NullOrUndefined, address, value);
            }
            Instruction::Coalesce { address, value } => {
                self.emit_jump_if_nullish(NullishJumpKind::NotNullOrUndefined, address, value);
            }
            Instruction::Case {
                address,
                value,
                condition,
            } => {
                self.emit_case(address, value, condition, pc, next_pc);
            }
            Instruction::JumpIfNotEqual { address, lhs, rhs } => {
                self.emit_jump_if_not_equal(address, lhs, rhs, pc, next_pc);
            }
            Instruction::JumpIfNotLessThan {
                address,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_fused_cmp_jump(CmpOp::Lt, address, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::JumpIfNotLessThanOrEqual {
                address,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_fused_cmp_jump(CmpOp::Le, address, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::JumpIfNotGreaterThan {
                address,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_fused_cmp_jump(CmpOp::Gt, address, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::JumpIfNotGreaterThanOrEqual {
                address,
                lhs,
                rhs,
                slot,
            } => {
                self.emit_fused_cmp_jump(CmpOp::Ge, address, lhs, rhs, slot, pc, next_pc);
            }
            Instruction::GetPropertyByName {
                dst, value, slot, ..
            }
            | Instruction::GetLengthProperty {
                dst, value, slot, ..
            } => {
                self.emit_ic_get_named(dst, value, slot, pc, next_pc);
            }
            Instruction::GetPropertyByNameWithThis {
                dst,
                receiver,
                value,
                slot,
                ..
            } => {
                self.emit_ic_get_named_with_this(dst, receiver, value, slot, pc, next_pc);
            }
            Instruction::GetPropertyByValue {
                dst,
                key,
                receiver,
                object,
                slot,
            } => {
                self.emit_ic_get_keyed(dst, key, receiver, object, slot, (pc, next_pc));
            }
            Instruction::SetPropertyByName {
                value,
                object,
                slot,
                ..
            } => {
                self.emit_ic_set_named(value, object, slot, pc, next_pc);
            }
            Instruction::SetPropertyByValue {
                value,
                key,
                receiver,
                object,
                slot,
            } => {
                self.emit_ic_set_keyed(value, key, receiver, object, slot, (pc, next_pc));
            }
            Instruction::GetArgument { index, dst } => {
                self.emit_get_argument(index, dst, pc, next_pc);
            }
            Instruction::SetAccumulator { src } => {
                self.emit_set_accumulator(src, pc, next_pc);
            }
            Instruction::SetRegisterFromAccumulator { dst } => {
                self.emit_get_accumulator(dst, pc, next_pc);
            }
            Instruction::CheckReturn => self.emit_check_return(pc, next_pc),
            Instruction::Return => self.emit_direct_helper(rt_return, pc, next_pc),
            Instruction::CallReg { .. } => self.emit_direct_helper(rt_call_reg_fast, pc, next_pc),
            _ => self.emit_rt_exec_opcode(pc, next_pc),
        }
    }

    /// Branches to `slow` if the 64-bit NaN-boxed value in `reg` is an external RC leaf
    /// (`String` / `Symbol` / `BigInt`), clobbering `scratch`.
    fn emit_branch_if_rc_leaf(&mut self, reg: Gpr, scratch: Gpr, slow: Label) {
        let asm = self.masm.asm_mut();
        asm.mov_rr(scratch, reg);
        asm.shr_imm(scratch, 48);
        asm.sub32_ri(scratch, EXTERNAL_RC_TAG_BASE);
        asm.cmp32_ri(scratch, EXTERNAL_RC_TAG_SPAN);
        asm.jcc(Cond::Be, slow);
    }

    /// Writes a non-RC `RawValue` in `Gpr::Rax` into `dst`, invoking `rt_store_non_rc_slot` only
    /// when the overwritten slot currently holds a `String` / `Symbol` / `BigInt`.
    pub(crate) fn emit_store_non_rc_rax(&mut self, dst: RegisterOperand) {
        let slow = self.masm.new_label();
        let done = self.masm.new_label();
        self.masm.asm_mut().mov_rm(Gpr::R10, reg_mem(dst));
        self.emit_branch_if_rc_leaf(Gpr::R10, Gpr::R11, slow);
        self.masm.asm_mut().mov_mr(reg_mem(dst), Gpr::Rax);
        self.masm.jump(done);

        let _ = self.masm.bind(slow);
        let asm = self.masm.asm_mut();
        asm.mov_rr(X64Regs::ARG0, REG_RCTX);
        asm.mov32_ri(X64Regs::ARG1, u32::from(dst));
        asm.mov_rr(X64Regs::ARG2, Gpr::Rax);
        asm.mov_ri64(Gpr::R10, rt_store_non_rc_slot as *const () as usize as u64);
        asm.call_r(Gpr::R10);
        let _ = self.masm.bind(done);
    }

    #[inline]
    fn emit_store_imm64(&mut self, dst: RegisterOperand, bits: u64) {
        self.masm.load_imm64(Gpr::Rax, bits);
        self.emit_store_non_rc_rax(dst);
    }

    fn emit_move_guarded(&mut self, dst: RegisterOperand, src: RegisterOperand) {
        let slow = self.masm.new_label();
        let done = self.masm.new_label();
        self.masm.asm_mut().mov_rm(Gpr::Rax, reg_mem(src));
        self.emit_branch_if_rc_leaf(Gpr::Rax, Gpr::R11, slow);
        self.masm.asm_mut().mov_rm(Gpr::R10, reg_mem(dst));
        self.emit_branch_if_rc_leaf(Gpr::R10, Gpr::R11, slow);
        self.masm.asm_mut().mov_mr(reg_mem(dst), Gpr::Rax);
        self.masm.jump(done);

        let _ = self.masm.bind(slow);
        let asm = self.masm.asm_mut();
        asm.mov_rr(X64Regs::ARG0, REG_RCTX);
        asm.mov32_ri(X64Regs::ARG1, u32::from(dst));
        asm.mov32_ri(X64Regs::ARG2, u32::from(src));
        asm.mov_ri64(Gpr::R10, rt_move_slot as *const () as usize as u64);
        asm.call_r(Gpr::R10);
        let _ = self.masm.bind(done);
    }

    /// Calls `rt_exec_opcode(rctx, pc, next_pc) -> T1Exit`.
    /// On `Continue (0)`, reloads `R14 (FB)` and `R13 (JS_FP)` and falls through; otherwise jumps
    /// to `epilogue`.
    pub(crate) fn emit_rt_exec_opcode(&mut self, pc: u32, next_pc: u32) {
        self.emit_direct_helper(rt_exec_opcode, pc, next_pc);
    }

    fn emit_direct_helper(
        &mut self,
        helper: extern "C" fn(*mut super::trampoline::T1RuntimeCtx, u32, u32) -> u32,
        pc: u32,
        next_pc: u32,
    ) {
        let epilogue = self.epilogue;
        let asm = self.masm.asm_mut();
        asm.mov_rr(X64Regs::ARG0, REG_RCTX);
        asm.mov32_ri(X64Regs::ARG1, pc);
        asm.mov32_ri(X64Regs::ARG2, next_pc);
        asm.mov_ri64(Gpr::Rax, helper as *const () as usize as u64);
        asm.call_r(Gpr::Rax);
        asm.test32_rr(Gpr::Rax, Gpr::Rax);
        asm.jcc(Cond::Ne, epilogue);
        asm.mov_rm(REG_FB, Mem::disp(REG_RCTX, RCTX_FB_PTR_OFFSET));
        asm.mov_rm(REG_JS_FP, Mem::disp(REG_RCTX, RCTX_JS_FP_OFFSET));
    }

    /// Emits all deferred cold slow paths at the end of the function body.
    fn emit_slow_paths(&mut self) -> Result<(), CompileError> {
        let fallthrough = self.epilogue;
        self.masm
            .asm_mut()
            .mov32_ri(Gpr::Rax, super::trampoline::T1Exit::FrameExited as u32);
        self.masm.jump(fallthrough);

        let slow_paths = core::mem::take(&mut self.slow_paths);
        for slow in slow_paths {
            self.masm.bind(slow.label)?;
            self.emit_rt_exec_opcode(slow.pc, slow.next_pc);
            self.masm.jump(slow.resume);
        }
        Ok(())
    }

    fn emit_epilogue(&mut self) -> Result<(), CompileError> {
        self.masm.bind(self.epilogue)?;
        self.masm.emit_fixed_epilogue(T1_FRAME_BYTES);
        Ok(())
    }

    fn finish(self) -> Result<CompiledBody, CompileError> {
        let code = self.masm.finish()?;
        Ok((code, self.pc_map.into_boxed_slice()))
    }
}
