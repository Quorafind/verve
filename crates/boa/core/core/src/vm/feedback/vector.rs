//! In-heap [`FeedbackCell`] and variable-length [`FeedbackVector`] cells (JIT v2 J5-1).
//!
//! Layout invariants match `boa_jit_abi` constants so T0, T1 templates, and T2 snapshots share a
//! single flat representation with zero union punning and exact moving-GC weak/strong tracing.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::any::TypeId;
use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};
use core::slice;

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, RawValue, SizeRule,
    Visitor, WeakSlot, cell_prefix_ref, cell_ptr_from_raw_value, mark_dirty_cell,
    raw_value_slot_ref, untyped_cell_type_id, weak_slot_ref,
};
use boa_jit_abi::{
    FEEDBACK_CELL_CLOSURE_COUNT_OFFSET, FEEDBACK_CELL_FLAGS_OFFSET, FEEDBACK_CELL_SIZE,
    FEEDBACK_CELL_VECTOR_OFFSET, FEEDBACK_SLOT_AUX_OFFSET, FEEDBACK_SLOT_BITS_OFFSET,
    FEEDBACK_SLOT_COUNT_OFFSET, FEEDBACK_SLOT_KIND_OFFSET, FEEDBACK_SLOT_SIZE,
    FEEDBACK_SLOT_STRONG_OFFSET, FEEDBACK_SLOT_WEAK_OFFSET, FEEDBACK_VECTOR_BUDGET_OFFSET,
    FEEDBACK_VECTOR_EPOCH_OFFSET, FEEDBACK_VECTOR_FLAGS_OFFSET, FEEDBACK_VECTOR_INVOCATIONS_OFFSET,
    FEEDBACK_VECTOR_OPTIMIZED_OFFSET, FEEDBACK_VECTOR_OSR_OFFSET, FEEDBACK_VECTOR_SFI_OFFSET,
    FEEDBACK_VECTOR_SLOT_COUNT_OFFSET, FEEDBACK_VECTOR_SLOTS_OFFSET, FEEDBACK_VECTOR_TICKS_OFFSET,
    FeedbackIcState, FeedbackSlotKind, call_state,
};

use crate::object::cell::{cell_function_sfi, cell_is_function};
use crate::object::shape::v2::TempRoot;
use crate::vm::sfi::SharedFunctionInfo;

use super::FeedbackMetadata;

/// Fixed 24-byte in-heap cell shared by all closures created at the same bytecode site.
#[repr(C)]
pub struct FeedbackCell {
    pub header: CellHeader,
    pub vector: Cell<RawValue>,
    pub closure_count: Cell<u32>,
    pub flags: Cell<u32>,
}

const _: () = {
    type Fc = FeedbackCell;
    assert!(size_of::<Fc>() == FEEDBACK_CELL_SIZE && FEEDBACK_CELL_SIZE == 24);
    assert!(align_of::<Fc>() == CELL_ALIGN);
    assert!(offset_of!(Fc, header) == 0);
    assert!(offset_of!(Fc, vector) == FEEDBACK_CELL_VECTOR_OFFSET);
    assert!(offset_of!(Fc, closure_count) == FEEDBACK_CELL_CLOSURE_COUNT_OFFSET);
    assert!(offset_of!(Fc, flags) == FEEDBACK_CELL_FLAGS_OFFSET);
};

fn trace_feedback_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `FeedbackCell`.
    let fc = unsafe { cell_prefix_ref::<FeedbackCell>(cell.cell_ptr()) };
    visitor.visit_raw_value_slot(raw_value_slot_ref(&fc.vector));
}

pub static FEEDBACK_CELL_KIND: CellKind = CellKind {
    name: "FeedbackCell",
    size: SizeRule::Fixed(size_of::<FeedbackCell>()),
    trace: trace_feedback_cell,
    finalize: None,
    type_id: TypeId::of::<FeedbackCell>,
};

pub static FEEDBACK_CELL_SHAPE: CellShape = CellShape {
    kind: &FEEDBACK_CELL_KIND,
};

/// Fixed 32-byte in-heap cell storing up to 3 weak example JS closures for polymorphic call-site
/// SFI dispatch (`call_state::POLYMORPHIC`).
#[repr(C)]
struct PolyCallCell {
    header: CellHeader,
    targets: [WeakSlot; 3],
}

fn trace_poly_call_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    visitor.note_weak_container();
    // SAFETY: Invoked by STW GC on a live, initialized `PolyCallCell`.
    let poly = unsafe { cell_prefix_ref::<PolyCallCell>(cell.cell_ptr()) };
    for slot in &poly.targets {
        visitor.visit_weak_slot(weak_slot_ref(slot));
    }
}

static POLY_CALL_CELL_KIND: CellKind = CellKind {
    name: "PolyCallCell",
    size: SizeRule::Fixed(size_of::<PolyCallCell>()),
    trace: trace_poly_call_cell,
    finalize: None,
    type_id: TypeId::of::<PolyCallCell>,
};

static POLY_CALL_CELL_SHAPE: CellShape = CellShape {
    kind: &POLY_CALL_CELL_KIND,
};

