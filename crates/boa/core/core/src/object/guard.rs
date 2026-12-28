//! Transitional borrow guards ([`ObjectGuard`], [`ObjectGuardMut`]) and property views
//! ([`PropertiesView`], [`PropertiesViewMut`]) over JIT v2 object cells.
//!
//! Moving-GC safety:
//! - Guards created from rooted [`JsObject`](super::JsObject) hold its `RawGlobalSlot` directly,
//!   so `cell_ptr()` always resolves to the post-relocation address without extra rooting.
//! - Guards created from bare [`CellPtr`] hold `GuardCell::Raw(CellPtr)` and refresh the pointer
//!   via [`TempRoot`] across any heap allocation performed through [`PropertiesViewMut`].

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::any::{Any, TypeId};
use core::fmt::{self, Debug};
use core::marker::PhantomData;

use boa_heap::{CellPtr, Heap, RawGlobalSlot, RawValue, mark_dirty_cell, raw_global_cell_ptr};
use boa_jit_abi::ElementsKind;
use thin_vec::ThinVec;

use crate::JsValue;
use crate::builtins::{Array, DataView, OrdinaryObject, typed_array::TypedArray};
use crate::heap::TracedValue;
use crate::property::{PropertyDescriptor, PropertyKey};
use crate::string::StaticJsStrings;

use super::cell::{
    AccessorPair, cell_array_length, cell_array_length_writable, cell_borrow_native_mut_unit,
    cell_borrow_native_unit, cell_clear_inobject, cell_data_view_snapshot, cell_get_inobject,
    cell_header, cell_is_array, cell_is_fixed_layout, cell_is_ordinary, cell_set_array_length,
    cell_set_inobject, cell_shape_ptr, cell_try_downcast_mut, cell_try_downcast_ref,
    cell_typed_array_snapshot,
};
use super::dictionary::NameDictionary;
use super::elements::{
    Elements, SPARSE_ELEMENTS_THRESHOLD, SparseElements, default_data_descriptor,
    elements_kind_name, is_default_data_descriptor, join_elements_kind, make_holey,
    next_elements_capacity, should_transition_to_dictionary, value_to_element_traced,
};
use super::protectors::{WatchedMutation, notify_watched_mutation};
use super::prototype::{invalidate_prototype_chain, register_prototype_parent_in};
use super::shape::ShapeView;
use super::shape::slot::{Slot, SlotAttributes};
use super::shape::v2::{
    ProtoOverride, SHARED_PROPERTY_LIMIT, ShapeCell, TRANSITION_COUNT_MAX, TempRoot,
    borrow_descriptors, raw_from_opt_cell,
};
use super::slots::SlotArray;
use super::{
    BorrowError, BorrowMutError, ErasedObjectData, JsObject, JsPrototype, NativeObject, Ref,
    RefMut, with_fallback_heap,
};

/// Live object cell reference carried by [`ObjectGuard`] / [`ObjectGuardMut`].
#[derive(Clone, Copy)]
pub(crate) enum GuardCell {
    /// Borrowed from a live [`JsObject`]; auto-relocated by `GlobalSlab` on every GC.
    Global(RawGlobalSlot),
    /// Borrowed from an in-heap slot or bare [`CellPtr`]; refreshed across allocations via `TempRoot`.
    Raw(CellPtr),
}

impl GuardCell {
    #[inline]
    #[must_use]
    pub(crate) fn cell_ptr(self) -> CellPtr {
        match self {
            Self::Global(slot) => {
                raw_global_cell_ptr(slot).expect("borrowed JsObject must stay live")
            }
            Self::Raw(ptr) => ptr,
        }
    }

    #[inline]
    fn refresh(&mut self, root: &TempRoot) {
        if let Self::Raw(ptr) = self {
            *ptr = root.cell_ptr();
        }
    }
}

/// Pending property value passed into [`ObjectGuardMut::init_unique_properties_in`].
pub(crate) enum PendingPropertyValue {
    Data(JsValue),
    Accessor { get: JsValue, set: JsValue },
}

enum RootedSlotVal {
    Scalar(TracedValue),
    Cell(TempRoot),
}

impl RootedSlotVal {
    #[inline]
    fn from_traced(val: TracedValue) -> Self {
        if let Some(cell) = val.as_cell_ptr() {
            Self::Cell(TempRoot::new(cell))
        } else {
            Self::Scalar(val)
        }
    }

    #[inline]
    fn into_traced(self) -> TracedValue {
        match self {
            Self::Scalar(v) => v,
            Self::Cell(root) => TracedValue::from_cell_ptr(root.cell_ptr()),
        }
    }
}

enum PackedWriteVal {
    Value(JsValue),
    Cell(TempRoot),
}

impl PackedWriteVal {
    #[inline]
    fn to_traced(&self) -> TracedValue {
        match self {
            Self::Value(v) => TracedValue::from_js_value(v.clone()),
            Self::Cell(root) => TracedValue::from_cell_ptr(root.cell_ptr()),
        }
    }
}

/// Builds the ECMAScript `"length"` property descriptor for an inline [`ArrayObjectCell`].
#[inline]
#[must_use]
pub(crate) fn array_length_descriptor(cell: CellPtr) -> PropertyDescriptor {
    PropertyDescriptor::builder()
        .value(cell_array_length(cell))
        .writable(cell_array_length_writable(cell))
        .enumerable(false)
        .configurable(false)
        .build()
}

// ---- Shared borrow guard ----

#[inline]
fn downcast_owned<V: 'static, T: 'static>(v: V) -> T {
    let mut slot = Some(v);
    let any: &mut dyn Any = &mut slot;
    any.downcast_mut::<Option<T>>()
        .and_then(Option::take)
        .expect("typed JsObject<T> payload mismatch")
}

enum BorrowToken<'a, T: NativeObject> {
    FixedErased,
    Owned(T),
    NativeErased(#[allow(dead_code)] Ref<'a, ()>),
    NativeTyped(Ref<'a, T>),
}

/// Shared borrow guard over a JIT v2 JavaScript object cell.
pub struct ObjectGuard<'a, T: NativeObject = ErasedObjectData> {
    cell: GuardCell,
    token: BorrowToken<'a, T>,
    _life: PhantomData<&'a T>,
}

impl<T: NativeObject> Debug for ObjectGuard<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectGuard")
            .field("cell", &self.cell.cell_ptr())
            .finish()
    }
}

impl<T: NativeObject> ObjectGuard<'_, T> {
    pub(crate) fn try_new(cell: GuardCell) -> Result<Self, BorrowError> {
        let ptr = cell.cell_ptr();
        let token = if TypeId::of::<T>() == TypeId::of::<ErasedObjectData>() {
            if cell_is_fixed_layout(ptr) {
                BorrowToken::FixedErased
            } else {
                BorrowToken::NativeErased(cell_borrow_native_unit(ptr)?)
            }
        } else if TypeId::of::<T>() == TypeId::of::<OrdinaryObject>() {
            BorrowToken::Owned(downcast_owned(OrdinaryObject))
        } else if TypeId::of::<T>() == TypeId::of::<Array>() {
            BorrowToken::Owned(downcast_owned(Array))
        } else if TypeId::of::<T>() == TypeId::of::<TypedArray>() {
            BorrowToken::Owned(downcast_owned(
                cell_typed_array_snapshot(ptr).expect("TypedArray cell"),
            ))
        } else if TypeId::of::<T>() == TypeId::of::<DataView>() {
            BorrowToken::Owned(downcast_owned(
                cell_data_view_snapshot(ptr).expect("DataView cell"),
            ))
        } else {
            BorrowToken::NativeTyped(cell_try_downcast_ref::<T>(ptr).ok_or(BorrowError)?)
        };
        Ok(Self {
            cell,
            token,
            _life: PhantomData,
        })
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn cell_ptr(&self) -> CellPtr {
        self.cell.cell_ptr()
    }

    /// Returns a zero-overhead view of this object's current [`ShapeCell`].
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn shape(&self) -> ShapeView<'_> {
        ShapeView::from_cell(cell_shape_ptr(self.cell_ptr()))
    }

    /// Returns the object's `[[Prototype]]`.
    #[inline]
    #[must_use]
    pub fn prototype(&self) -> JsPrototype {
        self.shape().prototype()
    }

    /// Returns `true` if this object is extensible (`[[Extensible]]`).
    #[inline]
    #[must_use]
    pub fn extensible(&self) -> bool {
        cell_header(self.cell_ptr()).is_extensible()
    }

    /// Returns a read-only view of this object's named and indexed properties.
    #[inline]
    #[must_use]
    pub fn properties(&self) -> PropertiesView<'_> {
        PropertiesView {
            cell: self.cell,
            _life: PhantomData,
        }
    }

    /// Borrows the typed native data stored inside this object.
    #[inline]
    #[must_use]
    pub fn data(&self) -> &T {
        match &self.token {
            BorrowToken::NativeTyped(r) => r,
            BorrowToken::Owned(v) => v,
            BorrowToken::FixedErased | BorrowToken::NativeErased(_) => {
                panic!("cannot call data() on type-erased ObjectGuard<ErasedObjectData>")
            }
        }
    }
}

