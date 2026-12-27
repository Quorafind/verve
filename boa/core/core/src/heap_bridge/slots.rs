//! In-heap GC slot wrappers backed directly by [`boa_heap`].
//!
//! - [`HeapVal`]: 8-byte `TracedValue` (bare `CellPtr` for objects + direct RC leaves).
//! - [`HeapObj<T>`]: 8-byte `Cell<RawValue>` bare heap object slot (relocatable, zero cycle leak).
//! - [`HeapWeakObj<T>`]: 8-byte in-heap [`WeakSlot`] for objects.
//! - [`HeapBox<T>`]: 8-byte `Cell<RawValue>` bare heap pointer to `ManagedCell<T>`.
//! - [`HeapWeakBox<T>`]: 8-byte in-heap [`WeakSlot`] for `HeapBox<T>`.
//! - [`HeapRefCell<T>`]: transparent wrapper over `std::cell::RefCell<T>`.
//! - [`RootedBox<T>`]: 8-byte `RawGlobalSlot`-rooted box for handles that may escape outside `Vm`
//!   (such as `Realm`, `Script`, and `Module`).

#![forbid(unsafe_code)]

use core::cell::{Cell, RefCell};
use core::fmt;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;
use core::mem::{align_of, size_of};
use core::ops::Deref;

use boa_heap::{
    CellPtr, Heap, RawGlobalSlot, RawValue, Trace, ValueTag, Visitor, WeakSlot,
    cell_ptr_from_raw_value, clone_raw_global, drop_raw_global, raw_global_cell_ptr,
    raw_global_equals, raw_global_from_cell_immobile, raw_value_slot_ref, weak_slot_ref,
};

use crate::builtins::Number;
use crate::object::internal_methods::InternalObjectMethods;
use crate::object::{
    BorrowError, BorrowMutError, ErasedObjectData, JsObject, JsPrototype, NativeObject,
    ObjectGuard, ObjectGuardMut, Ref, RefMut, cell_borrow, cell_borrow_mut, cell_downcast_mut,
    cell_downcast_ref, cell_identity_hash, cell_is, cell_is_array, cell_is_callable,
    cell_is_constructor, cell_to_js_object, cell_try_borrow, cell_try_borrow_mut, cell_vtable,
    managed_box_ref,
};
use crate::value::hash::{hash_null, hash_number, hash_undefined};
use crate::{JsBigInt, JsString, JsSymbol, JsValue, JsVariant};

use super::TracedValue;

/// In-heap JavaScript value slot backed by [`TracedValue`].
#[repr(transparent)]
#[derive(Clone, Debug, Default)]
pub struct HeapVal(TracedValue);

impl Trace for HeapVal {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        Trace::trace(&self.0, visitor);
    }
}

impl HeapVal {
    /// Wraps a [`JsValue`] into an in-heap slot.
    #[inline]
    #[must_use]
    pub fn from_js_value(value: JsValue) -> Self {
        Self(TracedValue::from_js_value(value))
    }

