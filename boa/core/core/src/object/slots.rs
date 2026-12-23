//! Variable-length in-heap [`SlotArray`] backing store for out-of-object named properties.
//!
//! Layout (`#[repr(C)]`, `16 + capacity * 8` bytes): `+0` [`CellHeader`], `+8` `capacity: u32`,
//! `+12` `used: Cell<u32>`, `+16..` `[TracedValue; capacity]`. Overwrites and GC finalization
//! release external RC leaves (`JsString`/`JsSymbol`/`JsBigInt`) with zero leak or double-free.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};
use core::slice;

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, RawValue, SizeRule, Trace,
    Visitor, cell_prefix_ref, cell_ptr_from_raw_value, drop_raw_global, mark_dirty_cell,
    raw_global_cell_ptr, raw_global_from_cell, register_cell_finalizer, untyped_cell_type_id,
};
use boa_jit_abi::{SLOT_ARRAY_CAPACITY_OFFSET, SLOT_ARRAY_DATA_OFFSET, SLOT_ARRAY_USED_OFFSET};

use crate::heap::TracedValue;

#[repr(C)]
struct SlotArrayHeader {
    header: CellHeader,
    capacity: u32,
    used: Cell<u32>,
}

const _: () = {
    assert!(size_of::<SlotArrayHeader>() == SLOT_ARRAY_DATA_OFFSET);
    assert!(align_of::<SlotArrayHeader>() == CELL_ALIGN);
    assert!(offset_of!(SlotArrayHeader, capacity) == SLOT_ARRAY_CAPACITY_OFFSET);
    assert!(offset_of!(SlotArrayHeader, used) == SLOT_ARRAY_USED_OFFSET);
    assert!(size_of::<TracedValue>() == CELL_ALIGN && align_of::<TracedValue>() == CELL_ALIGN);
};

fn slot_array_size(cell: CellRef<'_>) -> usize {
    // SAFETY: `capacity` (`u32`) is initialized at 4-byte-aligned offset `8`; reading directly
    // avoids recursing into `CellRef::byte_size`.
    #[allow(clippy::cast_ptr_alignment)]
    let cap = unsafe {
        cell.as_ptr()
            .cast::<u32>()
            .add(SLOT_ARRAY_CAPACITY_OFFSET / size_of::<u32>())
            .read()
    };
    SLOT_ARRAY_DATA_OFFSET + (cap as usize) * size_of::<TracedValue>()
}

unsafe fn slot_slice<'a>(cell: CellPtr) -> &'a [TracedValue] {
    // SAFETY: Caller guarantees `cell` is a live, initialized, non-forwarded `SlotArrayCell`.
    let cap = unsafe { cell_prefix_ref::<SlotArrayHeader>(cell) }.capacity as usize;
    if cap == 0 {
        return &[];
    }
    // SAFETY: `16 + cap * 8` bytes were allocated 8-byte aligned and initialized with `TracedValue`.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        slice::from_raw_parts(
            cell.as_ptr()
                .add(SLOT_ARRAY_DATA_OFFSET)
                .cast::<TracedValue>(),
            cap,
        )
    }
}

fn trace_slot_array(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked during STW GC on a live, initialized `SlotArrayCell`.
    for slot in unsafe { slot_slice(cell.cell_ptr()) } {
        slot.trace(visitor);
    }
}

fn finalize_slot_array(cell: CellRef<'_>) {
    // SAFETY: Invoked at most once on a dead/tearing-down `SlotArrayCell` before sweep.
    for slot in unsafe { slot_slice(cell.cell_ptr()) } {
        slot.clear();
    }
}

static SLOT_ARRAY_KIND: CellKind = CellKind {
    name: "SlotArrayCell",
    size: SizeRule::Dynamic(slot_array_size),
    trace: trace_slot_array,
    finalize: Some(finalize_slot_array),
    type_id: untyped_cell_type_id,
};

static SLOT_ARRAY_SHAPE: CellShape = CellShape {
    kind: &SLOT_ARRAY_KIND,
};

