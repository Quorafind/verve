//! Zero-cross-heap-cycle transitional slot wrappers for J1-6..J1-11.
//!
//! Each wrapper is `#[repr(transparent)]` over its current `boa_gc` / `JsValue` / `JsObject`
//! backing representation so existing memory layouts (including the baseline JIT `ObjectLayout`
//! and 16-byte `Shape`) remain byte-identical during progressive migration, while exposing the
//! explicit slot API shape expected at the J1-12 atomic cutover into `boa_heap`.

#![forbid(unsafe_code)]

use core::fmt;
use core::hash::{Hash, Hasher};
use core::mem::{align_of, size_of};
use core::ops::Deref;

use boa_gc::{Finalize, Gc, GcRef, GcRefCell, GcRefMut, Trace, WeakGc};
use boa_heap::Heap;

use crate::object::internal_methods::InternalObjectMethods;
use crate::object::{
    BorrowError, BorrowMutError, ErasedObjectData, JsObject, JsPrototype, NativeObject, Object,
    WeakJsObject,
};
use crate::{JsBigInt, JsString, JsSymbol, JsValue};

/// In-heap JavaScript value slot.
///
/// Intentionally does **not** implement `Deref<Target = JsValue>` so every read/write crossing
/// between heap storage and rooted facade handles stays explicit ahead of the J1-12 cutover.
#[repr(transparent)]
#[derive(Clone, Debug, Default, PartialEq, Eq, Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
pub struct HeapVal(JsValue);

impl HeapVal {
    /// Wraps a [`JsValue`] into an in-heap slot.
    #[inline]
    #[must_use]
    pub const fn from_js_value(value: JsValue) -> Self {
        Self(value)
    }

    /// Clones the stored slot out as a rooted [`JsValue`].
    #[inline]
    #[must_use]
    pub fn to_js_value(&self) -> JsValue {
        self.0.clone()
    }

    /// Consumes this slot and returns the underlying [`JsValue`].
    #[inline]
    #[must_use]
    pub fn into_js_value(self) -> JsValue {
        self.0
    }

    /// Creates a slot initialized to JavaScript `undefined`.
    #[inline]
    #[must_use]
    pub const fn undefined() -> Self {
        Self(JsValue::undefined())
    }

    /// Creates a slot initialized to JavaScript `null`.
    #[inline]
    #[must_use]
    pub const fn null() -> Self {
        Self(JsValue::null())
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
        self.0.is_null_or_undefined()
    }

    /// Returns `true` if the stored value is a boolean.
    #[inline]
    #[must_use]
    pub fn is_boolean(&self) -> bool {
        self.0.is_boolean()
    }

    /// Returns `true` if the stored value is a number.
    #[inline]
    #[must_use]
    pub fn is_number(&self) -> bool {
        self.0.is_number()
    }

    /// Returns `true` if the stored value is a string.
    #[inline]
    #[must_use]
    pub fn is_string(&self) -> bool {
        self.0.is_string()
    }

    /// Returns `true` if the stored value is a symbol.
    #[inline]
    #[must_use]
    pub fn is_symbol(&self) -> bool {
        self.0.is_symbol()
    }

    /// Returns `true` if the stored value is a `BigInt`.
    #[inline]
    #[must_use]
    pub fn is_bigint(&self) -> bool {
        self.0.is_bigint()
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
        self.0.is_callable()
    }

    /// Returns `true` if the stored value is a constructor object.
    #[inline]
    #[must_use]
    pub fn is_constructor(&self) -> bool {
        self.0.is_constructor()
    }

    /// Returns the boolean payload if this slot holds a boolean.
    #[inline]
    #[must_use]
    pub fn as_boolean(&self) -> Option<bool> {
        self.0.as_boolean()
    }

    /// Returns the `f64` payload if this slot holds a number.
    #[inline]
    #[must_use]
    pub fn as_number(&self) -> Option<f64> {
        self.0.as_number()
    }

