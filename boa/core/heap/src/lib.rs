//! Immix-style garbage collected heap and cell runtime for Boa JIT v2.
//!
//! Implements the J1 non-moving core heap with `ImmixSpace`, `LargeSpace`, `PermSpace`,
//! iterative mark-sweep collection, ephemerons, weak slots, finalizers, and `Heap::verify`.
//! All `unsafe` code is encapsulated inside [`raw`].

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod gc;
mod immix;
mod large;
mod perm;
mod raw;
mod stats;
mod verify;

#[cfg(test)]
mod tests;

pub use boa_jit_abi::{Bump, CELL_ALIGN, RawValue};
pub use gc::{CellSpace, FinalizationToken, Heap, Visitor};
pub use immix::BlockSideTable;
pub use raw::{
    BITMAP_WORDS, BLOCK_MASK, BLOCK_SIZE, CellHeader, CellKind, CellPtr, CellRef, CellShape,
    LARGE_THRESHOLD, LINE_SIZE, LINES_PER_BLOCK, SizeRule, WeakSlot, WeakSlotRef, align_up,
};
pub use stats::{DEFAULT_GC_THRESHOLD_BYTES, DEFAULT_MAX_POOLED_BLOCKS, HeapConfig, HeapStats};
pub use verify::VerifyError;
