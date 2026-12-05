//! In-heap traced field handles: [`Member`], [`HeapValue`], and [`WeakMember`].

#![forbid(unsafe_code)]

use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;

use boa_jit_abi::RawValue;

use crate::gc::{Heap, Visitor};
use crate::handle::{Gc, HeapCell, NoGc, Value};
use crate::raw::{CellPtr, WeakSlot, raw_value_slot_ref, weak_slot_ref};

/// Arbitrary NaN-boxed value stored inside a GC-managed heap cell.
#[repr(transparent)]
pub struct HeapValue(Cell<RawValue>);

impl HeapValue {
    /// Creates a `HeapValue` initialized from an unrooted [`Value<'_>`].
    #[must_use]
    pub const fn new(value: Value<'_>) -> Self {
        Self(Cell::new(value.raw()))
    }

    /// Creates a `HeapValue` initialized to `undefined`.
    #[must_use]
    pub const fn undefined() -> Self {
        Self(Cell::new(RawValue::UNDEFINED))
    }

    /// Reads this field as an unrooted [`Value<'g>`] bound to `no_gc`.
    #[must_use]
    pub fn get<'g>(&self, no_gc: NoGc<'g>) -> Value<'g> {
        Value::from_raw_in_window(self.0.get(), no_gc)
    }

    /// Writes `value` into this field and invokes the heap write barrier for `owner`.
    ///
    /// # Panics
    /// Panics if `owner`, or an object pointer in `value`, does not belong to `heap`.
    pub fn set(&self, owner: Gc<'_, impl HeapCell>, value: Value<'_>, heap: &Heap) {
        assert!(heap.is_live(owner.cell_ptr()), "HeapValue owner wrong Heap");
        if let Some(ptr) = value.as_cell_ptr() {
            assert!(heap.is_live(ptr), "HeapValue target wrong Heap");
        }
        self.0.set(value.raw());
        heap.write_barrier(owner.cell_ptr(), value.raw());
    }

    /// Returns the raw [`RawValue`] currently stored in this field.
    #[must_use]
    pub fn raw(&self) -> RawValue {
        self.0.get()
    }

    /// Records this field with `visitor` during GC tracing.
    pub fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0));
    }
}

/// Strong, nullable reference field inside a GC-managed heap cell.
#[repr(transparent)]
pub struct Member<T: HeapCell>(HeapValue, PhantomData<*const T>);

impl<T: HeapCell> Member<T> {
    /// Creates a `Member` initialized to a live cell handle.
    #[must_use]
    pub fn new(value: Gc<'_, T>) -> Self {
        Self(HeapValue::new(value.to_value()), PhantomData)
    }

    /// Creates an empty (`null`) `Member`.
    #[must_use]
    pub const fn null() -> Self {
        Self(HeapValue::new(Value::null()), PhantomData)
    }

    /// Returns `true` if this member currently holds `null`.
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.0.raw() == RawValue::NULL
    }

    /// Reads the target cell as [`Gc<'g, T>`], or `None` if `null`.
    ///
    /// # Panics
    /// Panics if a non-null slot does not point to a live cell of type `T` in `no_gc`'s heap.
    #[must_use]
    pub fn get<'g>(&self, no_gc: NoGc<'g>) -> Option<Gc<'g, T>> {
        let raw = self.0.raw();
        if raw == RawValue::NULL {
            return None;
        }
        let ptr = CellPtr::from_object_raw_value(raw).expect("Member holds object CellPtr");
        Some(Gc::from_live(ptr, no_gc))
    }

    /// Writes `value` into this member and invokes the heap write barrier for `owner`.
    ///
    /// # Panics
    /// Panics if `owner` or `value` does not belong to `heap`.
    pub fn set(&self, owner: Gc<'_, impl HeapCell>, value: Gc<'_, T>, heap: &Heap) {
        self.0.set(owner, value.to_value(), heap);
    }

    /// Clears this member to `null`.
    pub fn clear(&self) {
        self.0.0.set(RawValue::NULL);
    }

    /// Records this member's outgoing edge with `visitor` during GC tracing.
    pub fn trace(&self, visitor: &mut Visitor) {
        self.0.trace(visitor);
    }
}

/// Typed weak reference field inside a GC-managed heap cell; cleared automatically on target death.
#[repr(transparent)]
pub struct WeakMember<T: HeapCell>(WeakSlot, PhantomData<*const T>);

impl<T: HeapCell> WeakMember<T> {
    /// Creates a `WeakMember` pointing weakly to `value`.
    #[must_use]
    pub fn new(value: Gc<'_, T>) -> Self {
        Self(WeakSlot::new(Some(value.cell_ptr())), PhantomData)
    }

    /// Creates an empty `WeakMember`.
    #[must_use]
    pub const fn empty() -> Self {
        Self(WeakSlot::new(None), PhantomData)
    }

    /// Returns `true` if this weak member has no target (empty or cleared by GC).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.get().is_none()
    }

    /// Upgrades this weak member to [`Gc<'g, T>`] if its target is still alive in `no_gc`'s heap.
    #[must_use]
    pub fn get<'g>(&self, no_gc: NoGc<'g>) -> Option<Gc<'g, T>> {
        let ptr = self.0.get()?;
        no_gc.heap().is_live(ptr).then(|| Gc::from_live(ptr, no_gc))
    }

    /// Updates this weak member to point weakly to `value`, or clears it if `None`.
    pub fn set(&self, value: Option<Gc<'_, T>>) {
        self.0.set(value.map(Gc::cell_ptr));
    }

    /// Registers this weak slot with `visitor` so GC clears it automatically if its target dies.
    pub fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_weak_slot(weak_slot_ref(&self.0));
    }
}

macro_rules! impl_member_traits {
    ($hv:ident, $m:ident, $wm:ident) => {
        impl Default for $hv {
            fn default() -> Self {
                Self::undefined()
            }
        }
        impl fmt::Debug for $hv {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple("HeapValue").field(&self.0.get()).finish()
            }
        }
        impl<T: HeapCell> Default for $m<T> {
            fn default() -> Self {
                Self::null()
            }
        }
        impl<T: HeapCell> fmt::Debug for $m<T> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple("Member").field(&self.0.raw()).finish()
            }
        }
        impl<T: HeapCell> Default for $wm<T> {
            fn default() -> Self {
                Self::empty()
            }
        }
        impl<T: HeapCell> fmt::Debug for $wm<T> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple("WeakMember").field(&self.0.get()).finish()
            }
        }
    };
}
impl_member_traits!(HeapValue, Member, WeakMember);
