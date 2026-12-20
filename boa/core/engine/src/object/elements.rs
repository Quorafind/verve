//! Variable-length in-heap [`Elements`] backing store and [`SparseElements`] dictionary store
//! for indexed object properties (`docs/jit-v2/02-objects.md`).
//!
//! Dense `ElementsCell` layout (`#[repr(C)]`, `16 + capacity * 8` bytes):
//! `+0` [`CellHeader`], `+8` `capacity: u32`, `+12` `flags: Cell<u32>`, `+16..` `[TracedValue; capacity]`.
//! Existence invariant: index `i` exists in a dense `ElementsCell` iff `i < capacity && !slots[i].is_hole()`.
//! All 6 dense [`ElementsKind`] states share this identical 8-byte `TracedValue` representation,
//! so lattice generalizations (`Int32 -> Number -> Any`, `Packed -> Holey`) switch only the
//! object's [`ShapeCell`](super::shape::v2::ShapeCell) with zero element copies.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};
use core::slice;

use bitflags::bitflags;
use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, RawValue, SizeRule, Trace,
    Visitor, cell_prefix_ref, cell_ptr_from_raw_value, managed_payload_ref, mark_dirty_cell,
    register_cell_finalizer, untyped_cell_type_id,
};
use boa_jit_abi::{
    ELEMENTS_CAPACITY_OFFSET, ELEMENTS_DATA_OFFSET, ELEMENTS_FLAGS_OFFSET, ElementsKind,
};
use rustc_hash::FxHashMap;

use crate::heap::{HeapRefCell, TracedValue};
use crate::property::{PropertyDescriptor, PropertyDescriptorBuilder};
use crate::value::JsVariant;
use crate::{JsValue, object::property_map::StoredPropertyDescriptor};

use super::shape::v2::TempRoot;

/// Distance or capacity threshold triggering transition from dense [`Elements`] to [`SparseElements`].
pub(crate) const SPARSE_ELEMENTS_THRESHOLD: u32 = 1024;

bitflags! {
    /// Per-backing-store flags stored in `ElementsHeader::flags`.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
    pub(crate) struct ElementsFlags: u32 {
        /// Copy-on-write: writers must clone the `ElementsCell` before mutating any slot.
        const COW = 1 << 0;
        /// Set lazily once any external RC leaf (`String`/`Symbol`/`BigInt`) is stored in this
        /// backing store so numeric/object-only arrays skip GC finalizer registration.
        const HAS_RC = 1 << 1;
    }
}

#[inline]
fn note_elements_rc(cell: CellPtr) {
    // SAFETY: `cell` is a live `ElementsCell` accessed under no-GC.
    let hdr = unsafe { cell_prefix_ref::<ElementsHeader>(cell) };
    let bits = hdr.flags.get();
    if (bits & ElementsFlags::HAS_RC.bits()) == 0 {
        hdr.flags.set(bits | ElementsFlags::HAS_RC.bits());
        register_cell_finalizer(cell);
    }
}

#[repr(C)]
struct ElementsHeader {
    header: CellHeader,
    capacity: u32,
    flags: Cell<u32>,
}

const _: () = {
    assert!(size_of::<ElementsHeader>() == ELEMENTS_DATA_OFFSET);
    assert!(align_of::<ElementsHeader>() == CELL_ALIGN);
    assert!(offset_of!(ElementsHeader, capacity) == ELEMENTS_CAPACITY_OFFSET);
    assert!(offset_of!(ElementsHeader, flags) == ELEMENTS_FLAGS_OFFSET);
    assert!(size_of::<TracedValue>() == CELL_ALIGN && align_of::<TracedValue>() == CELL_ALIGN);
};

fn elements_cell_size(cell: CellRef<'_>) -> usize {
    // SAFETY: `capacity` (`u32`) is initialized at 4-byte-aligned offset `ELEMENTS_CAPACITY_OFFSET`;
    // reading directly avoids recursing into `CellRef::byte_size`.
    #[allow(clippy::cast_ptr_alignment)]
    let cap = unsafe {
        cell.as_ptr()
            .cast::<u32>()
            .add(ELEMENTS_CAPACITY_OFFSET / size_of::<u32>())
            .read()
    };
    ELEMENTS_DATA_OFFSET + (cap as usize) * size_of::<TracedValue>()
}

/// Borrows the trailing `[TracedValue; capacity]` slice of a live `ElementsCell`.
///
/// # Safety
/// Caller guarantees `cell` is a live, initialized, non-forwarded `ElementsCell` immobile for `'a`.
unsafe fn elements_slice<'a>(cell: CellPtr) -> &'a [TracedValue] {
    // SAFETY: Caller guarantees `cell` is a valid live `ElementsCell`.
    let cap = unsafe { cell_prefix_ref::<ElementsHeader>(cell) }.capacity as usize;
    if cap == 0 {
        return &[];
    }
    // SAFETY: `16 + cap * 8` bytes were allocated 8-byte aligned and initialized with `TracedValue`.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        slice::from_raw_parts(
            cell.as_ptr()
                .add(ELEMENTS_DATA_OFFSET)
                .cast::<TracedValue>(),
            cap,
        )
    }
}

fn trace_elements_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live, initialized `ElementsCell`.
    for slot in unsafe { elements_slice(cell.cell_ptr()) } {
        if !slot.is_hole() {
            slot.trace(visitor);
        }
    }
}

fn finalize_elements_cell(cell: CellRef<'_>) {
    // SAFETY: Invoked at most once on a dead/tearing-down `ElementsCell` before sweep.
    for slot in unsafe { elements_slice(cell.cell_ptr()) } {
        if !slot.is_hole() {
            slot.clear();
        }
    }
}

/// Static [`CellKind`] for variable-length dense in-heap `ElementsCell` allocations.
pub(crate) static ELEMENTS_CELL_KIND: CellKind = CellKind {
    name: "ElementsCell",
    size: SizeRule::Dynamic(elements_cell_size),
    trace: trace_elements_cell,
    finalize: Some(finalize_elements_cell),
    type_id: untyped_cell_type_id,
};

static ELEMENTS_CELL_SHAPE: CellShape = CellShape {
    kind: &ELEMENTS_CELL_KIND,
};

/// Returns the constant header word (`&ELEMENTS_CELL_SHAPE as u64`) for inline T2 `ElementsCell`
/// TLAB allocation.
#[cfg(feature = "jit")]
#[inline]
#[must_use]
pub(crate) fn elements_shape_word() -> u64 {
    (&raw const ELEMENTS_CELL_SHAPE as usize) as u64
}

