//! Architecture-neutral single-pass T1 template baseline compiler frontend (JIT v2 J6).
//!
//! Performs target scanning, bytecode decoding, feedback/IC site dispatch, slow-path outlining,
//! and `(bytecode_pc, native_offset)` recording once for every architecture, delegating only
//! medium-grained instruction template emission to [`BaselineBackend`].

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use std::rc::Rc;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use boa_heap::Heap;
use boa_jit_abi::{FALSE_BITS, NULL_BITS, RawValue, TRUE_BITS, UNDEFINED_BITS};
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use boa_masm::exec::{ExecRegion, LiveCode};
use boa_masm::{AsmError, Label};
use rustc_hash::FxHashMap;

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use boa_core::heap::HeapBox;
use boa_core::vm::CodeBlock;
use boa_core::vm::opcode::{Address, IndexOperand, Instruction, RegisterOperand};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use super::code_cell::CodeCell;
use super::ops::{
    ArithOp, BinOpSite, BitOp, CmpJumpSite, CmpOp, CompileError, CompiledBody, IcSite, IcSiteArgs,
    MAX_T1_REGISTERS, NullishJumpKind, RuntimeHelperFn, UnaryIntOp, fb_bits_offset,
    ic_slot_strong_disp,
};
use super::runtime::{rt_call_reg_fast, rt_exec_opcode, rt_return};
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use super::trampoline::t1_unwind_spec;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StrictEqJump {
    Case,
    IntegerCase,
    NotEqual,
}

/// Medium-grained native template emitter implemented by each target architecture.
pub(crate) trait BaselineBackend: Sized {
    fn new() -> Self;
    fn new_label(&mut self) -> Label;
    fn bind(&mut self, label: Label) -> Result<(), AsmError>;
    fn offset(&self) -> usize;
    fn emit_jump(&mut self, target: Label);
    fn emit_prologue(&mut self);
    fn emit_direct_helper(
        &mut self,
        helper: RuntimeHelperFn,
        pc: u32,
        next_pc: u32,
        epilogue: Label,
    );
    fn emit_fallthrough_exit(&mut self, epilogue: Label);
    fn emit_epilogue(&mut self, epilogue: Label) -> Result<(), AsmError>;
    fn finish(self) -> Result<Vec<u8>, AsmError>;

    fn emit_move_guarded(&mut self, dst: RegisterOperand, src: RegisterOperand);
    fn emit_store_imm64(&mut self, dst: RegisterOperand, bits: u64);
    fn emit_binary_arith(&mut self, op: ArithOp, site: BinOpSite);
    fn emit_binary_bitwise(&mut self, op: BitOp, site: BinOpSite);
    fn emit_inc_dec(
        &mut self,
        is_inc: bool,
        dst: RegisterOperand,
        src: RegisterOperand,
        done: Label,
        slow: Label,
    );
    fn emit_unary_int(&mut self, op: UnaryIntOp, value: RegisterOperand, done: Label, slow: Label);
    fn emit_compare(&mut self, op: CmpOp, site: BinOpSite);
    fn emit_fused_cmp_jump(&mut self, op: CmpOp, site: CmpJumpSite);
    fn emit_jump_if_truthy(
        &mut self,
        jump_on_true: bool,
        target: Label,
        value: RegisterOperand,
        done: Label,
        slow: Label,
    );
    fn emit_jump_if_nullish(
        &mut self,
        kind: NullishJumpKind,
        target: Label,
        value: RegisterOperand,
    );
    fn emit_strict_eq_jump(
        &mut self,
        kind: StrictEqJump,
        target: Label,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        done: Label,
        slow: Label,
    );
    fn emit_jump_loop(&mut self, target: Label, back_dist: u32, done: Label, slow: Label);
    fn emit_get_argument(
        &mut self,
        idx: u32,
        byte_disp: i32,
        dst: RegisterOperand,
        done: Label,
        slow: Label,
    );
    fn emit_set_accumulator(&mut self, src: RegisterOperand, done: Label, slow: Label);
    fn emit_get_accumulator(&mut self, dst: RegisterOperand, done: Label, slow: Label);
    fn emit_check_return(&mut self, done: Label, slow: Label);
    fn emit_ic_site(&mut self, site: IcSite);
}