    /// Wraps a GC-managed object `CellPtr` directly into an in-heap slot without creating a
    /// `GlobalSlot` handle.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn from_cell_ptr(ptr: CellPtr) -> Self {
        Self(TracedValue::from_cell_ptr(ptr))
    }

    /// Clones a raw NaN-boxed value (retaining any external RC leaf) into an in-heap slot without
    /// materializing `HeapString`s or creating `GlobalSlot` handles.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn clone_from_raw(raw: RawValue) -> Self {
        Self(TracedValue::clone_from_raw(raw))
    }

    /// Clones the stored slot out as a rooted [`JsValue`].
    #[inline]
    #[must_use]
    pub fn to_js_value(&self) -> JsValue {
        self.0.to_js_value()
    }

    /// Returns the raw NaN-boxed representation without cloning any external RC leaf.
    #[inline]
    #[must_use]
    pub(crate) fn raw(&self) -> RawValue {
        self.0.raw()
    }

    /// Consumes this slot and returns a rooted [`JsValue`].
    #[inline]
    #[must_use]
    pub fn into_js_value(self) -> JsValue {
        self.0.to_js_value()
    }

    /// Creates a slot initialized to JavaScript `undefined`.
    #[inline]
    #[must_use]
    pub const fn undefined() -> Self {
        Self(TracedValue::undefined())
    }

    /// Creates a slot initialized to JavaScript `null`.
    #[inline]
    #[must_use]
    pub const fn null() -> Self {
        Self(TracedValue::null())
    }

    /// Creates a slot holding the internal `HOLE` tombstone sentinel (never exposed to JS).
    #[inline]
    #[must_use]
    pub(crate) const fn hole() -> Self {
        Self(TracedValue::hole())
    }

    /// Returns `true` if the stored slot holds the internal `HOLE` sentinel.
    #[inline]
    #[must_use]
    pub(crate) fn is_hole(&self) -> bool {
        self.0.raw().tag() == ValueTag::Hole
    }

    /// Returns `true` if the stored value is JavaScript `undefined`.
    #[inline]
    #[must_use]
    pub fn is_undefined(&self) -> bool {
        self.0.is_undefined()
    }

    /// Returns `true` if the stored value is JavaScript `null`.
    #[inline]
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    /// Returns `true` if the stored value is JavaScript `null` or `undefined`.
    #[inline]
    #[must_use]
    pub fn is_null_or_undefined(&self) -> bool {
        self.is_undefined() || self.is_null()
    }

    /// Returns `true` if the stored value is a boolean.
    #[inline]
    #[must_use]
    pub fn is_boolean(&self) -> bool {
        self.0.tag() == ValueTag::Bool
    }

    /// Returns `true` if the stored value is a number.
    #[inline]
    #[must_use]
    pub fn is_number(&self) -> bool {
        matches!(self.0.tag(), ValueTag::Int32 | ValueTag::Float64)
    }

    /// Returns `true` if the stored value is a string.
    #[inline]
    #[must_use]
    pub fn is_string(&self) -> bool {
        self.0.raw().is_any_string()
    }

    /// Returns `true` if the stored value is a symbol.
    #[inline]
    #[must_use]
    pub fn is_symbol(&self) -> bool {
        self.0.tag() == ValueTag::Symbol
    }

    /// Returns `true` if the stored value is a `BigInt`.
    #[inline]
    #[must_use]
    pub fn is_bigint(&self) -> bool {
        self.0.tag() == ValueTag::BigInt
    }

    /// Returns `true` if the stored value is an object.
    #[inline]
    #[must_use]
    pub fn is_object(&self) -> bool {
        self.0.is_object()
    }

    /// Returns `true` if the stored value is a callable object.
    #[inline]
    #[must_use]
    pub fn is_callable(&self) -> bool {
        self.0.as_cell_ptr().is_some_and(cell_is_callable)
    }

    /// Returns `true` if the stored value is a constructor object.
    #[inline]
    #[must_use]
    pub fn is_constructor(&self) -> bool {
        self.0.as_cell_ptr().is_some_and(cell_is_constructor)
    }

    /// Returns the boolean payload if this slot holds a boolean.
    #[inline]
    #[must_use]
    pub fn as_boolean(&self) -> Option<bool> {
        self.0.as_bool()
    }

    /// Returns the `f64` payload if this slot holds a number.
    #[inline]
    #[must_use]
    pub fn as_number(&self) -> Option<f64> {
        match self.0.tag() {
            ValueTag::Int32 => self.0.as_i32().map(f64::from),
            ValueTag::Float64 => self.0.as_f64(),
            _ => None,
        }
    }

    /// Returns the `i32` value if this slot holds an integral number fitting in `i32`.
    #[inline]
    #[must_use]
    pub fn as_i32(&self) -> Option<i32> {
        if let Some(i) = self.0.as_i32() {
            return Some(i);
        }
        if let Some(f) = self.0.as_f64() {
            let i = f as i32;
            if f.to_bits() == f64::from(i).to_bits() {
                return Some(i);
            }
        }
        None
    }

    /// Returns the string payload if this slot holds a string.
    #[inline]
    #[must_use]
    pub fn as_string(&self) -> Option<JsString> {
        self.0.as_string()
    }

    /// Returns the symbol payload if this slot holds a symbol.
    #[inline]
    #[must_use]
    pub fn as_symbol(&self) -> Option<JsSymbol> {
        self.0.as_symbol()
    }

    /// Returns the `BigInt` payload if this slot holds a `BigInt`.
    #[inline]
    #[must_use]
    pub fn as_bigint(&self) -> Option<JsBigInt> {
        self.0.as_bigint()
    }

    /// Returns the stored object as a [`HeapObj`] if this slot holds an object.
    #[inline]
    #[must_use]
    pub fn as_heap_object(&self) -> Option<HeapObj> {
        self.0.as_cell_ptr().map(HeapObj::from_cell_ptr)
    }

    /// Returns a rooted [`JsObject`] if this slot holds an object.
    #[inline]
    #[must_use]
    pub fn as_object(&self) -> Option<JsObject> {
        self.0.as_object()
    }

    /// Returns a rooted callable [`JsObject`] if this slot holds a callable object.
    #[inline]
    #[must_use]
    pub fn as_callable(&self) -> Option<JsObject> {
        self.0
            .as_cell_ptr()
            .filter(|&cell| cell_is_callable(cell))
            .map(cell_to_js_object)
    }

    /// Returns `true` if `self` equals `other` under Rust `PartialEq` (`JsValue::same_value_zero`).
    #[inline]
    #[must_use]
    pub fn equals_js_value(&self, other: &JsValue) -> bool {
        match (self.0.tag(), other.variant()) {
            (ValueTag::Undefined | ValueTag::Hole, JsVariant::Undefined)
            | (ValueTag::Null, JsVariant::Null) => true,
            (ValueTag::Bool, JsVariant::Boolean(b)) => self.0.as_bool() == Some(b),
            (ValueTag::Int32, JsVariant::Integer32(b)) => self.0.as_i32() == Some(b),
            (ValueTag::Int32, JsVariant::Float64(b)) => self
                .0
                .as_i32()
                .is_some_and(|a| Number::same_value_zero(f64::from(a), b)),
            (ValueTag::Float64, JsVariant::Integer32(b)) => self
                .0
                .as_f64()
                .is_some_and(|a| Number::same_value_zero(a, f64::from(b))),
            (ValueTag::Float64, JsVariant::Float64(b)) => self
                .0
                .as_f64()
                .is_some_and(|a| Number::same_value_zero(a, b)),
            (ValueTag::String | ValueTag::HeapString, JsVariant::String(b)) => {
                crate::object::string_cell::raw_eq_js_str(self.0.raw(), b.as_str())
            }
            (ValueTag::Symbol, JsVariant::Symbol(b)) => self.0.as_symbol().as_ref() == Some(&b),
            (ValueTag::BigInt, JsVariant::BigInt(b)) => self
                .0
                .as_bigint()
                .is_some_and(|a| JsBigInt::same_value_zero(&a, &b)),
            (ValueTag::Object, JsVariant::Object(b)) => self.0.as_cell_ptr() == Some(b.cell_ptr()),
            _ => false,
        }
    }

    /// Returns `true` if `self` and `other` are equal under ECMAScript `SameValue`.
    #[inline]
    #[must_use]
    pub fn same_value_with(&self, other: &JsValue) -> bool {
        match (self.0.tag(), other.variant()) {
            (ValueTag::Int32, JsVariant::Float64(b)) => self
                .0
                .as_i32()
                .is_some_and(|a| Number::same_value(f64::from(a), b)),
            (ValueTag::Float64, JsVariant::Integer32(b)) => self
                .0
                .as_f64()
                .is_some_and(|a| Number::same_value(a, f64::from(b))),
            (ValueTag::Float64, JsVariant::Float64(b)) => {
                self.0.as_f64().is_some_and(|a| Number::same_value(a, b))
            }
            _ => self.equals_js_value(other),
        }
    }

    /// Returns `true` if `self` and `other` are strictly equal (`===`).
    #[inline]
    #[must_use]
    pub fn strict_equals_value(&self, other: &JsValue) -> bool {
        match (self.0.tag(), other.variant()) {
            (ValueTag::Int32, JsVariant::Float64(b)) => self
                .0
                .as_i32()
                .is_some_and(|a| Number::equal(f64::from(a), b)),
            (ValueTag::Float64, JsVariant::Integer32(b)) => self
                .0
                .as_f64()
                .is_some_and(|a| Number::equal(a, f64::from(b))),
            (ValueTag::Float64, JsVariant::Float64(b)) => {
                self.0.as_f64().is_some_and(|a| Number::equal(a, b))
            }
            _ => self.equals_js_value(other),
        }
    }
}