    /// Returns the `i32` value if this slot holds an integral number fitting in `i32`.
    #[inline]
    #[must_use]
    pub fn as_i32(&self) -> Option<i32> {
        self.0.as_i32()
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
        self.0.as_object().map(HeapObj::from_js_object)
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
        self.0.as_callable()
    }

    /// Returns `true` if `self` equals `other` under Rust `PartialEq` (`JsValue::eq`).
    #[inline]
    #[must_use]
    pub fn equals_js_value(&self, other: &JsValue) -> bool {
        &self.0 == other
    }

    /// Returns the NaN-boxed raw 64-bit representation of this slot.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    pub(crate) fn raw_bits(&self) -> u64 {
        self.0.raw_bits()
    }

    /// Returns `true` if `self` and `other` are equal under ECMAScript `SameValue`.
    #[inline]
    #[must_use]
    pub fn same_value_with(&self, other: &JsValue) -> bool {
        JsValue::same_value(&self.0, other)
    }

    /// Returns `true` if `self` and `other` are strictly equal (`===`).
    #[inline]
    #[must_use]
    pub fn strict_equals_value(&self, other: &JsValue) -> bool {
        self.0.strict_equals(other)
    }
}

impl From<JsValue> for HeapVal {
    #[inline]
    fn from(value: JsValue) -> Self {
        Self::from_js_value(value)
    }
}

impl Hash for HeapVal {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

/// In-heap strong object reference slot.
#[repr(transparent)]
#[derive(Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
pub struct HeapObj<T: NativeObject = ErasedObjectData>(JsObject<T>);

impl<T: NativeObject> HeapObj<T> {
    /// Wraps a [`JsObject<T>`] into an in-heap object slot.
    #[inline]
    #[must_use]
    pub const fn from_js_object(object: JsObject<T>) -> Self {
        Self(object)
    }

    /// Clones the stored slot out as a rooted [`JsObject<T>`].
    #[inline]
    #[must_use]
    pub fn to_js_object(&self) -> JsObject<T> {
        self.0.clone()
    }

    /// Consumes this slot and returns the underlying [`JsObject<T>`].
    #[inline]
    #[must_use]
    pub fn into_js_object(self) -> JsObject<T> {
        self.0
    }

    /// Returns `true` if `self` and `other` point to the exact same object allocation.
    #[inline]
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        JsObject::equals(&self.0, &other.0)
    }

    /// Returns this object's move-stable, non-zero 32-bit identity hash.
    #[inline]
    #[must_use]
    pub fn identity_hash(&self) -> u32 {
        self.0.identity_hash()
    }

    /// Returns a stable identity address for the underlying object allocation.
    #[inline]
    #[must_use]
    pub fn addr(&self) -> usize {
        core::ptr::from_ref(self.0.as_ref()).cast::<()>() as usize
    }

    /// Creates a non-owning weak handle referencing this object.
    #[inline]
    #[must_use]
    pub fn downgrade(&self) -> HeapWeakObj<T> {
        HeapWeakObj(self.0.downgrade())
    }

    /// Erases the concrete native object type `T` into a generic [`HeapObj`].
    #[inline]
    #[must_use]
    pub fn upcast(self) -> HeapObj {
        HeapObj(self.0.upcast())
    }

    /// Immutably borrows the underlying [`Object<T>`].
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow(&self) -> GcRef<'_, Object<T>> {
        self.0.borrow()
    }

    /// Mutably borrows the underlying [`Object<T>`].
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_mut(&self) -> GcRefMut<'_, Object<T>> {
        self.0.borrow_mut()
    }

    /// Fallibly borrows the underlying [`Object<T>`] immutably.
    #[inline]
    pub fn try_borrow(&self) -> Result<GcRef<'_, Object<T>>, BorrowError> {
        self.0.try_borrow()
    }

    /// Fallibly borrows the underlying [`Object<T>`] mutably.
    #[inline]
    pub fn try_borrow_mut(&self) -> Result<GcRefMut<'_, Object<T>>, BorrowMutError> {
        self.0.try_borrow_mut()
    }

    /// Returns `true` if `self` points to the exact same object allocation as `other`.
    #[inline]
    #[must_use]
    pub fn equals_js_object(&self, other: &JsObject<T>) -> bool {
        JsObject::equals(&self.0, other)
    }

    /// Returns `true` if this object is callable.
    #[inline]
    #[must_use]
    pub fn is_callable(&self) -> bool {
        self.0.is_callable()
    }

    /// Returns `true` if this object is a constructor.
    #[inline]
    #[must_use]
    pub fn is_constructor(&self) -> bool {
        self.0.is_constructor()
    }

    /// Returns the object's internal methods vtable.
    #[inline]
    #[must_use]
    pub fn vtable(&self) -> &'static InternalObjectMethods {
        self.0.vtable()
    }

    /// Returns the prototype of this object.
    #[inline]
    #[must_use]
    pub fn prototype(&self) -> JsPrototype {
        self.0.prototype()
    }
}

