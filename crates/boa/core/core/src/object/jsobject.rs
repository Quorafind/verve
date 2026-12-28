//! This module implements the `JsObject` structure.
//!
//! The `JsObject` is a garbage collected Object.

use super::{
    JsPrototype, NativeObject, ObjectGuard, ObjectGuardMut, PrivateName,
    cell::{
        alloc_native_cell_in, alloc_object_cell_in, alloc_ordinary_cell_in, cell_array_length,
        cell_array_length_writable, cell_downcast_mut as raw_cell_downcast_mut,
        cell_downcast_ref as raw_cell_downcast_ref, cell_header, cell_is as raw_cell_is,
        cell_is_array as raw_cell_is_array, cell_layout_for_type, cell_set_array_length,
        cell_set_array_length_writable, cell_shape_ptr, cell_type_name,
        cell_vtable as raw_cell_vtable,
    },
    guard::GuardCell,
    internal_methods::{InternalObjectMethods, ORDINARY_INTERNAL_METHODS},
    shape::{RootShape, ShapeView, v2::ShapeCell},
};
use crate::{
    Context, JsData, JsResult, JsString, JsSymbol, JsValue,
    builtins::{
        array_buffer::{ArrayBuffer, BufferObject, SharedArrayBuffer},
        object::OrdinaryObject,
        typed_array::TypedArray,
    },
    context::intrinsics::Intrinsics,
    error::JsNativeError,
    js_error, js_string,
    property::{PropertyDescriptor, PropertyKey},
    value::PreferredType,
};
use boa_heap::{
    CellPtr, GlobalSlot, RawGlobalSlot, RawWeakSlot, Trace, clone_raw_global, clone_raw_weak,
    drop_raw_global, drop_raw_weak, managed_payload_ref, raw_global_cell_ptr, raw_global_equals,
    raw_global_from_cell, raw_weak_cell_ptr, raw_weak_from_cell,
};
use boa_jit_abi::ObjectFlags;
use core::any::{Any, TypeId};
use core::ptr::fn_addr_eq;
use std::collections::HashSet;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    error::Error,
    fmt::{self, Debug, Display},
    hash::Hash,
    marker::PhantomData,
    mem::ManuallyDrop,
    result::Result as StdResult,
};

use std::ptr::NonNull;

/// A wrapper type for an immutably borrowed type T.
pub type Ref<'a, T> = std::cell::Ref<'a, T>;

/// A wrapper type for a mutably borrowed type T.
pub type RefMut<'a, T> = std::cell::RefMut<'a, T>;

/// A erased object data type that must never be used directly.
#[derive(Debug, Copy, Clone, Trace)]
pub struct ErasedObjectData {}

impl JsData for ErasedObjectData {}

/// Garbage collected `Object`.
#[repr(transparent)]
pub struct JsObject<T: NativeObject = ErasedObjectData> {
    slot: RawGlobalSlot,
    _marker: PhantomData<*const T>,
}

const _: () = {
    assert!(size_of::<JsObject>() == 8);
    assert!(align_of::<JsObject>() == 8);
};

impl<T: NativeObject> Clone for JsObject<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            slot: clone_raw_global(self.slot),
            _marker: PhantomData,
        }
    }
}

impl<T: NativeObject> Drop for JsObject<T> {
    #[inline]
    fn drop(&mut self) {
        let _ = drop_raw_global(self.slot);
    }
}

thread_local! {
    /// Per-thread non-zero xorshift32 state for move-stable 32-bit object identity hashes.
    static IDENTITY_HASH_STATE: Cell<u32> = const { Cell::new(0x9E37_79B9) };

    /// Fallback heap used only by legacy heapless constructors/mutators (e.g. standalone doc-tests).
    static FALLBACK_HEAP: RefCell<boa_heap::Heap> = RefCell::new({
        let mut heap = boa_heap::Heap::new();
        heap.set_generational(true);
        heap.set_defer_zeal(true);
        heap
    });
}

/// Runs `f` against the thread-local fallback heap for legacy heapless APIs.
pub(crate) fn with_fallback_heap<R>(f: impl FnOnce(&mut boa_heap::Heap) -> R) -> R {
    FALLBACK_HEAP.with(|heap| f(&mut heap.borrow_mut()))
}

#[doc(hidden)]
#[allow(missing_docs)]
pub fn fallback_heap_allocated_bytes() -> usize {
    FALLBACK_HEAP.with(|heap| heap.borrow().stats().allocated_bytes)
}

fn alloc_object_in<T: NativeObject>(
    shape: CellPtr,
    flags: ObjectFlags,
    data: T,
    heap: &mut boa_heap::Heap,
) -> JsObject<T> {
    cell_to_js_object(alloc_object_cell_in(shape, flags, data, heap))
}

/// Generates the next non-zero 32-bit object identity hash on the current thread.
#[inline]
pub(super) fn next_identity_hash() -> u32 {
    IDENTITY_HASH_STATE.with(|state| {
        let mut x = state.get();
        if x == 0 {
            x = 0x9E37_79B9;
        }
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        debug_assert_ne!(x, 0);
        state.set(x);
        x
    })
}

impl JsObject {
    /// Converts the `JsObject` into a raw pointer to its immobile `GlobalSlot`.
    pub(crate) fn into_raw(self) -> NonNull<GlobalSlot> {
        let this = ManuallyDrop::new(self);
        this.slot.as_non_null()
    }

    /// Creates a new `JsObject` from a raw pointer to its immobile `GlobalSlot`.
    ///
    /// # Safety
    /// The caller must ensure that the pointer is valid and points to a live `GlobalSlot`
    /// owning a reference count for a `VTableObject`.
    pub(crate) unsafe fn from_raw(raw: NonNull<GlobalSlot>) -> Self {
        JsObject {
            slot: RawGlobalSlot::from_non_null(raw),
            _marker: PhantomData,
        }
    }

    /// Creates a new ordinary object with its prototype set to the `Object` prototype.
    ///
    /// This is an alias for [`Self::with_object_proto`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject};
    /// let context = &mut Context::default();
    /// let obj = JsObject::default(context.intrinsics());
    ///
    /// assert!(obj.is_ordinary());
    /// ```
    #[inline]
    #[must_use]
    pub fn default(intrinsics: &Intrinsics) -> Self {
        Self::with_object_proto(intrinsics)
    }

    /// Creates a new ordinary object in `heap` with an immutable `null` prototype (`Object.prototype`).
    #[must_use]
    pub(crate) fn with_immutable_proto_in(heap: &mut boa_heap::Heap) -> Self {
        let shape = ShapeCell::unique_ordinary_in(None, heap);
        cell_to_js_object(alloc_ordinary_cell_in(
            shape,
            ObjectFlags::IMMUTABLE_PROTO,
            heap,
        ))
    }