// ---- Exclusive mutable borrow guard ----

enum BorrowTokenMut<'a, T: NativeObject> {
    FixedErased,
    Owned(T),
    NativeErased(#[allow(dead_code)] RefMut<'a, ()>),
    NativeTyped(RefMut<'a, T>),
}

/// Exclusive mutable borrow guard over a JIT v2 JavaScript object cell.
pub struct ObjectGuardMut<'a, T: NativeObject = ErasedObjectData> {
    cell: GuardCell,
    token: BorrowTokenMut<'a, T>,
    _life: PhantomData<&'a mut T>,
}

impl<T: NativeObject> Debug for ObjectGuardMut<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectGuardMut")
            .field("cell", &self.cell.cell_ptr())
            .finish()
    }
}

impl<T: NativeObject> ObjectGuardMut<'_, T> {
    pub(crate) fn try_new(cell: GuardCell) -> Result<Self, BorrowMutError> {
        let ptr = cell.cell_ptr();
        let token = if TypeId::of::<T>() == TypeId::of::<ErasedObjectData>() {
            if cell_is_fixed_layout(ptr) {
                BorrowTokenMut::FixedErased
            } else {
                BorrowTokenMut::NativeErased(cell_borrow_native_mut_unit(ptr)?)
            }
        } else if TypeId::of::<T>() == TypeId::of::<OrdinaryObject>() {
            BorrowTokenMut::Owned(downcast_owned(OrdinaryObject))
        } else if TypeId::of::<T>() == TypeId::of::<Array>() {
            BorrowTokenMut::Owned(downcast_owned(Array))
        } else if TypeId::of::<T>() == TypeId::of::<TypedArray>() {
            BorrowTokenMut::Owned(downcast_owned(
                cell_typed_array_snapshot(ptr).expect("TypedArray cell"),
            ))
        } else if TypeId::of::<T>() == TypeId::of::<DataView>() {
            BorrowTokenMut::Owned(downcast_owned(
                cell_data_view_snapshot(ptr).expect("DataView cell"),
            ))
        } else {
            BorrowTokenMut::NativeTyped(cell_try_downcast_mut::<T>(ptr).ok_or(BorrowMutError)?)
        };
        Ok(Self {
            cell,
            token,
            _life: PhantomData,
        })
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn cell_ptr(&self) -> CellPtr {
        self.cell.cell_ptr()
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn shape(&self) -> ShapeView<'_> {
        ShapeView::from_cell(cell_shape_ptr(self.cell_ptr()))
    }

    /// Returns the object's `[[Prototype]]`.
    #[inline]
    #[must_use]
    pub fn prototype(&self) -> JsPrototype {
        self.shape().prototype()
    }

    /// Returns `true` if this object is extensible (`[[Extensible]]`).
    #[inline]
    #[must_use]
    pub fn extensible(&self) -> bool {
        cell_header(self.cell_ptr()).is_extensible()
    }

    /// Sets the object's `[[Extensible]]` internal slot.
    #[inline]
    pub fn set_extensible(&mut self, extensible: bool) {
        cell_header(self.cell_ptr()).set_extensible(extensible);
    }

    /// Sets the object's `[[Prototype]]` using the fallback heap (prefer [`Self::set_prototype_in`]).
    #[inline]
    pub fn set_prototype<O: Into<JsPrototype>>(&mut self, prototype: O) -> bool {
        with_fallback_heap(|heap| self.set_prototype_in(prototype, heap))
    }

    /// Sets the object's `[[Prototype]]`, transitioning its [`ShapeCell`] inside `heap`.
    pub fn set_prototype_in<O: Into<JsPrototype>>(
        &mut self,
        prototype: O,
        heap: &mut Heap,
    ) -> bool {
        let prototype = prototype.into();
        let new_proto_ptr = prototype.as_ref().map(JsObject::cell_ptr);
        let obj_ptr = self.cell.cell_ptr();
        let old_shape = cell_shape_ptr(obj_ptr);
        if ShapeView::from_cell(old_shape).prototype_ptr() == new_proto_ptr {
            return false;
        }
        let obj_root = TempRoot::new(obj_ptr);
        let proto_root = new_proto_ptr.map(TempRoot::new);
        let next_shape = ShapeCell::transition_change_prototype_in(old_shape, new_proto_ptr, heap);
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        cell_header(live_obj).set_shape(live_obj, next_shape);
        let hdr = cell_header(live_obj);
        if hdr.is_prototype_or_watched() {
            if hdr.is_prototype() {
                invalidate_prototype_chain(live_obj);
                if let Some(ref p_root) = proto_root {
                    register_prototype_parent_in(live_obj, p_root.cell_ptr(), heap);
                    self.cell.refresh(&obj_root);
                }
            }
            let live_obj = obj_root.cell_ptr();
            if cell_header(live_obj).is_watched() {
                notify_watched_mutation(live_obj, WatchedMutation::Prototype);
            }
        }
        true
    }

    /// Returns a read-only view of this object's properties.
    #[inline]
    #[must_use]
    pub fn properties(&self) -> PropertiesView<'_> {
        PropertiesView {
            cell: self.cell,
            _life: PhantomData,
        }
    }

    /// Returns a mutable view of this object's properties.
    #[inline]
    #[must_use]
    pub fn properties_mut(&mut self) -> PropertiesViewMut<'_> {
        PropertiesViewMut {
            cell: &mut self.cell,
        }
    }

    /// Borrows the typed native data stored inside this object.
    #[inline]
    #[must_use]
    pub fn data(&self) -> &T {
        match &self.token {
            BorrowTokenMut::NativeTyped(r) => r,
            BorrowTokenMut::Owned(v) => v,
            BorrowTokenMut::FixedErased | BorrowTokenMut::NativeErased(_) => {
                panic!("cannot call data() on type-erased ObjectGuardMut<ErasedObjectData>")
            }
        }
    }

    /// Mutably borrows the typed native data stored inside this object.
    #[inline]
    #[must_use]
    pub fn data_mut(&mut self) -> &mut T {
        let ptr = self.cell.cell_ptr();
        match &mut self.token {
            BorrowTokenMut::NativeTyped(r) => {
                mark_dirty_cell(ptr);
                r
            }
            BorrowTokenMut::Owned(v) => v,
            BorrowTokenMut::FixedErased | BorrowTokenMut::NativeErased(_) => {
                panic!("cannot call data_mut() on type-erased ObjectGuardMut<ErasedObjectData>")
            }
        }
    }

    /// Inserts a property using the fallback heap (prefer [`Self::insert_in`]).
    #[inline]
    pub fn insert<K, P>(&mut self, key: K, property: P) -> bool
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        with_fallback_heap(|heap| self.insert_in(key, property, heap))
    }

    /// Inserts a property into this object inside `heap`.
    #[inline]
    pub fn insert_in<K, P>(&mut self, key: K, property: P, heap: &mut Heap) -> bool
    where
        K: Into<PropertyKey>,
        P: Into<PropertyDescriptor>,
    {
        self.properties_mut()
            .insert_in(&key.into(), property.into(), heap)
    }

    /// Removes a property from this object inside `heap`.
    #[inline]
    pub fn remove_in(&mut self, key: &PropertyKey, heap: &mut Heap) -> bool {
        self.properties_mut().remove_in(key, heap)
    }

    /// Replaces this object's named properties and prototype with a fresh dictionary [`ShapeCell`]
    /// populated from `entries` (used by `BuiltInConstructorWithPrototype`).
    pub(crate) fn init_unique_properties_in(
        &mut self,
        prototype: &JsPrototype,
        entries: Vec<(PropertyKey, SlotAttributes, PendingPropertyValue)>,
        heap: &mut Heap,
    ) {
        self.properties_mut()
            .init_unique_properties_in(prototype, entries, heap);
    }
}

// ---- Read-only property view ----

/// Read-only view over a JIT v2 object's named properties and indexed elements.
#[derive(Clone, Copy)]
pub struct PropertiesView<'a> {
    cell: GuardCell,
    _life: PhantomData<&'a ()>,
}

impl Debug for PropertiesView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropertiesView")
            .field("cell", &self.cell.cell_ptr())
            .finish()
    }
}

impl<'a> PropertiesView<'a> {
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn cell_ptr(self) -> CellPtr {
        self.cell.cell_ptr()
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn shape(self) -> ShapeView<'a> {
        ShapeView::from_cell(cell_shape_ptr(self.cell_ptr()))
    }

