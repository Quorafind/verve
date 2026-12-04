//! This module implements the `JsObject` structure.
//!
//! The `JsObject` is a garbage collected Object.

use super::{
    JsPrototype, NativeObject, Object, ObjectData, PrivateName, PropertyMap,
    internal_methods::{InternalObjectMethods, ORDINARY_INTERNAL_METHODS},
    shape::RootShape,
};
use crate::{
    Context, JsData, JsResult, JsString, JsSymbol, JsValue,
    builtins::{
        array::ARRAY_EXOTIC_INTERNAL_METHODS,
        array_buffer::{ArrayBuffer, BufferObject, SharedArrayBuffer},
        object::OrdinaryObject,
    },
    context::intrinsics::Intrinsics,
    error::JsNativeError,
    heap::{
        GcTraced, HeapBox, HeapObj, HeapRefCell, HeapVal, HeapWeakBox, HeapWeakObj, RootedBox,
        TracedValue,
    },
    js_error, js_string,
    property::{PropertyDescriptor, PropertyKey},
    value::PreferredType,
};
use boa_gc::{self, Finalize, Trace};
use boa_heap::{
    CellPtr, GlobalSlot, RawGlobalSlot, RawWeakSlot, cell_payload_prefix_ref, clone_raw_global,
    clone_raw_weak, drop_raw_global, drop_raw_weak, managed_payload_ref, raw_global_cell_ptr,
    raw_global_equals, raw_global_from_cell, raw_value_slot_ref, raw_weak_cell_ptr,
    raw_weak_from_cell, weak_slot_ref,
};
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
use thin_vec::ThinVec;

#[cfg(not(feature = "jsvalue-enum"))]
use std::ptr::NonNull;

/// A wrapper type for an immutably borrowed type T.
pub type Ref<'a, T> = std::cell::Ref<'a, T>;

/// A wrapper type for a mutably borrowed type T.
pub type RefMut<'a, T> = std::cell::RefMut<'a, T>;

pub(crate) type ErasedVTableObject = VTableObject<ErasedObjectData>;

/// Where an object's vtable and its `GcRefCell<Object>` are in a [`VTableObject`], for the JIT.
#[cfg(feature = "jit")]
pub(crate) const VTABLE_OBJECT_OFFSETS: (usize, usize) = (
    std::mem::offset_of!(ErasedVTableObject, vtable),
    std::mem::offset_of!(ErasedVTableObject, object),
);

/// An `Object` with inner data set to `ErasedObjectData`.
pub type ErasedObject = Object<ErasedObjectData>;

/// A erased object data type that must never be used directly.
#[derive(Debug, Trace, Finalize)]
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

impl<T: NativeObject> Finalize for JsObject<T> {}

// SAFETY: `JsObject` holds an immobile `RawGlobalSlot` whose target is traced and relocated
// directly by `boa_heap::GlobalSlab`.
unsafe impl<T: NativeObject> Trace for JsObject<T> {
    boa_gc::empty_trace!();
}

thread_local! {
    /// Per-thread non-zero xorshift32 state for move-stable 32-bit object identity hashes.
    static IDENTITY_HASH_STATE: Cell<u32> = const { Cell::new(0x9E37_79B9) };

    /// Fallback heap used only by legacy heapless constructors/mutators (e.g. standalone doc-tests).
    static FALLBACK_HEAP: RefCell<boa_heap::Heap> = RefCell::new({
        let mut heap = boa_heap::Heap::new();
        heap.set_generational(false);
        heap.set_defer_zeal(true);
        heap
    });
}

/// Runs `f` against the thread-local fallback heap for legacy heapless APIs.
pub(crate) fn with_fallback_heap<R>(f: impl FnOnce(&mut boa_heap::Heap) -> R) -> R {
    FALLBACK_HEAP.with(|heap| f(&mut heap.borrow_mut()))
}

#[cfg(test)]
pub(crate) fn fallback_heap_allocated_bytes() -> usize {
    FALLBACK_HEAP.with(|heap| heap.borrow().stats().allocated_bytes)
}