    /// Creates a new ordinary object with its prototype set to the `Object` prototype.
    ///
    /// This is equivalent to calling the specification's abstract operation
    /// [`OrdinaryObjectCreate(%Object.prototype%)`][call].
    ///
    /// [call]: https://tc39.es/ecma262/#sec-ordinaryobjectcreate
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject};
    /// let context = &mut Context::default();
    /// let obj = JsObject::with_object_proto(context.intrinsics());
    ///
    /// assert!(obj.is_ordinary());
    /// assert!(obj.prototype().is_some());
    /// ```
    #[inline]
    #[must_use]
    pub fn with_object_proto(intrinsics: &Intrinsics) -> Self {
        Self::from_proto_and_data(
            intrinsics.constructors().object().prototype(),
            OrdinaryObject,
        )
    }

    /// Creates a new ordinary object in `heap` with its prototype set to `proto`.
    ///
    /// Equivalent to [`OrdinaryObjectCreate(proto)`][call].
    ///
    /// [call]: https://tc39.es/ecma262/#sec-ordinaryobjectcreate
    #[inline]
    #[must_use]
    pub fn with_object_proto_in(proto: Self, heap: &mut boa_heap::Heap) -> Self {
        Self::from_proto_and_data_in(proto, OrdinaryObject, heap)
    }

    /// Creates a new ordinary object, with its prototype set to null.
    ///
    /// This is equivalent to calling the specification's abstract operation
    /// [`OrdinaryObjectCreate(null)`][call].
    ///
    /// [call]: https://tc39.es/ecma262/#sec-ordinaryobjectcreate
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::JsObject;
    /// let obj = JsObject::with_null_proto();
    /// assert!(obj.prototype().is_none());
    /// assert!(obj.is_ordinary());
    /// ```
    #[inline]
    #[must_use]
    pub fn with_null_proto() -> Self {
        Self::from_proto_and_data(None, OrdinaryObject)
    }

    /// Creates a new ordinary object in `heap` with its prototype set to null.
    ///
    /// Equivalent to [`OrdinaryObjectCreate(null)`][call].
    ///
    /// [call]: https://tc39.es/ecma262/#sec-ordinaryobjectcreate
    #[inline]
    #[must_use]
    pub fn with_null_proto_in(heap: &mut boa_heap::Heap) -> Self {
        Self::from_proto_and_data_in(None, OrdinaryObject, heap)
    }

    /// Creates a new object with the provided prototype and object data.
    ///
    /// This is equivalent to calling the specification's abstract operation [`OrdinaryObjectCreate`],
    /// with the difference that the `additionalInternalSlotsList` parameter is determined by
    /// the provided `data`.
    ///
    /// [`OrdinaryObjectCreate`]: https://tc39.es/ecma262/#sec-ordinaryobjectcreate
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject};
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// let context = &mut Context::default();
    /// let obj = JsObject::from_proto_and_data(
    ///     context.intrinsics().constructors().object().prototype(),
    ///     OrdinaryObject,
    /// );
    ///
    /// assert!(obj.is_ordinary());
    /// assert!(obj.prototype().is_some());
    ///
    /// // Create an object with no prototype.
    /// let null_obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    /// assert!(null_obj.prototype().is_none());
    /// ```
    pub fn from_proto_and_data<O: Into<Option<Self>>, T: NativeObject>(
        prototype: O,
        data: T,
    ) -> Self {
        with_fallback_heap(|heap| Self::from_proto_and_data_in(prototype, data, heap))
    }

    /// [`JsObject::from_proto_and_data`] with internal methods other than the data's own: a
    /// legacy platform object's (see [`crate::object::LegacyPlatformObject`]) or a host exotic
    /// object's. `T` must be a host's native data (not one of the engine's own object kinds),
    /// whose cell keeps its internal methods.
    pub(crate) fn from_proto_and_data_with_methods_in<O: Into<Option<Self>>, T: NativeObject>(
        prototype: O,
        data: T,
        internal_methods: &'static InternalObjectMethods,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        let prototype = prototype.into();
        let (kind, itype, ekind, start) = cell_layout_for_type(&data);
        debug_assert!(
            matches!(itype, boa_jit_abi::InstanceType::Boxed),
            "only a native object's cell keeps its own internal methods"
        );
        let shape = ShapeCell::unique_fixed_in(
            kind,
            itype,
            ekind,
            start,
            prototype.as_ref().map(JsObject::cell_ptr),
            heap,
        );
        let cell = alloc_native_cell_in(shape, ObjectFlags::EMPTY, internal_methods, data, heap);
        cell_to_js_object::<T>(cell).upcast()
    }

    /// Creates a new object in `heap` with the provided prototype and object data.
    ///
    /// Equivalent to [`OrdinaryObjectCreate`][call] with internal slots determined by `data`.
    ///
    /// [call]: https://tc39.es/ecma262/#sec-ordinaryobjectcreate
    pub fn from_proto_and_data_in<O: Into<Option<Self>>, T: NativeObject>(
        prototype: O,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        JsObject::new_unique_in(prototype, data, heap).upcast()
    }

    /// Creates a new typed object in `heap` using a shared shape rooted at `root_shape`.
    ///
    /// Equivalent to [`OrdinaryObjectCreate`][call] with internal slots determined by `data`.
    ///
    /// [call]: https://tc39.es/ecma262/#sec-ordinaryobjectcreate
    pub fn from_proto_and_data_with_shared_shape_in<O: Into<Option<Self>>, T: NativeObject>(
        root_shape: &RootShape,
        prototype: O,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> JsObject<T> {
        JsObject::new_in(root_shape, prototype, data, heap)
    }

    /// Downcasts the object's inner data if the object is of type `T`.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently mutably borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{JsObject, JsData};
    /// # use boa_heap::Trace;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// #[derive(Debug, Trace, JsData)]
    /// struct CustomStruct;
    ///
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    ///
    /// // Downcast consumes the object on success.
    /// let typed = obj.downcast::<OrdinaryObject>();
    /// assert!(typed.is_ok());
    ///
    /// // Downcast fails for a wrong type, returning the original object.
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    /// let result = obj.downcast::<CustomStruct>();
    /// assert!(result.is_err());
    /// ```
    pub fn downcast<T: NativeObject>(self) -> Result<JsObject<T>, Self> {
        if self.is::<T>() {
            // SAFETY: We have verified that the object is of type `T`, so we can safely cast it.
            let object = unsafe { self.downcast_unchecked::<T>() };

            Ok(object)
        } else {
            Err(self)
        }
    }

    /// Downcasts the object's inner data to `T` without verifying the inner type of `T`.
    ///
    /// # Safety
    ///
    /// For this cast to be sound, `self` must contain an instance of `T` inside its inner data.
    #[must_use]
    pub unsafe fn downcast_unchecked<T: NativeObject>(self) -> JsObject<T> {
        let this = ManuallyDrop::new(self);
        JsObject {
            slot: this.slot,
            _marker: PhantomData,
        }
    }

    /// Downcasts a reference to the object,
    /// if the object is of type `T`.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently mutably borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{JsObject, JsData};
    /// # use boa_heap::Trace;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// #[derive(Debug, Trace, JsData)]
    /// struct CustomStruct;
    ///
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    ///
    /// // Downcast ref succeeds for the correct type.
    /// assert!(obj.downcast_ref::<OrdinaryObject>().is_some());
    ///
    /// // Returns `None` for a wrong type.
    /// assert!(obj.downcast_ref::<CustomStruct>().is_none());
    /// ```
    #[must_use]
    #[track_caller]
    pub fn downcast_ref<T: NativeObject>(&self) -> Option<Ref<'_, T>> {
        cell_downcast_ref::<T>(self.cell_ptr())
    }

    /// Downcasts a mutable reference to the object,
    /// if the object is type native object type `T`.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{JsObject, JsData};
    /// # use boa_heap::Trace;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// #[derive(Debug, Trace, JsData)]
    /// struct CustomStruct;
    ///
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    ///
    /// // Downcast mut succeeds for the correct type.
    /// assert!(obj.downcast_mut::<OrdinaryObject>().is_some());
    ///
    /// // Returns `None` for a wrong type.
    /// assert!(obj.downcast_mut::<CustomStruct>().is_none());
    /// ```
    #[must_use]
    #[track_caller]
    pub fn downcast_mut<T: NativeObject>(&self) -> Option<RefMut<'_, T>> {
        cell_downcast_mut::<T>(self.cell_ptr())
    }

    /// Checks if this object is an instance of a certain `NativeObject`.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently mutably borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{JsObject, JsData};
    /// # use boa_heap::Trace;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// #[derive(Debug, Trace, JsData)]
    /// struct CustomStruct;
    ///
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    ///
    /// assert!(obj.is::<OrdinaryObject>());
    /// assert!(!obj.is::<CustomStruct>());
    /// ```
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn is<T: NativeObject>(&self) -> bool {
        cell_is::<T>(self.cell_ptr())
    }

    /// Checks if it's an ordinary object.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently mutably borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject};
    /// let context = &mut Context::default();
    /// let obj = JsObject::with_object_proto(context.intrinsics());
    ///
    /// assert!(obj.is_ordinary());
    /// ```
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn is_ordinary(&self) -> bool {
        self.is::<OrdinaryObject>()
    }

    /// Checks if it's an `Array` object.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject, JsValue ,JsResult};
    /// # use boa_engine::object::builtins::JsArray;
    /// # fn main() -> JsResult<()> {
    /// let context = &mut Context::default();
    ///
    /// let array = JsArray::new(context)?;
    /// // A JsArray's inner JsObject is an array.
    /// assert!(JsObject::from(array).is_array());
    ///
    /// // An ordinary object is not an array.
    /// let obj = JsObject::with_object_proto(context.intrinsics());
    /// assert!(!obj.is_array());
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn is_array(&self) -> bool {
        raw_cell_is_array(self.cell_ptr())
    }

    /// Reads the inline `u32` `length` field of an [`ArrayObjectCell`](super::cell::ArrayObjectCell).
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn array_length(&self) -> u32 {
        cell_array_length(self.cell_ptr())
    }

    /// Sets the inline `u32` `length` field of an [`ArrayObjectCell`](super::cell::ArrayObjectCell).
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn set_array_length(&self, len: u32) {
        cell_set_array_length(self.cell_ptr(), len);
    }

    /// Returns whether the inline `length` property of an `ArrayObjectCell` is writable.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn array_length_writable(&self) -> bool {
        cell_array_length_writable(self.cell_ptr())
    }

    /// Sets whether the inline `length` property of an `ArrayObjectCell` is writable.
    #[inline]
    pub(crate) fn set_array_length_writable(&self, writable: bool) {
        cell_set_array_length_writable(self.cell_ptr(), writable);
    }

    /// The inner implementation of `deep_strict_equals`, which keeps a list of values we've
    /// seen to avoid recursive objects.
    pub(crate) fn deep_strict_equals_inner(
        lhs: &Self,
        rhs: &Self,
        encounters: &mut HashSet<usize>,
        context: &mut Context,
    ) -> JsResult<bool> {
        // Loop through all the keys and if one is not equal, return false.
        fn key_loop(
            lhs: &JsObject,
            rhs: &JsObject,
            encounters: &mut HashSet<usize>,
            context: &mut Context,
        ) -> JsResult<bool> {
            let l_keys = lhs.own_property_keys(context)?;
            let r_keys = rhs.own_property_keys(context)?;

            if l_keys.len() != r_keys.len() {
                return Ok(false);
            }

            for key in &l_keys {
                let vl = lhs.get_property(key);
                let vr = rhs.get_property(key);

                match (vl, vr) {
                    (None, None) => {}
                    (Some(vl), Some(vr)) => match (vl.value(), vr.value()) {
                        (None, None) => {}
                        (Some(lv), Some(rv)) => {
                            if !lv.deep_strict_equals_inner(rv, encounters, context)? {
                                return Ok(false);
                            }
                        }
                        _ => {
                            return Ok(false);
                        }
                    },
                    _ => {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        }

        let addr_l = lhs.cell_ptr().addr();
        let addr_r = rhs.cell_ptr().addr();

        if addr_r == addr_l {
            return Ok(true);
        }

        let contains_l = encounters.contains(&addr_l);
        let contains_r = encounters.contains(&addr_r);
        if contains_l || contains_r {
            return Ok(false);
        }

        encounters.insert(addr_l);
        encounters.insert(addr_r);

        // Make sure we clean up after the recursion.
        let result = key_loop(lhs, rhs, encounters, context);
        encounters.remove(&addr_l);
        encounters.remove(&addr_r);
        result
    }

    /// Checks that all own property keys and values are equal (recursively).
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject, JsResult, js_string};
    /// # fn main() -> JsResult<()> {
    /// let context = &mut Context::default();
    ///
    /// let obj1 = JsObject::with_object_proto(context.intrinsics());
    /// obj1.set(js_string!("key"), 42, false, context)?;
    ///
    /// let obj2 = JsObject::with_object_proto(context.intrinsics());
    /// obj2.set(js_string!("key"), 42, false, context)?;
    ///
    /// assert!(JsObject::deep_strict_equals(&obj1, &obj2, context)?);
    /// # Ok(())
    /// # }
    /// ```
    #[inline]
    pub fn deep_strict_equals(lhs: &Self, rhs: &Self, context: &mut Context) -> JsResult<bool> {
        Self::deep_strict_equals_inner(lhs, rhs, &mut HashSet::new(), context)
    }

    /// The abstract operation `ToPrimitive` takes an input argument and an optional argument
    /// `PreferredType`.
    ///
    /// <https://tc39.es/ecma262/#sec-toprimitive>
    pub fn to_primitive(
        &self,
        context: &mut Context,
        preferred_type: PreferredType,
    ) -> JsResult<JsValue> {
        // a. Let exoticToPrim be ? GetMethod(input, @@toPrimitive).
        let Some(exotic_to_prim) = self.get_method(JsSymbol::to_primitive(), context)? else {
            // c. If preferredType is not present, let preferredType be number.
            let preferred_type = match preferred_type {
                PreferredType::Default | PreferredType::Number => PreferredType::Number,
                PreferredType::String => PreferredType::String,
            };
            return self.ordinary_to_primitive(context, preferred_type);
        };

        // b. If exoticToPrim is not undefined, then
        //    i. If preferredType is not present, let hint be "default".
        //    ii. Else if preferredType is string, let hint be "string".
        //    iii. Else,
        //        1. Assert: preferredType is number.
        //        2. Let hint be "number".
        let hint = match preferred_type {
            PreferredType::Default => js_string!("default"),
            PreferredType::String => js_string!("string"),
            PreferredType::Number => js_string!("number"),
        }
        .into();

        //    iv. Let result be ? Call(exoticToPrim, input, « hint »).
        let result = exotic_to_prim.call(&self.clone().into(), &[hint], context)?;

        //    v. If Type(result) is not Object, return result.
        //    vi. Throw a TypeError exception.
        if result.is_object() {
            Err(js_error!(
                TypeError: "method `[Symbol.toPrimitive]` cannot return an object"
            ))
        } else {
            Ok(result)
        }
    }

    /// Converts an object to a primitive.
    ///
    /// Diverges from the spec to prevent a stack overflow when the object is recursive.
    /// For example,
    /// ```javascript
    /// let a = [1];
    /// a[1] = a;
    /// console.log(a.toString()); // We print "1,"
    /// ```
    /// The spec doesn't mention what to do in this situation, but a naive implementation
    /// would overflow the stack recursively calling `toString()`. We follow v8 and SpiderMonkey
    /// instead by returning a default value for the given `hint` -- either `0.` or `""`.
    /// Example in v8: <https://repl.it/repls/IvoryCircularCertification#index.js>
    ///
    /// More information:
    ///  - [ECMAScript][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-ordinarytoprimitive
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn ordinary_to_primitive(
        &self,
        context: &mut Context,
        hint: PreferredType,
    ) -> JsResult<JsValue> {
        // 1. Assert: Type(O) is Object.
        //      Already is JsObject by type.
        // 2. Assert: Type(hint) is String and its value is either "string" or "number".
        debug_assert!(hint == PreferredType::String || hint == PreferredType::Number);

        // Diverge from the spec here to make sure we aren't going to overflow the stack by converting
        // a recursive structure
        // We can follow v8 & SpiderMonkey's lead and return a default value for the hint in this situation
        // (see https://repl.it/repls/IvoryCircularCertification#index.js)
        let recursion_limiter = RecursionLimiter::from_addr(self.cell_ptr().addr());
        if recursion_limiter.live {
            // we're in a recursive object, bail
            return Ok(match hint {
                PreferredType::Number => JsValue::new(0),
                PreferredType::String => JsValue::new(js_string!()),
                PreferredType::Default => unreachable!("checked type hint in step 2"),
            });
        }

        // 3. If hint is "string", then
        //    a. Let methodNames be « "toString", "valueOf" ».
        // 4. Else,
        //    a. Let methodNames be « "valueOf", "toString" ».
        let method_names = if hint == PreferredType::String {
            [js_string!("toString"), js_string!("valueOf")]
        } else {
            [js_string!("valueOf"), js_string!("toString")]
        };

        // 5. For each name in methodNames in List order, do
        for name in method_names {
            // a. Let method be ? Get(O, name).
            let method = self.get(name, context)?;

            // b. If IsCallable(method) is true, then
            if let Some(method) = method.as_callable() {
                // i. Let result be ? Call(method, O).
                let result = method.call(&self.clone().into(), &[], context)?;

                // ii. If Type(result) is not Object, return result.
                if !result.is_object() {
                    return Ok(result);
                }
            }
        }

        // 6. Throw a TypeError exception.
        Err(JsNativeError::typ()
            .with_message("cannot convert object to primitive value")
            .into())
    }

    /// The abstract operation `ToPropertyDescriptor`.
    ///
    /// More information:
    /// - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-topropertydescriptor
    pub fn to_property_descriptor(&self, context: &mut Context) -> JsResult<PropertyDescriptor> {
        // 1 is implemented on the method `to_property_descriptor` of value

        // 2. Let desc be a new Property Descriptor that initially has no fields.
        let mut desc = PropertyDescriptor::builder();

        // 仅在前四项都是自有数据属性时读取槽。get、set 仍须按序查找原型。
        let own_data = || {
            if !self.is_ordinary() {
                return None;
            }
            let object = self.borrow();
            let props = object.properties();
            let enumerable =
                props.lookup_data_slot(&PropertyKey::String(js_string!("enumerable")))?;
            let configurable =
                props.lookup_data_slot(&PropertyKey::String(js_string!("configurable")))?;
            let value = props.lookup_data_slot(&PropertyKey::String(js_string!("value")))?;
            let writable = props.lookup_data_slot(&PropertyKey::String(js_string!("writable")))?;
            Some((
                props.get_slot_value_fast(enumerable).to_boolean(),
                props.get_slot_value_fast(configurable).to_boolean(),
                props.get_slot_value_fast(value),
                props.get_slot_value_fast(writable).to_boolean(),
            ))
        };
        if let Some((enumerable, configurable, value, writable)) = own_data() {
            desc = desc
                .enumerable(enumerable)
                .configurable(configurable)
                .value(value)
                .writable(writable);
        } else {
            // 3. Let hasEnumerable be ? HasProperty(Obj, "enumerable").
            // 4. If hasEnumerable is true, then ...
            if let Some(enumerable) = self.try_get(js_string!("enumerable"), context)? {
                // a. Let enumerable be ! ToBoolean(? Get(Obj, "enumerable")).
                // b. Set desc.[[Enumerable]] to enumerable.
                desc = desc.enumerable(enumerable.to_boolean());
            }

            // 5. Let hasConfigurable be ? HasProperty(Obj, "configurable").
            // 6. If hasConfigurable is true, then ...
            if let Some(configurable) = self.try_get(js_string!("configurable"), context)? {
                // a. Let configurable be ! ToBoolean(? Get(Obj, "configurable")).
                // b. Set desc.[[Configurable]] to configurable.
                desc = desc.configurable(configurable.to_boolean());
            }

            // 7. Let hasValue be ? HasProperty(Obj, "value").
            // 8. If hasValue is true, then ...
            if let Some(value) = self.try_get(js_string!("value"), context)? {
                // a. Let value be ? Get(Obj, "value").
                // b. Set desc.[[Value]] to value.
                desc = desc.value(value);
            }

            // 9. Let hasWritable be ? HasProperty(Obj, ).
            // 10. If hasWritable is true, then ...
            if let Some(writable) = self.try_get(js_string!("writable"), context)? {
                // a. Let writable be ! ToBoolean(? Get(Obj, "writable")).
                // b. Set desc.[[Writable]] to writable.
                desc = desc.writable(writable.to_boolean());
            }
        }

        // 11. Let hasGet be ? HasProperty(Obj, "get").
        // 12. If hasGet is true, then
        // 12.a. Let getter be ? Get(Obj, "get").
        let get = if let Some(getter) = self.try_get(js_string!("get"), context)? {
            // b. If IsCallable(getter) is false and getter is not undefined, throw a TypeError exception.
            // todo: extract IsCallable to be callable from Value
            if !getter.is_undefined() && getter.as_object().is_none_or(|o| !o.is_callable()) {
                return Err(JsNativeError::typ()
                    .with_message("Property descriptor getter must be callable")
                    .into());
            }
            // c. Set desc.[[Get]] to getter.
            Some(getter)
        } else {
            None
        };

        // 13. Let hasSet be ? HasProperty(Obj, "set").
        // 14. If hasSet is true, then
        // 14.a. Let setter be ? Get(Obj, "set").
        let set = if let Some(setter) = self.try_get(js_string!("set"), context)? {
            // 14.b. If IsCallable(setter) is false and setter is not undefined, throw a TypeError exception.
            // todo: extract IsCallable to be callable from Value
            if !setter.is_undefined() && setter.as_object().is_none_or(|o| !o.is_callable()) {
                return Err(JsNativeError::typ()
                    .with_message("Property descriptor setter must be callable")
                    .into());
            }
            // 14.c. Set desc.[[Set]] to setter.
            Some(setter)
        } else {
            None
        };

        // 15. If desc.[[Get]] is present or desc.[[Set]] is present, then ...
        // a. If desc.[[Value]] is present or desc.[[Writable]] is present, throw a TypeError exception.
        if get.as_ref().or(set.as_ref()).is_some() && desc.inner().is_data_descriptor() {
            return Err(JsNativeError::typ()
                .with_message(
                    "Invalid property descriptor.\
Cannot both specify accessors and a value or writable attribute",
                )
                .into());
        }

        desc = desc.maybe_get(get).maybe_set(set);

        // 16. Return desc.
        Ok(desc.build())
    }

    // Allow lint, false positive.
    #[allow(clippy::assigning_clones)]
    pub(crate) fn get_property(&self, key: &PropertyKey) -> Option<PropertyDescriptor> {
        let mut obj = Some(self.clone());

        while let Some(o) = obj {
            if let Some(v) = o.borrow().properties().get(key) {
                return Some(v);
            }
            obj = o.borrow().prototype();
        }
        None
    }

    /// Casts to a `BufferObject` if the object is an `ArrayBuffer` or a `SharedArrayBuffer`.
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn into_buffer_object(self) -> Result<BufferObject, JsObject> {
        match self.downcast::<ArrayBuffer>() {
            Ok(buffer) => Ok(BufferObject::from_buffer(buffer)),
            Err(object) => object
                .downcast::<SharedArrayBuffer>()
                .map(BufferObject::from_shared_buffer),
        }
    }
}

impl<T: NativeObject> JsObject<T> {
    /// Immutably borrows the `Object`.
    ///
    /// The borrow lasts until the returned `Ref` exits scope.
    /// Multiple immutable borrows can be taken out at the same time.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently mutably borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::JsObject;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    ///
    /// // Multiple immutable borrows are allowed.
    /// let borrowed = obj.borrow();
    /// assert!(borrowed.prototype().is_none());
    /// ```
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow(&self) -> ObjectGuard<'_, T> {
        self.try_borrow().expect("Object already mutably borrowed")
    }

    /// Mutably borrows the Object.
    ///
    /// The borrow lasts until the returned [`ObjectGuardMut`] exits scope.
    /// The object cannot be borrowed while this borrow is active.
    ///
    /// # Panics
    /// Panics if the object is currently borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject};
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// let context = &mut Context::default();
    /// let obj = JsObject::from_proto_and_data(
    ///     context.intrinsics().constructors().object().prototype(),
    ///     OrdinaryObject,
    /// );
    ///
    /// // Set the prototype to `None` via a mutable borrow.
    /// obj.borrow_mut().set_prototype(None);
    /// assert!(obj.prototype().is_none());
    /// ```
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_mut(&self) -> ObjectGuardMut<'_, T> {
        self.try_borrow_mut().expect("Object already borrowed")
    }

    /// Immutably borrows the typed inner payload `T` directly as a [`Ref`].
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_data(&self) -> Ref<'_, T> {
        raw_cell_downcast_ref::<T>(self.cell_ptr()).expect("typed JsObject<T> payload mismatch")
    }

    /// Mutably borrows the typed inner payload `T` directly as a [`RefMut`].
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn borrow_data_mut(&self) -> RefMut<'_, T> {
        raw_cell_downcast_mut::<T>(self.cell_ptr()).expect("typed JsObject<T> payload mismatch")
    }

    /// Immutably borrows the `Object`, returning an error if the value is currently mutably borrowed.
    ///
    /// The borrow lasts until the returned [`ObjectGuard`] exits scope.
    /// Multiple immutable borrows can be taken out at the same time.
    ///
    /// This is the non-panicking variant of [`borrow`](#method.borrow).
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::JsObject;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    ///
    /// // Non-panicking immutable borrow.
    /// let result = obj.try_borrow();
    /// assert!(result.is_ok());
    /// ```
    #[inline]
    pub fn try_borrow(&self) -> StdResult<ObjectGuard<'_, T>, BorrowError> {
        ObjectGuard::try_new(GuardCell::Global(self.slot))
    }

    /// Mutably borrows the object, returning an error if the value is currently borrowed.
    ///
    /// The borrow lasts until the returned [`ObjectGuardMut`] exits scope.
    /// The object cannot be borrowed while this borrow is active.
    ///
    /// This is the non-panicking variant of [`borrow_mut`](#method.borrow_mut).
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::JsObject;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    ///
    /// // Non-panicking mutable borrow.
    /// let result = obj.try_borrow_mut();
    /// assert!(result.is_ok());
    /// ```
    #[inline]
    pub fn try_borrow_mut(&self) -> StdResult<ObjectGuardMut<'_, T>, BorrowMutError> {
        ObjectGuardMut::try_new(GuardCell::Global(self.slot))
    }

    /// Checks if the garbage collected memory is the same.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::JsObject;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// let obj = JsObject::from_proto_and_data(None, OrdinaryObject);
    /// let clone = obj.clone();
    ///
    /// // A clone points to the same GC allocation.
    /// assert!(JsObject::equals(&obj, &clone));
    ///
    /// // A separate object is different, even with identical data.
    /// let other = JsObject::from_proto_and_data(None, OrdinaryObject);
    /// assert!(!JsObject::equals(&obj, &other));
    /// ```
    #[must_use]
    #[inline]
    pub fn equals(lhs: &Self, rhs: &Self) -> bool {
        raw_global_equals(lhs.slot, rhs.slot)
    }

    /// Get the prototype of the object.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently mutably borrowed.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject};
    /// let context = &mut Context::default();
    ///
    /// let obj = JsObject::with_object_proto(context.intrinsics());
    /// assert!(obj.prototype().is_some());
    ///
    /// let null_obj = JsObject::with_null_proto();
    /// assert!(null_obj.prototype().is_none());
    /// ```
    #[inline]
    #[must_use]
    #[track_caller]
    pub fn prototype(&self) -> JsPrototype {
        ShapeView::from_cell(cell_shape_ptr(self.cell_ptr())).prototype()
    }

    /// Get the extensibility of the object.
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn extensible(&self) -> bool {
        cell_header(self.cell_ptr()).is_extensible()
    }

    /// Single bit-test fast guard checking if this object is a prototype or protector-watched.
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn is_prototype_or_watched(&self) -> bool {
        cell_header(self.cell_ptr()).is_prototype_or_watched()
    }

    /// Set the prototype of the object.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently mutably borrowed
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject};
    /// let context = &mut Context::default();
    /// let obj = JsObject::with_object_proto(context.intrinsics());
    ///
    /// assert!(obj.prototype().is_some());
    ///
    /// // Set the prototype to `None`.
    /// obj.set_prototype(None);
    /// assert!(obj.prototype().is_none());
    /// ```
    #[inline]
    #[track_caller]
    #[allow(clippy::must_use_candidate)]
    pub fn set_prototype(&self, prototype: JsPrototype) -> bool {
        self.borrow_mut().set_prototype(prototype)
    }

    /// Sets the prototype of this object, allocating any new shape in `heap`.
    #[inline]
    #[track_caller]
    #[allow(clippy::must_use_candidate)]
    pub fn set_prototype_in(&self, prototype: JsPrototype, heap: &mut boa_heap::Heap) -> bool {
        self.borrow_mut().set_prototype_in(prototype, heap)
    }

    /// Promotes this object into an exclusive prototype shape (`PROTOTYPE_SHAPE`) in `heap` so
    /// subsequent property/method installations stay in fast mode without polluting shared shape
    /// transition trees and remain cacheable by prototype inline caches.
    #[doc(hidden)]
    #[inline]
    pub fn mark_as_prototype_in(&self, heap: &mut boa_heap::Heap) {
        let _ = crate::object::prototype::ensure_prototype_object(self.cell_ptr(), heap);
    }

    /// Helper function for property insertion allocating shapes in `heap`.
    #[track_caller]
    pub(crate) fn insert_in<K, P>(&self, key: K, property: P, heap: &mut boa_heap::Heap) -> bool
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        self.borrow_mut().insert_in(key, property, heap)
    }

    /// Inserts a field in the object `properties` without checking if it's writable.
    ///
    /// If a field was already in the object with the same name, than `true` is returned
    /// with that field, otherwise `false` is returned.
    pub fn insert_property<K, P>(&self, key: K, property: P) -> bool
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        with_fallback_heap(|heap| self.insert_in(key.into(), property, heap))
    }

    /// Inserts a field in the object `properties` using `heap` without checking if it's writable.
    pub fn insert_property_in<K, P>(&self, key: K, property: P, heap: &mut boa_heap::Heap) -> bool
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        self.insert_in(key.into(), property, heap)
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[inline]
    #[must_use]
    pub fn cell_ptr(&self) -> CellPtr {
        raw_global_cell_ptr(self.slot).expect("live JsObject must reference a valid heap cell")
    }

    /// Returns the current heap cell address of this object (diagnostic use only; may change after
    /// moving GC).
    #[inline]
    #[must_use]
    pub fn addr(&self) -> usize {
        self.cell_ptr().addr()
    }

    /// It determines if Object is a callable function with a `[[Call]]` internal method.
    ///
    /// More information:
    /// - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-iscallable
    #[inline]
    #[must_use]
    pub fn is_callable(&self) -> bool {
        !fn_addr_eq(self.vtable().__call__, ORDINARY_INTERNAL_METHODS.__call__)
    }

    /// It determines if Object is a function object with a `[[Construct]]` internal method.
    ///
    /// More information:
    /// - [ECMAScript reference][spec]
    ///
    /// [spec]: https://tc39.es/ecma262/#sec-isconstructor
    #[inline]
    #[must_use]
    pub fn is_constructor(&self) -> bool {
        !fn_addr_eq(
            self.vtable().__construct__,
            ORDINARY_INTERNAL_METHODS.__construct__,
        )
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn vtable(&self) -> &'static InternalObjectMethods {
        raw_cell_vtable(self.cell_ptr())
    }

    /// A reference to this object that does not keep it alive: what a host keeps beside an
    /// object it hands out again while JavaScript still holds it — one wrapper per native
    /// thing — without being the reason it lives. Unlike a `WeakRef`, it neither keeps its
    /// target until the end of the job nor needs a call into JavaScript to read.
    #[must_use]
    pub fn downgrade(&self) -> WeakJsObject<T> {
        WeakJsObject {
            slot: raw_weak_from_cell(self.cell_ptr()),
            _marker: PhantomData,
        }
    }

    /// Returns this object's move-stable, non-zero 32-bit identity hash.
    ///
    /// The hash is generated lazily on first request without borrowing the inner `RefCell`,
    /// so calling this method never conflicts with an active `borrow_mut()`.
    #[inline]
    #[must_use]
    pub fn identity_hash(&self) -> u32 {
        cell_identity_hash(self.cell_ptr())
    }

    /// Returns the raw stored identity hash (`0` if not yet lazily assigned).
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn raw_identity_hash(&self) -> u32 {
        cell_header(self.cell_ptr()).raw_identity_hash()
    }

    /// Overrides the stored identity hash in tests to deterministically exercise 32-bit collisions.
    #[doc(hidden)]
    #[inline]
    pub fn set_identity_hash_for_test(&self, hash: u32) {
        cell_header(self.cell_ptr()).set_identity_hash(hash);
    }

    /// Create a new private name with a move-stable identifier bound to this object.
    pub(crate) fn private_name(&self, description: JsString) -> PrivateName {
        PrivateName::new(description, self.identity_hash() as usize)
    }
}