    /// Returns the raw `ShapeCell` address for fast non-unique shape identity checks, or `0`
    /// when the object uses a unique dictionary shape.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn shape_addr(self) -> usize {
        let ptr = cell_shape_ptr(self.cell_ptr());
        if ShapeView::from_cell(ptr).is_unique() {
            0
        } else {
            ptr.addr()
        }
    }

    /// Returns the raw cell address of this object's `[[Prototype]]`, or `0` for `null` prototype,
    /// without allocating a [`JsObject`] handle.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn prototype_cell_addr(self) -> usize {
        self.shape().prototype_ptr().map_or(0, CellPtr::addr)
    }

    /// Looks up a non-unique own data property's logical slot index (returns `None` for missing,
    /// accessor, or unique-shape properties).
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn lookup_data_slot(self, key: &PropertyKey) -> Option<u32> {
        let shape = self.shape();
        if shape.is_unique() {
            return None;
        }
        let slot = shape.lookup(key)?;
        (!slot.attributes.is_accessor_descriptor()).then_some(slot.index)
    }

    /// Reads the raw NaN-boxed [`boa_heap::RawValue`] from a previously resolved data slot index
    /// without constructing a [`PropertyDescriptor`] or cloning managed values.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn read_slot_bits(self, logical_idx: u32) -> RawValue {
        RawValue::from_bits(self.read_slot_raw(logical_idx).to_bits())
    }

    /// Reads a [`JsValue`] from a previously resolved data slot index.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn get_slot_value_fast(self, logical_idx: u32) -> JsValue {
        self.get_slot_value(logical_idx)
    }

    /// Resolves a live own data property in a dictionary-mode object, returning
    /// `(dict_cell_addr, version, entry_idx, value)` for O(1) version-guarded re-reads.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn lookup_dict_data_entry(self, key: &PropertyKey) -> Option<(usize, u32, u32, JsValue)> {
        let cell = self.cell_ptr();
        let shape = ShapeView::from_cell(cell_shape_ptr(cell));
        if !shape.is_unique() {
            return None;
        }
        let dict_cell = cell_header(cell).slots_ptr()?;
        let dict = NameDictionary::from_cell(dict_cell);
        let slot = dict.lookup(key)?;
        if slot.attributes.is_accessor_descriptor() {
            return None;
        }
        let value = dict.get_data_value_at(slot.index)?;
        Some((dict_cell.addr(), dict.version(), slot.index, value))
    }

    /// Reads a previously resolved dictionary-mode data property in O(1) when the backing
    /// `NameDictionary` cell address and version still match.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn get_dict_entry_fast(
        self,
        dict_addr: usize,
        version: u32,
        entry_idx: u32,
    ) -> Option<JsValue> {
        let cell = self.cell_ptr();
        let dict_cell = cell_header(cell).slots_ptr()?;
        if dict_cell.addr() != dict_addr {
            return None;
        }
        let dict = NameDictionary::from_cell(dict_cell);
        if dict.version() != version {
            return None;
        }
        dict.get_data_value_at(entry_idx)
    }

    #[inline]
    #[must_use]
    pub(crate) fn slot_count(self) -> usize {
        let cell = self.cell_ptr();
        let shape = ShapeView::from_cell(cell_shape_ptr(cell));
        if shape.is_unique() {
            cell_header(cell)
                .slots_ptr()
                .map_or(0, |dict| NameDictionary::from_cell(dict).len() as usize)
        } else {
            shape.property_count() as usize
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn read_slot_raw(self, logical_idx: u32) -> TracedValue {
        let cell = self.cell_ptr();
        let shape = ShapeView::from_cell(cell_shape_ptr(cell));
        read_slot_raw_inner(cell, shape, logical_idx)
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_slot_value(self, logical_idx: u32) -> JsValue {
        self.read_slot_raw(logical_idx).to_js_value()
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_slot_accessor(self, logical_idx: u32, is_setter: bool) -> JsValue {
        let raw = self.read_slot_raw(logical_idx);
        let Some(pair_cell) = raw.as_cell_ptr() else {
            return JsValue::undefined();
        };
        let pair = AccessorPair::from_cell(pair_cell);
        if is_setter {
            pair.set.to_js_value()
        } else {
            pair.get.to_js_value()
        }
    }

    /// Materializes a [`PropertyDescriptor`] from a resolved [`Slot`].
    #[must_use]
    pub(crate) fn get_storage(self, Slot { index, attributes }: Slot) -> PropertyDescriptor {
        let raw = self.read_slot_raw(index);
        let mut builder = PropertyDescriptor::builder()
            .configurable(attributes.configurable())
            .enumerable(attributes.enumerable());
        if attributes.is_accessor_descriptor() {
            let pair = raw.as_cell_ptr().map(AccessorPair::from_cell);
            if attributes.has_get() {
                let get = pair.map_or_else(JsValue::undefined, |p| p.get.to_js_value());
                builder = builder.get(get);
            }
            if attributes.has_set() {
                let set = pair.map_or_else(JsValue::undefined, |p| p.set.to_js_value());
                builder = builder.set(set);
            }
        } else {
            builder = builder
                .writable(attributes.writable())
                .value(raw.to_js_value());
        }
        builder.build()
    }

    /// Gets the own [`PropertyDescriptor`] for `key`, if present.
    #[must_use]
    pub fn get(self, key: &PropertyKey) -> Option<PropertyDescriptor> {
        if let PropertyKey::Index(index) = key {
            return self.get_indexed(index.get());
        }
        let cell = self.cell_ptr();
        if cell_is_array(cell)
            && matches!(key, PropertyKey::String(s) if *s == StaticJsStrings::LENGTH)
        {
            return Some(array_length_descriptor(cell));
        }
        let slot = self.shape().lookup(key)?;
        Some(self.get_storage(slot))
    }

    /// Gets the own [`PropertyDescriptor`] for `key` and records its resolved [`Slot`].
    #[must_use]
    pub(crate) fn get_with_slot(
        self,
        key: &PropertyKey,
        out_slot: &mut Slot,
    ) -> Option<PropertyDescriptor> {
        if let PropertyKey::Index(index) = key {
            return self.get_indexed(index.get());
        }
        let cell = self.cell_ptr();
        if cell_is_array(cell)
            && matches!(key, PropertyKey::String(s) if *s == StaticJsStrings::LENGTH)
        {
            out_slot.attributes |= SlotAttributes::NOT_CACHEABLE;
            return Some(array_length_descriptor(cell));
        }
        let slot = self.shape().lookup(key)?;
        out_slot.index = slot.index;
        out_slot.attributes = (out_slot.attributes & SlotAttributes::INLINE_CACHE_BITS)
            | slot.attributes
            | SlotAttributes::FOUND;
        Some(self.get_storage(slot))
    }

    /// Returns `true` if `key` is an own property of this object.
    #[inline]
    #[must_use]
    pub fn contains_key(self, key: &PropertyKey) -> bool {
        if let PropertyKey::Index(index) = key {
            return self.contains_indexed(index.get());
        }
        let cell = self.cell_ptr();
        if cell_is_array(cell)
            && matches!(key, PropertyKey::String(s) if *s == StaticJsStrings::LENGTH)
        {
            return true;
        }
        self.shape().lookup(key).is_some()
    }

    /// Returns `true` if `key` is an own property, recording its [`Slot`] without cloning values.
    #[inline]
    #[must_use]
    pub(crate) fn contains_key_with_slot(self, key: &PropertyKey, out_slot: &mut Slot) -> bool {
        if let PropertyKey::Index(index) = key {
            return self.contains_indexed(index.get());
        }
        let cell = self.cell_ptr();
        if cell_is_array(cell)
            && matches!(key, PropertyKey::String(s) if *s == StaticJsStrings::LENGTH)
        {
            out_slot.attributes |= SlotAttributes::NOT_CACHEABLE;
            return true;
        }
        if let Some(slot) = self.shape().lookup(key) {
            out_slot.index = slot.index;
            out_slot.attributes = (out_slot.attributes & SlotAttributes::INLINE_CACHE_BITS)
                | slot.attributes
                | SlotAttributes::FOUND;
            return true;
        }
        false
    }

    /// Returns the [`ElementsKind`] recorded on this object's [`ShapeCell`].
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn elements_kind(self) -> ElementsKind {
        self.shape().elements_kind()
    }

    /// Returns a diagnostic string naming this object's current [`ElementsKind`].
    #[inline]
    #[must_use]
    pub fn elements_kind_name(self) -> &'static str {
        elements_kind_name(self.elements_kind())
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn is_dictionary_elements(self) -> bool {
        self.elements_kind() == ElementsKind::Dictionary
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn dense_elements(self) -> Option<Elements> {
        if self.is_dictionary_elements() {
            return None;
        }
        Elements::from_raw_value(cell_header(self.cell_ptr()).elements_raw())
    }

    #[inline]
    #[must_use]
    pub(crate) fn sparse_elements(self) -> Option<SparseElements> {
        if !self.is_dictionary_elements() {
            return None;
        }
        SparseElements::from_raw_value(cell_header(self.cell_ptr()).elements_raw())
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_indexed(self, index: u32) -> Option<PropertyDescriptor> {
        if self.is_dictionary_elements() {
            return self.sparse_elements()?.get_descriptor(index);
        }
        let val = self.dense_elements()?.get_js_value(index)?;
        Some(default_data_descriptor(val))
    }

    #[inline]
    #[must_use]
    pub(crate) fn contains_indexed(self, index: u32) -> bool {
        if self.is_dictionary_elements() {
            return self
                .sparse_elements()
                .is_some_and(|s| s.contains_key(index));
        }
        self.dense_elements().is_some_and(|e| e.has_element(index))
    }

    /// Returns `true` if this object has no indexed elements.
    #[inline]
    #[must_use]
    pub(crate) fn indexed_properties_is_empty(self) -> bool {
        let kind = self.elements_kind();
        if kind == ElementsKind::Empty {
            return true;
        }
        if kind == ElementsKind::Dictionary {
            return self.sparse_elements().is_none_or(SparseElements::is_empty);
        }
        let cell = self.cell_ptr();
        if kind.is_packed() && cell_is_array(cell) {
            return cell_array_length(cell) == 0;
        }
        self.dense_elements()
            .is_none_or(|elems| !elems.has_any_element())
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_dense_property(self, index: u32) -> Option<JsValue> {
        self.dense_elements()?.get_js_value(index)
    }

    #[must_use]
    pub(crate) fn to_dense_indexed_properties(self) -> Option<ThinVec<JsValue>> {
        let kind = self.elements_kind();
        if kind == ElementsKind::Dictionary {
            return None;
        }
        if kind == ElementsKind::Empty {
            return Some(ThinVec::new());
        }
        let cell = self.cell_ptr();
        let Some(elems) = self.dense_elements() else {
            return (cell_is_array(cell) && cell_array_length(cell) == 0).then(ThinVec::new);
        };
        if cell_is_array(cell) {
            let len = cell_array_length(cell);
            let mut out = ThinVec::with_capacity(len as usize);
            for i in 0..len {
                out.push(elems.get_js_value(i)?);
            }
            return Some(out);
        }
        if !kind.is_packed() {
            return None;
        }
        let cap = elems.capacity();
        let mut out = ThinVec::new();
        for i in 0..cap {
            if let Some(v) = elems.get_js_value(i) {
                out.push(v);
            } else {
                break;
            }
        }
        Some(out)
    }

    #[must_use]
    pub(crate) fn index_property_keys_vec(self) -> Vec<u32> {
        if self.is_dictionary_elements() {
            return self
                .sparse_elements()
                .map_or_else(Vec::new, SparseElements::keys_vec);
        }
        let mut keys = Vec::new();
        if let Some(elems) = self.dense_elements() {
            elems.collect_keys(&mut keys);
        }
        keys
    }
}

// ---- Mutable property view ----

/// Exclusive mutable view over a JIT v2 object's named properties and indexed elements.
pub struct PropertiesViewMut<'a> {
    cell: &'a mut GuardCell,
}

impl Debug for PropertiesViewMut<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PropertiesViewMut")
            .field("cell", &self.cell.cell_ptr())
            .finish()
    }
}

impl PropertiesViewMut<'_> {
    #[inline]
    #[must_use]
    pub(crate) fn as_view(&self) -> PropertiesView<'_> {
        PropertiesView {
            cell: *self.cell,
            _life: PhantomData,
        }
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn shape(&self) -> ShapeView<'_> {
        self.as_view().shape()
    }

    /// Gets the own [`PropertyDescriptor`] for `key`, if present.
    #[inline]
    #[must_use]
    pub fn get(&self, key: &PropertyKey) -> Option<PropertyDescriptor> {
        self.as_view().get(key)
    }

    #[inline]
    pub(crate) fn set_slot_value(&mut self, logical_idx: u32, value: JsValue) {
        let cell = self.cell.cell_ptr();
        let shape = ShapeView::from_cell(cell_shape_ptr(cell));
        write_slot_raw_inner(cell, shape, logical_idx, TracedValue::from_js_value(value));
    }

    /// Writes `value` directly to a previously resolved writable data slot index on a non-unique
    /// ordinary object.
    #[doc(hidden)]
    #[inline]
    pub fn set_slot_value_fast(&mut self, logical_idx: u32, value: JsValue) {
        self.set_slot_value(logical_idx, value);
    }

    /// Inserts a property using the fallback heap (prefer [`Self::insert_in`]).
    #[inline]
    pub fn insert(&mut self, key: &PropertyKey, property: PropertyDescriptor) -> bool {
        with_fallback_heap(|heap| self.insert_in(key, property, heap))
    }

    /// Inserts a property into this object inside `heap`.
    #[inline]
    pub fn insert_in(
        &mut self,
        key: &PropertyKey,
        property: PropertyDescriptor,
        heap: &mut Heap,
    ) -> bool {
        let mut dummy = Slot::new();
        self.insert_with_slot(key, property, &mut dummy, heap)
    }

    /// Inserts or updates `key` with `property` inside `heap`, writing the resolved slot to `out_slot`.
    pub(crate) fn insert_with_slot(
        &mut self,
        key: &PropertyKey,
        property: PropertyDescriptor,
        out_slot: &mut Slot,
        heap: &mut Heap,
    ) -> bool {
        if let PropertyKey::Index(index) = key {
            return self.insert_indexed_in(index.get(), property, heap);
        }
        let attributes = property.to_slot_attributes();
        let packed = if attributes.is_accessor_descriptor() {
            let obj_root = TempRoot::new(self.cell.cell_ptr());
            let val = pack_descriptor_in(&property, attributes, heap);
            self.cell.refresh(&obj_root);
            val
        } else {
            PackedWriteVal::Value(property.value().cloned().unwrap_or_default())
        };
        if self.shape().is_unique() {
            return self.insert_dictionary_in(key, attributes, &packed, out_slot, heap);
        }
        self.insert_shared_in(key, attributes, &packed, out_slot, heap)
    }

    /// Removes `key` from this object inside `heap`.
    pub fn remove_in(&mut self, key: &PropertyKey, heap: &mut Heap) -> bool {
        if let PropertyKey::Index(index) = key {
            return self.remove_indexed_in(index.get(), heap);
        }
        if self.shape().is_shared() {
            let Some(slot) = self.shape().lookup(key) else {
                return false;
            };
            if self.try_tail_delete_shared(slot, key) {
                return true;
            }
            self.convert_to_dictionary_in(Some(key), heap);
            notify_structural_mutation(self.cell.cell_ptr(), WatchedMutation::Property(key));
            return true;
        }
        self.remove_dictionary_in(key, heap)
    }

    fn try_tail_delete_shared(&mut self, slot: Slot, key: &PropertyKey) -> bool {
        let obj_ptr = self.cell.cell_ptr();
        let shape = ShapeView::from_cell(cell_shape_ptr(obj_ptr));
        let sc = shape.shape_cell();
        if slot.index + 1 != sc.property_count() {
            return false;
        }
        let Some(parent_ptr) = sc.parent_ptr() else {
            return false;
        };
        // SAFETY: `parent_ptr` is kept live by `sc.parent`.
        let parent = unsafe { ShapeCell::from_cell(parent_ptr) };
        if parent.is_dictionary()
            || parent.property_count() + 1 != sc.property_count()
            || parent.prototype_ptr() != sc.prototype_ptr()
            || parent.elements_kind != sc.elements_kind
            || parent.proto_info_ptr() != sc.proto_info_ptr()
            || parent.is_prototype_shape() != sc.is_prototype_shape()
            || parent.is_watched() != sc.is_watched()
        {
            return false;
        }
        // Clear the deleted slot to release any external RC leaf before shrinking property_count.
        write_slot_raw_inner(obj_ptr, shape, slot.index, TracedValue::undefined());
        cell_header(obj_ptr).set_shape(obj_ptr, parent_ptr);
        notify_structural_mutation(obj_ptr, WatchedMutation::Property(key));
        true
    }

    /// Transitions this object's [`ShapeCell`] to `next_kind` inside `heap`.
    pub(crate) fn transition_elements_kind_in(&mut self, next_kind: ElementsKind, heap: &mut Heap) {
        let obj_ptr = self.cell.cell_ptr();
        let old_shape = cell_shape_ptr(obj_ptr);
        if ShapeView::from_cell(old_shape).elements_kind() == next_kind {
            return;
        }
        let obj_root = TempRoot::new(obj_ptr);
        let next_shape = ShapeCell::transition_elements_kind_in(old_shape, next_kind, heap);
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        cell_header(live_obj).set_shape(live_obj, next_shape);
    }

    /// Ensures a writable (non-COW) dense [`Elements`] store with at least `min_cap` slots.
    pub(crate) fn ensure_dense_writable_in(&mut self, min_cap: u32, heap: &mut Heap) -> Elements {
        debug_assert!(!self.as_view().is_dictionary_elements());
        let obj_ptr = self.cell.cell_ptr();
        let existing = Elements::from_raw_value(cell_header(obj_ptr).elements_raw());
        if let Some(elems) = existing
            && elems.capacity() >= min_cap
            && !elems.is_cow()
        {
            return elems;
        }
        let obj_root = TempRoot::new(obj_ptr);
        let new_elems = match existing {
            Some(elems) if elems.capacity() >= min_cap => elems.clone_in(heap),
            Some(elems) => Elements::grow_in(elems, min_cap, heap),
            None => {
                // When first materializing backing storage for a sized `new Array(N)` at index 0,
                // allocate `N` slots upfront (up to 1M) to avoid ~18 doubling reallocations.
                const MAX_PRESIZE_ARRAY_LEN: u32 = 1_048_576;
                let target_cap = if min_cap == 1 && cell_is_array(obj_ptr) {
                    let arr_len = cell_array_length(obj_ptr);
                    if arr_len > 1 && arr_len <= MAX_PRESIZE_ARRAY_LEN {
                        arr_len
                    } else {
                        next_elements_capacity(0, min_cap)
                    }
                } else {
                    next_elements_capacity(0, min_cap)
                };
                Elements::alloc_in(target_cap, heap)
            }
        };
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        cell_header(live_obj).set_elements(live_obj, new_elems.to_raw_value());
        new_elems
    }

    /// Transitions this object's elements store to [`ElementsKind::Dictionary`] (`SparseElementsCell`).
    pub(crate) fn convert_elements_to_dictionary_in(&mut self, heap: &mut Heap) -> SparseElements {
        if self.as_view().is_dictionary_elements()
            && let Some(existing) = self.as_view().sparse_elements()
        {
            return existing;
        }
        let obj_ptr = self.cell.cell_ptr();
        let obj_root = TempRoot::new(obj_ptr);
        let dense = if self.as_view().is_dictionary_elements() {
            None
        } else {
            Elements::from_raw_value(cell_header(obj_ptr).elements_raw())
        };
        let sparse = SparseElements::from_dense_in(dense, heap);
        let sparse_root = TempRoot::new(sparse.cell_ptr());
        let old_shape = cell_shape_ptr(obj_root.cell_ptr());
        let dict_shape =
            ShapeCell::transition_elements_kind_in(old_shape, ElementsKind::Dictionary, heap);
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        let live_sparse = SparseElements::from_cell(sparse_root.cell_ptr());
        cell_header(live_obj).set_elements(live_obj, live_sparse.to_raw_value());
        cell_header(live_obj).set_shape(live_obj, dict_shape);
        live_sparse
    }

    fn insert_indexed_in(&mut self, index: u32, desc: PropertyDescriptor, heap: &mut Heap) -> bool {
        let cur_kind = self.as_view().elements_kind();
        if cur_kind == ElementsKind::Dictionary || !is_default_data_descriptor(&desc) {
            let sparse = self.convert_elements_to_dictionary_in(heap);
            let replaced = sparse.insert_descriptor(index, desc);
            notify_elements_mutation(self.cell.cell_ptr());
            return replaced;
        }
        let Some(value) = desc.value() else {
            let sparse = self.convert_elements_to_dictionary_in(heap);
            let replaced = sparse.insert_descriptor(index, desc);
            notify_elements_mutation(self.cell.cell_ptr());
            return replaced;
        };
        let obj_ptr = self.cell.cell_ptr();
        let existing = Elements::from_raw_value(cell_header(obj_ptr).elements_raw());
        let cap = existing.map_or(0, Elements::capacity);
        let is_arr = cell_is_array(obj_ptr);
        let (logical_len, creates_hole) = if is_arr {
            let len = cell_array_length(obj_ptr);
            (len, index > len)
        } else {
            let prev_present = index == 0 || existing.is_some_and(|e| e.has_element(index - 1));
            (cap, !prev_present)
        };
        if index >= logical_len.saturating_add(SPARSE_ELEMENTS_THRESHOLD)
            || index >= cap.saturating_add(SPARSE_ELEMENTS_THRESHOLD)
        {
            let sparse = self.convert_elements_to_dictionary_in(heap);
            let replaced = sparse.insert_descriptor(index, desc);
            notify_elements_mutation(self.cell.cell_ptr());
            return replaced;
        }
        let min_cap = index.saturating_add(1);
        if index >= cap {
            let new_cap = next_elements_capacity(cap, min_cap);
            if new_cap >= SPARSE_ELEMENTS_THRESHOLD {
                let non_hole = if is_arr && cur_kind.is_packed() {
                    logical_len
                } else {
                    existing.map_or(0, |e| e.count_non_hole(cap))
                };
                if should_transition_to_dictionary(
                    logical_len,
                    index,
                    new_cap,
                    non_hole.saturating_add(1),
                ) {
                    let sparse = self.convert_elements_to_dictionary_in(heap);
                    let replaced = sparse.insert_descriptor(index, desc);
                    notify_elements_mutation(self.cell.cell_ptr());
                    return replaced;
                }
            }
        }
        let next_kind = join_elements_kind(cur_kind, value, creates_hole);
        if next_kind != cur_kind {
            self.transition_elements_kind_in(next_kind, heap);
        }
        let elems = self.ensure_dense_writable_in(min_cap, heap);
        let replaced = elems.has_element(index);
        elems.set_raw(index, value_to_element_traced(value));
        notify_elements_mutation(self.cell.cell_ptr());
        replaced
    }

    fn remove_indexed_in(&mut self, index: u32, heap: &mut Heap) -> bool {
        let cur_kind = self.as_view().elements_kind();
        if cur_kind == ElementsKind::Dictionary {
            let removed = self
                .as_view()
                .sparse_elements()
                .is_some_and(|s| s.remove(index));
            if removed {
                notify_elements_mutation(self.cell.cell_ptr());
            }
            return removed;
        }
        if !self.as_view().contains_indexed(index) {
            return false;
        }
        let elems = self.ensure_dense_writable_in(index + 1, heap);
        elems.set_hole(index);
        if cur_kind.is_packed() {
            self.transition_elements_kind_in(make_holey(cur_kind), heap);
        }
        notify_elements_mutation(self.cell.cell_ptr());
        true
    }

    /// Overwrites an existing non-hole dense indexed slot in place (zero element copies on kind
    /// generalization; clones first if COW). Returns `false` for holes, out-of-bounds, or
    /// dictionary elements.
    pub(crate) fn set_dense_existing_in(
        &mut self,
        index: u32,
        value: &JsValue,
        heap: &mut Heap,
    ) -> bool {
        let cur_kind = self.as_view().elements_kind();
        if cur_kind == ElementsKind::Dictionary || !self.as_view().contains_indexed(index) {
            return false;
        }
        let next_kind = join_elements_kind(cur_kind, value, false);
        if next_kind != cur_kind {
            self.transition_elements_kind_in(next_kind, heap);
        }
        let elems = self.ensure_dense_writable_in(index + 1, heap);
        elems.set_raw(index, value_to_element_traced(value));
        notify_elements_mutation(self.cell.cell_ptr());
        true
    }

    /// Writes `value` to an existing dense slot or fills an in-bounds hole of a plain dense
    /// `Array` when `default_proto_clean` holds (`NoElements` protector intact and default
    /// `%Array.prototype%`). Returns `false` if dictionary-mode, out-of-bounds, or too sparse.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn set_dense_array_element_in(
        &mut self,
        index: u32,
        value: &JsValue,
        default_proto_clean: bool,
        heap: &mut Heap,
    ) -> bool {
        let cur_kind = self.as_view().elements_kind();
        if cur_kind == ElementsKind::Dictionary {
            return false;
        }
        if self.as_view().contains_indexed(index) {
            let next_kind = join_elements_kind(cur_kind, value, false);
            if next_kind != cur_kind {
                self.transition_elements_kind_in(next_kind, heap);
            }
            let elems = self.ensure_dense_writable_in(index + 1, heap);
            elems.set_raw(index, value_to_element_traced(value));
            notify_elements_mutation(self.cell.cell_ptr());
            return true;
        }
        let obj_ptr = self.cell.cell_ptr();
        if !default_proto_clean || !cell_is_array(obj_ptr) {
            return false;
        }
        let len = cell_array_length(obj_ptr);
        if index >= len {
            return false;
        }
        let existing = Elements::from_raw_value(cell_header(obj_ptr).elements_raw());
        let cap = existing.map_or(0, Elements::capacity);
        if index >= cap.saturating_add(SPARSE_ELEMENTS_THRESHOLD) {
            return false;
        }
        // `new Array(N)` followed by sequential fill from index 0: allocate the exact `len`
        // backing once instead of 19+ doubling reallocations and repeated `count_non_hole` scans.
        let prealloc_full = index == 0 && existing.is_none() && len <= 1_048_576;
        let min_cap = index + 1;
        if !prealloc_full && index >= cap {
            let new_cap = next_elements_capacity(cap, min_cap);
            if new_cap >= SPARSE_ELEMENTS_THRESHOLD {
                let non_hole = existing.map_or(0, |e| e.count_non_hole(cap));
                if should_transition_to_dictionary(len, index, new_cap, non_hole.saturating_add(1))
                {
                    return false;
                }
            }
        }
        let next_kind = join_elements_kind(cur_kind, value, false);
        if next_kind != cur_kind {
            self.transition_elements_kind_in(next_kind, heap);
        }
        let elems = if prealloc_full {
            let obj_root = TempRoot::new(self.cell.cell_ptr());
            let new_elems = Elements::alloc_in(len, heap);
            self.cell.refresh(&obj_root);
            let live_obj = obj_root.cell_ptr();
            cell_header(live_obj).set_elements(live_obj, new_elems.to_raw_value());
            new_elems
        } else {
            self.ensure_dense_writable_in(min_cap, heap)
        };
        elems.set_raw(index, value_to_element_traced(value));
        notify_elements_mutation(self.cell.cell_ptr());
        true
    }

    /// Appends `value` at `ArrayObjectCell::length` in dense storage and increments `length`.
    /// Returns `false` if the array is dictionary-mode, at max length, or too sparse.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn push_dense_array_in(&mut self, value: &JsValue, heap: &mut Heap) -> bool {
        let obj_ptr = self.cell.cell_ptr();
        if !cell_is_array(obj_ptr) {
            return false;
        }
        let cur_kind = self.as_view().elements_kind();
        if cur_kind == ElementsKind::Dictionary {
            return false;
        }
        let len = cell_array_length(obj_ptr);
        if len == u32::MAX {
            return false;
        }
        let existing = Elements::from_raw_value(cell_header(obj_ptr).elements_raw());
        let cap = existing.map_or(0, Elements::capacity);
        if len >= cap.saturating_add(SPARSE_ELEMENTS_THRESHOLD) {
            return false;
        }
        let min_cap = len + 1;
        if len >= cap && cur_kind.is_holey() {
            let new_cap = next_elements_capacity(cap, min_cap);
            if new_cap >= SPARSE_ELEMENTS_THRESHOLD {
                let non_hole = existing.map_or(0, |e| e.count_non_hole(cap));
                if should_transition_to_dictionary(len, len, new_cap, non_hole.saturating_add(1)) {
                    return false;
                }
            }
        }
        let next_kind = join_elements_kind(cur_kind, value, false);
        if next_kind != cur_kind {
            self.transition_elements_kind_in(next_kind, heap);
        }
        let elems = self.ensure_dense_writable_in(min_cap, heap);
        elems.set_raw(len, value_to_element_traced(value));
        let live_obj = self.cell.cell_ptr();
        cell_set_array_length(live_obj, min_cap);
        notify_elements_mutation(live_obj);
        true
    }

    /// Removes and returns the last element from a non-dictionary `ArrayObjectCell` and decrements
    /// `length`. Caller guarantees the array is a plain extensible dense array with `NoElements`
    /// intact and writable `length`.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn pop_dense_array_in(&mut self, heap: &mut Heap) -> Option<JsValue> {
        let obj_ptr = self.cell.cell_ptr();
        if !cell_is_array(obj_ptr) || self.as_view().elements_kind() == ElementsKind::Dictionary {
            return None;
        }
        let len = cell_array_length(obj_ptr);
        if len == 0 {
            return Some(JsValue::undefined());
        }
        let new_len = len - 1;
        let existing = Elements::from_raw_value(cell_header(obj_ptr).elements_raw());
        let popped = if let Some(elems) = existing {
            let cap = elems.capacity();
            if new_len < cap {
                let writable = if elems.is_cow() {
                    self.ensure_dense_writable_in(cap, heap)
                } else {
                    elems
                };
                writable.take_slot(new_len).unwrap_or_default()
            } else {
                JsValue::undefined()
            }
        } else {
            JsValue::undefined()
        };
        let live_obj = self.cell.cell_ptr();
        cell_set_array_length(live_obj, new_len);
        notify_elements_mutation(live_obj);
        Some(popped)
    }

    /// Appends a hole (`RawValue::HOLE`) to an `ArrayObjectCell` literal without degrading to
    /// dictionary storage: promotes `Empty`/`Packed*` to `Holey*` and increments `length`.
    pub(crate) fn push_elision_in(&mut self, heap: &mut Heap) -> bool {
        let obj_ptr = self.cell.cell_ptr();
        if !cell_is_array(obj_ptr) {
            return false;
        }
        let len = cell_array_length(obj_ptr);
        if len == u32::MAX {
            return false;
        }
        let cur_kind = self.as_view().elements_kind();
        if cur_kind == ElementsKind::Empty || cur_kind.is_packed() {
            self.transition_elements_kind_in(make_holey(cur_kind), heap);
        }
        let live_obj = self.cell.cell_ptr();
        cell_set_array_length(live_obj, len + 1);
        notify_elements_mutation(live_obj);
        true
    }

    /// Truncates dense `[new_len..capacity)` slots to `HOLE` (cloning first if COW).
    pub(crate) fn truncate_dense_in(&mut self, new_len: u32, heap: &mut Heap) {
        if self.as_view().is_dictionary_elements() {
            return;
        }
        let Some(existing) = self.as_view().dense_elements() else {
            return;
        };
        let cap = existing.capacity();
        if cap <= new_len {
            return;
        }
        let elems = self.ensure_dense_writable_in(cap, heap);
        elems.truncate(new_len);
        notify_elements_mutation(self.cell.cell_ptr());
    }

    /// Shifts a packed `ArrayObjectCell` left by one element (`Array.prototype.shift` fast path).
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn shift_dense_in(
        &mut self,
        len: u32,
        default_proto_clean: bool,
        heap: &mut Heap,
    ) -> Option<JsValue> {
        let obj_ptr = self.cell.cell_ptr();
        let kind = self.as_view().elements_kind();
        if !cell_is_array(obj_ptr)
            || len == 0
            || !cell_array_length_writable(obj_ptr)
            || !(kind.is_packed() || (default_proto_clean && kind.is_holey()))
        {
            return None;
        }
        let Some(existing) = Elements::from_raw_value(cell_header(obj_ptr).elements_raw()) else {
            cell_set_array_length(obj_ptr, len - 1);
            notify_elements_mutation(obj_ptr);
            return Some(JsValue::undefined());
        };
        let count = len.min(existing.capacity());
        if count == 0 {
            cell_set_array_length(obj_ptr, len - 1);
            notify_elements_mutation(obj_ptr);
            return Some(JsValue::undefined());
        }
        let elems = self.ensure_dense_writable_in(count, heap);
        let first = elems.shift_left(count);
        let live_obj = self.cell.cell_ptr();
        cell_set_array_length(live_obj, len - 1);
        notify_elements_mutation(live_obj);
        Some(first)
    }

    /// Fills dense indices `[start..end)` of a plain array with `value`.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn fill_dense_range_in(
        &mut self,
        start: u32,
        end: u32,
        value: &JsValue,
        heap: &mut Heap,
    ) -> bool {
        if start >= end {
            return true;
        }
        let cur_kind = self.as_view().elements_kind();
        if cur_kind == ElementsKind::Dictionary {
            return false;
        }
        let cap = self
            .as_view()
            .dense_elements()
            .map_or(0, Elements::capacity);
        if start > cap || (start > 0 && end > cap && cur_kind.is_holey()) {
            return false;
        }
        let next_kind = join_elements_kind(cur_kind, value, false);
        if next_kind != cur_kind {
            self.transition_elements_kind_in(next_kind, heap);
        }
        let elems = self.ensure_dense_writable_in(end, heap);
        for idx in start..end {
            elems.set_raw(idx, value_to_element_traced(value));
        }
        notify_elements_mutation(self.cell.cell_ptr());
        true
    }

    /// Replaces indexed properties with a tightly packed dense `ElementsCell` inside `heap`.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn override_indexed_properties_in(&mut self, properties: &[JsValue], heap: &mut Heap) {
        if properties.is_empty() {
            let cell = self.cell.cell_ptr();
            cell_header(cell).set_elements(cell, RawValue::NULL);
            notify_elements_mutation(cell);
            return;
        }
        let obj_root = TempRoot::new(self.cell.cell_ptr());
        let (elems, kind) = Elements::from_slice_in(properties, heap);
        let elems_root = elems.map(|e| TempRoot::new(e.cell_ptr()));
        let old_shape = cell_shape_ptr(obj_root.cell_ptr());
        let next_shape = ShapeCell::transition_elements_kind_in(old_shape, kind, heap);
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        let raw_elems = raw_from_opt_cell(elems_root.as_ref().map(TempRoot::cell_ptr));
        cell_header(live_obj).set_elements(live_obj, raw_elems);
        cell_header(live_obj).set_shape(live_obj, next_shape);
        notify_elements_mutation(live_obj);
    }

    /// Appends a single shared data slot and transitions the object to `target_shape`
    /// (used by [`AddCache::add`](crate::vm::inline_cache::AddCache::add)).
    pub(crate) fn push_shared_slot_in(
        &mut self,
        target_shape: CellPtr,
        value: JsValue,
        heap: &mut Heap,
    ) {
        let obj_root = TempRoot::new(self.cell.cell_ptr());
        let shape_root = TempRoot::new(target_shape);
        let old_count = ShapeView::from_cell(cell_shape_ptr(obj_root.cell_ptr())).property_count();
        let inobj_cap = u32::from(ShapeView::from_cell(shape_root.cell_ptr()).inobject_capacity());
        if old_count >= inobj_cap {
            self.ensure_slot_array_cap_in(old_count - inobj_cap + 1, heap);
        }
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        let live_shape = shape_root.cell_ptr();
        cell_header(live_obj).set_shape(live_obj, live_shape);
        write_slot_raw_inner(
            live_obj,
            ShapeView::from_cell(live_shape),
            old_count,
            TracedValue::from_js_value(value),
        );
    }

    /// Replaces named properties and prototype with a fresh dictionary [`ShapeCell`] (builder path).
    pub(crate) fn init_unique_properties_in(
        &mut self,
        prototype: &JsPrototype,
        entries: Vec<(PropertyKey, SlotAttributes, PendingPropertyValue)>,
        heap: &mut Heap,
    ) {
        let obj_root = TempRoot::new(self.cell.cell_ptr());
        let proto_root = prototype.as_ref().map(|p| TempRoot::new(p.cell_ptr()));
        let mut rooted = Vec::with_capacity(entries.len());
        for (key, attrs, pending) in entries {
            let val = match pending {
                PendingPropertyValue::Data(v) => {
                    RootedSlotVal::from_traced(TracedValue::from_js_value(v))
                }
                PendingPropertyValue::Accessor { get, set } => {
                    RootedSlotVal::Cell(TempRoot::new(AccessorPair::alloc_in(get, set, heap)))
                }
            };
            rooted.push((key, attrs, val));
        }
        let count = u32::try_from(rooted.len()).expect("property count fits in u32");
        let dict_root = if rooted.is_empty() {
            None
        } else {
            let dict = NameDictionary::alloc_for_count_in(count, heap);
            let root = TempRoot::new(dict.cell_ptr());
            populate_name_dict(NameDictionary::from_cell(root.cell_ptr()), rooted);
            Some(root)
        };
        let old_shape = cell_shape_ptr(obj_root.cell_ptr());
        let new_shape = ShapeCell::clone_as_new_dictionary_in(
            old_shape,
            ProtoOverride::Set(proto_root.as_ref().map(TempRoot::cell_ptr)),
            dict_root.as_ref().map(TempRoot::cell_ptr),
            count,
            heap,
        );
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        if cell_is_ordinary(live_obj) {
            cell_clear_inobject(live_obj);
        }
        cell_header(live_obj).set_slots(
            live_obj,
            raw_from_opt_cell(dict_root.as_ref().map(TempRoot::cell_ptr)),
        );
        cell_header(live_obj).set_shape(live_obj, new_shape);
        let hdr = cell_header(live_obj);
        if hdr.is_prototype_or_watched() {
            if hdr.is_prototype() {
                invalidate_prototype_chain(live_obj);
                if let Some(ref p_root) = proto_root {
                    register_prototype_parent_in(live_obj, p_root.cell_ptr(), heap);
                    self.cell.refresh(&obj_root);
                }
            }
            let live_obj = obj_root.cell_ptr();
            if cell_header(live_obj).is_watched() {
                notify_watched_mutation(live_obj, WatchedMutation::Prototype);
            }
        }
    }

    // ---- Internal shared/dictionary transition helpers ----

    fn ensure_slot_array_cap_in(&mut self, min_cap: u32, heap: &mut Heap) {
        let obj_ptr = self.cell.cell_ptr();
        let existing = SlotArray::from_raw_value(cell_header(obj_ptr).slots_raw());
        if let Some(arr) = existing
            && arr.capacity() >= min_cap
        {
            return;
        }
        let obj_root = TempRoot::new(obj_ptr);
        let new_arr = match existing {
            Some(arr) => SlotArray::grow_in(arr, min_cap, heap),
            None => SlotArray::alloc_in(min_cap.max(4).next_power_of_two(), heap),
        };
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        cell_header(live_obj).set_slots(live_obj, new_arr.to_raw_value());
    }

    fn update_existing_shared_in(
        &mut self,
        slot: Slot,
        key: &PropertyKey,
        attributes: SlotAttributes,
        packed: &PackedWriteVal,
        out_slot: &mut Slot,
        heap: &mut Heap,
    ) -> bool {
        let obj_ptr = self.cell.cell_ptr();
        let shape_ptr = cell_shape_ptr(obj_ptr);
        let sc = ShapeView::from_cell(shape_ptr).shape_cell();
        let attrs_changed = slot.attributes != attributes;
        if attrs_changed {
            let kind_changed =
                slot.attributes.is_accessor_descriptor() != attributes.is_accessor_descriptor();
            if (kind_changed && !sc.is_prototype_shape())
                || sc.transition_count >= TRANSITION_COUNT_MAX
                || sc.exceeds_branch_limit(false, key, attributes)
            {
                self.convert_to_dictionary_in(None, heap);
                return self.insert_dictionary_in(key, attributes, packed, out_slot, heap);
            }
            let obj_root = TempRoot::new(obj_ptr);
            let next_shape =
                ShapeCell::transition_change_attributes_in(shape_ptr, key, attributes, heap);
            self.cell.refresh(&obj_root);
            let live_obj = obj_root.cell_ptr();
            cell_header(live_obj).set_shape(live_obj, next_shape);
        }
        let live_obj = self.cell.cell_ptr();
        let live_shape = ShapeView::from_cell(cell_shape_ptr(live_obj));
        write_slot_raw_inner(live_obj, live_shape, slot.index, packed.to_traced());
        if attrs_changed {
            notify_structural_mutation(live_obj, WatchedMutation::Property(key));
        } else {
            notify_watched_mutation(live_obj, WatchedMutation::Property(key));
        }
        out_slot.index = slot.index;
        out_slot.attributes =
            (out_slot.attributes & SlotAttributes::INLINE_CACHE_BITS) | attributes;
        true
    }

    fn insert_shared_in(
        &mut self,
        key: &PropertyKey,
        attributes: SlotAttributes,
        packed: &PackedWriteVal,
        out_slot: &mut Slot,
        heap: &mut Heap,
    ) -> bool {
        let obj_ptr = self.cell.cell_ptr();
        let shape_ptr = cell_shape_ptr(obj_ptr);
        let shape = ShapeView::from_cell(shape_ptr);
        if let Some(slot) = shape.lookup(key) {
            return self.update_existing_shared_in(slot, key, attributes, packed, out_slot, heap);
        }

        let sc = shape.shape_cell();
        let count = shape.property_count();
        if count >= SHARED_PROPERTY_LIMIT
            || sc.transition_count >= TRANSITION_COUNT_MAX
            || sc.exceeds_branch_limit(true, key, attributes)
        {
            self.convert_to_dictionary_in(None, heap);
            return self.insert_dictionary_in(key, attributes, packed, out_slot, heap);
        }

        let inobj_cap = u32::from(shape.inobject_capacity());
        let obj_root = TempRoot::new(obj_ptr);
        let next_shape =
            ShapeCell::transition_add_property_in(shape_ptr, key.clone(), attributes, heap);
        let next_shape_root = TempRoot::new(next_shape);
        self.cell.refresh(&obj_root);
        if count >= inobj_cap {
            self.ensure_slot_array_cap_in(count - inobj_cap + 1, heap);
        }
        let live_obj = obj_root.cell_ptr();
        let live_shape = next_shape_root.cell_ptr();
        self.cell.refresh(&obj_root);
        cell_header(live_obj).set_shape(live_obj, live_shape);
        write_slot_raw_inner(
            live_obj,
            ShapeView::from_cell(live_shape),
            count,
            packed.to_traced(),
        );
        notify_structural_mutation(live_obj, WatchedMutation::Property(key));
        out_slot.index = count;
        out_slot.attributes =
            (out_slot.attributes & SlotAttributes::INLINE_CACHE_BITS) | attributes;
        false
    }

    fn insert_dictionary_in(
        &mut self,
        key: &PropertyKey,
        attributes: SlotAttributes,
        packed: &PackedWriteVal,
        out_slot: &mut Slot,
        heap: &mut Heap,
    ) -> bool {
        let dict_cell = self.ensure_dict_cell_in(heap);
        let obj_root = TempRoot::new(self.cell.cell_ptr());
        let (dict, index, existed, attrs_changed, rehashed) = NameDictionary::insert_or_update_in(
            NameDictionary::from_cell(dict_cell),
            key.clone(),
            attributes,
            packed.to_traced(),
            heap,
        );
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        let live_count = dict.live_count();
        if rehashed {
            cell_header(live_obj).set_slots(live_obj, dict.to_raw_value());
            self.reallocate_dictionary_shape_in(dict.cell_ptr(), live_count, heap);
        } else if attrs_changed {
            self.reallocate_dictionary_shape_in(dict.cell_ptr(), live_count, heap);
        } else if !existed {
            let shape_ptr = cell_shape_ptr(live_obj);
            ShapeView::from_cell(shape_ptr)
                .shape_cell()
                .property_count
                .set(live_count);
        }
        let live_obj = self.cell.cell_ptr();
        if !existed || attrs_changed || rehashed {
            notify_structural_mutation(live_obj, WatchedMutation::Property(key));
        } else {
            notify_watched_mutation(live_obj, WatchedMutation::Property(key));
        }
        out_slot.index = index;
        out_slot.attributes =
            (out_slot.attributes & SlotAttributes::INLINE_CACHE_BITS) | attributes;
        existed
    }

    fn remove_dictionary_in(&mut self, key: &PropertyKey, heap: &mut Heap) -> bool {
        let Some(dict_cell) = cell_header(self.cell.cell_ptr()).slots_ptr() else {
            return false;
        };
        let dict = NameDictionary::from_cell(dict_cell);
        if !dict.remove(key) {
            return false;
        }
        let live_count = dict.live_count();
        self.reallocate_dictionary_shape_in(dict_cell, live_count, heap);
        notify_structural_mutation(self.cell.cell_ptr(), WatchedMutation::Property(key));
        true
    }

    fn ensure_dict_cell_in(&mut self, heap: &mut Heap) -> CellPtr {
        if let Some(existing) = cell_header(self.cell.cell_ptr()).slots_ptr() {
            return existing;
        }
        let obj_root = TempRoot::new(self.cell.cell_ptr());
        let dict = NameDictionary::alloc_for_count_in(1, heap);
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        let raw = dict.to_raw_value();
        cell_header(live_obj).set_slots(live_obj, raw);
        let shape_ptr = cell_shape_ptr(live_obj);
        ShapeView::from_cell(shape_ptr)
            .shape_cell()
            .set_descriptors(shape_ptr, raw);
        dict.cell_ptr()
    }

    fn reallocate_dictionary_shape_in(
        &mut self,
        dict_cell: CellPtr,
        property_count: u32,
        heap: &mut Heap,
    ) {
        let obj_root = TempRoot::new(self.cell.cell_ptr());
        let old_shape = cell_shape_ptr(obj_root.cell_ptr());
        let fresh = ShapeCell::clone_as_new_dictionary_in(
            old_shape,
            ProtoOverride::Keep,
            Some(dict_cell),
            property_count,
            heap,
        );
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        cell_header(live_obj).set_shape(live_obj, fresh);
    }

    fn convert_to_dictionary_in(&mut self, skip_key: Option<&PropertyKey>, heap: &mut Heap) {
        let obj_ptr = self.cell.cell_ptr();
        let obj_root = TempRoot::new(obj_ptr);
        let shape = ShapeView::from_cell(cell_shape_ptr(obj_ptr));
        let count = shape.property_count();
        let entries_snapshot = if count > 0 {
            shape
                .shape_cell()
                .descriptors_ptr()
                .map_or_else(Vec::new, |ptr| {
                    borrow_descriptors(ptr).snapshot_prefix(count)
                })
        } else {
            Vec::new()
        };
        let inobj_cap = shape.inobject_capacity();
        let mut rooted = Vec::with_capacity(entries_snapshot.len());
        for entry in entries_snapshot {
            if skip_key == Some(&entry.key) {
                continue;
            }
            let idx = entry.details.location.logical_index(inobj_cap);
            let val = read_slot_raw_inner(obj_ptr, shape, idx);
            rooted.push((
                entry.key,
                entry.details.attributes,
                RootedSlotVal::from_traced(val),
            ));
        }
        let new_count = u32::try_from(rooted.len()).expect("dictionary count fits in u32");
        let dict_root = if rooted.is_empty() {
            None
        } else {
            let dict = NameDictionary::alloc_for_count_in(new_count, heap);
            let root = TempRoot::new(dict.cell_ptr());
            populate_name_dict(NameDictionary::from_cell(root.cell_ptr()), rooted);
            Some(root)
        };
        let old_shape = cell_shape_ptr(obj_root.cell_ptr());
        let fresh = ShapeCell::clone_as_new_dictionary_in(
            old_shape,
            ProtoOverride::Keep,
            dict_root.as_ref().map(TempRoot::cell_ptr),
            new_count,
            heap,
        );
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        if cell_is_ordinary(live_obj) {
            cell_clear_inobject(live_obj);
        }
        cell_header(live_obj).set_slots(
            live_obj,
            raw_from_opt_cell(dict_root.as_ref().map(TempRoot::cell_ptr)),
        );
        cell_header(live_obj).set_shape(live_obj, fresh);
    }
}