/// Allocates a [`VTableObject<T>`] cell inside `heap` and returns a rooted [`JsObject<T>`].
fn alloc_vtable_object<T: NativeObject>(
    vtable: &'static InternalObjectMethods,
    object: Object<T>,
    heap: &mut boa_heap::Heap,
) -> JsObject<T> {
    let cell = heap.alloc_managed_raw(GcTraced(VTableObject {
        vtable,
        identity_hash: Cell::new(0),
        object: HeapRefCell::new(object),
    }));
    JsObject {
        slot: raw_global_from_cell(cell),
        _marker: PhantomData,
    }
}

/// Generates the next non-zero 32-bit object identity hash on the current thread.
#[inline]
fn next_identity_hash() -> u32 {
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

/// An `Object` that has an additional `vtable` with its internal methods and a lazily
/// initialized, move-stable 32-bit identity hash.
// We have to skip implementing `Debug` for this because not using the
// implementation of `Debug` for `JsObject` could easily cause stack overflows,
// so we have to force our users to debug the `JsObject` instead.
#[allow(missing_debug_implementations)]
#[repr(C)]
#[derive(Trace, Finalize)]
pub(crate) struct VTableObject<T: NativeObject + ?Sized> {
    #[unsafe_ignore_trace]
    vtable: &'static InternalObjectMethods,
    #[unsafe_ignore_trace]
    identity_hash: Cell<u32>,
    object: HeapRefCell<Object<T>>,
}

impl JsObject {
    /// Converts the `JsObject` into a raw pointer to its immobile `GlobalSlot`.
    #[cfg(not(feature = "jsvalue-enum"))]
    pub(crate) fn into_raw(self) -> NonNull<GlobalSlot> {
        let this = ManuallyDrop::new(self);
        this.slot.as_non_null()
    }

    /// Creates a new `JsObject` from a raw pointer to its immobile `GlobalSlot`.
    ///
    /// # Safety
    /// The caller must ensure that the pointer is valid and points to a live `GlobalSlot`
    /// owning a reference count for a `VTableObject`.
    #[cfg(not(feature = "jsvalue-enum"))]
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

    /// Creates a new `JsObject` in `heap` from its inner object and its vtable.
    pub(crate) fn from_object_and_vtable_in<T: NativeObject>(
        object: Object<T>,
        vtable: &'static InternalObjectMethods,
        heap: &mut boa_heap::Heap,
    ) -> Self {
        alloc_vtable_object(vtable, object, heap).upcast()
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
        let internal_methods = data.internal_methods();
        let object = Object {
            data: ObjectData::new(data),
            properties: PropertyMap::from_prototype_unique_shape_in(prototype.into(), heap),
            extensible: true,
            private_elements: ThinVec::new(),
        };
        alloc_vtable_object(internal_methods, object, heap).upcast()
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
        let internal_methods = data.internal_methods();
        let object = Object {
            data: ObjectData::new(data),
            properties: PropertyMap::from_prototype_with_shared_shape_in(
                root_shape,
                prototype.into(),
                heap,
            ),
            extensible: true,
            private_elements: ThinVec::new(),
        };
        alloc_vtable_object(internal_methods, object, heap)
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
    /// # use boa_engine::{JsObject, JsData, Trace, Finalize};
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// #[derive(Debug, Trace, Finalize, JsData)]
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
    /// # use boa_engine::{JsObject, JsData, Trace, Finalize};
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// #[derive(Debug, Trace, Finalize, JsData)]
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
    /// # use boa_engine::{JsObject, JsData, Trace, Finalize};
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// #[derive(Debug, Trace, Finalize, JsData)]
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

    /// [`downcast_ref`](Self::downcast_ref), but `None` while the object is mutably borrowed.
    ///
    /// For the paths that must not panic and have a slow path to fall back on.
    #[must_use]
    pub(crate) fn try_downcast_ref<T: NativeObject>(&self) -> Option<Ref<'_, T>> {
        cell_try_downcast_ref::<T>(self.cell_ptr())
    }

    /// [`downcast_mut`](Self::downcast_mut), but `None` while the object is borrowed.
    #[cfg(feature = "jit")]
    #[must_use]
    pub(crate) fn try_downcast_mut<T: NativeObject>(&self) -> Option<RefMut<'_, T>> {
        cell_try_downcast_mut::<T>(self.cell_ptr())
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
    /// # use boa_engine::{JsObject, JsData, Trace, Finalize};
    /// # use boa_engine::builtins::object::OrdinaryObject;
    /// #[derive(Debug, Trace, Finalize, JsData)]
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
        std::ptr::eq(self.vtable(), &raw const ARRAY_EXOTIC_INTERNAL_METHODS)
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
    pub(crate) fn ordinary_to_primitive(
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
        let recursion_limiter = RecursionLimiter::new(self.as_ref());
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
            if let Some(v) = o.borrow().properties.get(key) {
                return Some(v);
            }
            obj = o.borrow().prototype().clone();
        }
        None
    }

    /// Casts to a `BufferObject` if the object is an `ArrayBuffer` or a `SharedArrayBuffer`.
    #[inline]
    pub(crate) fn into_buffer_object(self) -> Result<BufferObject, JsObject> {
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
    pub fn borrow(&self) -> Ref<'_, Object<T>> {
        self.try_borrow().expect("Object already mutably borrowed")
    }

    /// Mutably borrows the Object.
    ///
    /// The borrow lasts until the returned `RefMut` exits scope.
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
    pub fn borrow_mut(&self) -> RefMut<'_, Object<T>> {
        self.try_borrow_mut().expect("Object already borrowed")
    }

    /// Immutably borrows the `Object`, returning an error if the value is currently mutably borrowed.
    ///
    /// The borrow lasts until the returned `GcCellRef` exits scope.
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
    pub fn try_borrow(&self) -> StdResult<Ref<'_, Object<T>>, BorrowError> {
        self.vtable_object().object.try_borrow()
    }

    /// Mutably borrows the object, returning an error if the value is currently borrowed.
    ///
    /// The borrow lasts until the returned `RefMut` exits scope.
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
    pub fn try_borrow_mut(&self) -> StdResult<RefMut<'_, Object<T>>, BorrowMutError> {
        self.vtable_object().object.try_borrow_mut()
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
        self.borrow().prototype()
    }

    /// Get the extensibility of the object.
    ///
    /// # Panics
    ///
    /// Panics if the object is currently mutably borrowed.
    pub(crate) fn extensible(&self) -> bool {
        self.borrow().extensible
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

    /// Helper function for property insertion.
    #[track_caller]
    pub(crate) fn insert<K, P>(&self, key: K, property: P) -> bool
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        self.borrow_mut().insert(key, property)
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
        self.insert(key.into(), property)
    }

    /// Inserts a field in the object `properties` using `heap` without checking if it's writable.
    pub fn insert_property_in<K, P>(&self, key: K, property: P, heap: &mut boa_heap::Heap) -> bool
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        self.insert_in(key.into(), property, heap)
    }

    #[inline]
    #[must_use]
    pub(crate) fn cell_ptr(&self) -> CellPtr {
        raw_global_cell_ptr(self.slot).expect("live JsObject must reference a valid heap cell")
    }

    #[inline]
    fn vtable_object(&self) -> &VTableObject<T> {
        let cell = self.cell_ptr();
        // SAFETY: `self.slot` roots a live `ManagedCell<GcTraced<VTableObject<U>>>` for some
        // `U: NativeObject` whose leading `#[repr(C)]` prefix matches `VTableObject<T>` (either
        // `T == U` or `T == ErasedObjectData` with `size_of::<ErasedObjectData>() == 0`); no GC
        // runs while `&self` is borrowed.
        unsafe { &cell_payload_prefix_ref::<GcTraced<VTableObject<T>>>(cell).0 }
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

    pub(crate) fn vtable(&self) -> &'static InternalObjectMethods {
        self.vtable_object().vtable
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
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn raw_identity_hash(&self) -> u32 {
        self.vtable_object().identity_hash.get()
    }

    /// Overrides the stored identity hash in tests to deterministically exercise 32-bit collisions.
    #[cfg(test)]
    #[inline]
    pub(crate) fn set_identity_hash_for_test(&self, hash: u32) {
        self.vtable_object().identity_hash.set(hash);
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
        let internal_methods = data.internal_methods();
        let object = Object {
            data: ObjectData::new(data),
            properties: PropertyMap::from_prototype_with_shared_shape_in(
                root_shape,
                prototype.into(),
                heap,
            ),
            extensible: true,
            private_elements: ThinVec::new(),
        };
        alloc_vtable_object(internal_methods, object, heap)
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
        let internal_methods = data.internal_methods();
        let object = Object {
            data: ObjectData::new(data),
            properties: PropertyMap::from_prototype_unique_shape_in(prototype.into(), heap),
            extensible: true,
            private_elements: ThinVec::new(),
        };
        alloc_vtable_object(internal_methods, object, heap)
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

impl<T: NativeObject> AsRef<RefCell<Object<T>>> for JsObject<T> {
    #[inline]
    fn as_ref(&self) -> &RefCell<Object<T>> {
        self.vtable_object().object.as_ref_cell()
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

impl<T: NativeObject> Finalize for WeakJsObject<T> {}

// SAFETY: `WeakJsObject` holds an immobile `RawWeakSlot` cleared and relocated by `GlobalSlab`.
unsafe impl<T: NativeObject> Trace for WeakJsObject<T> {
    boa_gc::empty_trace!();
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
        let ptr = ptr.cast::<()>() as usize;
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
        let limiter = RecursionLimiter::new(self.as_ref());

        // Typically, using `!limiter.live` would be good enough here.
        // However, the JS object hierarchy involves quite a bit of repetition, and the sheer amount of data makes
        // understanding the Debug output impossible; limiting the usefulness of it.
        //
        // Instead, we check if the object has appeared before in the entire graph. This means that objects will appear
        // at most once, hopefully making things a bit clearer.
        if !limiter.visited && !limiter.live {
            let ptr: *const _ = self.as_ref();
            let ptr = ptr.cast::<()>();
            let obj = self.borrow();
            let kind = obj.data().type_name_of_value();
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

                return f.write_fmt(format_args!("({:?}) {:?} 0x{:X}", kind, name, ptr as usize));
            }

            f.write_fmt(format_args!("({:?}) 0x{:X}", kind, ptr as usize))
        } else {
            f.write_str("{ ... }")
        }
    }
}

// ---- J1-12 `boa_gc::Trace` -> `boa_heap::Visitor` bridge and cell accessors ----
// Kept in `object/jsobject.rs` so `heap_bridge/` stays 100% `#![forbid(unsafe_code)]`.

/// Bridges a `boa_gc::Trace` value into `boa_heap::Visitor` by attaching `visitor` as the
/// tracer's external visitor pointer for the duration of this call.
#[inline]
pub(crate) fn trace_gc_into_heap<T: Trace + ?Sized>(value: &T, visitor: &mut boa_heap::Visitor) {
    let mut tracer = boa_gc::Tracer::with_external_visitor(std::ptr::from_mut(visitor).cast());
    // SAFETY: `tracer` lives strictly for this call while `visitor` is exclusively borrowed.
    unsafe { value.trace(&mut tracer) };
}

/// Runs `f` with the active `&mut boa_heap::Visitor` attached to `tracer`, if any.
#[inline]
pub(crate) fn with_heap_visitor(
    tracer: &mut boa_gc::Tracer,
    f: impl FnOnce(&mut boa_heap::Visitor),
) {
    let ptr = tracer.external_visitor().cast::<boa_heap::Visitor>();
    if !ptr.is_null() {
        // SAFETY: Non-null `external_visitor` pointers are created solely by `trace_gc_into_heap`
        // from a live `&mut boa_heap::Visitor` for the duration of that call.
        let visitor = unsafe { &mut *ptr };
        f(visitor);
    }
}

/// Borrows the payload `T` inside a live `ManagedCell<GcTraced<T>>`.
#[inline]
pub(crate) fn managed_gc_traced_ref<'a, T: Trace + 'static>(cell: CellPtr) -> &'a T {
    // SAFETY: Caller holds a live `HeapBox<T>` / `RootedBox<T>` whose cell was allocated as
    // `ManagedCell<GcTraced<T>>` and cannot be collected or relocated while the borrow is live.
    unsafe { &managed_payload_ref::<GcTraced<T>>(cell).0 }
}

/// Wraps a live `VTableObject<T>` cell into a rooted [`JsObject<T>`].
#[inline]
pub(crate) fn cell_to_js_object<T: NativeObject>(cell: CellPtr) -> JsObject<T> {
    JsObject {
        slot: raw_global_from_cell(cell),
        _marker: PhantomData,
    }
}

/// Returns the erased `VTableObject` prefix for a live object cell.
#[inline]
fn cell_erased_vtable<'a>(cell: CellPtr) -> &'a ErasedVTableObject {
    // SAFETY: `cell` refers to a live `ManagedCell<GcTraced<VTableObject<U>>>` whose leading
    // `#[repr(C)]` prefix matches `ErasedVTableObject` (`size_of::<ErasedObjectData>() == 0`).
    unsafe { &cell_payload_prefix_ref::<GcTraced<ErasedVTableObject>>(cell).0 }
}

/// Returns the `VTableObject<T>` prefix for a live object cell known to store `T` (or erased).
#[inline]
fn cell_vtable_object<'a, T: NativeObject>(cell: CellPtr) -> &'a VTableObject<T> {
    // SAFETY: `cell` refers to a live `ManagedCell<GcTraced<VTableObject<U>>>` compatible with `T`
    // (`T == U` or `T == ErasedObjectData`), and no GC runs while the returned borrow is live.
    unsafe { &cell_payload_prefix_ref::<GcTraced<VTableObject<T>>>(cell).0 }
}

#[inline]
pub(crate) fn cell_vtable(cell: CellPtr) -> &'static InternalObjectMethods {
    cell_erased_vtable(cell).vtable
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
    std::ptr::eq(cell_vtable(cell), &raw const ARRAY_EXOTIC_INTERNAL_METHODS)
}