impl PolyCallCell {
    fn alloc_single_in(first: CellPtr, heap: &mut Heap) -> CellPtr {
        heap.alloc_fixed(
            &POLY_CALL_CELL_SHAPE,
            Self {
                header: CellHeader::new(&POLY_CALL_CELL_SHAPE),
                targets: [
                    WeakSlot::new(Some(first)),
                    WeakSlot::new(None),
                    WeakSlot::new(None),
                ],
            },
        )
    }

    fn alloc_in(first: CellPtr, second: CellPtr, heap: &mut Heap) -> CellPtr {
        heap.alloc_fixed(
            &POLY_CALL_CELL_SHAPE,
            Self {
                header: CellHeader::new(&POLY_CALL_CELL_SHAPE),
                targets: [
                    WeakSlot::new(Some(first)),
                    WeakSlot::new(Some(second)),
                    WeakSlot::new(None),
                ],
            },
        )
    }

    #[inline]
    fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: Caller passes a live, non-forwarded `PolyCallCell`.
        unsafe { cell_prefix_ref::<Self>(cell) }
    }
}

impl FeedbackCell {
    /// Allocates a fresh 24-byte [`FeedbackCell`] with no vector attached yet.
    #[must_use]
    pub fn alloc_in(heap: &mut Heap) -> CellPtr {
        heap.alloc_fixed(
            &FEEDBACK_CELL_SHAPE,
            Self {
                header: CellHeader::new(&FEEDBACK_CELL_SHAPE),
                vector: Cell::new(RawValue::NULL),
                closure_count: Cell::new(0),
                flags: Cell::new(0),
            },
        )
    }

    #[inline]
    #[must_use]
    pub fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: Caller passes a live, non-forwarded `FeedbackCell`.
        unsafe { cell_prefix_ref::<Self>(cell) }
    }

    #[inline]
    #[must_use]
    pub fn vector(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.vector.get())
    }

    #[inline]
    pub fn set_vector(cell: CellPtr, vector_cell: CellPtr) {
        let raw = vector_cell
            .to_raw_value()
            .expect("FeedbackVector cell fits in RawValue");
        Self::from_cell(cell).vector.set(raw);
        mark_dirty_cell(cell);
    }

    /// Detaches any [`FeedbackVector`] from `cell` and resets its deferred-call counter so idle
    /// code/feedback caches can be reclaimed by GC.
    #[inline]
    pub fn clear_vector(cell: CellPtr) {
        let fc = Self::from_cell(cell);
        fc.vector.set(RawValue::NULL);
        fc.flags.set(0);
    }

    /// Saturating-increments the deferred invocation count stored in `flags` while no
    /// [`FeedbackVector`] is allocated yet, returning the updated call count.
    #[inline]
    pub fn record_deferred_call(&self) -> u32 {
        let next = self.flags.get().saturating_add(1);
        self.flags.set(next);
        next
    }

    /// Returns the deferred invocation count accumulated before a [`FeedbackVector`] was attached.
    #[inline]
    #[must_use]
    pub fn deferred_calls(&self) -> u32 {
        self.flags.get()
    }

    #[inline]
    pub fn increment_closures(&self) {
        self.closure_count
            .set(self.closure_count.get().saturating_add(1));
    }

    /// Returns the attached [`FeedbackVector`] cell, allocating and installing one on demand.
    #[allow(dead_code)]
    #[must_use]
    pub fn ensure_vector(
        cell: CellPtr,
        sfi: Option<CellPtr>,
        metadata: &FeedbackMetadata,
        initial_budget: i32,
        heap: &mut Heap,
    ) -> CellPtr {
        if let Some(existing) = Self::from_cell(cell).vector() {
            return existing;
        }
        let cell_root = TempRoot::new(cell);
        let vec_cell = FeedbackVector::alloc_in(sfi, metadata, initial_budget, heap);
        Self::set_vector(cell_root.cell_ptr(), vec_cell);
        vec_cell
    }
}

/// Fixed 24-byte inline feedback slot entry stored inside a variable-length [`FeedbackVector`].
#[repr(C)]
pub struct FeedbackSlotEntry {
    pub strong: Cell<RawValue>,
    pub weak: WeakSlot,
    pub kind: u8,
    pub bits: Cell<u8>,
    pub aux: Cell<u16>,
    pub count: Cell<u32>,
}

/// Fixed 56-byte header prefix of a variable-length in-heap [`FeedbackVector`].
#[repr(C)]
pub struct FeedbackVectorHeader {
    pub header: CellHeader,
    pub sfi: Cell<RawValue>,
    pub optimized_code: WeakSlot,
    pub osr_code: WeakSlot,
    pub budget: Cell<i32>,
    pub invocation_count: Cell<u32>,
    pub profiler_ticks: Cell<u16>,
    pub flags: Cell<u16>,
    pub slot_count: u32,
    pub epoch: Cell<u64>,
}