// ---- Low-level slot read/write & invalidation helpers ----

#[inline]
fn notify_structural_mutation(obj: CellPtr, mutation: WatchedMutation<'_>) {
    let hdr = cell_header(obj);
    if hdr.is_prototype_or_watched() {
        if hdr.is_prototype() {
            invalidate_prototype_chain(obj);
        }
        if hdr.is_watched() {
            notify_watched_mutation(obj, mutation);
        }
    }
}

#[inline]
fn notify_elements_mutation(obj: CellPtr) {
    notify_structural_mutation(obj, WatchedMutation::Index);
}

#[inline]
fn read_slot_raw_inner(cell: CellPtr, shape: ShapeView<'_>, logical_idx: u32) -> TracedValue {
    if shape.is_unique() {
        let dict = cell_header(cell)
            .slots_ptr()
            .expect("dictionary property access requires NameDictionaryCell");
        return NameDictionary::from_cell(dict)
            .get_entry(logical_idx)
            .expect("dictionary slot index in bounds")
            .1;
    }
    let inobj_cap = u32::from(shape.inobject_capacity());
    if logical_idx < inobj_cap {
        cell_get_inobject(cell, logical_idx as usize)
    } else {
        SlotArray::from_raw_value(cell_header(cell).slots_raw())
            .expect("out-of-object property access requires SlotArray")
            .get(logical_idx - inobj_cap)
    }
}