impl HeapObj {
    /// Returns `true` if this object is an `Array` exotic object.
    #[inline]
    #[must_use]
    pub fn is_array(&self) -> bool {
        self.0.is_array()
    }

    /// Checks whether this object's inner native data is of type `U`.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn is<U: NativeObject>(&self) -> bool {
        self.0.is::<U>()
    }

    /// Downcasts this generic [`HeapObj`] to a typed [`HeapObj<U>`].
    #[inline]
    pub fn downcast<U: NativeObject>(self) -> Result<HeapObj<U>, Self> {
        self.0
            .downcast::<U>()
            .map(HeapObj::from_js_object)
            .map_err(HeapObj::from_js_object)
    }

    /// Immutably borrows the object's inner native data as `U` if the type matches.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn downcast_ref<U: NativeObject>(&self) -> Option<GcRef<'_, U>> {
        self.0.downcast_ref::<U>()
    }

    /// Mutably borrows the object's inner native data as `U` if the type matches.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn downcast_mut<U: NativeObject>(&self) -> Option<GcRefMut<'_, U>> {
        self.0.downcast_mut::<U>()
    }
}

impl<T: NativeObject> Clone for HeapObj<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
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
        f.debug_tuple("HeapObj").field(&self.0).finish()
    }
}

impl<T: NativeObject> From<JsObject<T>> for HeapObj<T> {
    #[inline]
    fn from(object: JsObject<T>) -> Self {
        Self::from_js_object(object)
    }
}

/// In-heap weak object reference slot that does not keep its target alive.
#[repr(transparent)]
#[derive(Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
pub struct HeapWeakObj<T: NativeObject = ErasedObjectData>(WeakJsObject<T>);

impl<T: NativeObject> HeapWeakObj<T> {
    /// Creates a weak object slot from a [`JsObject<T>`].
    #[inline]
    #[must_use]
    pub fn from_js_object(object: &JsObject<T>) -> Self {
        Self(object.downgrade())
    }

    /// Creates a weak object slot from a [`HeapObj<T>`].
    #[inline]
    #[must_use]
    pub fn from_heap_obj(object: &HeapObj<T>) -> Self {
        object.downgrade()
    }

    /// Upgrades to a strong [`JsObject<T>`] if the target has not been collected.
    #[inline]
    #[must_use]
    pub fn upgrade(&self) -> Option<JsObject<T>> {
        self.0.upgrade()
    }

    /// Upgrades to a strong [`HeapObj<T>`] if the target has not been collected.
    #[inline]
    #[must_use]
    pub fn upgrade_heap(&self) -> Option<HeapObj<T>> {
        self.0.upgrade().map(HeapObj::from_js_object)
    }

    /// Returns `true` if the target object is still alive.
    #[inline]
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.0.is_alive()
    }

    /// Wraps a transitional [`WeakJsObject<T>`] handle into a [`HeapWeakObj<T>`].
    #[inline]
    #[must_use]
    pub const fn from_weak_js_object(weak: WeakJsObject<T>) -> Self {
        Self(weak)
    }

    /// Clones out the underlying [`WeakJsObject<T>`] during the J1 transition.
    #[inline]
    #[must_use]
    pub fn to_weak_js_object(&self) -> WeakJsObject<T> {
        self.0.clone()
    }
}

