//! Portable macro-assembler interface and target-specific implementations.
//!
//! Baseline templates and `CacheIR` stub compilers emit architecture-neutral code
//! against [`MacroAssembler`] via static monomorphization (`fn emit<M: MacroAssembler>`)
//! without trait objects or `unsafe` code.

#![forbid(unsafe_code)]

pub mod aarch64;
pub mod x64;

#[cfg(test)]
pub(crate) mod tests;

use boa_jit_abi::{RuntimeFn, ValueTag};

use crate::{Arch, AsmError, Label};

pub use aarch64::{AArch64MacroAssembler, AArch64Regs, aarch64_fixed_prologue_size};
pub use x64::{X64MacroAssembler, X64Regs, align_frame_bytes, fixed_prologue_size};

/// General-purpose register type for a [`MacroAssembler`] backend.
pub type GprOf<M> = <<M as MacroAssembler>::Arch as Arch>::Gpr;

/// Floating-point register type for a [`MacroAssembler`] backend.
pub type FprOf<M> = <<M as MacroAssembler>::Arch as Arch>::Fpr;

/// Portable base-plus-displacement memory operand `[base + disp]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BaseMem<R> {
    /// Base general-purpose register holding the frame, context, or object address.
    pub base: R,
    /// Signed 32-bit byte offset relative to `base`.
    pub disp: i32,
}

impl<R> BaseMem<R> {
    /// Creates an indirect memory operand `[base]` with zero displacement.
    #[must_use]
    pub const fn base(base: R) -> Self {
        Self { base, disp: 0 }
    }

    /// Creates a base-plus-displacement memory operand `[base + disp]`.
    #[must_use]
    pub const fn disp(base: R, disp: i32) -> Self {
        Self { base, disp }
    }
}

/// Polarity of a NaN-boxing tag test branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TagCond {
    /// Branch when the value matches the tested tag.
    Equal,
    /// Branch when the value does not match the tested tag.
    NotEqual,
}

/// Signed 32-bit integer comparison condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntCond {
    /// Equal (`lhs == rhs`).
    Eq,
    /// Not equal (`lhs != rhs`).
    Ne,
    /// Signed less than (`lhs < rhs`).
    Lt,
    /// Signed less than or equal (`lhs <= rhs`).
    Le,
    /// Signed greater than (`lhs > rhs`).
    Gt,
    /// Signed greater than or equal (`lhs >= rhs`).
    Ge,
}

/// Constant-blinding policy for program-supplied immediates.
///
/// When enabled, [`MacroAssembler::load_imm64`] and [`MacroAssembler::load_imm32`]
/// XOR-mask immediates with `key` in the machine-code stream and unmask them at runtime.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BlindingMode {
    /// Emit immediates directly without masking (trusted code).
    #[default]
    Disabled,
    /// Mask immediates with `key` in the instruction stream and unmask at runtime.
    Enabled {
        /// Per-compilation random 64-bit blinding key.
        key: u64,
    },
}

/// Architecture-independent logical register assignments for JIT code emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegRoles<R> {
    /// Frame pointer register (callee-saved).
    pub fp: R,
    /// Active [`boa_jit_abi::JitContext`] pointer register (callee-saved).
    pub jcx: R,
    /// Primary accumulator and C ABI return-value register.
    pub acc: R,
    /// Caller-saved scratch registers `S0..S3`.
    pub scratch: [R; 4],
    /// Platform C ABI argument registers `ARG0..ARG3`.
    pub args: [R; 4],
}

/// Portable macro-assembler trait shared across baseline templates and inline-cache stubs.
pub trait MacroAssembler {
    /// Underlying target architecture marker and register definitions.
    type Arch: Arch;

    /// Canonical logical register roles for this backend and host ABI.
    const REGS: RegRoles<GprOf<Self>>;

    /// Allocates a new unbound [`Label`].
    #[must_use]
    fn new_label(&mut self) -> Label;

    /// Binds `label` to the current code offset and patches forward jumps.
    ///
    /// # Errors
    ///
    /// Returns [`AsmError`] if `label` is invalid, already bound, or out of branch range.
    fn bind(&mut self, label: Label) -> Result<(), AsmError>;

    /// Emits an unconditional jump to `target`.
    fn jump(&mut self, target: Label);

    /// Emits a near return instruction.
    fn ret(&mut self);

    /// Emits the fixed T1 frame-pointer prologue reserving `frame_bytes` (16-byte aligned).
    fn emit_fixed_prologue(&mut self, frame_bytes: u32);

    /// Emits the matching fixed T1 epilogue releasing `frame_bytes` and returning.
    fn emit_fixed_epilogue(&mut self, frame_bytes: u32);

    /// Loads a 64-bit value from `src` into `dst`.
    fn load64(&mut self, dst: GprOf<Self>, src: BaseMem<GprOf<Self>>);

