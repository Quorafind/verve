//! Variable-length, `RefCell`-free in-heap `ContextCell` backing store for lexical and function
//! closure environments (`24 + length * 8` bytes, slots initialized to `TracedValue::hole()`).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::fmt;
use core::mem::{align_of, offset_of, size_of};
use core::slice;

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, RawValue, SizeRule, Trace,
    Visitor, cell_prefix_ref, cell_ptr_from_raw_value, mark_dirty_cell, raw_value_slot_ref,
    untyped_cell_type_id,
};
use boa_jit_abi::{
    CONTEXT_FLAG_POISONED, CONTEXT_FLAGS_OFFSET, CONTEXT_LENGTH_OFFSET, CONTEXT_PARENT_OFFSET,
    CONTEXT_SLOTS_OFFSET,
};

use crate::JsValue;
use crate::heap::TracedValue;
use crate::object::shape::v2::TempRoot;

/// Fixed 24-byte header prefix of a variable-length in-heap `ContextCell`.
#[repr(C)]
pub(crate) struct ContextHeader {
    pub(crate) header: CellHeader,
    pub(crate) parent: Cell<RawValue>,
    pub(crate) length: u32,
    pub(crate) flags: Cell<u32>,
}

const _: () = {
    assert!(size_of::<ContextHeader>() == CONTEXT_SLOTS_OFFSET && CONTEXT_SLOTS_OFFSET == 24);
    assert!(align_of::<ContextHeader>() == CELL_ALIGN && size_of::<TracedValue>() == CELL_ALIGN);
    assert!(
        offset_of!(ContextHeader, header) == 0
            && offset_of!(ContextHeader, parent) == CONTEXT_PARENT_OFFSET
            && offset_of!(ContextHeader, length) == CONTEXT_LENGTH_OFFSET
            && offset_of!(ContextHeader, flags) == CONTEXT_FLAGS_OFFSET
    );
};

/// Returns the parent `ContextCell` pointer stored at `ContextHeader::parent`, if any.
///
/// # Safety
/// `cell` must be a live, non-forwarded `ContextCell` under no-GC.
#[cfg(feature = "jit")]
#[inline]
pub(crate) unsafe fn context_cell_parent(cell: CellPtr) -> Option<CellPtr> {
    // SAFETY: Caller guarantees `cell` is a live `ContextCell` under no-GC.
    let raw = unsafe { cell_prefix_ref::<ContextHeader>(cell) }
        .parent
        .get();
    cell_ptr_from_raw_value(raw)
}

fn context_cell_size(cell: CellRef<'_>) -> usize {
    // SAFETY: `length` (`u32`) is initialized at 4-byte-aligned offset `16`; reading directly
    // avoids recursing into `CellRef::byte_size`.
    #[allow(clippy::cast_ptr_alignment)]
    let len = unsafe {
        cell.as_ptr()
            .cast::<u32>()
            .add(CONTEXT_LENGTH_OFFSET / size_of::<u32>())
            .read()
    };
    CONTEXT_SLOTS_OFFSET + (len as usize) * size_of::<TracedValue>()
}

unsafe fn context_slots<'a>(cell: CellPtr) -> &'a [TracedValue] {
    // SAFETY: Caller guarantees `cell` is a live, initialized, non-forwarded `ContextCell`.
    let len = unsafe { cell_prefix_ref::<ContextHeader>(cell) }.length as usize;
    if len == 0 {
        return &[];
    }
    // SAFETY: `24 + len * 8` bytes were allocated 8-byte aligned and initialized with `TracedValue`.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        slice::from_raw_parts(cell.as_ptr().add(CONTEXT_SLOTS_OFFSET).cast(), len)
    }
}

fn trace_context_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked during STW GC on a live, initialized `ContextCell`.
    let hdr = unsafe { cell_prefix_ref::<ContextHeader>(cell.cell_ptr()) };
    visitor.visit_raw_value_slot(raw_value_slot_ref(&hdr.parent));
    // SAFETY: Same live cell; `0..length` slots are initialized `TracedValue`s.
    for slot in unsafe { context_slots(cell.cell_ptr()) } {
        slot.trace(visitor);
    }
}