const _: () = {
    type S = FeedbackSlotEntry;
    type H = FeedbackVectorHeader;
    assert!(size_of::<S>() == FEEDBACK_SLOT_SIZE && FEEDBACK_SLOT_SIZE == 24);
    assert!(align_of::<S>() == CELL_ALIGN);
    assert!(offset_of!(S, strong) == FEEDBACK_SLOT_STRONG_OFFSET);
    assert!(offset_of!(S, weak) == FEEDBACK_SLOT_WEAK_OFFSET);
    assert!(offset_of!(S, kind) == FEEDBACK_SLOT_KIND_OFFSET);
    assert!(offset_of!(S, bits) == FEEDBACK_SLOT_BITS_OFFSET);
    assert!(offset_of!(S, aux) == FEEDBACK_SLOT_AUX_OFFSET);
    assert!(offset_of!(S, count) == FEEDBACK_SLOT_COUNT_OFFSET);

    assert!(size_of::<H>() == FEEDBACK_VECTOR_SLOTS_OFFSET && FEEDBACK_VECTOR_SLOTS_OFFSET == 56);
    assert!(align_of::<H>() == CELL_ALIGN);
    assert!(offset_of!(H, header) == 0);
    assert!(offset_of!(H, sfi) == FEEDBACK_VECTOR_SFI_OFFSET);
    assert!(offset_of!(H, optimized_code) == FEEDBACK_VECTOR_OPTIMIZED_OFFSET);
    assert!(offset_of!(H, osr_code) == FEEDBACK_VECTOR_OSR_OFFSET);
    assert!(offset_of!(H, budget) == FEEDBACK_VECTOR_BUDGET_OFFSET);
    assert!(offset_of!(H, invocation_count) == FEEDBACK_VECTOR_INVOCATIONS_OFFSET);
    assert!(offset_of!(H, profiler_ticks) == FEEDBACK_VECTOR_TICKS_OFFSET);
    assert!(offset_of!(H, flags) == FEEDBACK_VECTOR_FLAGS_OFFSET);
    assert!(offset_of!(H, slot_count) == FEEDBACK_VECTOR_SLOT_COUNT_OFFSET);
    assert!(offset_of!(H, epoch) == FEEDBACK_VECTOR_EPOCH_OFFSET);
};

fn feedback_vector_size(cell: CellRef<'_>) -> usize {
    // SAFETY: `slot_count` (`u32`) is initialized at 4-byte-aligned offset `44`.
    #[allow(clippy::cast_ptr_alignment)]
    let count = unsafe {
        cell.as_ptr()
            .cast::<u32>()
            .add(FEEDBACK_VECTOR_SLOT_COUNT_OFFSET / size_of::<u32>())
            .read()
    } as usize;
    FEEDBACK_VECTOR_SLOTS_OFFSET + count * FEEDBACK_SLOT_SIZE
}

/// # Safety
/// Caller guarantees `cell` is a live, initialized, non-forwarded `FeedbackVector` cell.
#[inline]
unsafe fn feedback_slots<'a>(cell: CellPtr) -> &'a [FeedbackSlotEntry] {
    // SAFETY: Header prefix is initialized and 8-byte aligned.
    let count = unsafe { cell_prefix_ref::<FeedbackVectorHeader>(cell) }.slot_count as usize;
    if count == 0 {
        return &[];
    }
    // SAFETY: `56 + count * 24` bytes are allocated 8-byte aligned and initialized.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        slice::from_raw_parts(
            cell.as_ptr().add(FEEDBACK_VECTOR_SLOTS_OFFSET).cast(),
            count,
        )
    }
}

fn trace_feedback_vector(cell: CellRef<'_>, visitor: &mut Visitor) {
    visitor.note_weak_container();
    // SAFETY: Invoked by STW GC on a live, initialized `FeedbackVector`.
    let hdr = unsafe { cell_prefix_ref::<FeedbackVectorHeader>(cell.cell_ptr()) };
    visitor.visit_raw_value_slot(raw_value_slot_ref(&hdr.sfi));
    visitor.visit_weak_slot(weak_slot_ref(&hdr.optimized_code));
    visitor.visit_weak_slot(weak_slot_ref(&hdr.osr_code));
    // SAFETY: Same live `FeedbackVector`; all `0..slot_count` entries are initialized.
    for slot in unsafe { feedback_slots(cell.cell_ptr()) } {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&slot.strong));
        visitor.visit_weak_slot(weak_slot_ref(&slot.weak));
    }
}

pub static FEEDBACK_VECTOR_KIND: CellKind = CellKind {
    name: "FeedbackVector",
    size: SizeRule::Dynamic(feedback_vector_size),
    trace: trace_feedback_vector,
    finalize: None,
    type_id: untyped_cell_type_id,
};

pub static FEEDBACK_VECTOR_SHAPE: CellShape = CellShape {
    kind: &FEEDBACK_VECTOR_KIND,
};

/// Namespace of safe operations over an in-heap `FeedbackVector` [`CellPtr`].
pub struct FeedbackVector;

impl FeedbackVector {
    /// Allocates a new variable-length `FeedbackVector` matching `metadata`.
    #[must_use]
    pub fn alloc_in(
        sfi: Option<CellPtr>,
        metadata: &FeedbackMetadata,
        initial_budget: i32,
        heap: &mut Heap,
    ) -> CellPtr {
        let sfi_root = sfi.map(TempRoot::new);
        let slot_count = u32::try_from(metadata.len()).expect("feedback slot count fits u32");
        let byte_size = (slot_count as usize)
            .checked_mul(FEEDBACK_SLOT_SIZE)
            .and_then(|n| n.checked_add(FEEDBACK_VECTOR_SLOTS_OFFSET))
            .expect("FeedbackVector byte size overflow");
        let kinds = metadata.slots();

        let vec_cell = heap.alloc_dynamic_raw(&FEEDBACK_VECTOR_SHAPE, byte_size, |base| {
            // SAFETY: `byte_size` is 8-byte aligned and covers header + `slot_count` entries.
            unsafe { init_feedback_vector_raw(base, initial_budget, kinds) };
        });
        if let Some(root) = sfi_root {
            let sfi_cell = root.cell_ptr();
            let raw = sfi_cell.to_raw_value().expect("SFI cell fits in RawValue");
            Self::header(vec_cell).sfi.set(raw);
            mark_dirty_cell(vec_cell);
            if let Some(meta_cell) =
                SharedFunctionInfo::from_cell(sfi_cell).feedback_metadata_cell()
            {
                FeedbackMetadata::cell_update_representative_fv(meta_cell, vec_cell, false);
            }
        }
        vec_cell
    }