impl From<JsValue> for HeapVal {
    #[inline]
    fn from(value: JsValue) -> Self {
        Self::from_js_value(value)
    }
}

/// Compares two raw NaN-boxed values under ECMAScript `SameValueZero` without cloning strings
/// or materializing `StringCell`s.
#[doc(hidden)]
#[cfg_attr(not(feature = "jit"), allow(unreachable_pub, dead_code))]
#[inline]
#[must_use]
pub fn raw_same_value_zero(lhs: RawValue, rhs: RawValue) -> bool {
    if lhs == rhs {
        return true;
    }
    match (lhs.tag(), rhs.tag()) {
        (ValueTag::Undefined | ValueTag::Hole, ValueTag::Undefined | ValueTag::Hole) => true,
        (ValueTag::Int32, ValueTag::Float64) => lhs
            .as_i32()
            .zip(rhs.as_f64())
            .is_some_and(|(a, b)| Number::same_value_zero(f64::from(a), b)),
        (ValueTag::Float64, ValueTag::Int32) => lhs
            .as_f64()
            .zip(rhs.as_i32())
            .is_some_and(|(a, b)| Number::same_value_zero(a, f64::from(b))),
        (ValueTag::Float64, ValueTag::Float64) => lhs
            .as_f64()
            .zip(rhs.as_f64())
            .is_some_and(|(a, b)| Number::same_value_zero(a, b)),
        (ValueTag::String | ValueTag::HeapString, ValueTag::String | ValueTag::HeapString) => {
            crate::object::string_cell::raw_strings_equal(lhs, rhs)
        }
        (ValueTag::Symbol, ValueTag::Symbol) => {
            crate::value::inner::clone_symbol_leaf(lhs)
                == crate::value::inner::clone_symbol_leaf(rhs)
        }
        (ValueTag::BigInt, ValueTag::BigInt) => crate::value::inner::clone_bigint_leaf(lhs)
            .zip(crate::value::inner::clone_bigint_leaf(rhs))
            .is_some_and(|(a, b)| JsBigInt::same_value_zero(&a, &b)),
        _ => false,
    }
}