fn finalize_context_cell(cell: CellRef<'_>) {
    // SAFETY: Invoked at most once on a dead/tearing-down `ContextCell` before sweep;
    // releases any external RC leaves (`JsString`, `JsSymbol`, `JsBigInt`).
    for slot in unsafe { context_slots(cell.cell_ptr()) } {
        slot.clear();
    }
}

pub(crate) static CONTEXT_CELL_KIND: CellKind = CellKind {
    name: "ContextCell",
    size: SizeRule::Dynamic(context_cell_size),
    trace: trace_context_cell,
    finalize: Some(finalize_context_cell),
    type_id: untyped_cell_type_id,
};

pub(crate) static CONTEXT_CELL_SHAPE: CellShape = CellShape {
    kind: &CONTEXT_CELL_KIND,
};

/// 8-byte relocatable in-heap handle referencing a variable-length `ContextCell`.
#[repr(transparent)]
pub(crate) struct ContextCellHandle(Cell<RawValue>);

const _: () = assert!(size_of::<ContextCellHandle>() == 8 && align_of::<ContextCellHandle>() == 8);

impl Trace for ContextCellHandle {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0));
    }
}

impl Clone for ContextCellHandle {
    #[inline]
    fn clone(&self) -> Self {
        Self(Cell::new(self.0.get()))
    }
}

impl fmt::Debug for ContextCellHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ContextCellHandle")
            .field(&self.0.get())
            .finish()
    }
}

impl ContextCellHandle {
    #[inline]
    #[must_use]
    pub(crate) fn from_cell_ptr(cell: CellPtr) -> Self {
        Self(Cell::new(
            cell.to_raw_value()
                .expect("ContextCell fits in 48-bit aligned RawValue"),
        ))
    }

    /// Allocates a new `ContextCell` with `length` slots initialized to `TracedValue::hole()`.
    #[must_use]
    pub(crate) fn alloc_in(parent: Option<CellPtr>, length: u32, heap: &mut Heap) -> Self {
        let total = context_byte_size(length);
        let parent_root = parent.map(TempRoot::new);
        let cell = heap.alloc_dynamic_raw(&CONTEXT_CELL_SHAPE, total, |base| {
            let parent_raw = parent_root.as_ref().map_or(RawValue::NULL, |r| {
                r.cell_ptr()
                    .to_raw_value()
                    .expect("parent ContextCell fits in RawValue")
            });
            // SAFETY: `base` is 8-byte aligned and writable for `total` bytes.
            unsafe { init_context_cell_raw(base, parent_raw, length, 0) };
        });
        if parent_root.is_some() {
            mark_dirty_cell(cell);
        }
        Self::from_cell_ptr(cell)
    }

    /// Allocates a larger `ContextCell`, copying `parent`, `flags`, and live slots from `old_cell`.
    #[must_use]
    pub(crate) fn grow_raw_in(old_cell: CellPtr, new_length: u32, heap: &mut Heap) -> CellPtr {
        // SAFETY: `old_cell` is a live `ContextCell` on entry.
        let old_hdr = unsafe { cell_prefix_ref::<ContextHeader>(old_cell) };
        if new_length <= old_hdr.length {
            return old_cell;
        }
        let old_flags = old_hdr.flags.get();
        let old_root = TempRoot::new(old_cell);
        let total = context_byte_size(new_length);
        let new_cell = heap.alloc_dynamic_raw(&CONTEXT_CELL_SHAPE, total, |base| {
            let live_old = old_root.cell_ptr();
            // SAFETY: `live_old` is rooted and live; reading its `parent` field is sound.
            let parent_raw = unsafe { cell_prefix_ref::<ContextHeader>(live_old) }
                .parent
                .get();
            // SAFETY: `base` is 8-byte aligned and writable for `total` bytes.
            unsafe { init_context_cell_raw(base, parent_raw, new_length, old_flags) };
        });
        let new_handle = Self::from_cell_ptr(new_cell);
        // SAFETY: Both `old_root` and `new_cell` are live and no GC runs during copy.
        for (idx, slot) in unsafe { context_slots(old_root.cell_ptr()) }
            .iter()
            .enumerate()
        {
            new_handle.set_raw(idx as u32, slot.clone());
        }
        if new_handle.parent().is_some() {
            mark_dirty_cell(new_cell);
        }
        new_cell
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn grow_in(&self, new_length: u32, heap: &mut Heap) -> bool {
        let old = self.cell_ptr();
        let new_cell = Self::grow_raw_in(old, new_length, heap);
        if new_cell == old {
            return false;
        }
        self.replace_cell_ptr(new_cell);
        true
    }

    #[inline]
    pub(crate) fn replace_cell_ptr(&self, cell: CellPtr) {
        self.0
            .set(cell.to_raw_value().expect("ContextCell fits in RawValue"));
    }

    #[inline]
    #[must_use]
    pub(crate) fn cell_ptr(&self) -> CellPtr {
        cell_ptr_from_raw_value(self.0.get()).expect("ContextCellHandle references live cell")
    }

    #[inline]
    fn header(&self) -> &ContextHeader {
        // SAFETY: `self.cell_ptr()` is a live, non-forwarded `ContextCell` while no GC runs.
        unsafe { cell_prefix_ref::<ContextHeader>(self.cell_ptr()) }
    }

    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> u32 {
        self.header().length
    }

    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn parent(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.header().parent.get())
    }