    #[inline]
    #[must_use]
    pub fn header<'a>(cell: CellPtr) -> &'a FeedbackVectorHeader {
        // SAFETY: Caller passes a live, non-forwarded `FeedbackVector` cell.
        unsafe { cell_prefix_ref::<FeedbackVectorHeader>(cell) }
    }

    #[inline]
    #[must_use]
    pub fn slots<'a>(cell: CellPtr) -> &'a [FeedbackSlotEntry] {
        // SAFETY: Caller passes a live, non-forwarded `FeedbackVector` cell.
        unsafe { feedback_slots(cell) }
    }

    #[inline]
    #[must_use]
    pub fn slot<'a>(cell: CellPtr, index: u32) -> Option<&'a FeedbackSlotEntry> {
        Self::slots(cell).get(index as usize)
    }

    #[inline]
    #[must_use]
    pub fn slot_count(cell: CellPtr) -> u32 {
        Self::header(cell).slot_count
    }

    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn sfi_cell(cell: CellPtr) -> Option<CellPtr> {
        cell_ptr_from_raw_value(Self::header(cell).sfi.get())
    }

    /// Deducts `delta` bytecode bytes from `budget`; returns `true` when the budget expires (`<= 0`).
    #[inline]
    pub fn deduct_budget(cell: CellPtr, delta: i32) -> bool {
        let hdr = Self::header(cell);
        let next = hdr.budget.get().saturating_sub(delta);
        hdr.budget.set(next);
        next <= 0
    }

    #[inline]
    pub fn reset_budget(cell: CellPtr, budget: i32) {
        Self::header(cell).budget.set(budget);
    }

    #[inline]
    pub fn increment_ticks(cell: CellPtr) -> u16 {
        let hdr = Self::header(cell);
        let next = hdr.profiler_ticks.get().saturating_add(1);
        hdr.profiler_ticks.set(next);
        next
    }

    #[inline]
    pub fn increment_invocations(cell: CellPtr) -> u32 {
        let hdr = Self::header(cell);
        let next = hdr.invocation_count.get().saturating_add(1);
        hdr.invocation_count.set(next);
        if next == 16
            && let Some(sfi_cell) = cell_ptr_from_raw_value(hdr.sfi.get())
            && let Some(meta_cell) =
                SharedFunctionInfo::from_cell(sfi_cell).feedback_metadata_cell()
        {
            FeedbackMetadata::cell_update_representative_fv(meta_cell, cell, true);
        }
        next
    }

    /// Sets the invocation counter of `cell` (used when materializing a deferred vector).
    #[inline]
    pub fn set_invocations(cell: CellPtr, count: u32) {
        Self::header(cell).invocation_count.set(count);
    }

    /// Clears optimized-code weak links and `CacheIR` stub chains on `cell` before flushing
    /// shared JIT stub executable memory, ensuring even suspended generator/async frames cannot
    /// retain stale native stub pointers.
    pub fn clear_caches_for_idle(cell: CellPtr) {
        let hdr = Self::header(cell);
        hdr.optimized_code.set(None);
        hdr.osr_code.set(None);
        hdr.flags
            .set(hdr.flags.get() & !boa_jit_abi::feedback_flags::T2_QUEUED);
        for slot in Self::slots(cell) {
            if slot.kind == FeedbackSlotKind::Ic as u8 {
                slot.strong.set(RawValue::NULL);
                slot.weak.set(None);
                slot.bits.set(FeedbackIcState::Uninitialized as u8);
            }
        }
    }

    #[cfg(feature = "jit")]
    #[inline]
    pub fn reset_tiering_counters(cell: CellPtr) {
        let hdr = Self::header(cell);
        hdr.invocation_count.set(0);
        hdr.profiler_ticks.set(0);
        hdr.epoch.set(0);
    }

    #[inline]
    #[allow(dead_code)]
    pub fn reset_profiler_ticks(cell: CellPtr) {
        Self::header(cell).profiler_ticks.set(0);
    }

    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub fn t2_retry_after_invoc(cell: CellPtr) -> u32 {
        Self::header(cell).epoch.get() as u32
    }

    #[inline]
    #[allow(dead_code)]
    pub fn set_t2_retry_after_invoc(cell: CellPtr, target: u32) {
        Self::header(cell).epoch.set(u64::from(target));
    }

    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn invocation_count(cell: CellPtr) -> u32 {
        Self::header(cell).invocation_count.get()
    }

    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn profiler_ticks(cell: CellPtr) -> u16 {
        Self::header(cell).profiler_ticks.get()
    }

    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub fn flags(cell: CellPtr) -> u16 {
        Self::header(cell).flags.get()
    }

