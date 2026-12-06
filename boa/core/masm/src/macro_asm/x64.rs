//! x86-64 implementation of [`MacroAssembler`] and register role assignments.

use boa_jit_abi::{
    BIGINT_TAG, BOOLEAN_TAG, CELL_ALIGN, HEAP_STRING_TAG, HOLE_BITS, INT32_TAG, NULL_BITS,
    OBJECT_TAG, POINTER_MASK, RuntimeFn, STRING_TAG, SYMBOL_TAG, UNDEFINED_BITS, ValueTag,
    jit_context_offsets,
};

use crate::x64::{Cond, Gpr, Mem, X64};
use crate::{AsmError, Assembler, Label};

use super::{BaseMem, BlindingMode, IntCond, MacroAssembler, RegRoles, TagCond};

const MAX_FRAME_BYTES: u32 = 0x7FFF_FFF0;
const PROLOGUE_BASE_SIZE: u8 = 4;
const PROLOGUE_SUB_IMM8_SIZE: u8 = 4;
const PROLOGUE_SUB_IMM32_SIZE: u8 = 7;
#[cfg(windows)]
const WIN64_SHADOW_SPACE: i32 = 32;

const TAG_SHIFT: u8 = 48;
const TAGGED_HI_SPAN: i32 = tag_hi(BIGINT_TAG) - tag_hi(INT32_TAG);
#[allow(clippy::cast_possible_truncation)]
const INT32_TAG_UPPER32: i32 = (INT32_TAG >> 32) as i32;

const CURSOR_OFFSET: i32 = offset_to_i32(jit_context_offsets::CURSOR);
const LIMIT_OFFSET: i32 = offset_to_i32(jit_context_offsets::LIMIT);
const SIDE_TABLE_BASE_OFFSET: i32 = offset_to_i32(jit_context_offsets::SIDE_TABLE_BASE);
const RUNTIME_TABLE_OFFSET: i32 = offset_to_i32(jit_context_offsets::RUNTIME_TABLE);

const fn tag_hi(tag: u64) -> i32 {
    let hi = tag >> TAG_SHIFT;
    assert!(hi <= i32::MAX as u64, "tag upper 16 bits exceed i32::MAX");
    #[allow(clippy::cast_possible_truncation)]
    {
        hi as i32
    }
}

const fn offset_to_i32(offset: usize) -> i32 {
    assert!(offset <= i32::MAX as usize, "ABI offset exceeds i32::MAX");
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    {
        offset as i32
    }
}

const _: () = {
    assert!(tag_hi(INT32_TAG) > 0 && TAGGED_HI_SPAN >= 0);
    // Bit 31 must be clear so `or r64, imm32` zero-extends into the upper 32 bits.
    assert!(INT32_TAG_UPPER32 > 0);
    assert!(CELL_ALIGN.is_power_of_two());
    assert!(RuntimeFn::COUNT * size_of::<usize>() <= i32::MAX as usize);
};

/// Rounds a requested fixed stack frame size up to a 16-byte boundary.
///
/// # Panics
///
/// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned `imm32` displacement (`0x7FFF_FFF0`).
#[must_use]
pub const fn align_frame_bytes(frame_bytes: u32) -> u32 {
    assert!(
        frame_bytes <= MAX_FRAME_BYTES,
        "frame_bytes exceeds maximum 16-byte-aligned imm32 stack frame"
    );
    let rem = frame_bytes % 16;
    if rem == 0 {
        frame_bytes
    } else {
        frame_bytes + (16 - rem)
    }
}

/// Returns the exact machine-code byte length emitted by [`X64MacroAssembler::emit_fixed_prologue`]
/// for a stack frame of `frame_bytes` bytes.
///
/// # Panics
///
/// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned `imm32` displacement.
#[must_use]
pub const fn fixed_prologue_size(frame_bytes: u32) -> u8 {
    let alloc = align_frame_bytes(frame_bytes);
    if alloc == 0 {
        PROLOGUE_BASE_SIZE
    } else if alloc <= i8::MAX as u32 {
        PROLOGUE_BASE_SIZE + PROLOGUE_SUB_IMM8_SIZE
    } else {
        PROLOGUE_BASE_SIZE + PROLOGUE_SUB_IMM32_SIZE
    }
}

/// Canonical x86-64 register role constants for Boa JIT v2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct X64Regs;

#[cfg(windows)]
const HOST_ARGS: [Gpr; 4] = X64Regs::WINDOWS_ARGS;
#[cfg(not(windows))]
const HOST_ARGS: [Gpr; 4] = X64Regs::SYSV_ARGS;

