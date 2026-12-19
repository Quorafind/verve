//! `AArch64` implementation of [`MacroAssembler`] and AAPCS64 register role assignments.

use boa_jit_abi::{
    BIGINT_TAG, BOOLEAN_TAG, CELL_ALIGN, HEAP_STRING_TAG, HOLE_BITS, INT32_TAG, NULL_BITS,
    OBJECT_TAG, POINTER_MASK, RuntimeFn, STRING_TAG, SYMBOL_TAG, UNDEFINED_BITS, ValueTag,
    jit_context_offsets,
};

use crate::aarch64::{
    AArch64, Cond, Extend, Gpr, Mem, PairMode, encode_logical_imm, mov_imm64_insn_count,
    try_encode_add_sub_imm,
};
use crate::{AsmError, Assembler, Label};

use super::x64::align_frame_bytes;
use super::{BaseMem, BlindingMode, IntCond, MacroAssembler, RegRoles, TagCond};

const IP0: Gpr = Gpr::X16;

const TAG_SHIFT: u8 = 48;
const INT32_TAG_HI: u16 = tag_hi_u16(INT32_TAG);
const HEAP_STRING_TAG_HI: u16 = tag_hi_u16(HEAP_STRING_TAG);
const TAGGED_HI_SPAN: u32 = (tag_hi_u16(BIGINT_TAG) - tag_hi_u16(INT32_TAG)) as u32;

const CURSOR_OFFSET: i32 = offset_to_i32(jit_context_offsets::CURSOR);
const LIMIT_OFFSET: i32 = offset_to_i32(jit_context_offsets::LIMIT);
const SIDE_TABLE_BASE_OFFSET: i32 = offset_to_i32(jit_context_offsets::SIDE_TABLE_BASE);
const RUNTIME_TABLE_OFFSET: i32 = offset_to_i32(jit_context_offsets::RUNTIME_TABLE);