/// Returns the constant header word (`&SLOT_ARRAY_SHAPE as u64`) for inline T2 `SlotArrayCell`
/// TLAB allocation.
#[cfg(feature = "jit")]
#[inline]
#[must_use]
pub(crate) fn slot_array_shape_word() -> u64 {
    (&raw const SLOT_ARRAY_SHAPE as usize) as u64
}

/// Handle to a variable-length in-heap `SlotArrayCell`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotArray(CellPtr);

impl SlotArray {
    /// Allocates an immortal `capacity = 0` empty singleton in `PermSpace`.
    #[must_use]
    pub fn empty_in(heap: &mut Heap) -> Self {
        Self(
            heap.alloc_perm_dynamic_raw(&SLOT_ARRAY_SHAPE, SLOT_ARRAY_DATA_OFFSET, |base| {
                // SAFETY: `base` is 8-byte aligned and writable for 16 bytes.
                unsafe { init_slot_array_raw(base, 0) };
            }),
        )
    }

    /// Allocates a `SlotArrayCell` holding `capacity` slots initialized to `undefined`.
    #[must_use]
    pub fn alloc_in(capacity: u32, heap: &mut Heap) -> Self {
        let total = (capacity as usize)
            .checked_mul(size_of::<TracedValue>())
            .and_then(|n| n.checked_add(SLOT_ARRAY_DATA_OFFSET))
            .expect("SlotArray byte size overflow");
        Self(heap.alloc_dynamic_raw(&SLOT_ARRAY_SHAPE, total, |base| {
            // SAFETY: `base` is 8-byte aligned and writable for `total` bytes.
            unsafe { init_slot_array_raw(base, capacity) };
        }))
    }

    /// Allocates a 3-slot `SlotArrayCell` initialized in place with `(v0, v1, v2)`, skipping
    /// pre-zeroing and registering a GC finalizer only when a slot carries an external RC leaf.
    ///
    /// # Safety
    /// None of `v0`, `v1`, `v2` may hold a young GC-managed cell pointer (since `heap` allocation
    /// may trigger a moving GC before writing them into the newly allocated cell).
    #[must_use]
    pub unsafe fn from_non_gc_3_in(
        v0: TracedValue,
        v1: TracedValue,
        v2: TracedValue,
        heap: &mut Heap,
    ) -> Self {
        debug_assert!(!v0.is_gc_cell() && !v1.is_gc_cell() && !v2.is_gc_cell());
        let needs_fin =
            v0.needs_rc_finalizer() || v1.needs_rc_finalizer() || v2.needs_rc_finalizer();
        let total = SLOT_ARRAY_DATA_OFFSET + 3 * size_of::<TracedValue>();
        let cell = heap.alloc_dynamic_raw_dirty_lazy_fin(&SLOT_ARRAY_SHAPE, total, |base| {
            // SAFETY: `base` is 8-byte aligned and writable for `total` bytes.
            #[allow(clippy::cast_ptr_alignment)]
            unsafe {
                base.add(SLOT_ARRAY_CAPACITY_OFFSET)
                    .cast::<u32>()
                    .write(3u32);
                base.add(SLOT_ARRAY_USED_OFFSET)
                    .cast::<Cell<u32>>()
                    .write(Cell::new(3u32));
                let data = base.add(SLOT_ARRAY_DATA_OFFSET).cast::<TracedValue>();
                data.add(0).write(v0);
                data.add(1).write(v1);
                data.add(2).write(v2);
            }
        });
        if needs_fin {
            register_cell_finalizer(cell);
        }
        Self(cell)
    }

    #[inline]
    #[must_use]
    pub fn from_raw_value(raw: RawValue) -> Option<Self> {
        cell_ptr_from_raw_value(raw).map(Self)
    }

    #[inline]
    #[must_use]
    pub const fn cell_ptr(self) -> CellPtr {
        self.0
    }

    #[inline]
    #[must_use]
    pub fn to_raw_value(self) -> RawValue {
        self.0
            .to_raw_value()
            .expect("SlotArrayCell fits in 48-bit aligned RawValue")
    }