/// Handle to a variable-length in-heap `ElementsCell`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Elements(CellPtr);

impl Elements {
    /// Allocates an immortal `capacity = 0` empty singleton in `PermSpace`.
    #[must_use]
    #[cfg(test)]
    pub(crate) fn empty_in(heap: &mut Heap) -> Self {
        Self(
            heap.alloc_perm_dynamic_raw(&ELEMENTS_CELL_SHAPE, ELEMENTS_DATA_OFFSET, |base| {
                // SAFETY: `base` is 8-byte aligned and writable for `ELEMENTS_DATA_OFFSET` bytes.
                unsafe { init_elements_raw(base, 0) };
            }),
        )
    }

    /// Allocates a dense `ElementsCell` of `capacity` slots all initialized to [`RawValue::HOLE`].
    #[must_use]
    pub(crate) fn alloc_in(capacity: u32, heap: &mut Heap) -> Self {
        let total = (capacity as usize)
            .checked_mul(size_of::<TracedValue>())
            .and_then(|n| n.checked_add(ELEMENTS_DATA_OFFSET))
            .expect("ElementsCell byte size overflow");
        Self(
            heap.alloc_dynamic_raw_dirty_lazy_fin(&ELEMENTS_CELL_SHAPE, total, |base| {
                // SAFETY: `base` is 8-byte aligned and writable for `total` bytes; `init_elements_raw`
                // initializes every header field and all `capacity` element slots.
                unsafe { init_elements_raw(base, capacity) };
            }),
        )
    }

    /// Allocates a tightly sized packed `ElementsCell` from `values` and returns its exact
    /// monotonic [`ElementsKind`]. Returns `(None, ElementsKind::Empty)` when `values` is empty.
    #[must_use]
    pub(crate) fn from_slice_in(
        values: &[JsValue],
        heap: &mut Heap,
    ) -> (Option<Self>, ElementsKind) {
        if values.is_empty() {
            return (None, ElementsKind::Empty);
        }
        let len = u32::try_from(values.len()).expect("dense elements length fits in u32");
        let elems = Self::alloc_in(len, heap);
        // SAFETY: `elems` was just allocated and no GC runs while populating it.
        let slots = unsafe { elements_slice(elems.0) };
        let mut kind = ElementsKind::Empty;
        let mut has_obj = false;
        let mut has_rc = false;
        for (i, val) in values.iter().enumerate() {
            kind = join_elements_kind(kind, val, false);
            let traced = value_to_element_traced(val);
            has_obj |= traced.is_gc_cell();
            has_rc |= traced.needs_rc_finalizer();
            drop(slots[i].replace(traced));
        }
        if has_obj {
            mark_dirty_cell(elems.0);
        }
        if has_rc {
            note_elements_rc(elems.0);
        }
        (Some(elems), kind)
    }

    /// Allocates a tightly sized packed `ElementsCell` directly from unmanaged primitive
    /// [`RawValue`]s (`Int32`/`Float64`/`Boolean`/`Null`/`Undefined`, no `Object`/RC/hole),
    /// copying raw words directly without an intermediate `HOLE` fill pass.
    #[cfg(feature = "jit")]
    #[must_use]
    pub(crate) fn from_primitive_raws_in(values: &[RawValue], heap: &mut Heap) -> Option<Self> {
        const _: () = assert!(size_of::<TracedValue>() == size_of::<RawValue>());
        if values.is_empty() {
            return None;
        }
        let len = u32::try_from(values.len()).expect("dense elements length fits in u32");
        let total = values
            .len()
            .checked_mul(size_of::<TracedValue>())
            .and_then(|n| n.checked_add(ELEMENTS_DATA_OFFSET))
            .expect("ElementsCell byte size overflow");
        #[cfg(debug_assertions)]
        for &raw in values {
            debug_assert!(!raw.is_gc_cell() && !raw.is_hole());
        }
        Some(Self(heap.alloc_dynamic_raw_dirty_lazy_fin(
            &ELEMENTS_CELL_SHAPE,
            total,
            |base| {
                // SAFETY: `base` is 8-byte aligned and writable for `total` bytes; every element
                // in `values` is an unmanaged non-RC primitive `RawValue` with identical layout
                // to `TracedValue` (`#[repr(transparent)]` around `Cell<RawValue>`).
                #[allow(clippy::cast_ptr_alignment)]
                unsafe {
                    base.add(ELEMENTS_CAPACITY_OFFSET).cast::<u32>().write(len);
                    base.add(ELEMENTS_FLAGS_OFFSET)
                        .cast::<Cell<u32>>()
                        .write(Cell::new(ElementsFlags::empty().bits()));
                    core::ptr::copy_nonoverlapping(
                        values.as_ptr(),
                        base.add(ELEMENTS_DATA_OFFSET).cast::<RawValue>(),
                        values.len(),
                    );
                }
            },
        )))
    }

