//! Architecture-neutral types, constants, and offset helpers shared across T1 baseline frontend
//! and native backends.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_jit_abi::{
    BOOLEAN_TAG, FEEDBACK_SLOT_BITS_OFFSET, FEEDBACK_SLOT_SIZE, FEEDBACK_SLOT_STRONG_OFFSET,
    FEEDBACK_VECTOR_BUDGET_OFFSET, FEEDBACK_VECTOR_SLOTS_OFFSET, HEAP_STRING_TAG, INT32_TAG,
    OBJECT_TAG, ObjectFlags, STRING_TAG,
};
use boa_masm::AsmError;
use boa_masm::Label;
use boa_masm::exec::ExecError;

use boa_core::vm::opcode::{IndexOperand, RegisterOperand};

use super::trampoline::T1RuntimeCtx;

/// Maximum single-function register count compiled by T1 (`i32` byte-displacement safety).
pub(crate) const MAX_T1_REGISTERS: u32 = 1 << 20;

/// Upper 16-bit tag constants for NaN-boxed `RawValue` discrimination.
pub(crate) const INT32_TAG_HI: u16 = (INT32_TAG >> 48) as u16;
pub(crate) const BOOL_TAG_HI: u16 = (BOOLEAN_TAG >> 48) as u16;
pub(crate) const OBJ_TAG_HI: u16 = (OBJECT_TAG >> 48) as u16;
pub(crate) const HEAP_STRING_TAG_HI: u16 = (HEAP_STRING_TAG >> 48) as u16;
pub(crate) const STRING_TAG_HI: u16 = (STRING_TAG >> 48) as u16;

/// Upper 16-bit tag of the first external reference-counted leaf (`STRING_TAG = 0x7FFD`).
/// Tags `0x7FFD` (String), `0x7FFE` (Symbol), and `0x7FFF` (`BigInt`) satisfy `(hi - 0x7FFD) <= 2`.
pub(crate) const EXTERNAL_RC_TAG_BASE: u16 = 0x7FFD;
pub(crate) const EXTERNAL_RC_TAG_SPAN: u32 = 2;

/// `0x7FF9..=0x7FFF` are the 7 non-float NaN-boxing tag upper-16-bit prefixes.
pub(crate) const NON_FLOAT_TAG_BASE: u16 = INT32_TAG_HI;
pub(crate) const NON_FLOAT_TAG_SPAN: u32 = 6;

/// `0x7FFA..=0x7FFF` are the 6 non-numeric NaN-boxing tag upper-16-bit prefixes (excluding `Int32`).
pub(crate) const NON_NUMBER_TAG_BASE: u16 = 0x7FFA;
pub(crate) const NON_NUMBER_TAG_SPAN: u32 = 5;

/// Byte offset of `FeedbackVector::budget`.
pub(crate) const BUDGET_OFFSET: i32 = FEEDBACK_VECTOR_BUDGET_OFFSET as i32;

/// Object flag masks checked by inline `CacheIR` store stubs.
pub(crate) const PROTO_OR_WATCHED_MASK: u32 =
    ObjectFlags::IS_PROTOTYPE.bits() | ObjectFlags::WATCHED.bits();
pub(crate) const STORE_DENSE_FORBIDDEN_FLAGS: u32 =
    ObjectFlags::NOT_EXTENSIBLE.bits() | PROTO_OR_WATCHED_MASK;

/// Signature of T1 runtime helper functions invoked from generated machine code.
pub(crate) type RuntimeHelperFn = extern "C" fn(*mut T1RuntimeCtx, u32, u32) -> u32;

/// Compiled machine code buffer and `(bytecode_pc, native_offset)` table.
pub(crate) type CompiledBody = (Vec<u8>, Box<[(u32, u32)]>);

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

/// Binary arithmetic operation emitted inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

/// Binary bitwise operation emitted inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BitOp {
    And,
    Or,
    Xor,
    Shl,
    Sar,
    Shr,
}

/// Unary integer/boolean operation emitted inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnaryIntOp {
    Neg,
    BitNot,
    LogicalNot,
}

/// Relational or equality comparison emitted inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    StrictEq,
    StrictNe,
}

/// Nullish jump condition for `JumpIfNotUndefined`, `JumpIfNullOrUndefined`, and `Coalesce`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NullishJumpKind {
    NotUndefined,
    NullOrUndefined,
    NotNullOrUndefined,
}

/// Operand bundle for inline binary arithmetic, bitwise, or comparison templates.
#[derive(Clone, Copy)]
pub(crate) struct BinOpSite {
    pub(crate) dst: RegisterOperand,
    pub(crate) lhs: RegisterOperand,
    pub(crate) rhs: RegisterOperand,
    pub(crate) fb_off: Option<i32>,
    pub(crate) done: Label,
    pub(crate) slow: Label,
}

/// Operand bundle for fused relational comparison + conditional branch templates.
#[derive(Clone, Copy)]
pub(crate) struct CmpJumpSite {
    pub(crate) target: Label,
    pub(crate) lhs: RegisterOperand,
    pub(crate) rhs: RegisterOperand,
    pub(crate) fb_off: Option<i32>,
    pub(crate) done: Label,
    pub(crate) slow: Label,
}

/// Register operands forwarded to a compiled `CacheIR` IC stub.
#[derive(Clone, Copy)]
pub(crate) enum IcSiteArgs {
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

/// Operand bundle for inline IC dispatch site emission.
#[derive(Clone, Copy)]
pub(crate) struct IcSite {
    pub(crate) args: IcSiteArgs,
    pub(crate) dst: Option<RegisterOperand>,
    pub(crate) same_check: Option<(RegisterOperand, RegisterOperand)>,
    pub(crate) slot_disp: i32,
    pub(crate) done: Label,
    pub(crate) slow: Label,
}

/// Computes the byte offset of `FeedbackSlotEntry::bits` inside `FeedbackVector`.
#[inline]
pub(crate) fn fb_bits_offset(slot: IndexOperand) -> Option<i32> {
    let idx = u32::from(slot) as usize;
    let off = FEEDBACK_VECTOR_SLOTS_OFFSET
        .checked_add(idx.checked_mul(FEEDBACK_SLOT_SIZE)?)?
        .checked_add(FEEDBACK_SLOT_BITS_OFFSET)?;
    i32::try_from(off).ok()
}

/// Computes the byte offset of `FeedbackSlotEntry::strong` inside `FeedbackVector`.
#[inline]
pub(crate) fn ic_slot_strong_disp(slot: IndexOperand) -> Option<i32> {
    let off = usize::from(slot)
        .checked_mul(FEEDBACK_SLOT_SIZE)?
        .checked_add(FEEDBACK_VECTOR_SLOTS_OFFSET + FEEDBACK_SLOT_STRONG_OFFSET)?;
    i32::try_from(off).ok()
}
