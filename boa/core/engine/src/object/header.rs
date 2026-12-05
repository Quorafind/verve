//! Flat 32-byte [`ObjectHeader`] shared by all JIT v2 JavaScript object cells.
//!
//! Layout (`#[repr(C)]`, 32 bytes, 8-byte aligned): `+0` heap `ShapeCell` word (`HEAP_SHAPE_BIT`),
//! `+8` out-of-object `slots`, `+16` indexed `elements`, `+24` lazy `hash`, `+28` `flags`
//! (low 16 bits hold [`ObjectFlags`], high 16 bits hold transitional `ObjectGuard` borrow state).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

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

use super::shape::v2::ShapeCell;
use super::{BorrowError, BorrowMutError};

const HEADER_FLAGS_MASK: usize = CELL_ALIGN - 1;
const LOW_FLAGS_MASK: u32 = 0x0000_FFFF;
const BORROW_MASK: u32 = 0xFFFF_0000;
const BORROW_SHIFT: u32 = 16;
const BORROW_MUT: u32 = 0xFFFF;
const BORROW_MAX_READERS: u32 = 0xFFFE;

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
    assert!((ObjectFlags::ALL.bits() & BORROW_MASK) == 0);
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
        debug_assert!((flags.bits() & BORROW_MASK) == 0);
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
                .write(Cell::new(flags.bits() & LOW_FLAGS_MASK));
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
        // SAFETY: Both `old_shape` and `new_shape` are live `ShapeCell`s on the mutator thread.
        debug_assert!(core::ptr::eq(
            unsafe { ShapeCell::from_cell(self.shape_ptr()) }.instance_kind,
            unsafe { ShapeCell::from_cell(new_shape) }.instance_kind,
        ));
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

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn raw_identity_hash(&self) -> u32 {
        self.hash.get()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn set_identity_hash(&self, hash: u32) {
        self.hash.set(hash);
    }

    #[inline]
    #[must_use]
    pub(crate) fn flags(&self) -> ObjectFlags {
        ObjectFlags::from_bits_retain(self.flags.get() & LOW_FLAGS_MASK)
    }

    #[inline]
    pub(crate) fn set_flags(&self, flags: ObjectFlags) {
        let high = self.flags.get() & BORROW_MASK;
        self.flags.set(high | (flags.bits() & LOW_FLAGS_MASK));
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_extensible(&self) -> bool {
        !self.flags().contains(ObjectFlags::NOT_EXTENSIBLE)
    }

    #[inline]
    pub(crate) fn set_extensible(&self, extensible: bool) {
        let cur = self.flags();
        let next = if extensible {
            cur.difference(ObjectFlags::NOT_EXTENSIBLE)
        } else {
            cur.union(ObjectFlags::NOT_EXTENSIBLE)
        };
        self.set_flags(next);
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_immutable_proto(&self) -> bool {
        self.flags().contains(ObjectFlags::IMMUTABLE_PROTO)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_prototype(&self) -> bool {
        self.flags().contains(ObjectFlags::IS_PROTOTYPE)
    }

    #[inline]
    pub(crate) fn set_is_prototype(&self) {
        self.set_flags(self.flags().union(ObjectFlags::IS_PROTOTYPE));
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_watched(&self) -> bool {
        self.flags().contains(ObjectFlags::WATCHED)
    }

    #[inline]
    pub(crate) fn set_watched(&self) {
        self.set_flags(self.flags().union(ObjectFlags::WATCHED));
    }

    /// Single bit-test fast guard rejecting objects that are either prototypes or protector-watched.
    #[inline]
    #[must_use]
    pub(crate) fn is_prototype_or_watched(&self) -> bool {
        const MASK: u32 = ObjectFlags::IS_PROTOTYPE.bits() | ObjectFlags::WATCHED.bits();
        (self.flags.get() & MASK) != 0
    }

    #[inline]
    #[must_use]
    pub(crate) fn has_private_elements(&self) -> bool {
        self.flags().contains(ObjectFlags::HAS_PRIVATE_ELEMENTS)
    }

    #[inline]
    pub(crate) fn set_has_private_elements(&self) {
        self.set_flags(self.flags().union(ObjectFlags::HAS_PRIVATE_ELEMENTS));
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_borrowed(&self) -> bool {
        (self.flags.get() >> BORROW_SHIFT) != 0
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_mutably_borrowed(&self) -> bool {
        (self.flags.get() >> BORROW_SHIFT) == BORROW_MUT
    }

    #[inline]
    pub(crate) fn try_acquire_read(&self) -> Result<(), BorrowError> {
        let raw = self.flags.get();
        let state = raw >> BORROW_SHIFT;
        if state >= BORROW_MAX_READERS {
            return Err(BorrowError);
        }
        self.flags
            .set(((state + 1) << BORROW_SHIFT) | (raw & LOW_FLAGS_MASK));
        Ok(())
    }

    #[inline]
    pub(crate) fn release_read(&self) {
        let raw = self.flags.get();
        let state = raw >> BORROW_SHIFT;
        debug_assert!((1..=BORROW_MAX_READERS).contains(&state));
        self.flags
            .set(((state - 1) << BORROW_SHIFT) | (raw & LOW_FLAGS_MASK));
    }

    #[inline]
    pub(crate) fn try_acquire_write(&self) -> Result<(), BorrowMutError> {
        let raw = self.flags.get();
        if (raw >> BORROW_SHIFT) != 0 {
            return Err(BorrowMutError);
        }
        self.flags
            .set((BORROW_MUT << BORROW_SHIFT) | (raw & LOW_FLAGS_MASK));
        Ok(())
    }

    #[inline]
    pub(crate) fn release_write(&self) {
        let raw = self.flags.get();
        debug_assert_eq!(raw >> BORROW_SHIFT, BORROW_MUT);
        self.flags.set(raw & LOW_FLAGS_MASK);
    }

    /// Traces the relocatable `slots` and `elements` slots (`shape` is traced via `HEAP_SHAPE_BIT`).
    #[inline]
    pub(crate) fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.slots));
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.elements));
    }
}
