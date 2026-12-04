//! 8-byte NaN-boxed facade prototypes backed by [`boa_heap::RawGlobalSlot`].
//!
//! [`FacadeValue`] and [`FacadeObject`] prove the J1-3/J1-4 compatibility layout: scalar JS
//! values stay inline while object pointers pack an immobile 48-bit aligned `RawGlobalSlot`
//! address under `OBJECT_TAG`, allowing `Clone` and `Drop` without `&mut Heap` or `unsafe` code.

#![forbid(unsafe_code)]

use core::fmt;
use core::mem::{align_of, size_of};

use boa_heap::{CellPtr, Gc, Heap, HeapCell, NoGc, RawGlobalSlot, RawValue, Value, ValueTag};

/// 8-byte NaN-boxed value facade that roots heap objects through [`RawGlobalSlot`].
#[repr(transparent)]
pub struct FacadeValue(u64);

/// 8-byte reference-counted object facade backed by a single [`RawGlobalSlot`].
#[repr(transparent)]
pub struct FacadeObject(RawGlobalSlot);

const _: () = {
    assert!(size_of::<FacadeValue>() == 8);
    assert!(align_of::<FacadeValue>() == 8);
    assert!(size_of::<FacadeObject>() == 8);
    assert!(align_of::<FacadeObject>() == 8);
};

impl FacadeValue {
    /// Creates a `FacadeValue` holding a signed 32-bit integer inline.
    #[must_use]
    pub const fn from_i32(value: i32) -> Self {
        Self(RawValue::from_i32(value).to_bits())
    }

    /// Creates a `FacadeValue` holding a canonicalized IEEE-754 double inline.
    #[must_use]
    pub const fn from_f64(value: f64) -> Self {
        Self(RawValue::from_f64(value).to_bits())
    }

    /// Creates a `FacadeValue` holding a boolean inline.
    #[must_use]
    pub const fn from_bool(value: bool) -> Self {
        Self(RawValue::from_bool(value).to_bits())
    }

    /// Creates a `FacadeValue` representing JavaScript `null`.
    #[must_use]
    pub const fn null() -> Self {
        Self(RawValue::NULL.to_bits())
    }

    /// Creates a `FacadeValue` representing JavaScript `undefined`.
    #[must_use]
    pub const fn undefined() -> Self {
        Self(RawValue::UNDEFINED.to_bits())
    }

    /// Boxes a [`Value<'_>`] into an 8-byte `FacadeValue`, allocating a [`RawGlobalSlot`] for objects.
    #[must_use]
    pub fn from_heap_value(heap: &Heap, value: Value<'_>) -> Self {
        if value.is_object() {
            let slot = heap.alloc_raw_global(value.raw());
            let bits = slot
                .to_tagged_object_bits()
                .expect("RawGlobalSlot fits in 48-bit aligned pointer space");
            Self(bits)
        } else {
            Self(value.raw().to_bits())
        }
    }

    /// Boxes a live [`Gc<'_, T>`] handle into an 8-byte `FacadeValue`.
    #[must_use]
    pub fn from_gc<T: HeapCell>(heap: &Heap, gc: Gc<'_, T>) -> Self {
        Self::from_heap_value(heap, gc.to_value())
    }

    /// Returns the raw 64-bit NaN-boxed representation stored inside this facade.
    #[must_use]
    pub const fn to_bits(&self) -> u64 {
        self.0
    }

    /// Classifies this facade value's [`ValueTag`].
    #[must_use]
    pub const fn tag(&self) -> ValueTag {
        RawValue::from_bits(self.0).tag()
    }

    /// Returns `true` if this facade carries a [`RawGlobalSlot`]-backed object reference.
    #[must_use]
    pub const fn is_object(&self) -> bool {
        RawValue::from_bits(self.0).is_object()
    }

    /// Returns `true` if this facade represents `null`.
    #[must_use]
    pub const fn is_null(&self) -> bool {
        self.0 == RawValue::NULL.to_bits()
    }

    /// Returns `true` if this facade represents `undefined`.
    #[must_use]
    pub const fn is_undefined(&self) -> bool {
        self.0 == RawValue::UNDEFINED.to_bits()
    }

    /// Extracts an inline `i32` if present.
    #[must_use]
    pub const fn as_i32(&self) -> Option<i32> {
        RawValue::from_bits(self.0).as_i32()
    }

    /// Extracts an `f64` if present.
    #[must_use]
    pub const fn as_f64(&self) -> Option<f64> {
        RawValue::from_bits(self.0).as_f64()
    }