/// Out-of-line slow path emitted at the tail of the compiled function.
struct SlowOpcode {
    label: Label,
    pc: u32,
    next_pc: u32,
    resume: Label,
}

/// Compiles `code` in a single pass into raw native machine code and a `(bc_pc, native_off)`
/// mapping without allocating executable pages (shared by runtime compilation and offline tests).
pub(crate) fn compile_baseline_bytes<B: BaselineBackend>(
    code: &CodeBlock,
    string_consts: &[Option<RawValue>],
    max_bytecode_len: usize,
) -> Result<CompiledBody, CompileError> {
    let bytes = &code.bytecode.bytes;
    if bytes.is_empty() || bytes.len() > max_bytecode_len || code.register_count >= MAX_T1_REGISTERS
    {
        return Err(CompileError::TooLarge);
    }

    let has_feedback = !code.feedback_metadata.is_empty();
    let mut compiler = BaselineCompiler::<B>::new(bytes.len(), has_feedback, string_consts);
    compiler.scan_targets(bytes);
    compiler.backend.emit_prologue();
    compiler.emit_body(bytes)?;
    compiler.emit_slow_paths()?;
    compiler.backend.emit_epilogue(compiler.epilogue)?;
    compiler.finish()
}

/// Compiles `code` in a single pass into an executable [`CodeCell`] allocated on `heap`.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
pub(crate) fn compile_baseline<B: BaselineBackend>(
    code: &CodeBlock,
    string_consts: &[Option<RawValue>],
    max_bytecode_len: usize,
    live: &Rc<LiveCode>,
    heap: &mut Heap,
) -> Result<HeapBox<CodeCell>, CompileError> {
    let (machine_code, pc_map) =
        compile_baseline_bytes::<B>(code, string_consts, max_bytecode_len)?;
    let region = ExecRegion::new(&machine_code, live, Some(t1_unwind_spec()))?;
    let cell = CodeCell::new(region, pc_map);
    Ok(HeapBox::new_in(cell, heap))
}

struct BaselineCompiler<'a, B: BaselineBackend> {
    backend: B,
    has_feedback: bool,
    string_consts: &'a [Option<RawValue>],
    labels: FxHashMap<u32, Label>,
    pc_map: Vec<(u32, u32)>,
    slow_paths: Vec<SlowOpcode>,
    epilogue: Label,
}

impl<'a, B: BaselineBackend> BaselineCompiler<'a, B> {
    fn new(bytecode_len: usize, has_feedback: bool, string_consts: &'a [Option<RawValue>]) -> Self {
        let mut backend = B::new();
        let epilogue = backend.new_label();
        Self {
            backend,
            has_feedback,
            string_consts,
            labels: FxHashMap::default(),
            pc_map: Vec::with_capacity(bytecode_len / 3 + 4),
            slow_paths: Vec::new(),
            epilogue,
        }
    }

    fn label_for_pc(&mut self, pc: u32) -> Label {
        *self
            .labels
            .entry(pc)
            .or_insert_with(|| self.backend.new_label())
    }

    fn push_slow_opcode(&mut self, pc: u32, next_pc: u32, resume: Label) -> Label {
        let label = self.backend.new_label();
        self.slow_paths.push(SlowOpcode {
            label,
            pc,
            next_pc,
            resume,
        });
        label
    }

    fn alloc_done_slow(&mut self, pc: u32, next_pc: u32) -> (Label, Label) {
        let done = self.backend.new_label();
        let slow = self.push_slow_opcode(pc, next_pc, done);
        (done, slow)
    }

    #[inline]
    fn fb_off(&self, slot: IndexOperand) -> Option<i32> {
        self.has_feedback.then(|| fb_bits_offset(slot)).flatten()
    }

    #[inline]
    fn emit_rt_exec_opcode(&mut self, pc: u32, next_pc: u32) {
        self.backend
            .emit_direct_helper(rt_exec_opcode, pc, next_pc, self.epilogue);
    }