impl<T: NativeObject> JsObject<T> {
    /// Creates a new `JsObject` from its root shape, prototype, and data.
    ///
    /// Note that the returned object will not be erased to be convertible to a
    /// `JsValue`. To erase the pointer, call [`JsObject::upcast`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::{Context, JsObject};
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// let context = &mut Context::default();
    ///
    /// let typed_obj = JsObject::new(
    ///     context.root_shape(),
    ///     context.intrinsics().constructors().object().prototype(),
    ///     OrdinaryObject,
    /// );
    ///
    /// // Upcast to an erased JsObject to use with JsValue.
    /// let obj = typed_obj.upcast();
    /// assert!(obj.is_ordinary());
    /// ```
    pub fn new<O: Into<Option<JsObject>>>(root_shape: &RootShape, prototype: O, data: T) -> Self {
        with_fallback_heap(|heap| Self::new_in(root_shape, prototype, data, heap))
    }

    /// Creates a new typed `JsObject` in `heap` from its root shape, prototype, and data.
    pub fn new_in<O: Into<Option<JsObject>>>(
        root_shape: &RootShape,
        prototype: O,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        let base_shape = root_shape.for_type::<T>().cell_ptr();
        if !heap.is_live(base_shape) {
            return Self::new_unique_in(prototype, data, heap);
        }
        let prototype = prototype.into();
        let base_shape = if TypeId::of::<T>() == TypeId::of::<TypedArray>() {
            let any: &dyn Any = &data;
            let kind = any
                .downcast_ref::<TypedArray>()
                .expect("TypeId verified for TypedArray")
                .kind();
            ShapeCell::transition_elements_kind_in(base_shape, kind.to_elements_kind(), heap)
        } else {
            base_shape
        };
        let proto_ptr = prototype.as_ref().map(JsObject::cell_ptr);
        let shape = ShapeCell::transition_change_prototype_in(base_shape, proto_ptr, heap);
        alloc_object_in(shape, ObjectFlags::EMPTY, data, heap)
    }