/// Hashes a raw NaN-boxed value identically to [`HeapVal`]'s [`Hash`] implementation without
/// cloning external strings or materializing `StringCell`s.
#[doc(hidden)]
#[inline]
pub fn hash_raw_value<H: Hasher>(raw: RawValue, state: &mut H) {
    match raw.tag() {
        ValueTag::Undefined | ValueTag::Hole => hash_undefined(state),
        ValueTag::Null => hash_null(state),
        ValueTag::Bool => raw.as_bool().unwrap_or(false).hash(state),
        ValueTag::Int32 => hash_number(f64::from(raw.as_i32().unwrap_or(0)), state),
        ValueTag::Float64 => hash_number(raw.as_f64().unwrap_or(f64::NAN), state),
        ValueTag::String | ValueTag::HeapString => {
            crate::object::string_cell::raw_hash_js_str(raw, state);
        }
        ValueTag::Symbol => {
            if let Some(s) = crate::value::inner::clone_symbol_leaf(raw) {
                Hash::hash(&s, state);
            }
        }
        ValueTag::BigInt => {
            if let Some(b) = crate::value::inner::clone_bigint_leaf(raw) {
                b.hash(state);
            }
        }
        ValueTag::Object => {
            if let Some(cell) = cell_ptr_from_raw_value(raw) {
                cell_identity_hash(cell).hash(state);
            }
        }
    }
}

impl PartialEq for HeapVal {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        raw_same_value_zero(self.0.raw(), other.0.raw())
    }
}

impl Eq for HeapVal {}

impl Hash for HeapVal {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        hash_raw_value(self.0.raw(), state);
    }
}

/// In-heap strong object reference slot storing a bare relocatable `Cell<RawValue>`.
#[repr(transparent)]
pub struct HeapObj<T: NativeObject = ErasedObjectData> {
    slot: Cell<RawValue>,
    _marker: PhantomData<*const T>,
}

impl<T: NativeObject> Trace for HeapObj<T> {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.slot));
    }
}

impl<T: NativeObject> HeapObj<T> {
    /// Wraps a bare live heap [`CellPtr`] into a [`HeapObj<T>`].
    #[inline]
    #[must_use]
    pub(crate) fn from_cell_ptr(cell: CellPtr) -> Self {
        Self {
            slot: Cell::new(
                cell.to_raw_value()
                    .expect("live heap cell fits in 48-bit aligned RawValue"),
            ),
            _marker: PhantomData,
        }
    }

    /// Returns the underlying live [`CellPtr`].
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn cell_ptr(&self) -> CellPtr {
        cell_ptr_from_raw_value(self.slot.get()).expect("HeapObj must reference a valid heap cell")
    }

    /// Wraps a [`JsObject<T>`] into an in-heap object slot (releasing the `RawGlobalSlot`).
    #[inline]
    #[must_use]
    #[expect(clippy::needless_pass_by_value)]
    pub fn from_js_object(object: JsObject<T>) -> Self {
        Self::from_cell_ptr(object.cell_ptr())
    }

    /// Materializes a rooted [`JsObject<T>`] from this in-heap slot.
    #[inline]
    #[must_use]
    pub fn to_js_object(&self) -> JsObject<T> {
        cell_to_js_object::<T>(self.cell_ptr())
    }

    /// Consumes this slot and returns a rooted [`JsObject<T>`].
    #[inline]
    #[must_use]
    pub fn into_js_object(self) -> JsObject<T> {
        self.to_js_object()
    }