impl X64Regs {
    /// Frame pointer register (`RBP`, callee-saved).
    pub const FP: Gpr = Gpr::Rbp;
    /// Active [`boa_jit_abi::JitContext`] pointer (`R12`, callee-saved on Win64 and `SysV`).
    pub const JCX: Gpr = Gpr::R12;
    /// Primary accumulator and C ABI return register (`RAX`).
    pub const ACC: Gpr = Gpr::Rax;
    /// Caller-saved scratch register 0 (`R10`, never a C ABI argument register).
    pub const S0: Gpr = Gpr::R10;
    /// Caller-saved scratch register 1 (`R11`, never a C ABI argument register).
    pub const S1: Gpr = Gpr::R11;
    /// Caller-saved scratch register 2 (`R8`).
    pub const S2: Gpr = Gpr::R8;
    /// Caller-saved scratch register 3 (`R9`).
    pub const S3: Gpr = Gpr::R9;

    /// Windows x64 C ABI integer argument registers (`RCX`, `RDX`, `R8`, `R9`).
    pub const WINDOWS_ARGS: [Gpr; 4] = [Gpr::Rcx, Gpr::Rdx, Gpr::R8, Gpr::R9];
    /// System V AMD64 C ABI integer argument registers (`RDI`, `RSI`, `RDX`, `RCX`).
    pub const SYSV_ARGS: [Gpr; 4] = [Gpr::Rdi, Gpr::Rsi, Gpr::Rdx, Gpr::Rcx];

    /// First C ABI argument register for the current target OS.
    pub const ARG0: Gpr = HOST_ARGS[0];
    /// Second C ABI argument register for the current target OS.
    pub const ARG1: Gpr = HOST_ARGS[1];
    /// Third C ABI argument register for the current target OS.
    pub const ARG2: Gpr = HOST_ARGS[2];
    /// Fourth C ABI argument register for the current target OS.
    pub const ARG3: Gpr = HOST_ARGS[3];

    /// Bundled [`RegRoles`] table for the current target OS.
    pub const ROLES: RegRoles<Gpr> = RegRoles {
        fp: Self::FP,
        jcx: Self::JCX,
        acc: Self::ACC,
        scratch: [Self::S0, Self::S1, Self::S2, Self::S3],
        args: HOST_ARGS,
    };
}

/// x86-64 [`MacroAssembler`] backed by [`Assembler<X64>`].
#[derive(Debug, Default)]
pub struct X64MacroAssembler {
    asm: Assembler<X64>,
    blinding: BlindingMode,
}

impl X64MacroAssembler {
    /// Creates a new x86-64 macro-assembler with constant blinding disabled.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_blinding(BlindingMode::Disabled)
    }

    /// Creates a new x86-64 macro-assembler with the specified [`BlindingMode`].
    #[must_use]
    pub const fn with_blinding(blinding: BlindingMode) -> Self {
        Self {
            asm: Assembler::new(),
            blinding,
        }
    }

    /// Returns the active [`BlindingMode`].
    #[must_use]
    pub const fn blinding(&self) -> BlindingMode {
        self.blinding
    }

    /// Returns a shared reference to the underlying [`Assembler<X64>`].
    #[must_use]
    pub const fn asm(&self) -> &Assembler<X64> {
        &self.asm
    }

    /// Returns a mutable reference to the underlying [`Assembler<X64>`].
    #[must_use]
    pub const fn asm_mut(&mut self) -> &mut Assembler<X64> {
        &mut self.asm
    }

    /// Finalizes label fixups and returns the emitted x86-64 machine code.
    ///
    /// # Errors
    ///
    /// Propagates any [`AsmError`] reported by [`Assembler::finish`].
    pub fn finish(self) -> Result<Vec<u8>, AsmError> {
        self.asm.finish()
    }

    fn emit_tag_hi_branch(
        &mut self,
        v: Gpr,
        tag_bits: u64,
        cond: TagCond,
        scratch: Gpr,
        target: Label,
    ) {
        if scratch != v {
            self.asm.mov_rr(scratch, v);
        }
        self.asm.shr_imm(scratch, TAG_SHIFT);
        self.asm.cmp32_ri(scratch, tag_hi(tag_bits));
        self.asm.jcc(tag_cond_eq(cond), target);
    }

    fn emit_exact_bits_branch(
        &mut self,
        v: Gpr,
        bits: u64,
        cond: TagCond,
        scratch: Gpr,
        target: Label,
    ) {
        assert!(
            scratch != v,
            "branch_tag exact-bit comparison requires scratch != v"
        );
        self.asm.mov_ri64(scratch, bits);
        self.asm.cmp_rr(v, scratch);
        self.asm.jcc(tag_cond_eq(cond), target);
    }

    fn emit_blinded_imm64(&mut self, dst: Gpr, imm: u64, key: u64) {
        #[allow(clippy::cast_possible_truncation)]
        let (hi, lo, k_hi, k_lo) = (
            (imm >> 32) as u32,
            imm as u32,
            (key >> 32) as u32,
            key as u32,
        );
        // `xor r64, imm32` sign-extends the 32-bit immediate into the upper 32 bits;
        // pre-compensate `hi` so both low-half XORs reconstruct the exact upper half.
        let m_lo = (lo ^ k_lo).cast_signed();
        let k_lo_s = k_lo.cast_signed();
        #[allow(clippy::cast_possible_truncation)]
        let sign_fix =
            ((i64::from(m_lo).cast_unsigned() ^ i64::from(k_lo_s).cast_unsigned()) >> 32) as u32;
        self.asm.mov32_ri(dst, (hi ^ sign_fix) ^ k_hi);
        self.asm.xor32_ri(dst, k_hi.cast_signed());
        self.asm.shl_imm(dst, 32);
        self.asm.xor_ri(dst, m_lo);
        self.asm.xor_ri(dst, k_lo_s);
    }
}