    /// Resolves and roots the shared [`super::shape::Shape`] for native object type `T` with
    /// `prototype`, suitable for caching and passing to [`Self::from_cached_shape_and_data_in`].
    #[doc(hidden)]
    pub fn shared_shape_for_proto_in<O: Into<Option<JsObject>>>(
        root_shape: &RootShape,
        prototype: O,
        heap: &mut boa_heap::Heap,
    ) -> Option<super::shape::Shape> {
        debug_assert!(TypeId::of::<T>() != TypeId::of::<TypedArray>());
        let base_shape = root_shape.for_type::<T>().cell_ptr();
        if !heap.is_live(base_shape) {
            return None;
        }
        let prototype = prototype.into();
        let proto_ptr = prototype.as_ref().map(JsObject::cell_ptr);
        let shape = ShapeCell::transition_change_prototype_in(base_shape, proto_ptr, heap);
        Some(super::shape::Shape::from_cell_ptr(shape))
    }

    /// Allocates a typed `JsObject<T>` directly from a cached [`super::shape::Shape`] previously
    /// resolved by [`Self::shared_shape_for_proto_in`], skipping root-shape and transition lookups.
    #[doc(hidden)]
    #[inline]
    pub fn from_cached_shape_and_data_in(
        shape: &super::shape::Shape,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        alloc_object_in(shape.cell_ptr(), ObjectFlags::EMPTY, data, heap)
    }