    /// Overwrites `[0..values.len())` of a writable non-COW `ElementsCell` with unmanaged
    /// primitive [`RawValue`]s (e.g. sorted numeric array write-back).
    #[cfg(feature = "jit")]
    #[inline]
    pub(crate) fn write_primitive_raws_in_place(self, values: &[RawValue]) {
        debug_assert!(!self.is_cow() && (self.capacity() as usize) >= values.len());
        // SAFETY: `self.0` is live, writable, and has at least `values.len()` slots.
        let slots = unsafe { elements_slice(self.0) };
        for (slot, &raw) in slots.iter().zip(values.iter()) {
            debug_assert!(!raw.is_gc_cell() && !raw.is_hole());
            let prev = slot.replace(TracedValue::clone_from_raw(raw));
            if !prev.is_hole() {
                drop(prev);
            }
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn from_raw_value(raw: RawValue) -> Option<Self> {
        cell_ptr_from_raw_value(raw).map(Self)
    }

    #[inline]
    #[must_use]
    pub(crate) const fn from_cell(cell: CellPtr) -> Self {
        Self(cell)
    }

    #[inline]
    #[must_use]
    pub(crate) const fn cell_ptr(self) -> CellPtr {
        self.0
    }

    #[inline]
    #[must_use]
    pub(crate) fn to_raw_value(self) -> RawValue {
        self.0
            .to_raw_value()
            .expect("ElementsCell fits in 48-bit aligned RawValue")
    }

    #[inline]
    #[must_use]
    pub(crate) fn capacity(self) -> u32 {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        unsafe { cell_prefix_ref::<ElementsHeader>(self.0) }.capacity
    }

    #[inline]
    #[must_use]
    pub(crate) fn flags(self) -> ElementsFlags {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let bits = unsafe { cell_prefix_ref::<ElementsHeader>(self.0) }
            .flags
            .get();
        ElementsFlags::from_bits_truncate(bits)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_cow(self) -> bool {
        self.flags().contains(ElementsFlags::COW)
    }

    #[inline]
    #[allow(dead_code)]
    pub(crate) fn set_cow(self, cow: bool) {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let hdr = unsafe { cell_prefix_ref::<ElementsHeader>(self.0) };
        let mut flags = ElementsFlags::from_bits_truncate(hdr.flags.get());
        flags.set(ElementsFlags::COW, cow);
        hdr.flags.set(flags.bits());
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_raw(self, idx: u32) -> RawValue {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        slots
            .get(idx as usize)
            .map_or(RawValue::HOLE, TracedValue::raw)
    }

    #[inline]
    #[must_use]
    pub(crate) fn has_element(self, idx: u32) -> bool {
        !self.get_raw(idx).is_hole()
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_traced(self, idx: u32) -> Option<TracedValue> {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        let slot = slots.get(idx as usize)?;
        (!slot.is_hole()).then(|| slot.clone())
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_js_value(self, idx: u32) -> Option<JsValue> {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        let slot = slots.get(idx as usize)?;
        (!slot.is_hole()).then(|| slot.to_js_value())
    }

    /// Writes `val` at `idx`, releasing any previous external RC leaf and firing the write barrier.
    /// Caller must ensure `!self.is_cow()` and `idx < self.capacity()`.
    #[inline]
    pub(crate) fn set_raw(self, idx: u32, val: TracedValue) {
        debug_assert!(!self.is_cow());
        let needs_wb = val.is_gc_cell();
        let is_rc = val.needs_rc_finalizer();
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        let prev = slots[idx as usize].replace(val);
        if !prev.is_hole() {
            drop(prev);
        }
        if needs_wb {
            mark_dirty_cell(self.0);
        } else if is_rc {
            note_elements_rc(self.0);
        }
    }

    /// Overwrites a known non-RC slot `idx` with an unmanaged primitive [`RawValue`] (`Int32`,
    /// `Float64`, `Bool`, `Null`, `Undefined`), bypassing RC drop and write barriers.
    ///
    /// Caller must ensure `!self.is_cow()`, `idx < self.capacity()`, and that neither the old slot
    /// nor `raw` holds a GC pointer or external RC leaf.
    #[cfg(feature = "jit")]
    #[inline]
    pub(crate) fn set_raw_primitive_fast(self, idx: u32, raw: RawValue) {
        debug_assert!(!self.is_cow());
        debug_assert!(!raw.is_gc_cell() && !raw.is_hole());
        // SAFETY: `self.0` is a live `ElementsCell`; `idx < capacity`; neither old nor new is RC.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            let base = self.0.as_ptr().add(ELEMENTS_DATA_OFFSET).cast::<RawValue>();
            base.add(idx as usize).write(raw);
        }
    }

    /// Exposes `[0..len]` of a non-COW numeric `ElementsCell` as a mutable [`RawValue`] slice
    /// for zero-copy in-place sorting while no GC runs and no external RC leaves exist.
    ///
    /// # Safety
    /// Caller must guarantee `!self.is_cow()`, `len <= self.capacity() as usize`, no GC runs for
    /// `'a`, every slot in `0..len` holds an unmanaged primitive (`Int32`/`Float64`, no RC/GC
    /// cell), and every value written back is also an unmanaged primitive.
    #[cfg(feature = "jit")]
    #[inline]
    #[allow(clippy::cast_ptr_alignment)]
    pub(crate) unsafe fn as_primitive_raws_mut<'a>(self, len: usize) -> &'a mut [RawValue] {
        debug_assert!(!self.is_cow());
        debug_assert!(len <= self.capacity() as usize);
        // SAFETY: Forwarded from caller; `TracedValue` and `RawValue` share identical 8B layout.
        unsafe {
            let ptr = self.0.as_ptr().add(ELEMENTS_DATA_OFFSET).cast::<RawValue>();
            slice::from_raw_parts_mut(ptr, len)
        }
    }

    /// Clears slot `idx` to [`RawValue::HOLE`], releasing any previous external RC leaf.
    /// Caller must ensure `!self.is_cow()` and `idx < self.capacity()`.
    #[inline]
    pub(crate) fn set_hole(self, idx: u32) {
        debug_assert!(!self.is_cow());
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        if let Some(slot) = slots.get(idx as usize)
            && !slot.is_hole()
        {
            drop(slot.replace(TracedValue::hole()));
        }
    }

    /// Removes slot `idx` (replacing it with [`RawValue::HOLE`]) and returns its value if non-hole.
    /// Caller must ensure `!self.is_cow()`.
    #[inline]
    pub(crate) fn take_slot(self, idx: u32) -> Option<JsValue> {
        debug_assert!(!self.is_cow());
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        let slot = slots.get(idx as usize)?;
        if slot.is_hole() {
            return None;
        }
        let prev = slot.replace(TracedValue::hole());
        let val = prev.to_js_value();
        drop(prev);
        Some(val)
    }

    /// Truncates `[new_len..capacity)` to [`RawValue::HOLE`], releasing any tail RC leaves.
    /// Caller must ensure `!self.is_cow()`.
    pub(crate) fn truncate(self, new_len: u32) {
        debug_assert!(!self.is_cow());
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        let start = (new_len as usize).min(slots.len());
        for slot in &slots[start..] {
            if !slot.is_hole() {
                drop(slot.replace(TracedValue::hole()));
            }
        }
    }

    /// Shifts `[1..len)` left by one position into `[0..len - 1)`, clears `len - 1` to `HOLE`,
    /// and returns the previous element at index `0`. Caller guarantees `!self.is_cow()` and
    /// `0 < len <= self.capacity()`.
    pub(crate) fn shift_left(self, len: u32) -> JsValue {
        debug_assert!(!self.is_cow() && len > 0);
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        let count = (len as usize).min(slots.len());
        if count == 0 {
            return JsValue::undefined();
        }
        let first = slots[0].replace(TracedValue::hole());
        if count > 1 {
            // SAFETY: `self.0` is live, exclusively mutated (non-COW), and `1..count` lies within
            // `capacity`. Moving `TracedValue` bit patterns preserves every external RC refcount
            // 1:1; writing `TracedValue::hole()` into slot `count - 1` avoids double-dropping the
            // moved-left tail element.
            #[allow(clippy::cast_ptr_alignment)]
            unsafe {
                let base = self
                    .0
                    .as_ptr()
                    .add(ELEMENTS_DATA_OFFSET)
                    .cast::<TracedValue>();
                core::ptr::copy(base.add(1), base, count - 1);
                core::ptr::write(base.add(count - 1), TracedValue::hole());
            }
            mark_dirty_cell(self.0);
        }
        if first.is_hole() {
            JsValue::undefined()
        } else {
            first.to_js_value()
        }
    }

    /// Returns `true` if at least one slot in `0..capacity` is not `HOLE`.
    #[inline]
    #[must_use]
    pub(crate) fn has_any_element(self) -> bool {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        unsafe { elements_slice(self.0) }
            .iter()
            .any(|slot| !slot.is_hole())
    }

    /// Counts non-hole elements in `0..limit.min(capacity)`.
    #[must_use]
    pub(crate) fn count_non_hole(self, limit: u32) -> u32 {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        let end = (limit as usize).min(slots.len());
        let mut count = 0u32;
        for slot in &slots[..end] {
            if !slot.is_hole() {
                count += 1;
            }
        }
        count
    }

    /// Appends all existing (non-hole) indices in ascending order into `out`.
    pub(crate) fn collect_keys(self, out: &mut Vec<u32>) {
        // SAFETY: `self.0` is a live, non-forwarded `ElementsCell` while no GC runs.
        let slots = unsafe { elements_slice(self.0) };
        for (i, slot) in slots.iter().enumerate() {
            if !slot.is_hole() {
                out.push(u32::try_from(i).expect("dense element index fits in u32"));
            }
        }
    }

    /// Copies `[start..end)` into a newly allocated writable `ElementsCell` inside `heap`,
    /// keeping `self` rooted across moving GC.
    #[must_use]
    pub(crate) fn slice_clone_in(self, start: u32, end: u32, heap: &mut Heap) -> Self {
        let count = end.saturating_sub(start);
        let src_root = TempRoot::new(self.0);
        let dst = Self::alloc_in(count, heap);
        let live_src = Self(src_root.cell_ptr());
        // SAFETY: Both `live_src` and `dst` are live and no GC runs during the copy loop.
        let src_slots = unsafe { elements_slice(live_src.0) };
        // SAFETY: `dst` was just allocated with `count` slots.
        let dst_slots = unsafe { elements_slice(dst.0) };
        let mut has_obj = false;
        let mut has_rc = false;
        for i in 0..(count as usize) {
            let slot = &src_slots[(start as usize) + i];
            if !slot.is_hole() {
                let cloned = slot.clone();
                has_obj |= cloned.is_gc_cell();
                has_rc |= cloned.needs_rc_finalizer();
                drop(dst_slots[i].replace(cloned));
            }
        }
        if has_obj {
            mark_dirty_cell(dst.0);
        }
        if has_rc {
            note_elements_rc(dst.0);
        }
        dst
    }

    /// Clones `self` into a fresh writable (non-COW) `ElementsCell` of the same capacity.
    #[must_use]
    pub(crate) fn clone_in(self, heap: &mut Heap) -> Self {
        let cap = self.capacity();
        self.slice_clone_in(0, cap, heap)
    }

    /// Returns `self` if writable, or a fresh non-COW clone if [`ElementsFlags::COW`] is set.
    #[must_use]
    pub(crate) fn ensure_writable_in(self, heap: &mut Heap) -> Self {
        if self.is_cow() {
            self.clone_in(heap)
        } else {
            self
        }
    }

    /// Grows `old` to at least `min_cap` (`4 -> 8 -> 16 -> 2x`), cloning COW stores and
    /// preserving all non-hole entries across moving GC via [`TempRoot`].
    #[must_use]
    pub(crate) fn grow_in(old: Self, min_cap: u32, heap: &mut Heap) -> Self {
        let old_cap = old.capacity();
        if old_cap >= min_cap {
            return old.ensure_writable_in(heap);
        }
        let new_cap = next_elements_capacity(old_cap, min_cap);
        if old_cap == 0 {
            return Self::alloc_in(new_cap, heap);
        }
        let old_root = TempRoot::new(old.0);
        let total = (new_cap as usize)
            .checked_mul(size_of::<TracedValue>())
            .and_then(|n| n.checked_add(ELEMENTS_DATA_OFFSET))
            .expect("ElementsCell byte size overflow");
        let mut has_rc = false;
        let grown =
            Self(
                heap.alloc_dynamic_raw_dirty_lazy_fin(&ELEMENTS_CELL_SHAPE, total, |base| {
                    let live_old = Self(old_root.cell_ptr());
                    let old_has_rc = live_old.flags().contains(ElementsFlags::HAS_RC);
                    // SAFETY: `base` is 8-byte aligned and writable for `total` bytes; both `live_old`
                    // and `base` are live and immobile while no GC runs inside this closure.
                    #[allow(clippy::cast_ptr_alignment)]
                    unsafe {
                        base.add(ELEMENTS_CAPACITY_OFFSET)
                            .cast::<u32>()
                            .write(new_cap);
                        base.add(ELEMENTS_FLAGS_OFFSET)
                            .cast::<Cell<u32>>()
                            .write(Cell::new(ElementsFlags::empty().bits()));
                        let dst_data = base.add(ELEMENTS_DATA_OFFSET).cast::<TracedValue>();
                        let src_slots = elements_slice(live_old.0);
                        let copy_len = src_slots.len();
                        if old_has_rc {
                            for (i, src) in src_slots.iter().enumerate() {
                                if src.is_hole() {
                                    dst_data.add(i).write(TracedValue::hole());
                                } else {
                                    let cloned = src.clone();
                                    has_rc |= cloned.needs_rc_finalizer();
                                    dst_data.add(i).write(cloned);
                                }
                            }
                        } else {
                            // Fast path: source has no external RC leaves, so raw bit-copying preserves
                            // all primitives, GC cell pointers, and `HOLE` sentinels in one pass.
                            core::ptr::copy_nonoverlapping(src_slots.as_ptr(), dst_data, copy_len);
                        }
                        for i in copy_len..(new_cap as usize) {
                            dst_data.add(i).write(TracedValue::hole());
                        }
                    }
                }),
            );
        if has_rc {
            note_elements_rc(grown.0);
        }
        grown
    }
}

/// Computes the next dense backing capacity (`0 -> 4 -> 8 -> 16 -> 2x`, saturating at `min_cap`).
#[inline]
#[must_use]
pub(crate) const fn next_elements_capacity(current: u32, min_cap: u32) -> u32 {
    if min_cap == 0 {
        return current;
    }
    let mut cap = if current == 0 {
        4
    } else {
        let doubled = current.saturating_mul(2);
        if doubled < 4 { 4 } else { doubled }
    };
    while cap < min_cap {
        let doubled = cap.saturating_mul(2);
        if doubled <= cap {
            return min_cap;
        }
        cap = doubled;
    }
    cap
}

unsafe fn init_elements_raw(base: *mut u8, capacity: u32) {
    debug_assert!((base as usize).is_multiple_of(CELL_ALIGN));
    // SAFETY: Caller guarantees `base` is 8-byte aligned and covers header + `capacity` slots.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        base.add(ELEMENTS_CAPACITY_OFFSET)
            .cast::<u32>()
            .write(capacity);
        base.add(ELEMENTS_FLAGS_OFFSET)
            .cast::<Cell<u32>>()
            .write(Cell::new(ElementsFlags::empty().bits()));
        let data = base.add(ELEMENTS_DATA_OFFSET).cast::<TracedValue>();
        for i in 0..(capacity as usize) {
            data.add(i).write(TracedValue::hole());
        }
    }
}

// ---- Sparse / Dictionary elements ----

/// Entry stored inside a dictionary-mode [`SparseElementsCell`].
#[derive(Debug, Clone, Trace)]
pub(crate) enum SparseEntry {
    /// Default data property (`writable: true, enumerable: true, configurable: true`).
    Value(TracedValue),
    /// Non-default data or accessor descriptor.
    Descriptor(StoredPropertyDescriptor),
}

impl SparseEntry {
    fn from_descriptor(desc: PropertyDescriptor) -> Self {
        if is_default_data_descriptor(&desc)
            && let Some(val) = desc.value()
        {
            return Self::Value(value_to_element_traced(val));
        }
        Self::Descriptor(StoredPropertyDescriptor::from_property_descriptor(desc))
    }

    fn to_descriptor(&self) -> PropertyDescriptor {
        match self {
            Self::Value(val) => default_data_descriptor(val.to_js_value()),
            Self::Descriptor(stored) => stored.to_property_descriptor(),
        }
    }

    fn has_heap_object(&self) -> bool {
        match self {
            Self::Value(v) => v.is_gc_cell(),
            Self::Descriptor(d) => d.has_heap_object(),
        }
    }
}

/// Heap-managed dictionary element store backing [`ElementsKind::Dictionary`].
#[derive(Debug, Default, Trace)]
pub(crate) struct SparseElementsCell(pub(crate) HeapRefCell<FxHashMap<u32, SparseEntry>>);

/// Handle to a `ManagedCell<SparseElementsCell>`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SparseElements(CellPtr);

impl SparseElements {
    #[must_use]
    pub(crate) fn alloc_in(map: FxHashMap<u32, SparseEntry>, heap: &mut Heap) -> Self {
        Self(heap.alloc_managed_raw(SparseElementsCell(HeapRefCell::new(map))))
    }

    /// Migrates all non-hole entries from an optional dense [`Elements`] cell into a new
    /// [`SparseElementsCell`], preserving moving-GC safety via [`TempRoot`].
    #[must_use]
    pub(crate) fn from_dense_in(dense: Option<Elements>, heap: &mut Heap) -> Self {
        let dense_root = dense.map(|e| TempRoot::new(e.cell_ptr()));
        let sparse = Self::alloc_in(FxHashMap::default(), heap);
        if let Some(root) = dense_root {
            let live_dense = Elements::from_cell(root.cell_ptr());
            // SAFETY: `live_dense` is rooted and no GC runs while populating the map.
            let slots = unsafe { elements_slice(live_dense.0) };
            let mut map = sparse.cell_ref().0.borrow_mut();
            let mut has_obj = false;
            for (i, slot) in slots.iter().enumerate() {
                if !slot.is_hole() {
                    let cloned = slot.clone();
                    has_obj |= cloned.is_gc_cell();
                    let idx = u32::try_from(i).expect("dense element index fits in u32");
                    map.insert(idx, SparseEntry::Value(cloned));
                }
            }
            drop(map);
            if has_obj {
                mark_dirty_cell(sparse.0);
            }
        }
        sparse
    }

    #[inline]
    #[must_use]
    pub(crate) fn from_raw_value(raw: RawValue) -> Option<Self> {
        cell_ptr_from_raw_value(raw).map(Self)
    }

    #[inline]
    #[must_use]
    pub(crate) const fn from_cell(cell: CellPtr) -> Self {
        Self(cell)
    }

    #[inline]
    #[must_use]
    pub(crate) const fn cell_ptr(self) -> CellPtr {
        self.0
    }

    #[inline]
    #[must_use]
    pub(crate) fn to_raw_value(self) -> RawValue {
        self.0
            .to_raw_value()
            .expect("SparseElementsCell fits in 48-bit aligned RawValue")
    }

    #[inline]
    fn cell_ref<'a>(self) -> &'a SparseElementsCell {
        // SAFETY: `self.0` is a live `ManagedCell<SparseElementsCell>` while no GC runs.
        unsafe { managed_payload_ref::<SparseElementsCell>(self.0) }
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_empty(self) -> bool {
        self.cell_ref().0.borrow().is_empty()
    }

    #[inline]
    #[must_use]
    pub(crate) fn contains_key(self, idx: u32) -> bool {
        self.cell_ref().0.borrow().contains_key(&idx)
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_descriptor(self, idx: u32) -> Option<PropertyDescriptor> {
        self.cell_ref()
            .0
            .borrow()
            .get(&idx)
            .map(SparseEntry::to_descriptor)
    }

    pub(crate) fn insert_descriptor(self, idx: u32, desc: PropertyDescriptor) -> bool {
        let entry = SparseEntry::from_descriptor(desc);
        let has_obj = entry.has_heap_object();
        let replaced = self.cell_ref().0.borrow_mut().insert(idx, entry).is_some();
        if has_obj {
            mark_dirty_cell(self.0);
        }
        replaced
    }

    pub(crate) fn remove(self, idx: u32) -> bool {
        let removed = self.cell_ref().0.borrow_mut().remove(&idx).is_some();
        if removed {
            mark_dirty_cell(self.0);
        }
        removed
    }

    #[must_use]
    pub(crate) fn keys_vec(self) -> Vec<u32> {
        self.cell_ref().0.borrow().keys().copied().collect()
    }
}

// ---- ElementsKind monotonic lattice & transition predicates ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ElementValueClass {
    Int32,
    Number,
    Any,
}

#[inline]
fn classify_value(val: &JsValue) -> ElementValueClass {
    match val.variant() {
        JsVariant::Integer32(_) => ElementValueClass::Int32,
        JsVariant::Float64(_) => ElementValueClass::Number,
        _ => ElementValueClass::Any,
    }
}

/// Converts a [`JsValue`] into a [`TracedValue`] suitable for dense [`Elements`] storage,
/// preserving exact `Integer32` vs `Float64` representation (including `-0.0`).
#[inline]
#[must_use]
pub(crate) fn value_to_element_traced(val: &JsValue) -> TracedValue {
    TracedValue::from_js_value(val.clone())
}

/// Returns `true` if `desc` is a standard writable, enumerable, configurable data descriptor.
#[inline]
#[must_use]
pub(crate) fn is_default_data_descriptor(desc: &PropertyDescriptor) -> bool {
    desc.writable() == Some(true)
        && desc.enumerable() == Some(true)
        && desc.configurable() == Some(true)
        && desc.value().is_some()
}

/// Builds a default writable, enumerable, configurable data [`PropertyDescriptor`].
#[inline]
#[must_use]
pub(crate) fn default_data_descriptor(value: JsValue) -> PropertyDescriptor {
    PropertyDescriptorBuilder::new()
        .writable(true)
        .enumerable(true)
        .configurable(true)
        .value(value)
        .build()
}

/// Transitions a dense [`ElementsKind`] to its holey counterpart (no-op for holey/dictionary/typed).
#[inline]
#[must_use]
pub(crate) const fn make_holey(kind: ElementsKind) -> ElementsKind {
    match kind {
        ElementsKind::Empty | ElementsKind::PackedInt32 | ElementsKind::HoleyInt32 => {
            ElementsKind::HoleyInt32
        }
        ElementsKind::PackedNumber | ElementsKind::HoleyNumber => ElementsKind::HoleyNumber,
        ElementsKind::PackedAny | ElementsKind::HoleyAny => ElementsKind::HoleyAny,
        ElementsKind::Dictionary => ElementsKind::Dictionary,
        ElementsKind::TypedInt8
        | ElementsKind::TypedUint8
        | ElementsKind::TypedUint8Clamped
        | ElementsKind::TypedInt16
        | ElementsKind::TypedUint16
        | ElementsKind::TypedInt32
        | ElementsKind::TypedUint32
        | ElementsKind::TypedFloat16
        | ElementsKind::TypedFloat32
        | ElementsKind::TypedFloat64
        | ElementsKind::TypedBigInt64
        | ElementsKind::TypedBigUint64 => kind,
    }
}

/// Computes the monotonic lattice join of `cur` with a new element `val` and hole creation flag.
///
/// Guarantees `-0.0` (a `Float64`) never enters `Int32` and promotes to `Number`.
#[must_use]
pub(crate) fn join_elements_kind(
    cur: ElementsKind,
    val: &JsValue,
    creates_hole: bool,
) -> ElementsKind {
    let cls = classify_value(val);
    let joined = match (cur, cls) {
        (ElementsKind::Empty | ElementsKind::PackedInt32, ElementValueClass::Int32) => {
            ElementsKind::PackedInt32
        }
        (ElementsKind::HoleyInt32, ElementValueClass::Int32) => ElementsKind::HoleyInt32,
        (
            ElementsKind::Empty | ElementsKind::PackedInt32 | ElementsKind::PackedNumber,
            ElementValueClass::Number,
        )
        | (ElementsKind::PackedNumber, ElementValueClass::Int32) => ElementsKind::PackedNumber,
        (ElementsKind::HoleyInt32 | ElementsKind::HoleyNumber, ElementValueClass::Number)
        | (ElementsKind::HoleyNumber, ElementValueClass::Int32) => ElementsKind::HoleyNumber,
        (
            ElementsKind::Empty
            | ElementsKind::PackedInt32
            | ElementsKind::PackedNumber
            | ElementsKind::PackedAny,
            ElementValueClass::Any,
        )
        | (ElementsKind::PackedAny, ElementValueClass::Int32 | ElementValueClass::Number) => {
            ElementsKind::PackedAny
        }
        (
            ElementsKind::HoleyInt32 | ElementsKind::HoleyNumber | ElementsKind::HoleyAny,
            ElementValueClass::Any,
        )
        | (ElementsKind::HoleyAny, ElementValueClass::Int32 | ElementValueClass::Number) => {
            ElementsKind::HoleyAny
        }
        (ElementsKind::Dictionary, _) => ElementsKind::Dictionary,
        (
            ElementsKind::TypedInt8
            | ElementsKind::TypedUint8
            | ElementsKind::TypedUint8Clamped
            | ElementsKind::TypedInt16
            | ElementsKind::TypedUint16
            | ElementsKind::TypedInt32
            | ElementsKind::TypedUint32
            | ElementsKind::TypedFloat16
            | ElementsKind::TypedFloat32
            | ElementsKind::TypedFloat64
            | ElementsKind::TypedBigInt64
            | ElementsKind::TypedBigUint64,
            _,
        ) => cur,
    };
    if creates_hole {
        make_holey(joined)
    } else {
        joined
    }
}

/// Joins two dense [`ElementsKind`] values (used by `concat_dense`).
#[must_use]
pub(crate) const fn merge_dense_kinds(lhs: ElementsKind, rhs: ElementsKind) -> ElementsKind {
    match (lhs, rhs) {
        (ElementsKind::Empty, other) | (other, ElementsKind::Empty) => other,
        (ElementsKind::Dictionary, _) | (_, ElementsKind::Dictionary) => ElementsKind::Dictionary,
        (a, b) => {
            let holey = a.is_holey() || b.is_holey();
            let is_any = matches!(a, ElementsKind::PackedAny | ElementsKind::HoleyAny)
                || matches!(b, ElementsKind::PackedAny | ElementsKind::HoleyAny);
            let is_num = matches!(a, ElementsKind::PackedNumber | ElementsKind::HoleyNumber)
                || matches!(b, ElementsKind::PackedNumber | ElementsKind::HoleyNumber);
            match (is_any, is_num, holey) {
                (true, _, false) => ElementsKind::PackedAny,
                (true, _, true) => ElementsKind::HoleyAny,
                (false, true, false) => ElementsKind::PackedNumber,
                (false, true, true) => ElementsKind::HoleyNumber,
                (false, false, false) => ElementsKind::PackedInt32,
                (false, false, true) => ElementsKind::HoleyInt32,
            }
        }
    }
}

/// Returns `true` when writing `idx` into an object with logical `len`, backing `cap`, and
/// `non_hole` populated slots should transition to [`ElementsKind::Dictionary`].
#[inline]
#[must_use]
pub(crate) const fn should_transition_to_dictionary(
    len: u32,
    idx: u32,
    cap: u32,
    non_hole: u32,
) -> bool {
    if idx >= len.saturating_add(SPARSE_ELEMENTS_THRESHOLD)
        || idx >= cap.saturating_add(SPARSE_ELEMENTS_THRESHOLD)
    {
        return true;
    }
    cap >= SPARSE_ELEMENTS_THRESHOLD && non_hole.saturating_mul(2) < cap
}

/// Returns a human-readable diagnostic name for an [`ElementsKind`].
#[must_use]
pub(crate) const fn elements_kind_name(kind: ElementsKind) -> &'static str {
    match kind {
        ElementsKind::Empty => "Empty",
        ElementsKind::PackedInt32 => "PackedInt32",
        ElementsKind::HoleyInt32 => "HoleyInt32",
        ElementsKind::PackedNumber => "PackedNumber",
        ElementsKind::HoleyNumber => "HoleyNumber",
        ElementsKind::PackedAny => "PackedAny",
        ElementsKind::HoleyAny => "HoleyAny",
        ElementsKind::Dictionary => "Dictionary",
        ElementsKind::TypedInt8 => "TypedInt8",
        ElementsKind::TypedUint8 => "TypedUint8",
        ElementsKind::TypedUint8Clamped => "TypedUint8Clamped",
        ElementsKind::TypedInt16 => "TypedInt16",
        ElementsKind::TypedUint16 => "TypedUint16",
        ElementsKind::TypedInt32 => "TypedInt32",
        ElementsKind::TypedUint32 => "TypedUint32",
        ElementsKind::TypedFloat16 => "TypedFloat16",
        ElementsKind::TypedFloat32 => "TypedFloat32",
        ElementsKind::TypedFloat64 => "TypedFloat64",
        ElementsKind::TypedBigInt64 => "TypedBigInt64",
        ElementsKind::TypedBigUint64 => "TypedBigUint64",
    }
}

#[cfg(test)]
mod tests {
    use boa_heap::{
        CellSpace, Heap, Visitor, drop_raw_weak, raw_value_slot_ref, raw_weak_cell_ptr,
        raw_weak_from_cell,
    };

    use super::*;
    use crate::{Context, JsBigInt, JsString, Source, js_string};

    #[test]
    fn elements_lattice_negative_zero_and_sparse_thresholds() {
        assert_eq!(
            join_elements_kind(ElementsKind::Empty, &JsValue::new(1), false),
            ElementsKind::PackedInt32
        );
        // `-0.0` must promote `Int32` to `Number`, never stay `Int32`.
        assert_eq!(
            join_elements_kind(ElementsKind::PackedInt32, &JsValue::new(-0.0), false),
            ElementsKind::PackedNumber
        );
        assert_eq!(
            join_elements_kind(ElementsKind::PackedInt32, &JsValue::new(1.5), true),
            ElementsKind::HoleyNumber
        );
        assert_eq!(
            join_elements_kind(
                ElementsKind::HoleyNumber,
                &JsValue::new(js_string!("a")),
                false
            ),
            ElementsKind::HoleyAny
        );
        assert_eq!(
            join_elements_kind(ElementsKind::PackedInt32, &JsValue::new(2), true),
            ElementsKind::HoleyInt32
        );
        assert_eq!(make_holey(ElementsKind::Empty), ElementsKind::HoleyInt32);
        assert_eq!(
            make_holey(ElementsKind::PackedNumber),
            ElementsKind::HoleyNumber
        );
        assert_eq!(make_holey(ElementsKind::PackedAny), ElementsKind::HoleyAny);

        assert!(!should_transition_to_dictionary(0, 0, 4, 1));
        assert!(should_transition_to_dictionary(0, 1024, 0, 1));
        assert!(should_transition_to_dictionary(1_000_000, 999_999, 0, 1));
        assert!(!should_transition_to_dictionary(512, 512, 1024, 513));
        assert!(should_transition_to_dictionary(1024, 100, 1024, 100));
    }

    #[test]
    fn elements_cell_cow_truncate_rc_leaves_and_moving_gc() {
        let mut heap = Heap::new();
        heap.set_generational(true);
        heap.set_move_all(true);
        heap.set_verify_on_gc(true);

        let empty = Elements::empty_in(&mut heap);
        assert_eq!(heap.space_of(empty.cell_ptr()), Some(CellSpace::Perm));
        assert_eq!(empty.capacity(), 0);
        assert!(!empty.has_any_element());

        let elems = Elements::grow_in(empty, 1, &mut heap);
        assert_eq!(elems.capacity(), 4);
        assert!(!elems.has_element(0));
        assert!(elems.get_raw(0).is_hole());

        let s1 = JsString::from("elements_cow_rc_leaf_probe_one");
        let s2 = JsString::from("elements_cow_rc_leaf_probe_two");
        let big = JsBigInt::from(999_888_777_666_555_i64);
        assert_eq!(s1.refcount(), Some(1));
        assert_eq!(s2.refcount(), Some(1));

        let child = heap.alloc_managed_raw(123u64);
        elems.set_raw(0, TracedValue::from_string(s1.clone()));
        elems.set_raw(1, TracedValue::from_bigint(big.clone()));
        elems.set_raw(2, TracedValue::from_cell_ptr(child));
        elems.set_raw(3, TracedValue::from_f64(-0.0));
        assert_eq!(s1.refcount(), Some(2));
        assert_eq!(elems.count_non_hole(4), 4);

        // Mark COW and verify `ensure_writable_in` clones without mutating the template.
        elems.set_cow(true);
        assert!(elems.is_cow());
        let weak_template = raw_weak_from_cell(elems.cell_ptr());
        let cloned = elems.ensure_writable_in(&mut heap);
        assert_ne!(cloned.cell_ptr(), elems.cell_ptr());
        assert!(!cloned.is_cow());
        assert_eq!(s1.refcount(), Some(3));
        cloned.set_raw(0, TracedValue::from_string(s2.clone()));
        assert_eq!(s1.refcount(), Some(2));
        assert_eq!(s2.refcount(), Some(2));

        // Truncate tail and ensure `HOLE` entries never double-drop RC leaves.
        cloned.truncate(2);
        assert!(!cloned.has_element(2));
        assert!(!cloned.has_element(3));
        assert_eq!(cloned.count_non_hole(4), 2);

        let root_slot = Cell::new(cloned.to_raw_value());
        let mut rv = Visitor::new();
        rv.visit_raw_value_slot(raw_value_slot_ref(&root_slot));
        heap.collect_minor_with_roots_visitor(&rv);
        let after_minor = Elements::from_raw_value(root_slot.get()).expect("relocated minor");
        assert_ne!(after_minor.cell_ptr(), cloned.cell_ptr());
        assert_eq!(raw_weak_cell_ptr(weak_template), None);
        assert_eq!(drop_raw_weak(weak_template), 0);
        // Template cell was finalized during minor GC, releasing its ref on `s1`.
        assert_eq!(s1.refcount(), Some(1));
        assert_eq!(after_minor.get_js_value(0), Some(JsValue::new(s2.clone())));
        assert_eq!(after_minor.get_js_value(1), Some(JsValue::new(big)));

        // Grow across moving GC + generational old-to-young write barrier.
        heap.collect_with_roots_visitor(&rv);
        let old_elems = Elements::from_raw_value(root_slot.get()).expect("relocated full");
        assert!(heap.is_old(old_elems.cell_ptr()));
        let young_child = heap.alloc_managed_raw(456u64);
        assert!(heap.is_young(young_child));
        old_elems.set_raw(2, TracedValue::from_cell_ptr(young_child));
        assert!(heap.is_logged(old_elems.cell_ptr()));
        heap.collect_minor_with_roots_visitor(&rv);
        let after_wb = Elements::from_raw_value(root_slot.get()).expect("still live");
        assert_ne!(
            after_wb.get_traced(2).and_then(|v| v.as_cell_ptr()),
            Some(young_child)
        );
        assert!(heap.verify_with_visitor(&rv).is_ok());
    }

    #[test]
    fn array_object_cell_elements_kinds_sparse_frozen_and_gc_stress() {
        let mut context = Context::default();
        context.heap_mut().set_generational(true);
        context.heap_mut().set_move_all(true);
        context.heap_mut().set_verify_on_gc(true);

        // 1. Dense zero-copy transitions: Empty -> PackedInt32 -> PackedNumber (-0.0) -> PackedAny.
        let arr = context
            .eval(Source::from_bytes("const a = []; a"))
            .expect("empty array")
            .as_object()
            .expect("object");
        assert_eq!(
            arr.borrow().properties().elements_kind(),
            ElementsKind::Empty
        );

        context
            .eval(Source::from_bytes("a.push(1, 2, 3);"))
            .expect("push ints");
        assert_eq!(
            arr.borrow().properties().elements_kind(),
            ElementsKind::PackedInt32
        );

        context
            .eval(Source::from_bytes("a.push(-0.0);"))
            .expect("push -0.0");
        assert_eq!(
            arr.borrow().properties().elements_kind(),
            ElementsKind::PackedNumber
        );
        let neg_zero_ok = context
            .eval(Source::from_bytes("Object.is(a[3], -0)"))
            .expect("Object.is(-0)");
        assert_eq!(neg_zero_ok.as_boolean(), Some(true));

        context
            .eval(Source::from_bytes("a.push('str');"))
            .expect("push string");
        assert_eq!(
            arr.borrow().properties().elements_kind(),
            ElementsKind::PackedAny
        );

        // 2. `new Array(1_000_000)` must not pre-allocate backing elements.
        let huge = context
            .eval(Source::from_bytes("new Array(1_000_000)"))
            .expect("huge array")
            .as_object()
            .expect("object");
        assert_eq!(huge.array_length(), 1_000_000);
        assert_eq!(
            huge.borrow().properties().elements_kind(),
            ElementsKind::HoleyInt32
        );
        assert!(huge.borrow().properties().dense_elements().is_none());

        // 3. `[1, , 3]` stays `HoleyInt32` (never degrades to Dictionary).
        let holey = context
            .eval(Source::from_bytes("[1, , 3]"))
            .expect("holey literal")
            .as_object()
            .expect("object");
        assert_eq!(holey.array_length(), 3);
        assert_eq!(
            holey.borrow().properties().elements_kind(),
            ElementsKind::HoleyInt32
        );

        // 4. Sparse index transitions to `Dictionary`.
        let sparse = context
            .eval(Source::from_bytes("const sp = [1, 2]; sp[5000] = 3; sp"))
            .expect("sparse array")
            .as_object()
            .expect("object");
        assert_eq!(sparse.array_length(), 5001);
        assert_eq!(
            sparse.borrow().properties().elements_kind(),
            ElementsKind::Dictionary
        );

        // 5. Frozen/sealed arrays & receiver != obj semantics & shrink rollback.
        let checks = context
            .eval(Source::from_bytes(
                r#"
                const frozen = Object.freeze([10, 20]);
                const sealed = Object.seal([30, 40]);
                const parent = [1, 2];
                const sub = Object.create(parent);
                sub.length = 99;
                const locked = [1, 2, 3, 4];
                Object.defineProperty(locked, 2, { configurable: false });
                let shrunk = false;
                try {
                    Object.defineProperty(locked, 'length', { value: 1, writable: false });
                } catch (e) {
                    shrunk = e instanceof TypeError;
                }
                const lenDesc = Object.getOwnPropertyDescriptor(locked, 'length');
                Object.isFrozen(frozen)
                    && Object.isSealed(sealed)
                    && parent.length === 2
                    && sub.length === 99
                    && shrunk
                    && locked.length === 3
                    && lenDesc.writable === false
                    && locked[3] === undefined
                    && locked[2] === 3;
                "#,
            ))
            .expect("exotic semantics checks");
        assert_eq!(checks.as_boolean(), Some(true));

        // 6. Moving + generational + verify_on_gc stress pass.
        context.collect_heap();
        assert!(context.verify_heap().is_ok());
    }

    #[test]
    fn large_array_fill_and_array_like_copy_gc_zeal_stress() {
        let mut context = Context::default();
        context.heap_mut().set_generational(true);
        context.heap_mut().set_move_all(true);
        context.heap_mut().set_verify_on_gc(true);
        context.heap_mut().set_zeal(Some(64));

        let res = context
            .eval(Source::from_bytes(
                r#"
                for (let round = 0; round < 2; round++) {
                    var array = [];
                    array.length = 10000;
                    array.fill(7, 0);
                    var arr = Array.from(array);
                    var obj = { length: arr.length };
                    for (var i = 0; i < obj.length; i++) obj[i] = arr[i];
                    var ta = new Uint8Array(obj);
                    if (ta.length !== 10000 || ta[9999] !== 7) throw new Error("bad ta");
                }
                true
                "#,
            ))
            .expect("large array + array-like TypedArray stress");
        assert_eq!(res.as_boolean(), Some(true));
        context.collect_heap();
        assert!(context.verify_heap().is_ok());
    }
}