    /// Returns `true` if `self` and `other` point to the exact same object allocation.
    #[inline]
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.slot.get() == other.slot.get()
    }

    /// Returns this object's move-stable, non-zero 32-bit identity hash.
    #[inline]
    #[must_use]
    pub fn identity_hash(&self) -> u32 {
        cell_identity_hash(self.cell_ptr())
    }

    /// Returns the current byte address of the underlying object cell.
    #[inline]
    #[must_use]
    pub fn addr(&self) -> usize {
        self.cell_ptr().addr()
    }

    /// Creates a non-owning in-heap weak handle referencing this object.
    #[inline]
    #[must_use]
    pub fn downgrade(&self) -> HeapWeakObj<T> {
        HeapWeakObj::from_cell_ptr(self.cell_ptr())
    }

    /// Erases the concrete native object type `T` into a generic [`HeapObj`].
    #[inline]
    #[must_use]
    pub fn upcast(self) -> HeapObj {
        HeapObj {
            slot: self.slot,
            _marker: PhantomData,
        }
    }

    /// Immutably borrows the underlying object cell.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow(&self) -> ObjectGuard<'_, T> {
        cell_borrow::<T>(self.cell_ptr())
    }

    /// Mutably borrows the underlying object cell.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_mut(&self) -> ObjectGuardMut<'_, T> {
        cell_borrow_mut::<T>(self.cell_ptr())
    }

    /// Immutably borrows the typed inner native payload `T` directly.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_data(&self) -> Ref<'_, T> {
        cell_downcast_ref::<T>(self.cell_ptr()).expect("typed HeapObj<T> payload mismatch")
    }

    /// Mutably borrows the typed inner native payload `T` directly.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_data_mut(&self) -> RefMut<'_, T> {
        cell_downcast_mut::<T>(self.cell_ptr()).expect("typed HeapObj<T> payload mismatch")
    }

    /// Fallibly borrows the underlying object cell immutably.
    #[inline]
    pub fn try_borrow(&self) -> Result<ObjectGuard<'_, T>, BorrowError> {
        cell_try_borrow::<T>(self.cell_ptr())
    }

    /// Fallibly borrows the underlying object cell mutably.
    #[inline]
    pub fn try_borrow_mut(&self) -> Result<ObjectGuardMut<'_, T>, BorrowMutError> {
        cell_try_borrow_mut::<T>(self.cell_ptr())
    }

    /// Returns `true` if `self` points to the exact same object allocation as `other`.
    #[inline]
    #[must_use]
    pub fn equals_js_object(&self, other: &JsObject<T>) -> bool {
        self.cell_ptr() == other.cell_ptr()
    }

    /// Returns `true` if this object is callable.
    #[inline]
    #[must_use]
    pub fn is_callable(&self) -> bool {
        cell_is_callable(self.cell_ptr())
    }

    /// Returns `true` if this object is a constructor.
    #[inline]
    #[must_use]
    pub fn is_constructor(&self) -> bool {
        cell_is_constructor(self.cell_ptr())
    }

    /// Returns the object's internal methods vtable.
    #[inline]
    #[must_use]
    pub fn vtable(&self) -> &'static InternalObjectMethods {
        cell_vtable(self.cell_ptr())
    }

    /// Returns the prototype of this object.
    #[inline]
    #[must_use]
    pub fn prototype(&self) -> JsPrototype {
        self.borrow().prototype()
    }
}

impl HeapObj {
    /// Returns `true` if this object is an `Array` exotic object.
    #[inline]
    #[must_use]
    pub fn is_array(&self) -> bool {
        cell_is_array(self.cell_ptr())
    }

    /// Checks whether this object's inner native data is of type `U`.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn is<U: NativeObject>(&self) -> bool {
        cell_is::<U>(self.cell_ptr())
    }

    /// Downcasts this generic [`HeapObj`] to a typed [`HeapObj<U>`].
    #[inline]
    pub fn downcast<U: NativeObject>(self) -> Result<HeapObj<U>, Self> {
        if self.is::<U>() {
            Ok(HeapObj {
                slot: self.slot,
                _marker: PhantomData,
            })
        } else {
            Err(self)
        }
    }

    /// Immutably borrows the object's inner native data as `U` if the type matches.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn downcast_ref<U: NativeObject>(&self) -> Option<Ref<'_, U>> {
        cell_downcast_ref::<U>(self.cell_ptr())
    }

    /// Mutably borrows the object's inner native data as `U` if the type matches.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn downcast_mut<U: NativeObject>(&self) -> Option<RefMut<'_, U>> {
        cell_downcast_mut::<U>(self.cell_ptr())
    }
}

impl<T: NativeObject> Clone for HeapObj<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            slot: Cell::new(self.slot.get()),
            _marker: PhantomData,
        }
    }
}

impl<T: NativeObject> PartialEq for HeapObj<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other)
    }
}

impl<T: NativeObject> Eq for HeapObj<T> {}

impl<T: NativeObject> Hash for HeapObj<T> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.identity_hash().hash(state);
    }
}

impl<T: NativeObject> fmt::Debug for HeapObj<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HeapObj").field(&self.slot.get()).finish()
    }
}

impl<T: NativeObject> From<JsObject<T>> for HeapObj<T> {
    #[inline]
    fn from(object: JsObject<T>) -> Self {
        Self::from_js_object(object)
    }
}