const fn tag_hi_u16(tag: u64) -> u16 {
    #[allow(clippy::cast_possible_truncation)]
    {
        (tag >> TAG_SHIFT) as u16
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
    assert!(TAGGED_HI_SPAN <= 0xFFF);
    assert!(encode_logical_imm(true, OBJECT_TAG).is_some());
    assert!(encode_logical_imm(true, POINTER_MASK).is_some());
    assert!(CELL_ALIGN.is_power_of_two());
    assert!(RuntimeFn::COUNT * size_of::<usize>() <= i32::MAX as usize);
};

/// Returns the exact machine-code byte length emitted by
/// [`AArch64MacroAssembler::emit_fixed_prologue`] for a stack frame of `frame_bytes` bytes.
///
/// # Panics
///
/// Panics if `frame_bytes` exceeds the maximum 16-byte-aligned frame size.
#[must_use]
pub const fn aarch64_fixed_prologue_size(frame_bytes: u32) -> u8 {
    let alloc = align_frame_bytes(frame_bytes);
    // `stp x29, x30, [sp, #-16]!` (4B) + `mov x29, sp` (4B).
    let base: usize = 8;
    let extra = if alloc == 0 {
        0
    } else if try_encode_add_sub_imm(alloc).is_some() {
        4
    } else {
        // `mov_imm64(IP0, alloc)` + `sub sp, sp, IP0, uxtx`.
        mov_imm64_insn_count(alloc as u64) * 4 + 4
    };
    #[allow(clippy::cast_possible_truncation)]
    {
        (base + extra) as u8
    }
}

/// Canonical `AArch64` (AAPCS64) register role constants for Boa JIT v2.
///
/// Registers `X16` (`IP0`) and `X17` (`IP1`) are reserved as internal macro-assembler
/// temporaries for large immediates and out-of-range memory displacements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AArch64Regs;

impl AArch64Regs {
    /// Frame pointer register (`X29`, callee-saved).
    pub const FP: Gpr = Gpr::X29;
    /// Link register (`X30`).
    pub const LR: Gpr = Gpr::X30;
    /// Active [`boa_jit_abi::JitContext`] pointer (`X19`, callee-saved).
    pub const JCX: Gpr = Gpr::X19;
    /// Primary accumulator and AAPCS64 return register (`X0`).
    pub const ACC: Gpr = Gpr::X0;

    /// Caller-saved scratch register 0 (`X9`).
    pub const S0: Gpr = Gpr::X9;
    /// Caller-saved scratch register 1 (`X10`).
    pub const S1: Gpr = Gpr::X10;
    /// Caller-saved scratch register 2 (`X11`).
    pub const S2: Gpr = Gpr::X11;
    /// Caller-saved scratch register 3 (`X12`).
    pub const S3: Gpr = Gpr::X12;

    /// First AAPCS64 argument register (`X0`).
    pub const ARG0: Gpr = Gpr::X0;
    /// Second AAPCS64 argument register (`X1`).
    pub const ARG1: Gpr = Gpr::X1;
    /// Third AAPCS64 argument register (`X2`).
    pub const ARG2: Gpr = Gpr::X2;
    /// Fourth AAPCS64 argument register (`X3`).
    pub const ARG3: Gpr = Gpr::X3;

    /// AAPCS64 integer argument registers (`X0`..`X3`).
    pub const ARGS: [Gpr; 4] = [Self::ARG0, Self::ARG1, Self::ARG2, Self::ARG3];

    /// Bundled [`RegRoles`] table for `AArch64`.
    pub const ROLES: RegRoles<Gpr> = RegRoles {
        fp: Self::FP,
        jcx: Self::JCX,
        acc: Self::ACC,
        scratch: [Self::S0, Self::S1, Self::S2, Self::S3],
        args: Self::ARGS,
    };
}

/// `AArch64` [`MacroAssembler`] backed by [`Assembler<AArch64>`].
#[derive(Debug, Default)]
pub struct AArch64MacroAssembler {
    asm: Assembler<AArch64>,
    blinding: BlindingMode,
}

impl AArch64MacroAssembler {
    /// Creates a new `AArch64` macro-assembler with constant blinding disabled.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_blinding(BlindingMode::Disabled)
    }

    /// Creates a new `AArch64` macro-assembler with the specified [`BlindingMode`].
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

    /// Returns a shared reference to the underlying [`Assembler<AArch64>`].
    #[must_use]
    pub const fn asm(&self) -> &Assembler<AArch64> {
        &self.asm
    }

    /// Returns a mutable reference to the underlying [`Assembler<AArch64>`].
    #[must_use]
    pub const fn asm_mut(&mut self) -> &mut Assembler<AArch64> {
        &mut self.asm
    }

    /// Finalizes label fixups and returns the emitted `AArch64` machine code.
    ///
    /// # Errors
    ///
    /// Propagates any [`AsmError`] reported by [`Assembler::finish`].
    pub fn finish(self) -> Result<Vec<u8>, AsmError> {
        self.asm.finish()
    }

    fn emit_sp_adjust(&mut self, is_sub: bool, bytes: u32) {
        if bytes == 0 {
            return;
        }
        if try_encode_add_sub_imm(bytes).is_some() {
            if is_sub {
                self.asm.sub_imm(Gpr::Sp, Gpr::Sp, bytes);
            } else {
                self.asm.add_imm(Gpr::Sp, Gpr::Sp, bytes);
            }
        } else {
            self.asm.mov_imm64(IP0, u64::from(bytes));
            if is_sub {
                self.asm.sub_ext(Gpr::Sp, Gpr::Sp, IP0, Extend::Uxtx, 0);
            } else {
                self.asm.add_ext(Gpr::Sp, Gpr::Sp, IP0, Extend::Uxtx, 0);
            }
        }
    }

    /// Resolves `mem` to a directly encodable [`Mem`], materializing out-of-range offsets
    /// into [`IP0`] (`X16`) so callers can pass arbitrary `i32` displacements.
    fn materialize_mem(&mut self, mem: BaseMem<Gpr>, size_log2: u32) -> Mem {
        let align = 1_i32 << size_log2;
        let offset = mem.disp;
        if (offset >= 0 && (offset & (align - 1)) == 0 && (offset >> size_log2) < 4096)
            || (-256..=255).contains(&offset)
        {
            return Mem::disp(mem.base, offset);
        }

        assert!(
            mem.base != IP0,
            "BaseMem with out-of-range offset cannot use reserved temporary X16 as base"
        );
        if offset > 0 && try_encode_add_sub_imm(offset.cast_unsigned()).is_some() {
            self.asm.add_imm(IP0, mem.base, offset.cast_unsigned());
        } else if offset < 0 && try_encode_add_sub_imm(offset.unsigned_abs()).is_some() {
            self.asm.sub_imm(IP0, mem.base, offset.unsigned_abs());
        } else {
            self.asm.mov_imm64(IP0, i64::from(offset).cast_unsigned());
            if mem.base.is_sp() {
                self.asm.add_ext(IP0, Gpr::Sp, IP0, Extend::Uxtx, 0);
            } else {
                self.asm.add_reg(IP0, mem.base, IP0);
            }
        }
        Mem::base(IP0)
    }

    fn emit_tag_hi_branch(
        &mut self,
        v: Gpr,
        tag_bits: u64,
        cond: TagCond,
        scratch: Gpr,
        target: Label,
    ) {
        self.asm.lsr_imm(scratch, v, TAG_SHIFT);
        self.asm.movz32(IP0, tag_hi_u16(tag_bits), 0);
        self.asm.cmp32_reg(scratch, IP0);
        self.asm.b_cond(tag_cond_eq(cond), target);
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
        self.asm.mov_imm64(scratch, bits);
        self.asm.cmp_reg(v, scratch);
        self.asm.b_cond(tag_cond_eq(cond), target);
    }
}

