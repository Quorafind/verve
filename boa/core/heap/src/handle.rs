//! Unrooted short-window GC handles: [`HeapCell`], [`NoGc`], [`Gc`], and [`Value`].

#![forbid(unsafe_code)]

use core::fmt;
use core::marker::PhantomData;

use boa_jit_abi::{RawValue, ValueTag};

use crate::gc::Heap;
use crate::raw::{CellHeader, CellPtr, RawGlobalSlot, deref_cell};

/// Fixed-size `#[repr(C)]` heap cell whose leading field at offset 0 is a [`CellHeader`].
pub trait HeapCell: 'static {
    /// Returns the [`CellHeader`] stored at offset 0 of this cell.
    fn cell_header(&self) -> CellHeader;
}

/// Proof token borrowing [`Heap`] immutably to guarantee no GC or allocation runs during `'g`.
#[derive(Clone, Copy)]
pub struct NoGc<'g>(pub(crate) &'g Heap);

impl<'g> NoGc<'g> {
    pub(crate) const fn heap(self) -> &'g Heap {
        self.0
    }
    pub(crate) const fn heap_id(self) -> u64 {
        self.0.id()
    }
}

impl fmt::Debug for NoGc<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NoGc").field(&self.0.id()).finish()
    }
}

/// Unrooted, zero-overhead handle to a live heap cell of type `T`, bound to a [`NoGc<'g>`] window.
pub struct Gc<'g, T: HeapCell> {
    ptr: CellPtr,
    _marker: PhantomData<(&'g NoGc<'g>, *const T)>,
}

impl<'g, T: HeapCell> Gc<'g, T> {
    pub(crate) fn from_live(ptr: CellPtr, no_gc: NoGc<'g>) -> Self {
        let cell = no_gc
            .heap()
            .cell_ref(ptr)
            .expect("Gc target must be live in Heap");
        assert!(
            cell.heap_shape().is_none() && no_gc.heap().shape_matches_type::<T>(cell.shape()),
            "cell shape mismatches requested HeapCell type"
        );
        Self {
            ptr,
            _marker: PhantomData,
        }
    }

    /// Borrows the underlying cell for the full `'g` no-GC window.
    #[allow(clippy::should_implement_trait)]
    #[must_use]
    pub fn as_ref(&self) -> &'g T {
        deref_cell::<'g, T>(self.ptr)
    }

    /// Returns the raw [`CellPtr`] address of this cell.
    #[must_use]
    pub const fn cell_ptr(self) -> CellPtr {
        self.ptr
    }

    /// Encodes this cell pointer as a NaN-boxed object [`RawValue`].
    ///
    /// # Panics
    /// Panics if the cell address exceeds the 48-bit NaN-boxed pointer space.
    #[must_use]
    pub fn to_raw_value(self) -> RawValue {
        self.ptr
            .to_raw_value()
            .expect("live cell fits in 48-bit aligned RawValue")
    }

    /// Widens this typed handle into an unrooted [`Value<'g>`].
    #[must_use]
    pub fn to_value(self) -> Value<'g> {
        Value::from_gc(self)
    }

    /// Returns `true` if `self` and `other` refer to the exact same heap cell.
    #[must_use]
    pub fn ptr_eq<U: HeapCell>(self, other: Gc<'_, U>) -> bool {
        self.ptr == other.ptr
    }
}

macro_rules! impl_copy_handle_traits {
    ($name:ident<$lt:lifetime, $t:ident: HeapCell> => $field:ident) => {
        impl<$t: HeapCell> Clone for $name<'_, $t> {
            fn clone(&self) -> Self {
                *self
            }
        }
        impl<$t: HeapCell> Copy for $name<'_, $t> {}
        impl<$t: HeapCell> PartialEq for $name<'_, $t> {
            fn eq(&self, o: &Self) -> bool {
                self.$field == o.$field
            }
        }
        impl<$t: HeapCell> Eq for $name<'_, $t> {}
        impl<$t: HeapCell> fmt::Debug for $name<'_, $t> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($name))
                    .field(&self.$field)
                    .finish()
            }
        }
    };
}
impl_copy_handle_traits!(Gc<'g, T: HeapCell> => ptr);

/// Unrooted NaN-boxed value bound to a [`NoGc<'g>`] window.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Value<'g> {
    raw: RawValue,
    _no_gc: PhantomData<NoGc<'g>>,
}