    /// Allocates a typed object cell directly from a rooted cached shape [`boa_heap::CellPtr`],
    /// returning the bare [`boa_heap::CellPtr`] with zero `GlobalSlot` handle allocation.
    #[doc(hidden)]
    #[inline]
    pub fn alloc_cell_from_cached_shape_ptr_and_data_in(
        shape: CellPtr,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> CellPtr {
        alloc_object_cell_in(shape, ObjectFlags::EMPTY, data, heap)
    }

    /// Allocates a typed `JsObject<T>` directly from a rooted cached shape [`boa_heap::CellPtr`],
    /// avoiding a temporary `Shape` (`GlobalSlot`) clone when the caller already roots the shape.
    #[doc(hidden)]
    #[inline]
    pub fn from_cached_shape_ptr_and_data_in(
        shape: CellPtr,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        alloc_object_in(shape, ObjectFlags::EMPTY, data, heap)
    }

    /// Creates a new `JsObject` from prototype, and data.
    ///
    /// Note that the returned object will not be erased to be convertible to a
    /// `JsValue`. To erase the pointer, call [`JsObject::upcast`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::JsObject;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// let typed_obj = JsObject::new_unique(None, OrdinaryObject);
    ///
    /// // Upcast to an erased JsObject.
    /// let obj = typed_obj.upcast();
    /// assert!(obj.is_ordinary());
    /// assert!(obj.prototype().is_none());
    /// ```
    pub fn new_unique<O: Into<Option<JsObject>>>(prototype: O, data: T) -> Self {
        with_fallback_heap(|heap| Self::new_unique_in(prototype, data, heap))
    }

    /// Creates a new typed `JsObject` in `heap` with a unique shape from its prototype and data.
    pub fn new_unique_in<O: Into<Option<JsObject>>>(
        prototype: O,
        data: T,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        let prototype = prototype.into();
        let (kind, itype, ekind, start) = cell_layout_for_type(&data);
        let shape = ShapeCell::unique_fixed_in(
            kind,
            itype,
            ekind,
            start,
            prototype.as_ref().map(JsObject::cell_ptr),
            heap,
        );
        alloc_object_in(shape, ObjectFlags::EMPTY, data, heap)
    }

    /// Upcasts this object's inner data from a specific type `T` to an erased type
    /// `dyn NativeObject`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use boa_engine::JsObject;
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// // Create a typed JsObject<OrdinaryObject>.
    /// let typed_obj = JsObject::new_unique(None, OrdinaryObject);
    ///
    /// // Upcast erases the type, producing an untyped JsObject.
    /// let obj: JsObject = typed_obj.upcast();
    /// assert!(obj.is_ordinary());
    /// ```
    #[must_use]
    pub fn upcast(self) -> JsObject {
        let this = ManuallyDrop::new(self);
        JsObject {
            slot: this.slot,
            _marker: PhantomData,
        }
    }
}

/// A [`JsObject`] held without keeping it alive; see [`JsObject::downgrade`].
#[repr(transparent)]
pub struct WeakJsObject<T: NativeObject = ErasedObjectData> {
    slot: RawWeakSlot,
    _marker: PhantomData<*const T>,
}

const _: () = {
    assert!(size_of::<WeakJsObject>() == 8);
    assert!(align_of::<WeakJsObject>() == 8);
};

impl<T: NativeObject> WeakJsObject<T> {
    /// The object, while it is alive.
    #[must_use]
    pub fn upgrade(&self) -> Option<JsObject<T>> {
        raw_weak_cell_ptr(self.slot).map(cell_to_js_object::<T>)
    }