#[inline]
pub(crate) fn cell_identity_hash(cell: CellPtr) -> u32 {
    let vt = cell_erased_vtable(cell);
    let current = vt.identity_hash.get();
    if current != 0 {
        return current;
    }
    let generated = next_identity_hash();
    vt.identity_hash.set(generated);
    generated
}

#[inline]
pub(crate) fn cell_is<U: NativeObject>(cell: CellPtr) -> bool {
    cell.is_managed::<GcTraced<VTableObject<U>>>()
}

#[inline]
#[track_caller]
pub(crate) fn cell_borrow<'a, T: NativeObject>(cell: CellPtr) -> Ref<'a, Object<T>> {
    cell_try_borrow::<T>(cell).expect("Object already mutably borrowed")
}

#[inline]
#[track_caller]
pub(crate) fn cell_borrow_mut<'a, T: NativeObject>(cell: CellPtr) -> RefMut<'a, Object<T>> {
    cell_try_borrow_mut::<T>(cell).expect("Object already borrowed")
}

#[inline]
pub(crate) fn cell_try_borrow<'a, T: NativeObject>(
    cell: CellPtr,
) -> StdResult<Ref<'a, Object<T>>, BorrowError> {
    cell_vtable_object::<T>(cell).object.try_borrow()
}

#[inline]
pub(crate) fn cell_try_borrow_mut<'a, T: NativeObject>(
    cell: CellPtr,
) -> StdResult<RefMut<'a, Object<T>>, BorrowMutError> {
    cell_vtable_object::<T>(cell).object.try_borrow_mut()
}