    #[inline]
    #[allow(dead_code)]
    pub fn or_flags(cell: CellPtr, bits: u16) {
        let hdr = Self::header(cell);
        hdr.flags.set(hdr.flags.get() | bits);
    }

    #[inline]
    #[allow(dead_code)]
    pub fn clear_flags(cell: CellPtr, bits: u16) {
        let hdr = Self::header(cell);
        hdr.flags.set(hdr.flags.get() & !bits);
    }

    /// Returns the attached T2 optimized code cell, if still live.
    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub fn optimized_code(cell: CellPtr) -> Option<CellPtr> {
        Self::header(cell).optimized_code.get()
    }

    /// Attaches or clears the weak T2 optimized code cell reference on `fb_cell`.
    #[inline]
    #[allow(dead_code)]
    pub fn set_optimized_code(fb_cell: CellPtr, code_cell: Option<CellPtr>) {
        Self::header(fb_cell).optimized_code.set(code_cell);
        if code_cell.is_some() {
            mark_dirty_cell(fb_cell);
        }
    }

    /// Returns the attached T2 OSR code cell, if still live.
    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub fn osr_code(cell: CellPtr) -> Option<CellPtr> {
        Self::header(cell).osr_code.get()
    }

    /// Attaches or clears the weak T2 OSR code cell reference on `fb_cell`.
    #[inline]
    #[allow(dead_code)]
    pub fn set_osr_code(fb_cell: CellPtr, code_cell: Option<CellPtr>) {
        Self::header(fb_cell).osr_code.set(code_cell);
        if code_cell.is_some() {
            mark_dirty_cell(fb_cell);
        }
    }

    /// Monotonically merges `bits` into a `BinaryOp` or `Compare` slot.
    #[inline(always)]
    pub fn or_slot_bits(cell: CellPtr, index: u32, bits: u8) {
        if let Some(entry) = Self::slot(cell, index) {
            entry.bits.set(entry.bits.get() | bits);
        }
    }

    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn slot_bits(cell: CellPtr, index: u32) -> u8 {
        Self::slot(cell, index).map_or(0, |entry| entry.bits.get())
    }

    /// Records a call/construct target into a `Call` slot:
    /// `Uninitialized -> MonomorphicFn -> MonomorphicSfi (same SFI) -> Megamorphic`.
    #[inline]
    pub fn record_call_target(cell: CellPtr, index: u32, callee: Option<CellPtr>) {
        let Some(entry) = Self::slot(cell, index) else {
            return;
        };
        entry.count.set(entry.count.get().saturating_add(1));
        let state = entry.bits.get();
        if state == call_state::MEGAMORPHIC {
            return;
        }
        let Some(callee_cell) = callee else {
            entry.bits.set(call_state::MEGAMORPHIC);
            entry.weak.set(None);
            entry.strong.set(RawValue::NULL);
            return;
        };
        match state {
            call_state::UNINITIALIZED => {
                entry.weak.set(Some(callee_cell));
                entry.bits.set(call_state::MONOMORPHIC_FN);
                mark_dirty_cell(cell);
            }
            call_state::MONOMORPHIC_FN => {
                let prev = entry.weak.get();
                if prev == Some(callee_cell) {
                    return;
                }
                if let (Some(prev_sfi), Some(new_sfi)) = (
                    prev.filter(|&c| cell_is_function(c))
                        .and_then(cell_function_sfi),
                    cell_is_function(callee_cell)
                        .then(|| cell_function_sfi(callee_cell))
                        .flatten(),
                ) && prev_sfi == new_sfi
                {
                    // Retain a live weak example closure so T2 can snapshot its `CodeBlock`,
                    // shared `FeedbackVector`, initial `ShapeCell`, and `SharedFunctionInfo`.
                    entry.weak.set(Some(callee_cell));
                    entry.bits.set(call_state::MONOMORPHIC_SFI);
                    mark_dirty_cell(cell);
                    return;
                }
                entry.bits.set(call_state::MEGAMORPHIC);
                entry.weak.set(None);
            }
            call_state::MONOMORPHIC_SFI => {
                let prev_sfi = entry
                    .weak
                    .get()
                    .filter(|&c| cell_is_function(c))
                    .and_then(cell_function_sfi);
                let new_sfi = cell_is_function(callee_cell)
                    .then(|| cell_function_sfi(callee_cell))
                    .flatten();
                if new_sfi.is_some() && prev_sfi == new_sfi {
                    return;
                }
                entry.bits.set(call_state::MEGAMORPHIC);
                entry.weak.set(None);
                entry.strong.set(RawValue::NULL);
            }
            _ => {}
        }
    }

    /// Heap-capable call-target feedback recording supporting 2–4 distinct JS `SharedFunctionInfo`
    /// targets (`call_state::POLYMORPHIC`) via a weak-traced `PolyCallCell` in `entry.strong`.
    #[inline]
    pub fn record_call_target_in(
        cell: CellPtr,
        index: u32,
        callee: Option<CellPtr>,
        heap: &mut Heap,
    ) {
        Self::record_call_target_with_recv_in(cell, index, callee, None, heap);
    }