    /// Extracts a `bool` if present.
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        RawValue::from_bits(self.0).as_bool()
    }

    /// Returns the underlying [`RawGlobalSlot`] if this facade holds an object.
    #[must_use]
    pub fn as_raw_slot(&self) -> Option<RawGlobalSlot> {
        RawGlobalSlot::from_tagged_object_bits(self.0)
    }

    /// Returns the current reference count of the backing [`RawGlobalSlot`], or `None` for scalars.
    #[must_use]
    pub fn ref_count(&self) -> Option<u32> {
        self.as_raw_slot().map(RawGlobalSlot::ref_count)
    }

    /// Clones this facade's object handle into a [`FacadeObject`] if it holds an object.
    #[must_use]
    pub fn as_object(&self) -> Option<FacadeObject> {
        let slot = self.as_raw_slot()?;
        slot.inc_ref();
        Some(FacadeObject(slot))
    }

    /// Resolves this facade back into an unrooted [`Value<'g>`], returning `None` if dead or foreign.
    #[must_use]
    pub fn try_to_heap_value<'g>(&self, no_gc: NoGc<'g>) -> Option<Value<'g>> {
        if let Some(slot) = self.as_raw_slot() {
            Value::from_raw_global(slot, no_gc)
        } else {
            Value::from_raw_checked(RawValue::from_bits(self.0), no_gc)
        }
    }

    /// Resolves this facade back into an unrooted [`Value<'g>`] bound to `no_gc`.
    #[must_use]
    pub fn to_heap_value<'g>(&self, no_gc: NoGc<'g>) -> Value<'g> {
        self.try_to_heap_value(no_gc)
            .expect("FacadeValue must refer to a live value in this Heap")
    }

    /// Downcasts an object facade directly to [`Gc<'g, T>`] within `no_gc`.
    #[must_use]
    pub fn as_gc<'g, T: HeapCell>(&self, no_gc: NoGc<'g>) -> Option<Gc<'g, T>> {
        self.try_to_heap_value(no_gc)?.as_gc::<T>(no_gc)
    }

    fn effective_raw(&self) -> RawValue {
        match self.as_raw_slot() {
            Some(slot) => slot.get_raw(),
            None => RawValue::from_bits(self.0),
        }
    }
}

impl Clone for FacadeValue {
    fn clone(&self) -> Self {
        if let Some(slot) = self.as_raw_slot() {
            slot.inc_ref();
        }
        Self(self.0)
    }
}

impl Drop for FacadeValue {
    fn drop(&mut self) {
        if let Some(slot) = self.as_raw_slot() {
            let _ = slot.dec_ref();
        }
    }
}

impl PartialEq for FacadeValue {
    fn eq(&self, other: &Self) -> bool {
        self.effective_raw() == other.effective_raw()
    }
}

impl Eq for FacadeValue {}

impl fmt::Debug for FacadeValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("FacadeValue")
            .field(&self.effective_raw())
            .finish()
    }
}

impl FacadeObject {
    /// Roots a live [`Gc<'_, T>`] handle in a new 8-byte `FacadeObject`.
    #[must_use]
    pub fn from_gc<T: HeapCell>(heap: &Heap, gc: Gc<'_, T>) -> Self {
        Self(heap.alloc_raw_global(gc.to_raw_value()))
    }

    /// Returns the underlying immobile [`RawGlobalSlot`].
    #[must_use]
    pub const fn raw_slot(&self) -> RawGlobalSlot {
        self.0
    }

    /// Returns the current reference count of this object's backing slot.
    #[must_use]
    pub fn ref_count(&self) -> u32 {
        self.0.ref_count()
    }

    /// Returns `true` if `self` and `other` share the exact same [`RawGlobalSlot`].
    #[must_use]
    pub fn slot_eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    /// Reads the [`CellPtr`] stored inside this object's slot, if valid.
    #[must_use]
    pub fn cell_ptr(&self, no_gc: NoGc<'_>) -> Option<CellPtr> {
        Value::from_raw_global(self.0, no_gc)?.as_cell_ptr()
    }

    /// Downcasts this object facade to [`Gc<'g, T>`] within `no_gc`.
    #[must_use]
    pub fn as_gc<'g, T: HeapCell>(&self, no_gc: NoGc<'g>) -> Option<Gc<'g, T>> {
        Value::from_raw_global(self.0, no_gc)?.as_gc::<T>(no_gc)
    }

    /// Widens this object facade into an 8-byte [`FacadeValue`], incrementing the slot refcount.
    #[must_use]
    pub fn to_facade_value(&self) -> FacadeValue {
        self.0.inc_ref();
        let bits = self
            .0
            .to_tagged_object_bits()
            .expect("RawGlobalSlot fits in 48-bit aligned pointer space");
        FacadeValue(bits)
    }
}

impl Clone for FacadeObject {
    fn clone(&self) -> Self {
        self.0.inc_ref();
        Self(self.0)
    }
}

impl Drop for FacadeObject {
    fn drop(&mut self) {
        let _ = self.0.dec_ref();
    }
}

impl PartialEq for FacadeObject {
    fn eq(&self, other: &Self) -> bool {
        self.0.get_raw() == other.0.get_raw()
    }
}

impl Eq for FacadeObject {}

impl fmt::Debug for FacadeObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("FacadeObject")
            .field(&self.0.get_raw())
            .finish()
    }
}