    #[inline]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_poisoned(&self) -> bool {
        (self.header().flags.get() & CONTEXT_FLAG_POISONED) != 0
    }

    #[inline]
    pub(crate) fn set_poisoned(&self, poisoned: bool) {
        let flags = &self.header().flags;
        let cur = flags.get();
        flags.set(if poisoned {
            cur | CONTEXT_FLAG_POISONED
        } else {
            cur & !CONTEXT_FLAG_POISONED
        });
    }

    #[inline]
    #[track_caller]
    #[must_use]
    pub(crate) fn get(&self, idx: u32) -> Option<JsValue> {
        // SAFETY: `self.cell_ptr()` is a live, non-forwarded `ContextCell` while no GC runs.
        let slot = &unsafe { context_slots(self.cell_ptr()) }[idx as usize];
        (!slot.is_hole()).then(|| slot.to_js_value())
    }

    #[inline]
    #[track_caller]
    pub(crate) fn set(&self, idx: u32, val: JsValue) {
        self.set_raw(idx, TracedValue::from_js_value(val));
    }

    #[inline]
    #[track_caller]
    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn get_raw(&self, idx: u32) -> RawValue {
        // SAFETY: `self.cell_ptr()` is a live, non-forwarded `ContextCell` while no GC runs.
        let slots = unsafe { context_slots(self.cell_ptr()) };
        slots[idx as usize].raw()
    }

    #[inline]
    #[track_caller]
    pub(crate) fn set_raw(&self, idx: u32, val: TracedValue) {
        let cell = self.cell_ptr();
        let is_gc = val.is_gc_cell();
        // SAFETY: `cell` is a live, non-forwarded `ContextCell` while no GC runs.
        let slots = unsafe { context_slots(cell) };
        drop(slots[idx as usize].replace(val));
        if is_gc {
            mark_dirty_cell(cell);
        }
    }

    #[inline]
    #[track_caller]
    pub(crate) fn clear_slot(&self, idx: u32) {
        self.set_raw(idx, TracedValue::hole());
    }
}

fn context_byte_size(length: u32) -> usize {
    (length as usize)
        .checked_mul(size_of::<TracedValue>())
        .and_then(|n| n.checked_add(CONTEXT_SLOTS_OFFSET))
        .expect("ContextCell byte size overflow")
}

/// # Safety
/// `base` must be 8-byte aligned and writable for `24 + length * 8` bytes.
#[allow(clippy::cast_ptr_alignment)]
unsafe fn init_context_cell_raw(base: *mut u8, parent: RawValue, length: u32, flags: u32) {
    debug_assert!((base as usize).is_multiple_of(CELL_ALIGN));
    // SAFETY: Caller guarantees `base` covers `ContextHeader` + `length` `TracedValue` slots.
    unsafe {
        base.add(CONTEXT_PARENT_OFFSET)
            .cast::<Cell<RawValue>>()
            .write(Cell::new(parent));
        base.add(CONTEXT_LENGTH_OFFSET).cast::<u32>().write(length);
        base.add(CONTEXT_FLAGS_OFFSET)
            .cast::<Cell<u32>>()
            .write(Cell::new(flags));
        let slots = base.add(CONTEXT_SLOTS_OFFSET).cast::<TracedValue>();
        for i in 0..(length as usize) {
            slots.add(i).write(TracedValue::hole());
        }
    }
}