/// In-heap weak object reference slot backed by [`boa_heap::WeakSlot`].
#[repr(transparent)]
pub struct HeapWeakObj<T: NativeObject = ErasedObjectData> {
    slot: WeakSlot,
    _marker: PhantomData<*const T>,
}

impl<T: NativeObject> Trace for HeapWeakObj<T> {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_weak_slot(weak_slot_ref(&self.slot));
    }
}

impl<T: NativeObject> HeapWeakObj<T> {
    #[inline]
    #[must_use]
    pub(crate) fn from_cell_ptr(cell: CellPtr) -> Self {
        Self {
            slot: WeakSlot::new(Some(cell)),
            _marker: PhantomData,
        }
    }

    /// Creates a weak object slot from a [`JsObject<T>`].
    #[inline]
    #[must_use]
    pub fn from_js_object(object: &JsObject<T>) -> Self {
        Self::from_cell_ptr(object.cell_ptr())
    }

    /// Creates a weak object slot from a [`HeapObj<T>`].
    #[inline]
    #[must_use]
    pub fn from_heap_obj(object: &HeapObj<T>) -> Self {
        Self::from_cell_ptr(object.cell_ptr())
    }

    /// Upgrades to a strong [`JsObject<T>`] if the target has not been collected.
    #[inline]
    #[must_use]
    pub fn upgrade(&self) -> Option<JsObject<T>> {
        self.slot.get().map(cell_to_js_object::<T>)
    }

    /// Upgrades to a strong [`HeapObj<T>`] if the target has not been collected.
    #[inline]
    #[must_use]
    pub fn upgrade_heap(&self) -> Option<HeapObj<T>> {
        self.slot.get().map(HeapObj::from_cell_ptr)
    }

    /// Returns `true` if the target object is still alive.
    #[inline]
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.slot.get().is_some()
    }

    /// Returns `true` if this weak slot currently points to the same live object as `target`.
    #[inline]
    #[must_use]
    pub(crate) fn points_to_js_object(&self, target: &JsObject<T>) -> bool {
        self.slot.get() == Some(target.cell_ptr())
    }
}

impl<T: NativeObject> Clone for HeapWeakObj<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            slot: WeakSlot::new(self.slot.get()),
            _marker: PhantomData,
        }
    }
}

impl<T: NativeObject> fmt::Debug for HeapWeakObj<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HeapWeakObj")
            .field(&self.slot.get())
            .finish()
    }
}

/// In-heap GC-managed strong pointer to an internal engine cell `T`.
#[repr(transparent)]
pub struct HeapBox<T: Trace + 'static> {
    slot: Cell<RawValue>,
    _marker: PhantomData<*const T>,
}

impl<T: Trace + 'static> Trace for HeapBox<T> {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.slot));
    }
}

impl<T: Trace + 'static> HeapBox<T> {
    #[inline]
    #[must_use]
    pub(crate) fn from_cell_ptr(cell: CellPtr) -> Self {
        Self {
            slot: Cell::new(
                cell.to_raw_value()
                    .expect("live heap cell fits in 48-bit aligned RawValue"),
            ),
            _marker: PhantomData,
        }
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn cell_ptr(&self) -> CellPtr {
        cell_ptr_from_raw_value(self.slot.get()).expect("HeapBox must reference a valid heap cell")
    }

    /// Records this cell in its owning heap's generational write barrier when mutating
    /// interior-mutable references stored inside it.
    #[inline]
    pub fn mark_dirty(&self) {
        boa_heap::mark_dirty_cell(self.cell_ptr());
    }

    /// Allocates `value` directly in `heap` as a `ManagedCell<T>`.
    #[inline]
    #[must_use]
    pub fn new_in(value: T, heap: &mut Heap) -> Self {
        let cell = heap.alloc_managed_raw(value);
        Self::from_cell_ptr(cell)
    }

    /// Borrows the contained value `T`.
    #[inline]
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn as_ref(&self) -> &T {
        managed_box_ref::<T>(self.cell_ptr())
    }

    /// Returns `true` if `a` and `b` point to the exact same heap allocation.
    #[inline]
    #[must_use]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        a.slot.get() == b.slot.get()
    }

    /// Creates an in-heap weak reference to this [`HeapBox<T>`].
    #[inline]
    #[must_use]
    pub fn downgrade(&self) -> HeapWeakBox<T> {
        HeapWeakBox {
            slot: WeakSlot::new(Some(self.cell_ptr())),
            _marker: PhantomData,
        }
    }
}

impl<T: Trace + 'static> AsRef<T> for HeapBox<T> {
    #[inline]
    fn as_ref(&self) -> &T {
        HeapBox::as_ref(self)
    }
}