impl MacroAssembler for AArch64MacroAssembler {
    type Arch = AArch64;
    const REGS: RegRoles<Gpr> = AArch64Regs::ROLES;

    fn new_label(&mut self) -> Label {
        self.asm.new_label()
    }

    fn bind(&mut self, label: Label) -> Result<(), AsmError> {
        self.asm.bind(label)
    }

    fn jump(&mut self, target: Label) {
        self.asm.b(target);
    }

    fn ret(&mut self) {
        self.asm.ret();
    }

    fn emit_fixed_prologue(&mut self, frame_bytes: u32) {
        let alloc = align_frame_bytes(frame_bytes);
        self.asm
            .stp(Gpr::X29, Gpr::X30, Gpr::Sp, -16, PairMode::PreIndex);
        self.asm.mov_rr(Gpr::X29, Gpr::Sp);
        self.emit_sp_adjust(true, alloc);
    }

    fn emit_fixed_epilogue(&mut self, frame_bytes: u32) {
        let alloc = align_frame_bytes(frame_bytes);
        self.emit_sp_adjust(false, alloc);
        self.asm
            .ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
        self.asm.ret();
    }

    fn load64(&mut self, dst: Gpr, src: BaseMem<Gpr>) {
        let mem = self.materialize_mem(src, 3);
        self.asm.ldr(dst, mem);
    }

    fn store64(&mut self, dst: BaseMem<Gpr>, src: Gpr) {
        assert!(
            src != IP0,
            "store64 cannot store reserved temporary X16 across address materialization"
        );
        let mem = self.materialize_mem(dst, 3);
        self.asm.str(src, mem);
    }

    fn load32(&mut self, dst: Gpr, src: BaseMem<Gpr>) {
        let mem = self.materialize_mem(src, 2);
        self.asm.ldr32(dst, mem);
    }

    fn store32(&mut self, dst: BaseMem<Gpr>, src: Gpr) {
        assert!(
            src != IP0,
            "store32 cannot store reserved temporary X16 across address materialization"
        );
        let mem = self.materialize_mem(dst, 2);
        self.asm.str32(src, mem);
    }

    fn move_reg(&mut self, dst: Gpr, src: Gpr) {
        if dst != src {
            self.asm.mov_rr(dst, src);
        }
    }

    fn load_imm64(&mut self, dst: Gpr, imm: u64) {
        match self.blinding {
            BlindingMode::Disabled => self.asm.mov_imm64(dst, imm),
            BlindingMode::Enabled { key } => {
                assert!(
                    dst != IP0,
                    "blinded load_imm64 cannot target reserved temporary X16"
                );
                self.asm.mov_imm64(dst, imm ^ key);
                self.asm.mov_imm64(IP0, key);
                self.asm.eor_reg(dst, dst, IP0);
            }
        }
    }