    /// Whether the object is still alive, without taking a reference to it.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        raw_weak_cell_ptr(self.slot).is_some()
    }
}

impl<T: NativeObject> Clone for WeakJsObject<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            slot: clone_raw_weak(self.slot),
            _marker: PhantomData,
        }
    }
}

impl<T: NativeObject> Drop for WeakJsObject<T> {
    #[inline]
    fn drop(&mut self) {
        let _ = drop_raw_weak(self.slot);
    }
}

impl<T: NativeObject> Debug for WeakJsObject<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WeakJsObject")
    }
}

impl<T: NativeObject> PartialEq for JsObject<T> {
    fn eq(&self, other: &Self) -> bool {
        Self::equals(self, other)
    }
}

impl<T: NativeObject> Eq for JsObject<T> {}

impl<T: NativeObject> Hash for JsObject<T> {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.identity_hash().hash(state);
    }
}

/// An error returned by [`JsObject::try_borrow`](struct.JsObject.html#method.try_borrow).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BorrowError;

impl Display for BorrowError {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt("Object already mutably borrowed", f)
    }
}

impl Error for BorrowError {}

/// An error returned by [`JsObject::try_borrow_mut`](struct.JsObject.html#method.try_borrow_mut).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BorrowMutError;

impl Display for BorrowMutError {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt("Object already borrowed", f)
    }
}