impl<T: NativeObject> Clone for HeapWeakObj<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: NativeObject> fmt::Debug for HeapWeakObj<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HeapWeakObj").field(&self.0).finish()
    }
}

/// In-heap GC-managed strong pointer to an internal engine cell `T`.
#[repr(transparent)]
#[derive(Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
pub struct HeapBox<T: Trace + ?Sized + 'static>(Gc<T>);

impl<T: Trace + 'static> HeapBox<T> {
    /// Allocates `value` in the managed heap.
    #[inline]
    #[must_use]
    pub fn new(value: T) -> Self {
        Self(Gc::new(value))
    }

    /// Allocates `value` explicitly in `heap` (transitional wrapper ahead of the J1-12 cutover).
    #[inline]
    #[must_use]
    pub fn new_in(value: T, _heap: &mut Heap) -> Self {
        Self(Gc::new(value))
    }
}

impl<T: Trace + ?Sized + 'static> HeapBox<T> {
    /// Wraps an existing `boa_gc::Gc<T>` (including unsized trait objects) during J1 transition.
    #[inline]
    #[must_use]
    pub const fn from_gc(gc: Gc<T>) -> Self {
        Self(gc)
    }

    /// Clones out the underlying `boa_gc::Gc<T>` across transitional module boundaries.
    #[inline]
    #[must_use]
    pub fn to_gc(&self) -> Gc<T> {
        self.0.clone()
    }

    /// Consumes this [`HeapBox<T>`] and returns the underlying `boa_gc::Gc<T>`.
    #[inline]
    #[must_use]
    pub fn into_gc(self) -> Gc<T> {
        self.0
    }

    /// Borrows the underlying `boa_gc::Gc<T>` across transitional module boundaries.
    #[inline]
    #[must_use]
    pub const fn as_gc(&self) -> &Gc<T> {
        &self.0
    }

    /// Borrows the contained value `T`.
    #[inline]
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    pub fn as_ref(&self) -> &T {
        &self.0
    }

    /// Returns `true` if `a` and `b` point to the exact same heap allocation.
    #[inline]
    #[must_use]
    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        Gc::ptr_eq(&a.0, &b.0)
    }

    /// Creates a weak reference to this [`HeapBox<T>`].
    #[inline]
    #[must_use]
    pub fn downgrade(&self) -> HeapWeakBox<T> {
        HeapWeakBox(WeakGc::new(&self.0))
    }
}

impl<T: Trace + ?Sized + 'static> AsRef<T> for HeapBox<T> {
    #[inline]
    fn as_ref(&self) -> &T {
        &self.0
    }
}

impl<T: Trace + ?Sized + 'static> Deref for HeapBox<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Trace + ?Sized + 'static> Clone for HeapBox<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Trace + Default + 'static> Default for HeapBox<T> {
    #[inline]
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: Trace + fmt::Debug + ?Sized + 'static> fmt::Debug for HeapBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl<T: Trace + PartialEq + ?Sized + 'static> PartialEq for HeapBox<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        *self.0 == *other.0
    }
}

impl<T: Trace + Eq + ?Sized + 'static> Eq for HeapBox<T> {}

impl<T: Trace + Hash + ?Sized + 'static> Hash for HeapBox<T> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

/// In-heap weak pointer to a [`HeapBox<T>`].
#[repr(transparent)]
#[derive(Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
pub struct HeapWeakBox<T: Trace + ?Sized + 'static>(WeakGc<T>);

impl<T: Trace + ?Sized + 'static> HeapWeakBox<T> {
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
        self.0.upgrade().map(HeapBox)
    }

    /// Returns `true` if the referenced allocation has not been collected.
    #[inline]
    #[must_use]
    pub fn is_upgradable(&self) -> bool {
        self.0.is_upgradable()
    }

    /// Returns `true` if this weak reference points to `target` while `target` is alive.
    #[inline]
    #[must_use]
    pub fn points_to(&self, target: &HeapBox<T>) -> bool {
        self.0.points_to(&target.0)
    }
}

