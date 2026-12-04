//! Flat 32-byte [`ObjectHeader`] shared by all JIT v2 JavaScript object cells.
//!
//! Layout (`#[repr(C)]`, 32 bytes, 8-byte aligned): `+0` heap `ShapeCell` word (`HEAP_SHAPE_BIT`),
//! `+8` out-of-object `slots`, `+16` indexed `elements`, `+24` lazy `hash`, `+28` [`ObjectFlags`].

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
// J3-A1 foundation module wired into engine objects in J3-A2/J3-B.
#![allow(dead_code)]

use core::cell::Cell;
use core::mem::{align_of, offset_of, size_of};

use boa_heap::{
    CELL_ALIGN, CellPtr, HEAP_SHAPE_BIT, RawValue, Visitor, cell_prefix_ref,
    cell_ptr_from_raw_value, mark_dirty_cell, raw_value_slot_ref, set_heap_shape,
};
use boa_jit_abi::{
    FORWARDING_BIT, OBJECT_ELEMENTS_OFFSET, OBJECT_FLAGS_OFFSET, OBJECT_HASH_OFFSET,
    OBJECT_HEADER_SIZE, OBJECT_SHAPE_OFFSET, OBJECT_SLOTS_OFFSET, ObjectFlags,
};

const HEADER_FLAGS_MASK: usize = CELL_ALIGN - 1;

/// Leading 32-byte header embedded at offset `0` of every JIT v2 object cell.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ObjectHeader {
    pub(crate) shape: Cell<usize>,
    pub(crate) slots: Cell<RawValue>,
    pub(crate) elements: Cell<RawValue>,
    pub(crate) hash: Cell<u32>,
    pub(crate) flags: Cell<u32>,
}

const _: () = {
    assert!(size_of::<ObjectHeader>() == OBJECT_HEADER_SIZE);
    assert!(align_of::<ObjectHeader>() == CELL_ALIGN);
    assert!(offset_of!(ObjectHeader, shape) == OBJECT_SHAPE_OFFSET);
    assert!(offset_of!(ObjectHeader, slots) == OBJECT_SLOTS_OFFSET);
    assert!(offset_of!(ObjectHeader, elements) == OBJECT_ELEMENTS_OFFSET);
    assert!(offset_of!(ObjectHeader, hash) == OBJECT_HASH_OFFSET);
    assert!(offset_of!(ObjectHeader, flags) == OBJECT_FLAGS_OFFSET);
};

impl ObjectHeader {
    /// Borrows the leading [`ObjectHeader`] of a live, non-forwarded heap-shaped object cell.
    ///
    /// # Safety
    /// Caller guarantees `cell` is live, initialized with [`ObjectHeader`], and immobile for `'a`.
    #[inline]
    #[must_use]
    pub(crate) unsafe fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: Forwarded from caller; `cell_prefix_ref` validates header, alignment, and size.
        unsafe { cell_prefix_ref::<Self>(cell) }
    }

    /// Initializes fields `+8..32` inside a newly allocated heap-shaped cell (`+0..8` untouched).
    ///
    /// # Safety
    /// `cell_base` must be 8-byte aligned and writable for [`OBJECT_HEADER_SIZE`] bytes.
    #[inline]
    pub(crate) unsafe fn init_fields_raw(
        cell_base: *mut u8,
        slots: RawValue,
        elements: RawValue,
        flags: ObjectFlags,
    ) {
        debug_assert!((cell_base as usize).is_multiple_of(CELL_ALIGN));
        // SAFETY: `cell_base` is 8-byte aligned and covers 32 bytes at verified field offsets.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            cell_base
                .add(OBJECT_SLOTS_OFFSET)
                .cast::<Cell<RawValue>>()
                .write(Cell::new(slots));
            cell_base
                .add(OBJECT_ELEMENTS_OFFSET)
                .cast::<Cell<RawValue>>()
                .write(Cell::new(elements));
            cell_base
                .add(OBJECT_HASH_OFFSET)
                .cast::<Cell<u32>>()
                .write(Cell::new(0));
            cell_base
                .add(OBJECT_FLAGS_OFFSET)
                .cast::<Cell<u32>>()
                .write(Cell::new(flags.bits()));
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn shape_ptr(&self) -> CellPtr {
        let word = self.shape.get();
        assert!((word & FORWARDING_BIT) == 0 && (word & HEAP_SHAPE_BIT) != 0);
        CellPtr::from_addr(word & !HEADER_FLAGS_MASK)
            .expect("ObjectHeader shape address must be non-null and aligned")
    }

    #[inline]
    pub(crate) fn set_shape(&self, owner: CellPtr, new_shape: CellPtr) {
        debug_assert_eq!(core::ptr::from_ref(self) as usize, owner.addr());
        set_heap_shape(owner, new_shape);
    }

    #[inline]
    #[must_use]
    pub(crate) fn slots_raw(&self) -> RawValue {
        self.slots.get()
    }

    #[inline]
    #[must_use]
    pub(crate) fn slots_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.slots.get())
    }

    #[inline]
    pub(crate) fn set_slots(&self, owner: CellPtr, new_slots: RawValue) {
        debug_assert_eq!(core::ptr::from_ref(self) as usize, owner.addr());
        self.slots.set(new_slots);
        if new_slots.is_object() {
            mark_dirty_cell(owner);
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn elements_raw(&self) -> RawValue {
        self.elements.get()
    }

    #[inline]
    pub(crate) fn set_elements(&self, owner: CellPtr, new_elements: RawValue) {
        debug_assert_eq!(core::ptr::from_ref(self) as usize, owner.addr());
        self.elements.set(new_elements);
        if new_elements.is_object() {
            mark_dirty_cell(owner);
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn identity_hash(&self) -> u32 {
        let current = self.hash.get();
        if current != 0 {
            return current;
        }
        let assigned = super::next_identity_hash();
        self.hash.set(assigned);
        assigned
    }

    #[inline]
    #[must_use]
    pub(crate) fn flags(&self) -> ObjectFlags {
        ObjectFlags::from_bits_retain(self.flags.get())
    }

    #[inline]
    pub(crate) fn set_flags(&self, flags: ObjectFlags) {
        self.flags.set(flags.bits());
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_extensible(&self) -> bool {
        !self.flags().contains(ObjectFlags::NOT_EXTENSIBLE)
    }

    /// Traces the relocatable `slots` and `elements` slots (`shape` is traced via `HEAP_SHAPE_BIT`).
    #[inline]
    pub(crate) fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.slots));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.elements));
    }
}