impl<T: Trace + 'static> Deref for HeapBox<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        HeapBox::as_ref(self)
    }
}

impl<T: Trace + 'static> Clone for HeapBox<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            slot: Cell::new(self.slot.get()),
            _marker: PhantomData,
        }
    }
}

impl<T: Trace + fmt::Debug + 'static> fmt::Debug for HeapBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_ref(), f)
    }
}

impl<T: Trace + PartialEq + 'static> PartialEq for HeapBox<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        *self.as_ref() == *other.as_ref()
    }
}

impl<T: Trace + Eq + 'static> Eq for HeapBox<T> {}

impl<T: Trace + Hash + 'static> Hash for HeapBox<T> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_ref().hash(state);
    }
}

/// In-heap weak pointer to a [`HeapBox<T>`] backed by [`boa_heap::WeakSlot`].
#[repr(transparent)]
pub struct HeapWeakBox<T: Trace + 'static> {
    slot: WeakSlot,
    _marker: PhantomData<*const T>,
}

impl<T: Trace + 'static> Trace for HeapWeakBox<T> {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_weak_slot(weak_slot_ref(&self.slot));
    }
}

impl<T: Trace + 'static> HeapWeakBox<T> {
    /// Creates a weak handle referencing `boxed`.
    #[inline]
    #[must_use]
    pub fn from_box(boxed: &HeapBox<T>) -> Self {
        boxed.downgrade()
    }

    /// Upgrades to a strong [`HeapBox<T>`] if the allocation is still alive.
    #[inline]
    #[must_use]
    pub fn upgrade(&self) -> Option<HeapBox<T>> {
        self.slot.get().map(HeapBox::from_cell_ptr)
    }

    /// Returns `true` if the referenced allocation has not been collected.
    #[inline]
    #[must_use]
    pub fn is_upgradable(&self) -> bool {
        self.slot.get().is_some()
    }

    /// Returns `true` if this weak reference points to `target` while `target` is alive.
    #[inline]
    #[must_use]
    pub fn points_to(&self, target: &HeapBox<T>) -> bool {
        self.slot.get() == Some(target.cell_ptr())
    }
}

impl<T: Trace + 'static> Clone for HeapWeakBox<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            slot: WeakSlot::new(self.slot.get()),
            _marker: PhantomData,
        }
    }
}

impl<T: Trace + 'static> PartialEq for HeapWeakBox<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.slot.get() == other.slot.get()
    }
}

impl<T: Trace + 'static> Eq for HeapWeakBox<T> {}

impl<T: Trace + fmt::Debug + 'static> fmt::Debug for HeapWeakBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HeapWeakBox")
            .field(&self.slot.get())
            .finish()
    }
}

/// Rooted 8-byte GC handle backed by an immobile [`RawGlobalSlot`] for handles that may escape
/// outside the VM root set (such as `Realm`, `Script`, and `Module`).
#[doc(hidden)]
#[repr(transparent)]
pub struct RootedBox<T: Trace + 'static> {
    slot: RawGlobalSlot,
    _marker: PhantomData<*const T>,
}

impl<T: Trace + 'static> Trace for RootedBox<T> {
    #[inline]
    fn trace(&self, _visitor: &mut Visitor) {}
}

impl<T: Trace + 'static> RootedBox<T> {
    /// Allocates `value` in `heap` and returns a persistent rooted handle to it.
    #[inline]
    #[must_use]
    pub(crate) fn new_in(value: T, heap: &mut Heap) -> Self {
        let cell = heap.alloc_managed_raw(value);
        Self {
            slot: raw_global_from_cell_immobile(cell),
            _marker: PhantomData,
        }
    }

    #[inline]
    #[must_use]
    fn cell_ptr(&self) -> CellPtr {
        raw_global_cell_ptr(self.slot).expect("RootedBox must reference a live heap cell")
    }

    /// Records the underlying cell in its owning heap's generational write barrier.
    #[inline]
    pub(crate) fn mark_dirty(&self) {
        boa_heap::mark_dirty_cell(self.cell_ptr());
    }

    /// Returns `true` if `a` and `b` reference the same underlying heap allocation.
    #[inline]
    #[must_use]
    pub(crate) fn ptr_eq(a: &Self, b: &Self) -> bool {
        raw_global_equals(a.slot, b.slot)
    }

    /// Creates an unrooted in-heap [`HeapBox<T>`] pointing to the same cell.
    #[inline]
    #[must_use]
    pub(crate) fn to_heap_box(&self) -> HeapBox<T> {
        HeapBox::from_cell_ptr(self.cell_ptr())
    }

    /// Upgrades an in-heap [`HeapBox<T>`] into a rooted [`RootedBox<T>`].
    #[inline]
    #[must_use]
    pub(crate) fn from_heap_box(boxed: &HeapBox<T>) -> Self {
        Self {
            slot: raw_global_from_cell_immobile(boxed.cell_ptr()),
            _marker: PhantomData,
        }
    }
}