impl MacroAssembler for X64MacroAssembler {
    type Arch = X64;
    const REGS: RegRoles<Gpr> = X64Regs::ROLES;

    fn new_label(&mut self) -> Label {
        self.asm.new_label()
    }

    fn bind(&mut self, label: Label) -> Result<(), AsmError> {
        self.asm.bind(label)
    }

    fn jump(&mut self, target: Label) {
        self.asm.jmp(target);
    }

    fn ret(&mut self) {
        self.asm.ret();
    }

    fn emit_fixed_prologue(&mut self, frame_bytes: u32) {
        let alloc = align_frame_bytes(frame_bytes);
        self.asm.push_r(Gpr::Rbp);
        self.asm.mov_rr(Gpr::Rbp, Gpr::Rsp);
        if alloc > 0 {
            self.asm.sub_ri(Gpr::Rsp, alloc.cast_signed());
        }
    }

    fn emit_fixed_epilogue(&mut self, frame_bytes: u32) {
        let alloc = align_frame_bytes(frame_bytes);
        if alloc > 0 {
            self.asm.add_ri(Gpr::Rsp, alloc.cast_signed());
        }
        self.asm.pop_r(Gpr::Rbp);
        self.asm.ret();
    }

    fn load64(&mut self, dst: Gpr, src: BaseMem<Gpr>) {
        self.asm.mov_rm(dst, Mem::disp(src.base, src.disp));
    }

    fn store64(&mut self, dst: BaseMem<Gpr>, src: Gpr) {
        self.asm.mov_mr(Mem::disp(dst.base, dst.disp), src);
    }

    fn load32(&mut self, dst: Gpr, src: BaseMem<Gpr>) {
        self.asm.mov32_rm(dst, Mem::disp(src.base, src.disp));
    }

    fn store32(&mut self, dst: BaseMem<Gpr>, src: Gpr) {
        self.asm.mov32_mr(Mem::disp(dst.base, dst.disp), src);
    }

    fn move_reg(&mut self, dst: Gpr, src: Gpr) {
        if dst != src {
            self.asm.mov_rr(dst, src);
        }
    }

    fn load_imm64(&mut self, dst: Gpr, imm: u64) {
        match self.blinding {
            BlindingMode::Disabled => self.asm.mov_ri64(dst, imm),
            BlindingMode::Enabled { key } => self.emit_blinded_imm64(dst, imm, key),
        }
    }

    fn load_imm32(&mut self, dst: Gpr, imm: u32) {
        match self.blinding {
            BlindingMode::Disabled => self.asm.mov32_ri(dst, imm),
            BlindingMode::Enabled { key } => {
                #[allow(clippy::cast_possible_truncation)]
                let k = key as u32;
                self.asm.mov32_ri(dst, imm ^ k);
                self.asm.xor32_ri(dst, k.cast_signed());
            }
        }
    }