#[inline]
#[track_caller]
pub(crate) fn cell_downcast_ref<'a, U: NativeObject>(cell: CellPtr) -> Option<Ref<'a, U>> {
    if !cell_is::<U>(cell) {
        return None;
    }
    // SAFETY: `cell_is::<U>(cell)` verified that `cell` is a `ManagedCell<GcTraced<VTableObject<U>>>`.
    let vt = unsafe { &managed_payload_ref::<GcTraced<VTableObject<U>>>(cell).0 };
    Some(Ref::map(vt.object.borrow(), Object::data))
}

#[inline]
#[track_caller]
pub(crate) fn cell_downcast_mut<'a, U: NativeObject>(cell: CellPtr) -> Option<RefMut<'a, U>> {
    if !cell_is::<U>(cell) {
        return None;
    }
    // SAFETY: `cell_is::<U>(cell)` verified that `cell` is a `ManagedCell<GcTraced<VTableObject<U>>>`.
    let vt = unsafe { &managed_payload_ref::<GcTraced<VTableObject<U>>>(cell).0 };
    Some(RefMut::map(vt.object.borrow_mut(), Object::data_mut))
}

#[inline]
pub(crate) fn cell_try_downcast_ref<'a, U: NativeObject>(cell: CellPtr) -> Option<Ref<'a, U>> {
    if !cell_is::<U>(cell) {
        return None;
    }
    // SAFETY: `cell_is::<U>(cell)` verified that `cell` is a `ManagedCell<GcTraced<VTableObject<U>>>`.
    let vt = unsafe { &managed_payload_ref::<GcTraced<VTableObject<U>>>(cell).0 };
    vt.object
        .try_borrow()
        .ok()
        .map(|obj| Ref::map(obj, Object::data))
}