macro_rules! value_methods {
    (
        ctors: $(#[doc = $cdoc:expr] $cname:ident($($arg:ident: $aty:ty),*) => $cbody:expr;)*
        getters: $(#[doc = $gdoc:expr] $gname:ident -> $gret:ty : |$r:ident| $gbody:expr;)*
    ) => {
        $(#[doc = $cdoc] #[must_use] pub const fn $cname($($arg: $aty),*) -> Self { Self::from_raw($cbody) })*
        $(#[doc = $gdoc] #[must_use] pub const fn $gname(self) -> $gret { let $r = self.raw; $gbody })*
    };
}

impl<'g> Value<'g> {
    const fn from_raw(raw: RawValue) -> Self {
        Self {
            raw,
            _no_gc: PhantomData,
        }
    }

    pub(crate) fn from_raw_in_window(raw: RawValue, no_gc: NoGc<'g>) -> Self {
        if let Some(ptr) = CellPtr::from_object_raw_value(raw) {
            assert!(no_gc.heap().is_live(ptr), "Value object not live in Heap");
        }
        Self::from_raw(raw)
    }

    /// Validates and wraps a [`RawValue`] inside the `no_gc` window, returning `None` if an
    /// object pointer does not point to a live cell in `no_gc`'s heap.
    #[must_use]
    pub fn from_raw_checked(raw: RawValue, no_gc: NoGc<'g>) -> Option<Self> {
        if raw.is_object() {
            let ptr = CellPtr::from_object_raw_value(raw)?;
            if !no_gc.heap().is_live(ptr) {
                return None;
            }
        }
        Some(Self::from_raw(raw))
    }

    /// Reads the [`RawValue`] stored in a live [`RawGlobalSlot`] into an unrooted [`Value<'g>`].
    ///
    /// Returns `None` if `slot` has reference count `0` or holds a dead object pointer.
    #[must_use]
    pub fn from_raw_global(slot: RawGlobalSlot, no_gc: NoGc<'g>) -> Option<Self> {
        if slot.ref_count() == 0 {
            return None;
        }
        Self::from_raw_checked(slot.get_raw(), no_gc)
    }

    /// Encodes a live [`Gc<'g, T>`] handle as a [`Value<'g>`].
    #[must_use]
    pub fn from_gc<T: HeapCell>(gc: Gc<'g, T>) -> Self {
        Self::from_raw(gc.to_raw_value())
    }

    value_methods! {
        ctors:
            #[doc = "Encodes a signed 32-bit integer value."] from_i32(v: i32) => RawValue::from_i32(v);
            #[doc = "Encodes an IEEE-754 double, canonicalizing `NaN`."] from_f64(v: f64) => RawValue::from_f64(v);
            #[doc = "Encodes a boolean value."] from_bool(v: bool) => RawValue::from_bool(v);
            #[doc = "Returns JavaScript `null`."] null() => RawValue::NULL;
            #[doc = "Returns JavaScript `undefined`."] undefined() => RawValue::UNDEFINED;
            #[doc = "Returns the internal `HOLE` sentinel."] hole() => RawValue::HOLE;
        getters:
            #[doc = "Returns the underlying NaN-boxed [`RawValue`]."] raw -> RawValue : |r| r;
            #[doc = "Classifies this value into its [`ValueTag`]."] tag -> ValueTag : |r| r.tag();
            #[doc = "Returns `true` if `null`."] is_null -> bool : |r| r.to_bits() == RawValue::NULL.to_bits();
            #[doc = "Returns `true` if `undefined`."] is_undefined -> bool : |r| r.to_bits() == RawValue::UNDEFINED.to_bits();
            #[doc = "Returns `true` if `HOLE`."] is_hole -> bool : |r| r.is_hole();
            #[doc = "Returns `true` if an object pointer."] is_object -> bool : |r| r.is_object();
            #[doc = "Extracts an inline `i32`."] as_i32 -> Option<i32> : |r| r.as_i32();
            #[doc = "Extracts an `f64`."] as_f64 -> Option<f64> : |r| r.as_f64();
            #[doc = "Extracts a `bool`."] as_bool -> Option<bool> : |r| r.as_bool();
    }

    /// Extracts the underlying [`CellPtr`] if this value carries a valid object pointer.
    #[must_use]
    pub fn as_cell_ptr(self) -> Option<CellPtr> {
        CellPtr::from_object_raw_value(self.raw)
    }

    /// Downcasts an object value to [`Gc<'g, T>`] after verifying liveness and cell type.
    #[must_use]
    pub fn as_gc<T: HeapCell>(self, no_gc: NoGc<'g>) -> Option<Gc<'g, T>> {
        let ptr = self.as_cell_ptr()?;
        let cell = no_gc.heap().cell_ref(ptr)?;
        if cell.heap_shape().is_some() {
            return None;
        }
        no_gc
            .heap()
            .shape_matches_type::<T>(cell.shape())
            .then(|| Gc::from_live(ptr, no_gc))
    }
}

impl fmt::Debug for Value<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Value").field(&self.raw).finish()
    }
}