    fn branch_tag(&mut self, v: Gpr, tag: ValueTag, cond: TagCond, scratch: Gpr, target: Label) {
        match tag {
            ValueTag::Float64 => self.branch_is_double(v, cond, scratch, target),
            ValueTag::Int32 => self.emit_tag_hi_branch(v, INT32_TAG, cond, scratch, target),
            ValueTag::Bool => self.emit_tag_hi_branch(v, BOOLEAN_TAG, cond, scratch, target),
            ValueTag::Null => self.emit_exact_bits_branch(v, NULL_BITS, cond, scratch, target),
            ValueTag::Undefined => {
                self.emit_exact_bits_branch(v, UNDEFINED_BITS, cond, scratch, target);
            }
            ValueTag::Hole => self.emit_exact_bits_branch(v, HOLE_BITS, cond, scratch, target),
            ValueTag::Object => self.emit_tag_hi_branch(v, OBJECT_TAG, cond, scratch, target),
            ValueTag::String => self.emit_tag_hi_branch(v, STRING_TAG, cond, scratch, target),
            ValueTag::HeapString => {
                self.emit_tag_hi_branch(v, HEAP_STRING_TAG, cond, scratch, target);
            }
            ValueTag::Symbol => self.emit_tag_hi_branch(v, SYMBOL_TAG, cond, scratch, target),
            ValueTag::BigInt => self.emit_tag_hi_branch(v, BIGINT_TAG, cond, scratch, target),
        }
    }

    fn branch_is_double(&mut self, v: Gpr, cond: TagCond, scratch: Gpr, target: Label) {
        if scratch != v {
            self.asm.mov_rr(scratch, v);
        }
        // Tagged values occupy `HEAP_STRING_TAG (0x7FF7)` and `[INT32_TAG..=BIGINT_TAG]`;
        // exclude `0x7FF7` first so it is never classified as an IEEE-754 double.
        self.asm.shr_imm(scratch, TAG_SHIFT);
        match cond {
            TagCond::Equal => {
                let not_double = self.asm.new_label();
                self.asm.cmp32_ri(scratch, tag_hi(HEAP_STRING_TAG));
                self.asm.jcc(Cond::E, not_double);
                self.asm.sub32_ri(scratch, tag_hi(INT32_TAG));
                self.asm.cmp32_ri(scratch, TAGGED_HI_SPAN);
                self.asm.jcc(Cond::A, target);
                let _ = self.asm.bind(not_double);
            }
            TagCond::NotEqual => {
                self.asm.cmp32_ri(scratch, tag_hi(HEAP_STRING_TAG));
                self.asm.jcc(Cond::E, target);
                self.asm.sub32_ri(scratch, tag_hi(INT32_TAG));
                self.asm.cmp32_ri(scratch, TAGGED_HI_SPAN);
                self.asm.jcc(Cond::Be, target);
            }
        }
    }

    fn box_int32(&mut self, dst: Gpr, src: Gpr) {
        self.asm.mov32_rr(dst, src);
        self.asm.ror_imm(dst, 32);
        self.asm.or_ri(dst, INT32_TAG_UPPER32);
        self.asm.ror_imm(dst, 32);
    }

    fn unbox_int32(&mut self, dst: Gpr, src: Gpr) {
        self.asm.mov32_rr(dst, src);
    }

    fn box_object(&mut self, dst: Gpr, src: Gpr, scratch: Gpr) {
        if dst == src {
            assert!(
                scratch != dst,
                "box_object requires scratch != dst when dst == src"
            );
            self.asm.mov_ri64(scratch, OBJECT_TAG);
            self.asm.or_rr(dst, scratch);
        } else {
            self.asm.mov_ri64(dst, OBJECT_TAG);
            self.asm.or_rr(dst, src);
        }
    }

    fn unbox_pointer(&mut self, dst: Gpr, src: Gpr, scratch: Gpr) {
        if dst == src {
            assert!(
                scratch != dst,
                "unbox_pointer requires scratch != dst when dst == src"
            );
            self.asm.mov_ri64(scratch, POINTER_MASK);
            self.asm.and_rr(dst, scratch);
        } else {
            self.asm.mov_ri64(dst, POINTER_MASK);
            self.asm.and_rr(dst, src);
        }
    }

    fn add32_overflow(&mut self, dst: Gpr, a: Gpr, b: Gpr, on_overflow: Label) {
        if dst == a {
            self.asm.add32_rr(dst, b);
        } else if dst == b {
            self.asm.add32_rr(dst, a);
        } else {
            self.asm.mov32_rr(dst, a);
            self.asm.add32_rr(dst, b);
        }
        self.asm.jcc(Cond::O, on_overflow);
    }