    /// Variant of [`Self::record_call_target_in`] that also records weak receiver JS function
    /// targets (via `entry.aux` + `PolyCallCell`) when calling a monomorphic native function such
    /// as `Function.prototype.call`.
    #[inline]
    pub fn record_call_target_with_recv_in(
        cell: CellPtr,
        index: u32,
        callee: Option<CellPtr>,
        receiver_js_fn: Option<CellPtr>,
        heap: &mut Heap,
    ) {
        let Some(entry) = Self::slot(cell, index) else {
            return;
        };
        entry.count.set(entry.count.get().saturating_add(1));
        let state = entry.bits.get();
        if state == call_state::MEGAMORPHIC {
            return;
        }
        let Some(callee_cell) = callee else {
            entry.bits.set(call_state::MEGAMORPHIC);
            entry.weak.set(None);
            entry.strong.set(RawValue::NULL);
            entry.aux.set(0);
            return;
        };
        match state {
            call_state::UNINITIALIZED => {
                entry.weak.set(Some(callee_cell));
                entry.bits.set(call_state::MONOMORPHIC_FN);
                entry.aux.set(0);
                mark_dirty_cell(cell);
                if let Some(recv) = receiver_js_fn
                    && !cell_is_function(callee_cell)
                {
                    Self::record_native_call_receiver(cell, index, recv, heap);
                }
            }
            call_state::MONOMORPHIC_FN | call_state::MONOMORPHIC_SFI => {
                let prev = entry.weak.get();
                if prev == Some(callee_cell) {
                    if state == call_state::MONOMORPHIC_FN && !cell_is_function(callee_cell) {
                        if let Some(recv) = receiver_js_fn {
                            Self::record_native_call_receiver(cell, index, recv, heap);
                        } else if entry.aux.get() != 4 {
                            entry.aux.set(4);
                            entry.strong.set(RawValue::NULL);
                        }
                    }
                    return;
                }
                let prev_js = prev.filter(|&c| cell_is_function(c));
                let prev_sfi = prev_js.and_then(cell_function_sfi);
                let new_sfi = cell_is_function(callee_cell)
                    .then(|| cell_function_sfi(callee_cell))
                    .flatten();
                if let (Some(ps), Some(ns)) = (prev_sfi, new_sfi) {
                    if ps == ns {
                        if state == call_state::MONOMORPHIC_FN {
                            entry.weak.set(Some(callee_cell));
                            entry.bits.set(call_state::MONOMORPHIC_SFI);
                            entry.aux.set(0);
                            mark_dirty_cell(cell);
                        }
                        return;
                    }
                    if let Some(prev_cell) = prev_js {
                        let fb_root = TempRoot::new(cell);
                        let prev_root = TempRoot::new(prev_cell);
                        let new_root = TempRoot::new(callee_cell);
                        let poly_cell =
                            PolyCallCell::alloc_in(prev_root.cell_ptr(), new_root.cell_ptr(), heap);
                        let fb_live = fb_root.cell_ptr();
                        if let Some(live_entry) = Self::slot(fb_live, index) {
                            let raw = poly_cell
                                .to_raw_value()
                                .expect("PolyCallCell fits in RawValue");
                            live_entry.strong.set(raw);
                            live_entry.weak.set(None);
                            live_entry.bits.set(call_state::POLYMORPHIC);
                            live_entry.aux.set(0);
                            mark_dirty_cell(fb_live);
                        }
                        return;
                    }
                }
                entry.bits.set(call_state::MEGAMORPHIC);
                entry.weak.set(None);
                entry.strong.set(RawValue::NULL);
                entry.aux.set(0);
            }
            call_state::POLYMORPHIC => {
                let Some(new_sfi) = cell_is_function(callee_cell)
                    .then(|| cell_function_sfi(callee_cell))
                    .flatten()
                else {
                    entry.bits.set(call_state::MEGAMORPHIC);
                    entry.weak.set(None);
                    entry.strong.set(RawValue::NULL);
                    return;
                };
                let Some(poly_cell) = cell_ptr_from_raw_value(entry.strong.get()) else {
                    entry.bits.set(call_state::MEGAMORPHIC);
                    entry.weak.set(None);
                    return;
                };
                let poly = PolyCallCell::from_cell(poly_cell);
                let mut empty_slot: Option<usize> = None;
                for (i, slot) in poly.targets.iter().enumerate() {
                    if let Some(t) = slot.get() {
                        if cell_is_function(t) && cell_function_sfi(t) == Some(new_sfi) {
                            return;
                        }
                    } else if empty_slot.is_none() {
                        empty_slot = Some(i);
                    }
                }
                if let Some(idx) = empty_slot {
                    poly.targets[idx].set(Some(callee_cell));
                    mark_dirty_cell(poly_cell);
                } else {
                    entry.bits.set(call_state::MEGAMORPHIC);
                    entry.weak.set(None);
                    entry.strong.set(RawValue::NULL);
                }
            }
            _ => {}
        }
    }

    /// Reads the up-to-3 live weak example closures stored in a `POLYMORPHIC` call slot.
    #[inline]
    #[must_use]
    pub fn poly_call_targets(cell: CellPtr, index: u32) -> [Option<CellPtr>; 3] {
        let Some(entry) = Self::slot(cell, index) else {
            return [None; 3];
        };
        if entry.bits.get() != call_state::POLYMORPHIC {
            return [None; 3];
        }
        let Some(poly_cell) = cell_ptr_from_raw_value(entry.strong.get()) else {
            return [None; 3];
        };
        let poly = PolyCallCell::from_cell(poly_cell);
        [
            poly.targets[0].get(),
            poly.targets[1].get(),
            poly.targets[2].get(),
        ]
    }

