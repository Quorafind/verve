//! Monotonic runtime feedback infrastructure: [`FeedbackMetadata`], [`FeedbackCell`], and
//! [`FeedbackVector`] (JIT v2 Phase J5-1).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
#![allow(clippy::inline_always)]

mod metadata;
mod vector;

use boa_heap::{CellPtr, RawValue};
use boa_jit_abi::{ValueTag, compare_bits, type_bits};

pub use metadata::{FeedbackMetadata, FeedbackMetadataBuilder};
pub(crate) use vector::{FEEDBACK_CELL_KIND, FEEDBACK_VECTOR_KIND};
pub use vector::{FeedbackCell, FeedbackVector};

/// Classifies a NaN-boxed [`RawValue`] into a single [`type_bits`] bit for binary arithmetic.
#[inline(always)]
#[must_use]
pub const fn classify_binary_raw(raw: RawValue) -> u8 {
    match raw.tag() {
        ValueTag::Int32 => type_bits::INT32,
        ValueTag::Float64 => type_bits::DOUBLE,
        ValueTag::String | ValueTag::HeapString => type_bits::STRING,
        ValueTag::BigInt => type_bits::BIGINT,
        ValueTag::Bool
        | ValueTag::Null
        | ValueTag::Undefined
        | ValueTag::Hole
        | ValueTag::Object
        | ValueTag::Symbol => type_bits::OTHER,
    }
}

/// Classifies a NaN-boxed [`RawValue`] into a single [`compare_bits`] bit for comparisons.
#[inline(always)]
#[must_use]
pub const fn classify_compare_raw(raw: RawValue) -> u8 {
    match raw.tag() {
        ValueTag::Int32 => compare_bits::INT32,
        ValueTag::Float64 => compare_bits::NUMBER,
        ValueTag::String | ValueTag::HeapString => compare_bits::STRING,
        ValueTag::Symbol => compare_bits::SYMBOL,
        ValueTag::Object => compare_bits::RECEIVER,
        ValueTag::Null | ValueTag::Undefined => compare_bits::NULLISH,
        ValueTag::Bool | ValueTag::BigInt | ValueTag::Hole => compare_bits::OTHER,
    }
}

/// Records pre-classified operand type bits and output type feedback for a binary operation.
/// Sets [`type_bits::INT32_OVERFLOWED`] when both inputs are `Int32` and the result promotes to
/// `Float64`.
#[inline(always)]
pub fn record_binary_bits_with_out(
    fb: CellPtr,
    slot: u32,
    lhs_bit: u8,
    rhs_bit: u8,
    out: RawValue,
) {
    let out_bit = classify_binary_raw(out);
    let mut bits = lhs_bit | rhs_bit | out_bit;
    if lhs_bit == type_bits::INT32 && rhs_bit == type_bits::INT32 && out_bit == type_bits::DOUBLE {
        bits |= type_bits::INT32_OVERFLOWED;
    }
    FeedbackVector::or_slot_bits(fb, slot, bits);
}

/// Records operand type feedback for a relational or equality comparison.
#[inline(always)]
pub fn record_compare_feedback(fb: CellPtr, slot: u32, lhs: RawValue, rhs: RawValue) {
    let bits = classify_compare_raw(lhs) | classify_compare_raw(rhs);
    FeedbackVector::or_slot_bits(fb, slot, bits);
}