    /// Stores the 64-bit value in `src` to `dst`.
    fn store64(&mut self, dst: BaseMem<GprOf<Self>>, src: GprOf<Self>);

    /// Loads a 32-bit value from `src` into `dst`, zero-extending to 64 bits.
    fn load32(&mut self, dst: GprOf<Self>, src: BaseMem<GprOf<Self>>);

    /// Stores the low 32 bits of `src` to `dst`.
    fn store32(&mut self, dst: BaseMem<GprOf<Self>>, src: GprOf<Self>);

    /// Copies the 64-bit value in `src` into `dst` (elided when `dst == src`).
    fn move_reg(&mut self, dst: GprOf<Self>, src: GprOf<Self>);

    /// Loads a 64-bit immediate into `dst`, honoring the active [`BlindingMode`].
    fn load_imm64(&mut self, dst: GprOf<Self>, imm: u64);

    /// Loads a zero-extended 32-bit immediate into `dst`, honoring the active [`BlindingMode`].
    fn load_imm32(&mut self, dst: GprOf<Self>, imm: u32);

    /// Branches to `target` according to whether the NaN-boxed value in `v` has `tag`.
    fn branch_tag(
        &mut self,
        v: GprOf<Self>,
        tag: ValueTag,
        cond: TagCond,
        scratch: GprOf<Self>,
        target: Label,
    );

    /// Branches to `target` according to whether the canonical NaN-boxed value in `v` is an `f64`.
    fn branch_is_double(
        &mut self,
        v: GprOf<Self>,
        cond: TagCond,
        scratch: GprOf<Self>,
        target: Label,
    );

    /// Boxes the low 32-bit signed integer in `src` as a NaN-boxed [`ValueTag::Int32`] in `dst`.
    fn box_int32(&mut self, dst: GprOf<Self>, src: GprOf<Self>);

    /// Extracts the low 32-bit signed integer payload from `src` into `dst` (zero-extended).
    fn unbox_int32(&mut self, dst: GprOf<Self>, src: GprOf<Self>);

    /// Tags the 48-bit heap object address in `src` with [`boa_jit_abi::OBJECT_TAG`] into `dst`.
    fn box_object(&mut self, dst: GprOf<Self>, src: GprOf<Self>, scratch: GprOf<Self>);

    /// Strips the upper 16 NaN-boxing tag bits from `src` into `dst` using [`boa_jit_abi::POINTER_MASK`].
    fn unbox_pointer(&mut self, dst: GprOf<Self>, src: GprOf<Self>, scratch: GprOf<Self>);

    /// Computes signed 32-bit `dst = a + b` and branches to `on_overflow` on signed overflow.
    fn add32_overflow(
        &mut self,
        dst: GprOf<Self>,
        a: GprOf<Self>,
        b: GprOf<Self>,
        on_overflow: Label,
    );

    /// Computes signed 32-bit `dst = a - b` and branches to `on_overflow` on signed overflow.
    ///
    /// `dst` may alias `a` (or `a == b`), but must not alias `b` alone.
    fn sub32_overflow(
        &mut self,
        dst: GprOf<Self>,
        a: GprOf<Self>,
        b: GprOf<Self>,
        on_overflow: Label,
    );

    /// Compares signed 32-bit integers `lhs` and `rhs` and branches to `target` if `cond` holds.
    fn branch_int32(&mut self, lhs: GprOf<Self>, rhs: GprOf<Self>, cond: IntCond, target: Label);

    /// Calls runtime helper `f` via `[jcx + RUNTIME_TABLE]`, preserving platform C ABI stack rules.
    ///
    /// Callers must maintain 16-byte stack alignment prior to this call and pass a caller-saved
    /// `scratch` disjoint from live argument registers.
    fn call_runtime(&mut self, jcx: GprOf<Self>, f: RuntimeFn, scratch: GprOf<Self>);

    /// Inline bump allocation of `size` bytes (rounded up to [`boa_jit_abi::CELL_ALIGN`]).
    ///
    /// Writes the allocated pointer into `dst` and advances `JitContext::bump.cursor`, or
    /// branches to `slow` without modifying `cursor` on overflow.
    fn bump_alloc(
        &mut self,
        jcx: GprOf<Self>,
        size: u32,
        dst: GprOf<Self>,
        scratch: GprOf<Self>,
        slow: Label,
    );

    /// Generational write-barrier hook for storing `value` into `owner`.
    ///
    /// Skips when `JitContext::side_table_base == 0`; otherwise calls [`RuntimeFn::WriteBarrier`].
    fn write_barrier(
        &mut self,
        jcx: GprOf<Self>,
        owner: GprOf<Self>,
        value: GprOf<Self>,
        scratch: GprOf<Self>,
    );
}