    #[inline]
    #[must_use]
    pub fn capacity(self) -> u32 {
        // SAFETY: `self.0` is a live, non-forwarded `SlotArrayCell` while no GC runs.
        unsafe { cell_prefix_ref::<SlotArrayHeader>(self.0) }.capacity
    }

    #[inline]
    #[must_use]
    pub fn used(self) -> u32 {
        // SAFETY: `self.0` is a live, non-forwarded `SlotArrayCell` while no GC runs.
        unsafe { cell_prefix_ref::<SlotArrayHeader>(self.0) }
            .used
            .get()
    }

    #[inline]
    #[must_use]
    pub fn get(self, idx: u32) -> TracedValue {
        // SAFETY: `self.0` is a live, non-forwarded `SlotArrayCell` while no GC runs.
        let slots = unsafe { slot_slice(self.0) };
        slots[idx as usize].clone()
    }

    #[inline]
    #[must_use]
    pub fn get_raw(self, idx: u32) -> RawValue {
        // SAFETY: `self.0` is a live, non-forwarded `SlotArrayCell` while no GC runs.
        let slots = unsafe { slot_slice(self.0) };
        slots[idx as usize].raw()
    }

    #[inline]
    pub fn set(self, idx: u32, val: TracedValue) {
        let is_gc = val.is_gc_cell();
        // SAFETY: `self.0` is a live, non-forwarded `SlotArrayCell` while no GC runs.
        let hdr = unsafe { cell_prefix_ref::<SlotArrayHeader>(self.0) };
        // SAFETY: Same live cell; `TracedValue` mutates through `Cell`.
        let slots = unsafe { slot_slice(self.0) };
        drop(slots[idx as usize].replace(val));
        if idx + 1 > hdr.used.get() {
            hdr.used.set(idx + 1);
        }
        if is_gc {
            mark_dirty_cell(self.0);
        }
    }

    /// Overwrites an already-in-use non-RC slot `idx` with a non-RC, non-GC primitive [`RawValue`]
    /// (e.g. `RegExp.lastIndex` `Int32`), skipping `TracedValue` drop and write barriers.
    #[cfg(feature = "jit")]
    #[inline]
    pub fn set_raw_primitive_in_place(self, idx: u32, raw: RawValue) {
        debug_assert!(!raw.is_gc_cell());
        // SAFETY: `self.0` is a live `SlotArrayCell`; caller verified old slot is non-RC and `idx < used`.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            let base = self
                .0
                .as_ptr()
                .add(SLOT_ARRAY_DATA_OFFSET)
                .cast::<RawValue>();
            base.add(idx as usize).write(raw);
        }
    }

    /// Grows `old` to at least `min_cap` (`4 -> 8 -> 16 -> 2x`), preserving live entries across GC.
    #[must_use]
    pub fn grow_in(old: Self, min_cap: u32, heap: &mut Heap) -> Self {
        let old_cap = old.capacity();
        if old_cap >= min_cap {
            return old;
        }
        let new_cap = next_capacity(old_cap, min_cap);
        let old_used = old.used();
        if old_used == 0 {
            return Self::alloc_in(new_cap, heap);
        }
        let old_root = raw_global_from_cell(old.0);
        let grown = Self::alloc_in(new_cap, heap);
        let live_old = Self(raw_global_cell_ptr(old_root).expect("rooted SlotArray survived grow"));
        let _ = drop_raw_global(old_root);
        for idx in 0..old_used {
            grown.set(idx, live_old.get(idx));
        }
        grown
    }
}

const fn next_capacity(current: u32, min_cap: u32) -> u32 {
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

unsafe fn init_slot_array_raw(base: *mut u8, capacity: u32) {
    debug_assert!((base as usize).is_multiple_of(CELL_ALIGN));
    // SAFETY: Caller guarantees `base` is 8-byte aligned and covers header + `capacity` slots.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        base.add(SLOT_ARRAY_CAPACITY_OFFSET)
            .cast::<u32>()
            .write(capacity);
        base.add(SLOT_ARRAY_USED_OFFSET)
            .cast::<Cell<u32>>()
            .write(Cell::new(0));
        let data = base.add(SLOT_ARRAY_DATA_OFFSET).cast::<TracedValue>();
        for i in 0..(capacity as usize) {
            data.add(i).write(TracedValue::undefined());
        }
    }
}