impl<T: Trace + 'static> Clone for HeapWeakBox<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Trace + 'static> PartialEq for HeapWeakBox<T> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<T: Trace + 'static> Eq for HeapWeakBox<T> {}

impl<T: Trace + fmt::Debug + ?Sized + 'static> fmt::Debug for HeapWeakBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

/// In-heap interior-mutable cell with dynamically checked borrows.
#[repr(transparent)]
#[derive(Trace, Finalize)]
#[boa_gc(unsafe_no_drop)]
pub struct HeapRefCell<T: ?Sized + 'static>(GcRefCell<T>);

impl<T: 'static> HeapRefCell<T> {
    /// Creates a new [`HeapRefCell`] containing `value`.
    #[inline]
    #[must_use]
    pub const fn new(value: T) -> Self {
        Self(GcRefCell::new(value))
    }

    /// Wraps an existing `boa_gc::GcRefCell<T>` during the J1 transition.
    #[inline]
    #[must_use]
    pub const fn from_gc_ref_cell(cell: GcRefCell<T>) -> Self {
        Self(cell)
    }

    /// Consumes the cell and returns the wrapped value.
    #[inline]
    #[must_use]
    pub fn into_inner(self) -> T {
        self.0.into_inner()
    }
}

impl<T: ?Sized + 'static> HeapRefCell<T> {
    /// Borrows the underlying `boa_gc::GcRefCell<T>` across transitional module boundaries.
    #[inline]
    #[must_use]
    pub const fn as_gc_ref_cell(&self) -> &GcRefCell<T> {
        &self.0
    }

    /// Immutably borrows the wrapped value.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow(&self) -> GcRef<'_, T> {
        self.0.borrow()
    }

    /// Mutably borrows the wrapped value.
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_mut(&self) -> GcRefMut<'_, T> {
        self.0.borrow_mut()
    }

    /// Fallibly borrows the wrapped value immutably.
    #[inline]
    pub fn try_borrow(&self) -> Result<GcRef<'_, T>, BorrowError> {
        self.0.try_borrow().map_err(|_| BorrowError)
    }

    /// Fallibly borrows the wrapped value mutably.
    #[inline]
    pub fn try_borrow_mut(&self) -> Result<GcRefMut<'_, T>, BorrowMutError> {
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

const _: () = {
    assert!(size_of::<HeapVal>() == size_of::<JsValue>());
    assert!(align_of::<HeapVal>() == align_of::<JsValue>());
    assert!(size_of::<HeapObj>() == size_of::<JsObject>());
    assert!(align_of::<HeapObj>() == align_of::<JsObject>());
    assert!(size_of::<HeapWeakObj>() == size_of::<WeakJsObject>());
    assert!(align_of::<HeapWeakObj>() == align_of::<WeakJsObject>());
    assert!(size_of::<HeapBox<u64>>() == size_of::<Gc<u64>>());
    assert!(align_of::<HeapBox<u64>>() == align_of::<Gc<u64>>());
    assert!(size_of::<HeapWeakBox<u64>>() == size_of::<WeakGc<u64>>());
    assert!(align_of::<HeapWeakBox<u64>>() == align_of::<WeakGc<u64>>());
    assert!(size_of::<HeapRefCell<u64>>() == size_of::<GcRefCell<u64>>());
    assert!(align_of::<HeapRefCell<u64>>() == align_of::<GcRefCell<u64>>());
    assert!(size_of::<Vec<HeapVal>>() == size_of::<Vec<JsValue>>());
    assert!(size_of::<thin_vec::ThinVec<HeapVal>>() == size_of::<thin_vec::ThinVec<JsValue>>());
};

/// Returns the monotonic garbage-collection epoch counter for the current thread.
///
/// Used by weak caches (such as `ForwardTransition` prototype maps) to lazily prune dead weak
/// entries once per collection without scanning on hot paths when no GC has occurred.
#[inline]
#[must_use]
pub(crate) fn gc_collection_epoch() -> u64 {
    boa_gc::stats().collections as u64
}