#[cfg(feature = "jit")]
#[inline]
pub(crate) fn cell_try_downcast_mut<'a, U: NativeObject>(cell: CellPtr) -> Option<RefMut<'a, U>> {
    if !cell_is::<U>(cell) {
        return None;
    }
    // SAFETY: `cell_is::<U>(cell)` verified that `cell` is a `ManagedCell<GcTraced<VTableObject<U>>>`.
    let vt = unsafe { &managed_payload_ref::<GcTraced<VTableObject<U>>>(cell).0 };
    vt.object
        .try_borrow_mut()
        .ok()
        .map(|obj| RefMut::map(obj, Object::data_mut))
}

// ---- `boa_gc::Trace` implementations for `heap_bridge` slots ----

// SAFETY: Forwards the `Cell<RawValue>` slot to `boa_heap::Visitor::visit_raw_value_slot`.
unsafe impl Trace for TracedValue {
    #[inline]
    unsafe fn trace(&self, tracer: &mut boa_gc::Tracer) {
        with_heap_visitor(tracer, |v| boa_heap::Trace::trace(self, v));
    }

    #[inline]
    unsafe fn trace_non_roots(&self) {}

    #[inline]
    fn run_finalizer(&self) {
        Finalize::finalize(self);
    }
}

// SAFETY: Delegates directly to `TracedValue::trace`.
unsafe impl Trace for HeapVal {
    #[inline]
    unsafe fn trace(&self, tracer: &mut boa_gc::Tracer) {
        with_heap_visitor(tracer, |v| boa_heap::Trace::trace(self.as_traced(), v));
    }