    /// Pass 1: discover every internal branch target so forward jumps bind cleanly in Pass 2.
    fn scan_targets(&mut self, bytes: &[u8]) {
        let mut pc = 0usize;
        while pc < bytes.len() {
            let (instr, next_pc) = boa_core::vm::opcode::Bytecode::next_instruction_in(bytes, pc);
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

    /// Pass 2: single-pass instruction emission recording `(bytecode_pc, native_offset)`.
    fn emit_body(&mut self, bytes: &[u8]) -> Result<(), CompileError> {
        let mut pc = 0usize;
        let mut last_integer_dst = None;
        while pc < bytes.len() {
            let pc_u32 = u32::try_from(pc).map_err(|_| CompileError::TooLarge)?;
            if let Some(&lbl) = self.labels.get(&pc_u32) {
                self.backend.bind(lbl)?;
            }
            let native_off =
                u32::try_from(self.backend.offset()).map_err(|_| CompileError::TooLarge)?;
            self.pc_map.push((pc_u32, native_off));

            let (instr, next_pc) = boa_core::vm::opcode::Bytecode::next_instruction_in(bytes, pc);
            let next_u32 = u32::try_from(next_pc).map_err(|_| CompileError::TooLarge)?;
            self.emit_instruction(&instr, pc_u32, next_u32, last_integer_dst);
            last_integer_dst = match instr {
                Instruction::StoreZero { dst }
                | Instruction::StoreOne { dst }
                | Instruction::StoreInt8 { dst, .. }
                | Instruction::StoreInt16 { dst, .. }
                | Instruction::StoreInt32 { dst, .. } => Some(u32::from(dst)),
                _ => None,
            };
            pc = next_pc;
        }
        Ok(())
    }

    fn emit_bin_arith(
        &mut self,
        op: ArithOp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let (done, slow) = self.alloc_done_slow(pc, next_pc);
        let fb_off = self.fb_off(slot);
        self.backend.emit_binary_arith(
            op,
            BinOpSite {
                dst,
                lhs,
                rhs,
                fb_off,
                done,
                slow,
            },
        );
    }

    fn emit_bin_bit(
        &mut self,
        op: BitOp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let (done, slow) = self.alloc_done_slow(pc, next_pc);
        let fb_off = self.fb_off(slot);
        self.backend.emit_binary_bitwise(
            op,
            BinOpSite {
                dst,
                lhs,
                rhs,
                fb_off,
                done,
                slow,
            },
        );
    }

    fn emit_cmp(
        &mut self,
        op: CmpOp,
        dst: RegisterOperand,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let (done, slow) = self.alloc_done_slow(pc, next_pc);
        let fb_off = self.fb_off(slot);
        self.backend.emit_compare(
            op,
            BinOpSite {
                dst,
                lhs,
                rhs,
                fb_off,
                done,
                slow,
            },
        );
    }

    fn emit_cmp_jump(
        &mut self,
        op: CmpOp,
        address: Address,
        lhs: RegisterOperand,
        rhs: RegisterOperand,
        slot: IndexOperand,
        pc: u32,
        next_pc: u32,
    ) {
        let target = self.label_for_pc(u32::from(address));
        let (done, slow) = self.alloc_done_slow(pc, next_pc);
        let fb_off = self.fb_off(slot);
        self.backend.emit_fused_cmp_jump(
            op,
            CmpJumpSite {
                target,
                lhs,
                rhs,
                fb_off,
                done,
                slow,
            },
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
        let (done, slow) = self.alloc_done_slow(pc, next_pc);
        self.backend.emit_ic_site(IcSite {
            args,
            dst,
            same_check,
            slot_disp,
            done,
            slow,
        });
    }

    fn emit_instruction(
        &mut self,
        instr: &Instruction,
        pc: u32,
        next_pc: u32,
        last_integer_dst: Option<u32>,
    ) {
        match *instr {
            Instruction::Move { dst, src } => {
                if u32::from(dst) != u32::from(src) {
                    self.backend.emit_move_guarded(dst, src);
                }
            }
            Instruction::StoreUndefined { dst } => {
                self.backend.emit_store_imm64(dst, UNDEFINED_BITS);
            }
            Instruction::StoreNull { dst } => self.backend.emit_store_imm64(dst, NULL_BITS),
            Instruction::StoreTrue { dst } => self.backend.emit_store_imm64(dst, TRUE_BITS),
            Instruction::StoreFalse { dst } => self.backend.emit_store_imm64(dst, FALSE_BITS),
            Instruction::StoreZero { dst } => {
                self.backend
                    .emit_store_imm64(dst, RawValue::from_i32(0).to_bits());
            }
            Instruction::StoreOne { dst } => {
                self.backend
                    .emit_store_imm64(dst, RawValue::from_i32(1).to_bits());
            }
            Instruction::StoreInt8 { dst, value } => {
                self.backend
                    .emit_store_imm64(dst, RawValue::from_i32(i32::from(value)).to_bits());
            }
            Instruction::StoreInt16 { dst, value } => {
                self.backend
                    .emit_store_imm64(dst, RawValue::from_i32(i32::from(value)).to_bits());
            }
            Instruction::StoreInt32 { dst, value } => {
                self.backend
                    .emit_store_imm64(dst, RawValue::from_i32(value).to_bits());
            }
            Instruction::StoreFloat { dst, value } => {
                self.backend
                    .emit_store_imm64(dst, RawValue::from_f64(f64::from(value)).to_bits());
            }
            Instruction::StoreDouble { dst, value } => {
                self.backend
                    .emit_store_imm64(dst, RawValue::from_f64(value).to_bits());
            }
            Instruction::StoreLiteral { dst, index } => {
                if let Some(raw) = self
                    .string_consts
                    .get(usize::from(index))
                    .copied()
                    .flatten()
                {
                    self.backend.emit_store_imm64(dst, raw.to_bits());
                } else {
                    self.emit_rt_exec_opcode(pc, next_pc);
                }
            }
            Instruction::Add {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_arith(ArithOp::Add, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::Sub {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_arith(ArithOp::Sub, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::Mul {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_arith(ArithOp::Mul, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::Div {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_arith(ArithOp::Div, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::Mod {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_arith(ArithOp::Mod, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::BitAnd {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_bit(BitOp::And, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::BitOr {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_bit(BitOp::Or, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::BitXor {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_bit(BitOp::Xor, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::ShiftLeft {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_bit(BitOp::Shl, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::ShiftRight {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_bit(BitOp::Sar, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::UnsignedShiftRight {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_bin_bit(BitOp::Shr, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::Inc { dst, src } => {
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend.emit_inc_dec(true, dst, src, done, slow);
            }
            Instruction::Dec { dst, src } => {
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend.emit_inc_dec(false, dst, src, done, slow);
            }
            Instruction::Neg { value } => {
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend
                    .emit_unary_int(UnaryIntOp::Neg, value, done, slow);
            }
            Instruction::BitNot { value } => {
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend
                    .emit_unary_int(UnaryIntOp::BitNot, value, done, slow);
            }
            Instruction::LogicalNot { value } => {
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend
                    .emit_unary_int(UnaryIntOp::LogicalNot, value, done, slow);
            }
            Instruction::LessThan {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp(CmpOp::Lt, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::LessThanOrEq {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp(CmpOp::Le, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::GreaterThan {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp(CmpOp::Gt, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::GreaterThanOrEq {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp(CmpOp::Ge, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::StrictEq {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp(CmpOp::StrictEq, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::StrictNotEq {
                dst,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp(CmpOp::StrictNe, dst, lhs, rhs, slot, pc, next_pc),
            Instruction::Jump { address } => {
                let target = self.label_for_pc(u32::from(address));
                self.backend.emit_jump(target);
            }
            Instruction::JumpLoop { address } => {
                let target_u32 = u32::from(address);
                let target = self.label_for_pc(target_u32);
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                let back_dist = next_pc.saturating_sub(target_u32).clamp(1, 256);
                self.backend.emit_jump_loop(target, back_dist, done, slow);
            }
            Instruction::JumpIfTrue { address, value }
            | Instruction::LogicalOr { address, value } => {
                let target = self.label_for_pc(u32::from(address));
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend
                    .emit_jump_if_truthy(true, target, value, done, slow);
            }
            Instruction::JumpIfFalse { address, value }
            | Instruction::LogicalAnd { address, value } => {
                let target = self.label_for_pc(u32::from(address));
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend
                    .emit_jump_if_truthy(false, target, value, done, slow);
            }
            Instruction::JumpIfNotUndefined { address, value } => {
                let target = self.label_for_pc(u32::from(address));
                self.backend
                    .emit_jump_if_nullish(NullishJumpKind::NotUndefined, target, value);
            }
            Instruction::JumpIfNullOrUndefined { address, value } => {
                let target = self.label_for_pc(u32::from(address));
                self.backend
                    .emit_jump_if_nullish(NullishJumpKind::NullOrUndefined, target, value);
            }
            Instruction::Coalesce { address, value } => {
                let target = self.label_for_pc(u32::from(address));
                self.backend.emit_jump_if_nullish(
                    NullishJumpKind::NotNullOrUndefined,
                    target,
                    value,
                );
            }
            Instruction::Case {
                address,
                value,
                condition,
            } => {
                let target = self.label_for_pc(u32::from(address));
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                // 可能从其他分支或恢复点直接进入 Case，因此仅精简模板，仍检查两个标签。
                let kind = if last_integer_dst == Some(u32::from(condition)) {
                    StrictEqJump::IntegerCase
                } else {
                    StrictEqJump::Case
                };
                self.backend
                    .emit_strict_eq_jump(kind, target, value, condition, done, slow);
            }
            Instruction::JumpIfNotEqual { address, lhs, rhs } => {
                let target = self.label_for_pc(u32::from(address));
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend.emit_strict_eq_jump(
                    StrictEqJump::NotEqual,
                    target,
                    lhs,
                    rhs,
                    done,
                    slow,
                );
            }
            Instruction::JumpIfNotLessThan {
                address,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp_jump(CmpOp::Lt, address, lhs, rhs, slot, pc, next_pc),
            Instruction::JumpIfNotLessThanOrEqual {
                address,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp_jump(CmpOp::Le, address, lhs, rhs, slot, pc, next_pc),
            Instruction::JumpIfNotGreaterThan {
                address,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp_jump(CmpOp::Gt, address, lhs, rhs, slot, pc, next_pc),
            Instruction::JumpIfNotGreaterThanOrEqual {
                address,
                lhs,
                rhs,
                slot,
            } => self.emit_cmp_jump(CmpOp::Ge, address, lhs, rhs, slot, pc, next_pc),
            Instruction::GetPropertyByName {
                dst, value, slot, ..
            }
            | Instruction::GetLengthProperty {
                dst, value, slot, ..
            } => self.emit_ic_site(
                IcSiteArgs::GetNamed { obj: value },
                Some(dst),
                None,
                slot,
                pc,
                next_pc,
            ),
            Instruction::GetPropertyByNameWithThis {
                dst,
                receiver,
                value,
                slot,
                ..
            } => {
                let same_check =
                    (u32::from(receiver) != u32::from(value)).then_some((receiver, value));
                self.emit_ic_site(
                    IcSiteArgs::GetNamed { obj: value },
                    Some(dst),
                    same_check,
                    slot,
                    pc,
                    next_pc,
                );
            }
            Instruction::GetPropertyByValue {
                dst,
                key,
                receiver,
                object,
                slot,
            } => {
                let same_check =
                    (u32::from(receiver) != u32::from(object)).then_some((receiver, object));
                self.emit_ic_site(
                    IcSiteArgs::GetKeyed { obj: object, key },
                    Some(dst),
                    same_check,
                    slot,
                    pc,
                    next_pc,
                );
            }
            Instruction::SetPropertyByName {
                value,
                object,
                slot,
                ..
            } => self.emit_ic_site(
                IcSiteArgs::SetNamed {
                    obj: object,
                    val: value,
                },
                None,
                None,
                slot,
                pc,
                next_pc,
            ),
            Instruction::SetPropertyByValue {
                value,
                key,
                receiver,
                object,
                slot,
            } => {
                let same_check =
                    (u32::from(receiver) != u32::from(object)).then_some((receiver, object));
                self.emit_ic_site(
                    IcSiteArgs::SetKeyed {
                        obj: object,
                        key,
                        val: value,
                    },
                    None,
                    same_check,
                    slot,
                    pc,
                    next_pc,
                );
            }
            Instruction::GetArgument { index, dst } => {
                let idx = u32::from(index);
                let Some(byte_disp) = idx.checked_mul(8).and_then(|v| i32::try_from(v).ok()) else {
                    self.emit_rt_exec_opcode(pc, next_pc);
                    return;
                };
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend
                    .emit_get_argument(idx, byte_disp, dst, done, slow);
            }
            Instruction::SetAccumulator { src } => {
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend.emit_set_accumulator(src, done, slow);
            }
            Instruction::SetRegisterFromAccumulator { dst } => {
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend.emit_get_accumulator(dst, done, slow);
            }
            Instruction::CheckReturn => {
                let (done, slow) = self.alloc_done_slow(pc, next_pc);
                self.backend.emit_check_return(done, slow);
            }
            Instruction::Return => {
                self.backend
                    .emit_direct_helper(rt_return, pc, next_pc, self.epilogue);
            }
            Instruction::CallReg { .. } => {
                self.backend
                    .emit_direct_helper(rt_call_reg_fast, pc, next_pc, self.epilogue);
            }
            _ => self.emit_rt_exec_opcode(pc, next_pc),
        }
    }

    /// Emits all deferred cold slow paths at the end of the function body.
    fn emit_slow_paths(&mut self) -> Result<(), CompileError> {
        self.backend.emit_fallthrough_exit(self.epilogue);

        let slow_paths = core::mem::take(&mut self.slow_paths);
        for slow in slow_paths {
            self.backend.bind(slow.label)?;
            self.emit_rt_exec_opcode(slow.pc, slow.next_pc);
            self.backend.emit_jump(slow.resume);
        }
        Ok(())
    }

    fn finish(self) -> Result<CompiledBody, CompileError> {
        let code = self.backend.finish()?;
        Ok((code, self.pc_map.into_boxed_slice()))
    }
}

#[test]
fn integer_case_template_is_smaller_and_keeps_pc_map() {
    use boa_core::builtins::function::OrdinaryFunction;
    use boa_core::vm::opcode::Bytecode;

    fn check<B: BaselineBackend>(cb: &CodeBlock) {
        let (_, pc_map) = compile_baseline_bytes::<B>(cb, &[], usize::MAX).expect("compile switch");
        let mut pc = 0;
        let mut sizes = Vec::new();
        for (i, &(bc, offset)) in pc_map.iter().enumerate() {
            assert_eq!(bc as usize, pc);
            let (instr, next) = Bytecode::next_instruction_in(&cb.bytecode.bytes, pc);
            if matches!(instr, Instruction::Case { .. }) {
                sizes.push(pc_map[i + 1].1 - offset);
            }
            pc = next;
        }
        assert_eq!(pc, cb.bytecode.bytes.len());
        assert_eq!(sizes.len(), 2);
        eprintln!(
            "{} Case bytes: integer={}, generic={}",
            std::any::type_name::<B>(),
            sizes[0],
            sizes[1]
        );
        assert!(sizes[0] > 0 && sizes[0] < sizes[1], "{sizes:?}");
    }

    let mut ctx = boa_core::Context::default();
    let function = ctx
        .eval(boa_parser::Source::from_bytes(
            "(function(x) { switch (x) { case 3: return 1; case true: return 2; } })",
        ))
        .expect("eval")
        .as_object()
        .expect("function");
    let ordinary = function
        .downcast_ref::<OrdinaryFunction>()
        .expect("ordinary");
    check::<super::backend::aarch64::AArch64Backend>(ordinary.codeblock());
    #[cfg(target_arch = "x86_64")]
    check::<super::backend::x64::X64Backend>(ordinary.codeblock());
}