impl Error for BorrowMutError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum RecursionValueState {
    /// This value is "live": there's an active `RecursionLimiter` that hasn't been dropped.
    Live,
    /// This value has been seen before, but the recursion limiter has been dropped.
    /// For example:
    /// ```javascript
    /// let b = [];
    /// JSON.stringify([ // Create a recursion limiter for the root here
    ///    b,            // state for b's &JsObject here is None
    ///    b,            // state for b's &JsObject here is Visited
    /// ]);
    /// ```
    Visited,
}

/// Prevents infinite recursion during `Debug::fmt`, `JSON.stringify`, and other conversions.
/// This uses a thread local, so is not safe to use where the object graph will be traversed by
/// multiple threads!
#[derive(Debug)]
pub struct RecursionLimiter {
    /// If this was the first `JsObject` in the tree.
    top_level: bool,
    /// The ptr being kept in the `HashSet`, so we can delete it when we drop.
    ptr: usize,
    /// If this `JsObject` has been visited before in the graph, but not in the current branch.
    pub visited: bool,
    /// If this `JsObject` has been visited in the current branch of the graph.
    pub live: bool,
}

impl Drop for RecursionLimiter {
    fn drop(&mut self) {
        if self.top_level {
            // When the top level of the graph is dropped, we can free the entire map for the next traversal.
            SEEN.with(|hm| hm.borrow_mut().clear());
        } else if !self.live {
            // This was the first RL for this object to become live, so it's no longer live now that it's dropped.
            SEEN.with(|hm| {
                hm.borrow_mut()
                    .insert(self.ptr, RecursionValueState::Visited)
            });
        }
    }
}