    fn sub32_overflow(&mut self, dst: Gpr, a: Gpr, b: Gpr, on_overflow: Label) {
        assert!(
            dst != b || dst == a,
            "sub32_overflow: dst cannot alias b unless dst == a"
        );
        if dst != a {
            self.asm.mov32_rr(dst, a);
        }
        self.asm.sub32_rr(dst, b);
        self.asm.jcc(Cond::O, on_overflow);
    }

    fn branch_int32(&mut self, lhs: Gpr, rhs: Gpr, cond: IntCond, target: Label) {
        self.asm.cmp32_rr(lhs, rhs);
        self.asm.jcc(int_cond_to_x64(cond), target);
    }

    fn call_runtime(&mut self, jcx: Gpr, f: RuntimeFn, scratch: Gpr) {
        let entry_offset = offset_to_i32(f.table_byte_offset());
        self.asm
            .mov_rm(scratch, Mem::disp(jcx, RUNTIME_TABLE_OFFSET));
        self.asm.mov_rm(scratch, Mem::disp(scratch, entry_offset));
        #[cfg(windows)]
        {
            self.asm.sub_ri(Gpr::Rsp, WIN64_SHADOW_SPACE);
            self.asm.call_r(scratch);
            self.asm.add_ri(Gpr::Rsp, WIN64_SHADOW_SPACE);
        }
        #[cfg(not(windows))]
        self.asm.call_r(scratch);
    }

    fn bump_alloc(&mut self, jcx: Gpr, size: u32, dst: Gpr, scratch: Gpr, slow: Label) {
        assert!(
            dst != jcx && scratch != jcx && dst != scratch,
            "bump_alloc requires distinct jcx, dst, and scratch registers"
        );
        let aligned = align_cell_size(size);
        self.asm.mov_rm(dst, Mem::disp(jcx, CURSOR_OFFSET));
        if let Ok(aligned_i32) = i32::try_from(aligned) {
            self.asm.mov_rr(scratch, dst);
            self.asm.add_ri(scratch, aligned_i32);
        } else {
            self.asm.mov_ri64(scratch, aligned);
            self.asm.add_rr(scratch, dst);
        }
        self.asm.jcc(Cond::B, slow);
        self.asm.cmp_rm(scratch, Mem::disp(jcx, LIMIT_OFFSET));
        self.asm.jcc(Cond::A, slow);
        self.asm.mov_mr(Mem::disp(jcx, CURSOR_OFFSET), scratch);
    }

    fn write_barrier(&mut self, jcx: Gpr, owner: Gpr, value: Gpr, scratch: Gpr) {
        assert!(
            scratch != X64Regs::ARG0 && scratch != X64Regs::ARG1 && scratch != X64Regs::ARG2,
            "write_barrier requires scratch disjoint from ARG0..ARG2"
        );
        let done = self.new_label();
        self.asm
            .mov_rm(scratch, Mem::disp(jcx, SIDE_TABLE_BASE_OFFSET));
        self.asm.test_rr(scratch, scratch);
        self.asm.jcc(Cond::E, done);

        // Stage `(jcx, owner, value)` through the stack to resolve any aliasing with `ARG0..ARG2`
        // while leaving `RSP` unchanged and 16-byte aligned before `call_runtime`.
        self.asm.push_r(jcx);
        self.asm.push_r(owner);
        self.asm.push_r(value);
        self.asm.pop_r(X64Regs::ARG2);
        self.asm.pop_r(X64Regs::ARG1);
        self.asm.pop_r(X64Regs::ARG0);
        self.call_runtime(X64Regs::ARG0, RuntimeFn::WriteBarrier, scratch);
        self.asm
            .bind(done)
            .expect("internal write_barrier label bind cannot fail");
    }
}

const fn align_cell_size(size: u32) -> u64 {
    let align = CELL_ALIGN as u64;
    let raw = size as u64;
    let rem = raw % align;
    if rem == 0 { raw } else { raw + (align - rem) }
}

const fn tag_cond_eq(cond: TagCond) -> Cond {
    match cond {
        TagCond::Equal => Cond::E,
        TagCond::NotEqual => Cond::Ne,
    }
}

const fn int_cond_to_x64(cond: IntCond) -> Cond {
    match cond {
        IntCond::Eq => Cond::E,
        IntCond::Ne => Cond::Ne,
        IntCond::Lt => Cond::L,
        IntCond::Le => Cond::Le,
        IntCond::Gt => Cond::G,
        IntCond::Ge => Cond::Ge,
    }
}