    fn load_imm32(&mut self, dst: Gpr, imm: u32) {
        match self.blinding {
            BlindingMode::Disabled => self.asm.mov_imm32(dst, imm),
            BlindingMode::Enabled { key } => {
                assert!(
                    dst != IP0,
                    "blinded load_imm32 cannot target reserved temporary X16"
                );
                #[allow(clippy::cast_possible_truncation)]
                let k = key as u32;
                self.asm.mov_imm32(dst, imm ^ k);
                self.asm.mov_imm32(IP0, k);
                self.asm.eor32_reg(dst, dst, IP0);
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
        self.asm.lsr_imm(scratch, v, TAG_SHIFT);
        self.asm.movz32(IP0, HEAP_STRING_TAG_HI, 0);
        self.asm.cmp32_reg(scratch, IP0);
        match cond {
            TagCond::Equal => {
                let not_double = self.asm.new_label();
                self.asm.b_cond(Cond::Eq, not_double);
                self.asm.movz32(IP0, INT32_TAG_HI, 0);
                self.asm.sub32_reg(scratch, scratch, IP0);
                self.asm.cmp32_imm(scratch, TAGGED_HI_SPAN);
                self.asm.b_cond(Cond::Hi, target);
                let _ = self.asm.bind(not_double);
            }
            TagCond::NotEqual => {
                self.asm.b_cond(Cond::Eq, target);
                self.asm.movz32(IP0, INT32_TAG_HI, 0);
                self.asm.sub32_reg(scratch, scratch, IP0);
                self.asm.cmp32_imm(scratch, TAGGED_HI_SPAN);
                self.asm.b_cond(Cond::Ls, target);
            }
        }
    }

    fn box_int32(&mut self, dst: Gpr, src: Gpr) {
        self.asm.mov32_rr(dst, src);
        self.asm.movk(dst, INT32_TAG_HI, 3);
    }

    fn unbox_int32(&mut self, dst: Gpr, src: Gpr) {
        self.asm.mov32_rr(dst, src);
    }

    fn box_object(&mut self, dst: Gpr, src: Gpr, _scratch: Gpr) {
        self.asm.orr_imm(dst, src, OBJECT_TAG);
    }

    fn unbox_pointer(&mut self, dst: Gpr, src: Gpr, _scratch: Gpr) {
        self.asm.and_imm(dst, src, POINTER_MASK);
    }

    fn add32_overflow(&mut self, dst: Gpr, a: Gpr, b: Gpr, on_overflow: Label) {
        self.asm.adds32_reg(dst, a, b);
        self.asm.b_cond(Cond::Vs, on_overflow);
    }

    fn sub32_overflow(&mut self, dst: Gpr, a: Gpr, b: Gpr, on_overflow: Label) {
        assert!(
            dst != b || dst == a,
            "sub32_overflow: dst cannot alias b unless dst == a"
        );
        self.asm.subs32_reg(dst, a, b);
        self.asm.b_cond(Cond::Vs, on_overflow);
    }

    fn branch_int32(&mut self, lhs: Gpr, rhs: Gpr, cond: IntCond, target: Label) {
        self.asm.cmp32_reg(lhs, rhs);
        self.asm.b_cond(int_cond_to_a64(cond), target);
    }

    fn call_runtime(&mut self, jcx: Gpr, f: RuntimeFn, scratch: Gpr) {
        let entry_offset = offset_to_i32(f.table_byte_offset());
        self.load64(scratch, BaseMem::disp(jcx, RUNTIME_TABLE_OFFSET));
        self.load64(scratch, BaseMem::disp(scratch, entry_offset));
        self.asm.blr(scratch);
    }

    fn bump_alloc(&mut self, jcx: Gpr, size: u32, dst: Gpr, scratch: Gpr, slow: Label) {
        assert!(
            dst != jcx && scratch != jcx && dst != scratch,
            "bump_alloc requires distinct jcx, dst, and scratch registers"
        );
        let aligned = align_cell_size(size);
        self.load64(dst, BaseMem::disp(jcx, CURSOR_OFFSET));
        if let Ok(aligned_u32) = u32::try_from(aligned)
            && try_encode_add_sub_imm(aligned_u32).is_some()
        {
            self.asm.adds_imm(scratch, dst, aligned_u32);
        } else {
            self.asm.mov_imm64(scratch, aligned);
            self.asm.adds_reg(scratch, dst, scratch);
        }
        // Carry set (`C == 1`) signals unsigned 64-bit wrap-around on `ADDS`.
        self.asm.b_cond(Cond::Cs, slow);
        self.load64(IP0, BaseMem::disp(jcx, LIMIT_OFFSET));
        self.asm.cmp_reg(scratch, IP0);
        self.asm.b_cond(Cond::Hi, slow);
        self.store64(BaseMem::disp(jcx, CURSOR_OFFSET), scratch);
    }

    fn write_barrier(&mut self, jcx: Gpr, owner: Gpr, value: Gpr, scratch: Gpr) {
        assert!(
            scratch != AArch64Regs::ARG0
                && scratch != AArch64Regs::ARG1
                && scratch != AArch64Regs::ARG2,
            "write_barrier requires scratch disjoint from ARG0..ARG2"
        );
        let done = self.new_label();
        self.load64(scratch, BaseMem::disp(jcx, SIDE_TABLE_BASE_OFFSET));
        self.asm.cbz(scratch, done);

        // Stage `(jcx, owner, value)` through a 32-byte (16-byte-aligned) stack slot to
        // resolve arbitrary aliasing with `X0..X2` while keeping `SP` aligned for `BLR`.
        self.asm.stp(jcx, owner, Gpr::Sp, -32, PairMode::PreIndex);
        self.asm.str(value, Mem::disp(Gpr::Sp, 16));
        self.asm.ldr(AArch64Regs::ARG2, Mem::disp(Gpr::Sp, 16));
        self.asm.ldp(
            AArch64Regs::ARG0,
            AArch64Regs::ARG1,
            Gpr::Sp,
            32,
            PairMode::PostIndex,
        );
        self.call_runtime(AArch64Regs::ARG0, RuntimeFn::WriteBarrier, scratch);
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
        TagCond::Equal => Cond::Eq,
        TagCond::NotEqual => Cond::Ne,
    }
}

const fn int_cond_to_a64(cond: IntCond) -> Cond {
    match cond {
        IntCond::Eq => Cond::Eq,
        IntCond::Ne => Cond::Ne,
        IntCond::Lt => Cond::Lt,
        IntCond::Le => Cond::Le,
        IntCond::Gt => Cond::Gt,
        IntCond::Ge => Cond::Ge,
    }
}