thread_local! {
    /// The map of pointers to `JsObject` that have been visited during the current `Debug::fmt` graph,
    /// and the current state of their RecursionLimiter (dropped or live -- see `RecursionValueState`)
    static SEEN: RefCell<HashMap<usize, RecursionValueState>> = RefCell::new(HashMap::new());
}

impl RecursionLimiter {
    /// Determines if the specified `T` has been visited, and returns a struct that will free it when dropped.
    ///
    /// This is done by maintaining a thread-local hashset containing the pointers of `T` values that have been
    /// visited. The first `T` visited will clear the hashset, while any others will check if they are contained
    /// by the hashset.
    pub fn new<T: ?Sized>(o: &T) -> Self {
        let ptr: *const _ = o;
        Self::from_addr(ptr.cast::<()>() as usize)
    }

    /// Tracks recursion using a raw object cell address.
    #[must_use]
    pub(crate) fn from_addr(ptr: usize) -> Self {
        let (top_level, visited, live) = SEEN.with(|hm| {
            let mut hm = hm.borrow_mut();
            let top_level = hm.is_empty();
            let old_state = hm.insert(ptr, RecursionValueState::Live);

            (
                top_level,
                old_state == Some(RecursionValueState::Visited),
                old_state == Some(RecursionValueState::Live),
            )
        });

        Self {
            top_level,
            ptr,
            visited,
            live,
        }
    }
}

impl<T: NativeObject> Debug for JsObject<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let addr = self.cell_ptr().addr();
        let limiter = RecursionLimiter::from_addr(addr);

        if !limiter.visited && !limiter.live {
            let obj = self.borrow();
            let kind = cell_type_name(self.cell_ptr());
            if self.is_callable() {
                let name_prop = obj
                    .properties()
                    .get(&PropertyKey::String(js_string!("name")));
                let name = match name_prop {
                    None => JsString::default(),
                    Some(prop) => prop
                        .value()
                        .and_then(JsValue::as_string)
                        .unwrap_or_default(),
                };

                return f.write_fmt(format_args!("({kind:?}) {name:?} 0x{addr:X}"));
            }

            f.write_fmt(format_args!("({kind:?}) 0x{addr:X}"))
        } else {
            f.write_str("{ ... }")
        }
    }
}

// ---- `boa_heap` cell accessors ----
// Kept in `object/jsobject.rs` so `heap_bridge/` stays 100% `#![forbid(unsafe_code)]`.

/// Borrows the payload `T` inside a live `ManagedCell<T>`.
#[doc(hidden)]
#[inline]
pub fn managed_box_ref<'a, T: Trace + 'static>(cell: CellPtr) -> &'a T {
    // SAFETY: Caller holds a live `HeapBox<T>` / `RootedBox<T>` whose cell was allocated as
    // `ManagedCell<T>` and cannot be collected or relocated while the borrow is live.
    unsafe { managed_payload_ref::<T>(cell) }
}

/// Wraps a live JIT v2 object cell into a rooted [`JsObject<T>`].
#[doc(hidden)]
#[inline]
pub fn cell_to_js_object<T: NativeObject>(cell: CellPtr) -> JsObject<T> {
    JsObject {
        slot: raw_global_from_cell(cell),
        _marker: PhantomData,
    }
}

#[inline]
pub(crate) fn cell_vtable(cell: CellPtr) -> &'static InternalObjectMethods {
    raw_cell_vtable(cell)
}

#[inline]
pub(crate) fn cell_is_callable(cell: CellPtr) -> bool {
    !fn_addr_eq(
        cell_vtable(cell).__call__,
        ORDINARY_INTERNAL_METHODS.__call__,
    )
}

#[inline]
pub(crate) fn cell_is_constructor(cell: CellPtr) -> bool {
    !fn_addr_eq(
        cell_vtable(cell).__construct__,
        ORDINARY_INTERNAL_METHODS.__construct__,
    )
}

#[inline]
pub(crate) fn cell_is_array(cell: CellPtr) -> bool {
    raw_cell_is_array(cell)
}

#[inline]
pub(crate) fn cell_identity_hash(cell: CellPtr) -> u32 {
    cell_header(cell).identity_hash()
}

#[inline]
pub(crate) fn cell_is<U: NativeObject>(cell: CellPtr) -> bool {
    raw_cell_is::<U>(cell)
}

#[inline]
#[track_caller]
pub(crate) fn cell_borrow<'a, T: NativeObject>(cell: CellPtr) -> ObjectGuard<'a, T> {
    cell_try_borrow::<T>(cell).expect("Object already mutably borrowed")
}

#[inline]
#[track_caller]
pub(crate) fn cell_borrow_mut<'a, T: NativeObject>(cell: CellPtr) -> ObjectGuardMut<'a, T> {
    cell_try_borrow_mut::<T>(cell).expect("Object already borrowed")
}

#[inline]
pub(crate) fn cell_try_borrow<'a, T: NativeObject>(
    cell: CellPtr,
) -> StdResult<ObjectGuard<'a, T>, BorrowError> {
    ObjectGuard::try_new(GuardCell::Raw(cell))
}

#[inline]
pub(crate) fn cell_try_borrow_mut<'a, T: NativeObject>(
    cell: CellPtr,
) -> StdResult<ObjectGuardMut<'a, T>, BorrowMutError> {
    ObjectGuardMut::try_new(GuardCell::Raw(cell))
}

#[inline]
#[track_caller]
pub(crate) fn cell_downcast_ref<'a, U: NativeObject>(cell: CellPtr) -> Option<Ref<'a, U>> {
    raw_cell_downcast_ref::<U>(cell)
}

#[inline]
#[track_caller]
pub(crate) fn cell_downcast_mut<'a, U: NativeObject>(cell: CellPtr) -> Option<RefMut<'a, U>> {
    raw_cell_downcast_mut::<U>(cell)
}

/// Heap-traced wrapper around [`boa_heap::HeapWeakMap`] for `WeakMap` and `WeakSet`.
#[derive(Debug, Trace, JsData)]
pub(crate) struct TracedWeakMap(pub(crate) boa_heap::HeapWeakMap);