impl<T: Trace + 'static> Deref for RootedBox<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        managed_box_ref::<T>(self.cell_ptr())
    }
}

impl<T: Trace + 'static> Clone for RootedBox<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            slot: clone_raw_global(self.slot),
            _marker: PhantomData,
        }
    }
}

impl<T: Trace + 'static> Drop for RootedBox<T> {
    #[inline]
    fn drop(&mut self) {
        let _ = drop_raw_global(self.slot);
    }
}

impl<T: Trace + fmt::Debug + 'static> fmt::Debug for RootedBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// In-heap interior-mutable cell backed directly by `std::cell::RefCell<T>`.
#[repr(transparent)]
pub struct HeapRefCell<T: ?Sized + 'static>(RefCell<T>);

impl<T: Trace + ?Sized + 'static> Trace for HeapRefCell<T> {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        Trace::trace(&*self.0.borrow(), visitor);
    }
}

impl<T: 'static> HeapRefCell<T> {
    /// Creates a new [`HeapRefCell`] containing `value`.
    #[inline]
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self(RefCell::new(value))
    }

    /// Consumes the cell and returns the wrapped value.
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> T {
        self.0.into_inner()
    }
}

impl<T: ?Sized + 'static> HeapRefCell<T> {
    /// Immutably borrows the wrapped value.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow(&self) -> Ref<'_, T> {
        self.0.borrow()
    }

    /// Mutably borrows the wrapped value.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        self.0.borrow_mut()
    }

    /// Fallibly borrows the wrapped value immutably.
    #[inline]
    pub fn try_borrow(&self) -> Result<Ref<'_, T>, BorrowError> {
        self.0.try_borrow().map_err(|_| BorrowError)
    }

    /// Fallibly borrows the wrapped value mutably.
    #[inline]
    pub fn try_borrow_mut(&self) -> Result<RefMut<'_, T>, BorrowMutError> {
        self.0.try_borrow_mut().map_err(|_| BorrowMutError)
    }
}

impl<T: Default + 'static> Default for HeapRefCell<T> {
    #[inline]
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: fmt::Debug + ?Sized + 'static> fmt::Debug for HeapRefCell<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl<T: Trace + Clone + 'static> Clone for HeapRefCell<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: PartialEq + ?Sized + 'static> PartialEq for HeapRefCell<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T: Eq + ?Sized + 'static> Eq for HeapRefCell<T> {}

/// Optional 8B in-heap GC cell pointer (`RawValue::NULL` when absent), relocated by moving GC.
#[doc(hidden)]
#[repr(transparent)]
#[derive(Debug, Clone)]
pub struct HeapOptCell(Cell<RawValue>);

impl Trace for HeapOptCell {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0));
    }
}

#[allow(missing_docs)]
impl HeapOptCell {
    #[doc(hidden)]
    pub const fn none() -> Self {
        Self(Cell::new(RawValue::NULL))
    }
    #[doc(hidden)]
    pub fn get(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.0.get())
    }
    #[doc(hidden)]
    pub fn set(&self, cell: CellPtr) {
        self.0
            .set(cell.to_raw_value().expect("live cell fits in RawValue"));
    }
    #[doc(hidden)]
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn clear(&self) {
        self.0.set(RawValue::NULL);
    }
}

const _: () = {
    assert!(size_of::<HeapOptCell>() == 8 && align_of::<HeapOptCell>() == 8);
    assert!(size_of::<HeapVal>() == 8);
    assert!(align_of::<HeapVal>() == 8);
    assert!(size_of::<HeapObj>() == 8);
    assert!(align_of::<HeapObj>() == 8);
    assert!(size_of::<HeapWeakObj>() == 8);
    assert!(align_of::<HeapWeakObj>() == 8);
    assert!(size_of::<HeapBox<u64>>() == 8);
    assert!(align_of::<HeapBox<u64>>() == 8);
    assert!(size_of::<HeapWeakBox<u64>>() == 8);
    assert!(align_of::<HeapWeakBox<u64>>() == 8);
    assert!(size_of::<RootedBox<u64>>() == 8);
    assert!(align_of::<RootedBox<u64>>() == 8);
    assert!(size_of::<HeapRefCell<u64>>() == size_of::<RefCell<u64>>());
    assert!(align_of::<HeapRefCell<u64>>() == align_of::<RefCell<u64>>());
    assert!(size_of::<Vec<HeapVal>>() == size_of::<Vec<JsValue>>());
    assert!(size_of::<thin_vec::ThinVec<HeapVal>>() == size_of::<thin_vec::ThinVec<JsValue>>());
};