    #[inline]
    unsafe fn trace_non_roots(&self) {}

    #[inline]
    fn run_finalizer(&self) {
        Finalize::finalize(self);
    }
}

// SAFETY: Exposes the underlying `Cell<RawValue>` slot for exact tracing and moving relocation.
unsafe impl<T: NativeObject> Trace for HeapObj<T> {
    #[inline]
    unsafe fn trace(&self, tracer: &mut boa_gc::Tracer) {
        with_heap_visitor(tracer, |v| {
            v.visit_raw_value_slot(raw_value_slot_ref(self.raw_slot()));
        });
    }

    #[inline]
    unsafe fn trace_non_roots(&self) {}

    #[inline]
    fn run_finalizer(&self) {
        Finalize::finalize(self);
    }
}

// SAFETY: Registers the in-heap `WeakSlot` with `boa_heap::Visitor` for clearing and relocation.
unsafe impl<T: NativeObject> Trace for HeapWeakObj<T> {
    #[inline]
    unsafe fn trace(&self, tracer: &mut boa_gc::Tracer) {
        with_heap_visitor(tracer, |v| {
            v.visit_weak_slot(weak_slot_ref(self.weak_slot()));
        });
    }

    #[inline]
    unsafe fn trace_non_roots(&self) {}

    #[inline]
    fn run_finalizer(&self) {
        Finalize::finalize(self);
    }
}