#[cfg(test)]
mod tests {
    use boa_heap::{
        CellSpace, Heap, Visitor, drop_raw_weak, raw_value_slot_ref, raw_weak_cell_ptr,
        raw_weak_from_cell,
    };

    use super::*;
    use crate::{JsBigInt, js_string};

    #[test]
    fn slot_array_empty_grow_rc_leaves_and_moving_gc() {
        let mut heap = Heap::new();
        heap.set_generational(true);
        heap.set_move_all(true);
        heap.set_verify_on_gc(true);

        let empty = SlotArray::empty_in(&mut heap);
        assert_eq!(heap.space_of(empty.cell_ptr()), Some(CellSpace::Perm));
        assert_eq!((empty.capacity(), empty.used()), (0, 0));

        let arr4 = SlotArray::grow_in(empty, 1, &mut heap);
        assert_eq!(arr4.capacity(), 4);
        let weak_arr4 = raw_weak_from_cell(arr4.cell_ptr());
        let s1 = js_string!("hello_heap_slot_string_payload");
        let s2 = js_string!("replacement_heap_slot_string");
        let big = JsBigInt::from(123_456_789_012_345_678_i64);
        let child = heap.alloc_managed_raw(42u64);

        arr4.set(0, TracedValue::from_string(s1));
        arr4.set(0, TracedValue::from_string(s2.clone()));
        arr4.set(1, TracedValue::from_bigint(big.clone()));
        arr4.set(2, TracedValue::from_i32(-99));
        arr4.set(3, TracedValue::from_cell_ptr(child));
        assert_eq!(arr4.used(), 4);

        let arr8 = SlotArray::grow_in(arr4, 5, &mut heap);
        assert_eq!((arr8.capacity(), arr8.used()), (8, 4));

        let root_arr = Cell::new(arr8.to_raw_value());
        let mut rv = Visitor::new();
        rv.visit_raw_value_slot(raw_value_slot_ref(&root_arr));
        heap.collect_minor_with_roots_visitor(&rv);
        let after_minor = SlotArray::from_raw_value(root_arr.get()).expect("minor relocated");
        assert_ne!(after_minor.cell_ptr(), arr8.cell_ptr());
        assert_eq!(raw_weak_cell_ptr(weak_arr4), None);
        assert_eq!(drop_raw_weak(weak_arr4), 0);
        let child_minor = after_minor.get(3).as_cell_ptr().expect("minor child");
        assert_ne!(child_minor, child);

        heap.collect_with_roots_visitor(&rv);
        let moved = SlotArray::from_raw_value(root_arr.get()).expect("relocated SlotArray");
        assert_ne!(moved.cell_ptr(), after_minor.cell_ptr());
        assert_eq!(moved.get(0).as_string(), Some(s2));
        assert_eq!(moved.get(1).as_bigint(), Some(big));
        assert_eq!(moved.get(2).as_i32(), Some(-99));
        assert_ne!(moved.get(3).as_cell_ptr().expect("child"), child_minor);

        let young_child = heap.alloc_managed_raw(77u64);
        assert!(heap.is_old(moved.cell_ptr()) && heap.is_young(young_child));
        moved.set(4, TracedValue::from_cell_ptr(young_child));
        assert!(heap.is_logged(moved.cell_ptr()));
        heap.collect_minor_with_roots_visitor(&rv);
        let moved2 = SlotArray::from_raw_value(root_arr.get()).expect("still live");
        assert_ne!(moved2.get(4).as_cell_ptr().expect("young"), young_child);

        let arr16 = SlotArray::grow_in(moved2, 10, &mut heap);
        assert_eq!((arr16.capacity(), arr16.used()), (16, 5));
        root_arr.set(arr16.to_raw_value());
        assert!(heap.verify_with_visitor(&rv).is_ok());
    }
}