    /// Reads `(call_state, weak_target, call_count)` for a `Call` slot.
    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn call_feedback(cell: CellPtr, index: u32) -> (u8, Option<CellPtr>, u32) {
        Self::slot(cell, index).map_or((call_state::UNINITIALIZED, None, 0), |entry| {
            (entry.bits.get(), entry.weak.get(), entry.count.get())
        })
    }

    fn record_native_call_receiver(cell: CellPtr, index: u32, recv: CellPtr, heap: &mut Heap) {
        let Some(entry) = Self::slot(cell, index) else {
            return;
        };
        let aux = entry.aux.get();
        if aux == 4 {
            return;
        }
        if aux == 0 {
            let is_js_fn = cell_is_function(recv);
            let fb_root = TempRoot::new(cell);
            let recv_root = TempRoot::new(recv);
            let poly = PolyCallCell::alloc_single_in(recv_root.cell_ptr(), heap);
            let fb_live = fb_root.cell_ptr();
            if let Some(live_entry) = Self::slot(fb_live, index)
                && live_entry.bits.get() == call_state::MONOMORPHIC_FN
                && live_entry.aux.get() == 0
            {
                let raw = poly.to_raw_value().expect("PolyCallCell fits in RawValue");
                live_entry.strong.set(raw);
                // Record JS receivers as same-SFI (`aux = 2`) from the start so shared methods
                // like `EventEmitter.prototype.emit` inline sibling listener closures without a
                // `GuardFail` deopt across repeated emitter instances. Native function receivers
                // (e.g. `hasOwnProperty.call(obj, key)`) lack an SFI and stay pinned (`aux = 1`).
                live_entry.aux.set(if is_js_fn { 2 } else { 1 });
                mark_dirty_cell(fb_live);
            }
            return;
        }
        let Some(poly_cell) = cell_ptr_from_raw_value(entry.strong.get()) else {
            entry.aux.set(4);
            entry.strong.set(RawValue::NULL);
            return;
        };
        let poly = PolyCallCell::from_cell(poly_cell);
        if aux == 1 {
            let Some(prev) = poly.targets[0].get() else {
                poly.targets[0].set(Some(recv));
                mark_dirty_cell(poly_cell);
                return;
            };
            if prev == recv {
                return;
            }
            let Some(new_sfi) = cell_is_function(recv)
                .then(|| cell_function_sfi(recv))
                .flatten()
            else {
                entry.aux.set(4);
                entry.strong.set(RawValue::NULL);
                return;
            };
            if cell_is_function(prev) && cell_function_sfi(prev) == Some(new_sfi) {
                poly.targets[0].set(Some(recv));
                entry.aux.set(2);
                mark_dirty_cell(poly_cell);
                return;
            }
            if !cell_is_function(prev) {
                entry.aux.set(4);
                entry.strong.set(RawValue::NULL);
                return;
            }
            poly.targets[1].set(Some(recv));
            entry.aux.set(3);
            mark_dirty_cell(poly_cell);
            return;
        }
        let Some(new_sfi) = cell_is_function(recv)
            .then(|| cell_function_sfi(recv))
            .flatten()
        else {
            entry.aux.set(4);
            entry.strong.set(RawValue::NULL);
            return;
        };
        if aux == 2 {
            let Some(prev) = poly.targets[0].get() else {
                poly.targets[0].set(Some(recv));
                mark_dirty_cell(poly_cell);
                return;
            };
            if cell_is_function(prev) && cell_function_sfi(prev) == Some(new_sfi) {
                return;
            }
            poly.targets[1].set(Some(recv));
            entry.aux.set(3);
            mark_dirty_cell(poly_cell);
            return;
        }
        // `aux == 3`: up to 3 polymorphic receiver SFIs.
        let mut empty_slot: Option<usize> = None;
        for (i, slot) in poly.targets.iter().enumerate() {
            if let Some(t) = slot.get() {
                if cell_is_function(t) && cell_function_sfi(t) == Some(new_sfi) {
                    return;
                }
            } else if empty_slot.is_none() {
                empty_slot = Some(i);
            }
        }
        if let Some(idx) = empty_slot {
            poly.targets[idx].set(Some(recv));
            mark_dirty_cell(poly_cell);
        } else {
            entry.aux.set(4);
            entry.strong.set(RawValue::NULL);
        }
    }

    /// Reads recorded receiver JS function targets on a `MONOMORPHIC_FN` native call site
    /// (e.g. `h.call(this, a1)`): returns `(call_state, targets)`.
    #[inline]
    #[must_use]
    pub fn call_receiver_feedback(cell: CellPtr, index: u32) -> (u8, [Option<CellPtr>; 3]) {
        let Some(entry) = Self::slot(cell, index) else {
            return (call_state::UNINITIALIZED, [None; 3]);
        };
        if entry.bits.get() != call_state::MONOMORPHIC_FN {
            return (call_state::UNINITIALIZED, [None; 3]);
        }
        let state = match entry.aux.get() {
            1 => call_state::MONOMORPHIC_FN,
            2 => call_state::MONOMORPHIC_SFI,
            3 => call_state::POLYMORPHIC,
            _ => return (call_state::UNINITIALIZED, [None; 3]),
        };
        let Some(poly_cell) = cell_ptr_from_raw_value(entry.strong.get()) else {
            return (call_state::UNINITIALIZED, [None; 3]);
        };
        let poly = PolyCallCell::from_cell(poly_cell);
        (
            state,
            [
                poly.targets[0].get(),
                poly.targets[1].get(),
                poly.targets[2].get(),
            ],
        )
    }