#[inline]
fn write_slot_raw_inner(cell: CellPtr, shape: ShapeView<'_>, logical_idx: u32, val: TracedValue) {
    if shape.is_unique() {
        let dict = cell_header(cell)
            .slots_ptr()
            .expect("dictionary property write requires NameDictionaryCell");
        let ok = NameDictionary::from_cell(dict).set_value(logical_idx, val);
        debug_assert!(ok);
        return;
    }
    let inobj_cap = u32::from(shape.inobject_capacity());
    if logical_idx < inobj_cap {
        cell_set_inobject(cell, logical_idx as usize, val);
    } else {
        SlotArray::from_raw_value(cell_header(cell).slots_raw())
            .expect("out-of-object property write requires SlotArray")
            .set(logical_idx - inobj_cap, val);
    }
}

fn pack_descriptor_in(
    property: &PropertyDescriptor,
    attributes: SlotAttributes,
    heap: &mut Heap,
) -> PackedWriteVal {
    if attributes.is_accessor_descriptor() {
        let get = property
            .get()
            .cloned()
            .map(JsValue::new)
            .unwrap_or_default();
        let set = property
            .set()
            .cloned()
            .map(JsValue::new)
            .unwrap_or_default();
        PackedWriteVal::Cell(TempRoot::new(AccessorPair::alloc_in(get, set, heap)))
    } else {
        PackedWriteVal::Value(property.value().cloned().unwrap_or_default())
    }
}

fn populate_name_dict(
    dict: NameDictionary,
    rooted: Vec<(PropertyKey, SlotAttributes, RootedSlotVal)>,
) {
    for (key, attributes, val) in rooted {
        let _ = dict.push_unique_unchecked(key, attributes, val.into_traced());
    }
}
