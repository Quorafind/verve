//! Immix-style garbage collected heap, compile-time safe handles, and cell runtime for Boa JIT v2.
//!
//! Implements `ImmixSpace`, `LargeSpace`, `PermSpace`, four handle families
//! (`NoGc`/`Gc`/`Value`, `Scope`/`Local`/`LocalValue`, `GlobalTable`/`Global`/`GlobalValue`,
//! `Member`/`HeapValue`/`WeakMember`), iterative mark-evacuate-sweep sticky-generational
//! collection with forwarding pointers and [`PinGuard`] pinning, ephemerons, weak slots,
//! finalizers, `Trace` derive, and `Heap::verify`. All `unsafe` code is encapsulated inside
//! [`raw`].

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

#[cfg(test)]
extern crate self as boa_heap;
#[cfg(test)]
use trybuild as _;

mod gc;
mod global;
mod handle;
mod immix;
mod large;
mod managed;
mod member;
mod moving;
mod perm;
mod raw;
mod scope;
mod stats;
mod trace;
mod verify;
mod weak_map;

#[cfg(test)]
mod bridge_tests;
#[cfg(test)]
mod cutover_tests;
#[cfg(test)]
mod generational_tests;
#[cfg(test)]
mod handle_tests;
#[cfg(test)]
mod moving_tests;
#[cfg(test)]
mod tests;

pub use boa_jit_abi::{
    Bump, CELL_ALIGN, HEAP_SHAPE_BIT, RawValue, SHAPE_INSTANCE_KIND_OFFSET, ValueTag,
};
pub use boa_macros::HeapTrace as Trace;
pub use gc::{
    CellSpace, FinalizationToken, GcKind, Heap, Visitor, collection_epoch, collection_epoch_ptr,
    purge_thread_allocator, record_external_alloc, record_external_free, register_thread_purge,
    thread_external_bytes,
};
pub use global::{Global, GlobalTable, GlobalValue};
pub use handle::{Gc, HeapCell, NoGc, Value};
pub use immix::BlockSideTable;
pub use managed::{ManagedCell, managed_shape};
pub use member::{HeapValue, Member, WeakMember};
pub use moving::PinGuard;
pub use raw::{
    BITMAP_WORDS, BLOCK_MASK, BLOCK_SIZE, CellHeader, CellKind, CellPtr, CellRef, CellShape,
    EphemeronValueSlot, EphemeronValueSlotRef, GlobalSlot, GlobalSlotHeader, IMMIX_HEADER_BYTES,
    LARGE_THRESHOLD, LINE_SIZE, LINES_PER_BLOCK, PREFIX_SLAB_BIT, RawGlobalSlot, RawValueSlotRef,
    RawWeakSlot, SizeRule, WeakSlot, WeakSlotRef, align_up, cell_header_payload_offset,
    cell_payload_prefix_ref, cell_prefix_ref, cell_ptr_from_raw_value, clone_raw_global,
    clone_raw_weak, drop_raw_global, drop_raw_weak, gc_cell_ptr_from_raw_value,
    heap_string_ptr_from_raw_value, managed_payload_ref, mark_dirty_cell, mark_dirty_edge,
    raw_global_cell_ptr, raw_global_equals, raw_global_from_cell, raw_global_from_cell_immobile,
    raw_global_value, raw_value_slot_ref, raw_weak_cell_ptr, raw_weak_from_cell,
    register_cell_finalizer, set_heap_shape, untyped_cell_type_id, weak_slot_ref,
};
pub use scope::{Local, LocalValue, Scope};
pub use stats::{
    DEFAULT_EXTERNAL_GC_THRESHOLD_BYTES, DEFAULT_GC_THRESHOLD_BYTES, DEFAULT_MAX_POOLED_BLOCKS,
    HeapConfig, HeapStats,
};
pub use trace::{Trace, trace_cell};
pub use verify::VerifyError;
pub use weak_map::HeapWeakMap;