    /// Returns the shared [`FeedbackCell`] cached at `Closure` slot `index`, creating one on first
    /// execution so every closure made at that site shares a single `FeedbackVector`.
    #[must_use]
    pub fn get_or_create_closure_cell(fb_cell: CellPtr, index: u32, heap: &mut Heap) -> CellPtr {
        if let Some(entry) = Self::slot(fb_cell, index)
            && let Some(existing) = cell_ptr_from_raw_value(entry.strong.get())
        {
            FeedbackCell::from_cell(existing).increment_closures();
            return existing;
        }
        let fb_root = TempRoot::new(fb_cell);
        let new_cell = FeedbackCell::alloc_in(heap);
        FeedbackCell::from_cell(new_cell).increment_closures();
        let fb_live = fb_root.cell_ptr();
        if let Some(entry) = Self::slot(fb_live, index) {
            let raw = new_cell
                .to_raw_value()
                .expect("FeedbackCell fits in RawValue");
            entry.strong.set(raw);
            mark_dirty_cell(fb_live);
        }
        new_cell
    }

    /// Returns the IC stub chain head cell for an `Ic` slot, if any.
    #[inline]
    #[must_use]
    pub fn ic_stub_head(cell: CellPtr, index: u32) -> Option<CellPtr> {
        Self::slot(cell, index).and_then(|e| cell_ptr_from_raw_value(e.strong.get()))
    }

    /// Returns the IC polymorphism state for an `Ic` slot.
    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub fn ic_state(cell: CellPtr, index: u32) -> FeedbackIcState {
        Self::slot(cell, index).map_or(FeedbackIcState::Uninitialized, |e| {
            FeedbackIcState::from_u8(e.bits.get())
        })
    }

    /// Updates the IC polymorphism state and stub chain head for an `Ic` slot.
    #[inline]
    #[allow(dead_code)]
    pub fn set_ic_head(
        fb_cell: CellPtr,
        index: u32,
        state: FeedbackIcState,
        stub_head: Option<CellPtr>,
    ) {
        if let Some(entry) = Self::slot(fb_cell, index) {
            entry.bits.set(state as u8);
            let raw = stub_head.map_or(RawValue::NULL, |c| {
                c.to_raw_value().expect("CacheIrStub cell fits in RawValue")
            });
            entry.strong.set(raw);
            if stub_head.is_some() {
                mark_dirty_cell(fb_cell);
            }
        }
    }
}

/// # Safety
/// `base` must be 8-byte aligned and writable for `56 + kinds.len() * 24` bytes.
#[allow(clippy::cast_ptr_alignment)]
unsafe fn init_feedback_vector_raw(base: *mut u8, initial_budget: i32, kinds: &[FeedbackSlotKind]) {
    debug_assert!((base as usize).is_multiple_of(CELL_ALIGN));
    let slot_count = u32::try_from(kinds.len()).expect("feedback slot count fits u32");
    // SAFETY: Caller guarantees `base` covers `FeedbackVectorHeader` + `kinds.len()` entries.
    unsafe {
        base.add(FEEDBACK_VECTOR_SFI_OFFSET)
            .cast::<Cell<RawValue>>()
            .write(Cell::new(RawValue::NULL));
        base.add(FEEDBACK_VECTOR_OPTIMIZED_OFFSET)
            .cast::<WeakSlot>()
            .write(WeakSlot::new(None));
        base.add(FEEDBACK_VECTOR_OSR_OFFSET)
            .cast::<WeakSlot>()
            .write(WeakSlot::new(None));
        base.add(FEEDBACK_VECTOR_BUDGET_OFFSET)
            .cast::<Cell<i32>>()
            .write(Cell::new(initial_budget));
        base.add(FEEDBACK_VECTOR_INVOCATIONS_OFFSET)
            .cast::<Cell<u32>>()
            .write(Cell::new(0));
        base.add(FEEDBACK_VECTOR_TICKS_OFFSET)
            .cast::<Cell<u16>>()
            .write(Cell::new(0));
        base.add(FEEDBACK_VECTOR_FLAGS_OFFSET)
            .cast::<Cell<u16>>()
            .write(Cell::new(0));
        base.add(FEEDBACK_VECTOR_SLOT_COUNT_OFFSET)
            .cast::<u32>()
            .write(slot_count);
        base.add(FEEDBACK_VECTOR_EPOCH_OFFSET)
            .cast::<Cell<u64>>()
            .write(Cell::new(0));
        let slots = base
            .add(FEEDBACK_VECTOR_SLOTS_OFFSET)
            .cast::<FeedbackSlotEntry>();
        for (i, &kind) in kinds.iter().enumerate() {
            slots.add(i).write(FeedbackSlotEntry {
                strong: Cell::new(RawValue::NULL),
                weak: WeakSlot::new(None),
                kind: kind as u8,
                bits: Cell::new(0),
                aux: Cell::new(0),
                count: Cell::new(0),
            });
        }
    }
}