// SAFETY: Exposes the underlying `Cell<RawValue>` slot for exact tracing and moving relocation.
unsafe impl<T: Trace + 'static> Trace for HeapBox<T> {
    #[inline]
    unsafe fn trace(&self, tracer: &mut boa_gc::Tracer) {
        with_heap_visitor(tracer, |v| {
            v.visit_raw_value_slot(raw_value_slot_ref(self.raw_slot()));
        });
    }

    #[inline]
    unsafe fn trace_non_roots(&self) {}

    #[inline]
    fn run_finalizer(&self) {
        Finalize::finalize(self);
    }
}

// SAFETY: Registers the in-heap `WeakSlot` with `boa_heap::Visitor` for clearing and relocation.
unsafe impl<T: Trace + 'static> Trace for HeapWeakBox<T> {
    #[inline]
    unsafe fn trace(&self, tracer: &mut boa_gc::Tracer) {
        with_heap_visitor(tracer, |v| {
            v.visit_weak_slot(weak_slot_ref(self.weak_slot()));
        });
    }

    #[inline]
    unsafe fn trace_non_roots(&self) {}

    #[inline]
    fn run_finalizer(&self) {
        Finalize::finalize(self);
    }
}

// SAFETY: Borrows the contained `RefCell<T>` immutably during STW tracing and traces `T`.
unsafe impl<T: Trace + ?Sized + 'static> Trace for HeapRefCell<T> {
    #[inline]
    unsafe fn trace(&self, tracer: &mut boa_gc::Tracer) {
        let guard = self.as_ref_cell().borrow();
        // SAFETY: `guard` holds an active immutable borrow of `T` for the duration of this trace.
        unsafe { (*guard).trace(tracer) };
    }

    #[inline]
    unsafe fn trace_non_roots(&self) {}

    #[inline]
    fn run_finalizer(&self) {
        Finalize::finalize(self);
    }
}

// SAFETY: `RootedBox<T>` holds an immobile `RawGlobalSlot` traced and relocated by `GlobalSlab`.
unsafe impl<T: Trace + 'static> Trace for RootedBox<T> {
    boa_gc::empty_trace!();
}

/// Safe `boa_gc::Trace` adapter around [`boa_heap::HeapWeakMap`] for `WeakMap` and `WeakSet`.
#[derive(Debug, JsData)]
pub(crate) struct TracedWeakMap(pub(crate) boa_heap::HeapWeakMap);

impl Finalize for TracedWeakMap {}

// SAFETY: Delegates directly to `boa_heap::HeapWeakMap::trace` via `with_heap_visitor`.
unsafe impl Trace for TracedWeakMap {
    #[inline]
    unsafe fn trace(&self, tracer: &mut boa_gc::Tracer) {
        with_heap_visitor(tracer, |v| boa_heap::Trace::trace(&self.0, v));
    }

    #[inline]
    unsafe fn trace_non_roots(&self) {}

    #[inline]
    fn run_finalizer(&self) {
        Finalize::finalize(self);
    }
}
