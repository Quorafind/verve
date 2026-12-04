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
use core::ops::Deref;

use boa_heap::{CellPtr, Heap, RawGlobalSlot, RawValue, mark_dirty_cell, raw_global_cell_ptr};
use thin_vec::ThinVec;

use crate::JsValue;
use crate::builtins::OrdinaryObject;
use crate::heap::{HeapVal, TracedValue};
use crate::property::{PropertyDescriptor, PropertyKey};

use super::cell::{
    AccessorPair, DictEntry, DictProperties, ElementsBox, cell_borrow_native_mut_typed,
    cell_borrow_native_mut_unit, cell_borrow_native_typed, cell_borrow_native_unit,
    cell_clear_inobject, cell_get_inobject, cell_header, cell_is_ordinary, cell_set_inobject,
    cell_shape_ptr,
};
use super::shape::ShapeView;
use super::shape::slot::{Slot, SlotAttributes};
use super::shape::v2::{
    ProtoOverride, SHARED_PROPERTY_LIMIT, ShapeCell, TRANSITION_COUNT_MAX, TempRoot,
    borrow_descriptors, raw_from_opt_cell,
};
use super::slots::SlotArray;
use super::{
    BorrowError, BorrowMutError, ErasedObjectData, IndexedProperties, JsObject, JsPrototype,
    NativeObject, Ref, RefMut, with_fallback_heap,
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

thread_local! {
    static EMPTY_INDEXED: &'static IndexedProperties =
        Box::leak(Box::new(IndexedProperties::DenseI32(ThinVec::new())));
}

/// Shared borrow over an object's [`IndexedProperties`], returning an empty sentinel when
/// `ObjectHeader::elements` is `RawValue::NULL`.
pub(crate) enum IndexedPropertiesRef<'a> {
    Empty(&'static IndexedProperties),
    Borrowed(Ref<'a, IndexedProperties>),
}

impl Deref for IndexedPropertiesRef<'_> {
    type Target = IndexedProperties;

    #[inline]
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Empty(empty) => empty,
            Self::Borrowed(r) => r,
        }
    }
}

// ---- Shared borrow guard ----

const ORDINARY_ZST: OrdinaryObject = OrdinaryObject;

enum BorrowToken<'a, T: NativeObject> {
    Ordinary,
    NativeErased(#[allow(dead_code)] Ref<'a, ()>),
    NativeTyped(Ref<'a, T>),
}

/// Shared borrow guard over a JIT v2 JavaScript object cell.
pub struct ObjectGuard<'a, T: NativeObject = ErasedObjectData> {
    cell: GuardCell,
    token: BorrowToken<'a, T>,
    _life: PhantomData<&'a T>,
}

impl<T: NativeObject> Drop for ObjectGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        if matches!(self.token, BorrowToken::Ordinary) {
            cell_header(self.cell.cell_ptr()).release_read();
        }
    }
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
            if cell_is_ordinary(ptr) {
                cell_header(ptr).try_acquire_read()?;
                BorrowToken::Ordinary
            } else {
                BorrowToken::NativeErased(cell_borrow_native_unit(ptr)?)
            }
        } else if TypeId::of::<T>() == TypeId::of::<OrdinaryObject>() {
            debug_assert!(cell_is_ordinary(ptr));
            cell_header(ptr).try_acquire_read()?;
            BorrowToken::Ordinary
        } else {
            debug_assert!(!cell_is_ordinary(ptr));
            BorrowToken::NativeTyped(cell_borrow_native_typed::<T>(ptr)?)
        };
        Ok(Self {
            cell,
            token,
            _life: PhantomData,
        })
    }

    #[inline]
    #[must_use]
    pub(crate) fn cell_ptr(&self) -> CellPtr {
        self.cell.cell_ptr()
    }

    /// Returns a zero-overhead view of this object's current [`ShapeCell`].
    #[inline]
    #[must_use]
    pub(crate) fn shape(&self) -> ShapeView<'_> {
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
            BorrowToken::Ordinary => {
                let any: &dyn Any = &ORDINARY_ZST;
                any.downcast_ref::<T>()
                    .expect("OrdinaryObjectCell data() requires T = OrdinaryObject")
            }
            BorrowToken::NativeErased(_) => {
                panic!("cannot call data() on type-erased ObjectGuard<ErasedObjectData>")
            }
        }
    }
}

// ---- Exclusive mutable borrow guard ----

enum BorrowTokenMut<'a, T: NativeObject> {
    Ordinary { zst: OrdinaryObject },
    NativeErased(#[allow(dead_code)] RefMut<'a, ()>),
    NativeTyped(RefMut<'a, T>),
}

/// Exclusive mutable borrow guard over a JIT v2 JavaScript object cell.
pub struct ObjectGuardMut<'a, T: NativeObject = ErasedObjectData> {
    cell: GuardCell,
    token: BorrowTokenMut<'a, T>,
    _life: PhantomData<&'a mut T>,
}

impl<T: NativeObject> Drop for ObjectGuardMut<'_, T> {
    #[inline]
    fn drop(&mut self) {
        if matches!(self.token, BorrowTokenMut::Ordinary { .. }) {
            cell_header(self.cell.cell_ptr()).release_write();
        }
    }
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
            if cell_is_ordinary(ptr) {
                cell_header(ptr).try_acquire_write()?;
                BorrowTokenMut::Ordinary {
                    zst: OrdinaryObject,
                }
            } else {
                BorrowTokenMut::NativeErased(cell_borrow_native_mut_unit(ptr)?)
            }
        } else if TypeId::of::<T>() == TypeId::of::<OrdinaryObject>() {
            debug_assert!(cell_is_ordinary(ptr));
            cell_header(ptr).try_acquire_write()?;
            BorrowTokenMut::Ordinary {
                zst: OrdinaryObject,
            }
        } else {
            debug_assert!(!cell_is_ordinary(ptr));
            BorrowTokenMut::NativeTyped(cell_borrow_native_mut_typed::<T>(ptr)?)
        };
        Ok(Self {
            cell,
            token,
            _life: PhantomData,
        })
    }

    #[inline]
    #[must_use]
    pub(crate) fn cell_ptr(&self) -> CellPtr {
        self.cell.cell_ptr()
    }

    #[inline]
    #[must_use]
    pub(crate) fn shape(&self) -> ShapeView<'_> {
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
        let next_shape = ShapeCell::transition_change_prototype_in(old_shape, new_proto_ptr, heap);
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        cell_header(live_obj).set_shape(live_obj, next_shape);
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
            BorrowTokenMut::Ordinary { zst } => {
                let any: &dyn Any = zst;
                any.downcast_ref::<T>()
                    .expect("OrdinaryObjectCell data() requires T = OrdinaryObject")
            }
            BorrowTokenMut::NativeErased(_) => {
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
            BorrowTokenMut::Ordinary { zst } => {
                let any: &mut dyn Any = zst;
                any.downcast_mut::<T>()
                    .expect("OrdinaryObjectCell data_mut() requires T = OrdinaryObject")
            }
            BorrowTokenMut::NativeErased(_) => {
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
    pub(crate) fn cell_ptr(self) -> CellPtr {
        self.cell.cell_ptr()
    }

    #[inline]
    #[must_use]
    pub(crate) fn shape(self) -> ShapeView<'a> {
        ShapeView::from_cell(cell_shape_ptr(self.cell_ptr()))
    }

    #[inline]
    #[must_use]
    pub(crate) fn slot_count(self) -> usize {
        self.shape().property_count() as usize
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
    pub(crate) fn get_slot_heap_val(self, logical_idx: u32) -> HeapVal {
        HeapVal::from_js_value(self.get_slot_value(logical_idx))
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

    #[inline]
    #[must_use]
    pub(crate) fn get_slot_for_ic(self, slot: Slot, for_set: bool) -> JsValue {
        if slot.attributes.is_accessor_descriptor() {
            let present = if for_set {
                slot.attributes.has_set()
            } else {
                slot.attributes.has_get()
            };
            if !present {
                return JsValue::undefined();
            }
            return self.get_slot_accessor(slot.index, for_set);
        }
        self.get_slot_value(slot.index)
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
            return self.borrow_indexed().get(index.get());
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
            return self.borrow_indexed().get(index.get());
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
            return self.borrow_indexed().contains_key(index.get());
        }
        self.shape().lookup(key).is_some()
    }

    /// Returns `true` if `key` is an own property, recording its [`Slot`] without cloning values.
    #[inline]
    #[must_use]
    pub(crate) fn contains_key_with_slot(self, key: &PropertyKey, out_slot: &mut Slot) -> bool {
        if let PropertyKey::Index(index) = key {
            return self.borrow_indexed().contains_key(index.get());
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

    /// Returns `true` if this object has no indexed elements.
    #[inline]
    #[must_use]
    pub(crate) fn indexed_properties_is_empty(self) -> bool {
        let Some(elem_cell) = cell_header(self.cell_ptr()).elements_ptr() else {
            return true;
        };
        ElementsBox::from_cell(elem_cell).0.borrow().is_empty()
    }

    /// Borrows this object's [`IndexedProperties`] (returns an empty sentinel when `elements == NULL`).
    #[inline]
    #[must_use]
    pub(crate) fn borrow_indexed(self) -> IndexedPropertiesRef<'a> {
        let Some(elem_cell) = cell_header(self.cell_ptr()).elements_ptr() else {
            return IndexedPropertiesRef::Empty(EMPTY_INDEXED.with(|e| *e));
        };
        IndexedPropertiesRef::Borrowed(ElementsBox::from_cell(elem_cell).0.borrow())
    }

    #[inline]
    #[must_use]
    pub(crate) fn get_dense_property(self, index: u32) -> Option<JsValue> {
        let elem_cell = cell_header(self.cell_ptr()).elements_ptr()?;
        ElementsBox::from_cell(elem_cell)
            .0
            .borrow()
            .get_dense_property(index)
    }

    #[inline]
    #[must_use]
    pub(crate) fn to_dense_indexed_properties(self) -> Option<ThinVec<JsValue>> {
        let Some(elem_cell) = cell_header(self.cell_ptr()).elements_ptr() else {
            return Some(ThinVec::new());
        };
        ElementsBox::from_cell(elem_cell)
            .0
            .borrow()
            .to_dense_indexed_properties()
    }

    #[must_use]
    pub(crate) fn index_property_keys_vec(self) -> Vec<u32> {
        let Some(elem_cell) = cell_header(self.cell_ptr()).elements_ptr() else {
            return Vec::new();
        };
        ElementsBox::from_cell(elem_cell)
            .0
            .borrow()
            .keys()
            .collect()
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
    pub(crate) fn shape(&self) -> ShapeView<'_> {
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
            let elem_cell = self.ensure_elements_box_in(heap);
            let replaced = ElementsBox::from_cell(elem_cell)
                .0
                .borrow_mut()
                .insert(index.get(), property);
            mark_dirty_cell(elem_cell);
            return replaced;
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
            let Some(elem_cell) = cell_header(self.cell.cell_ptr()).elements_ptr() else {
                return false;
            };
            let removed = ElementsBox::from_cell(elem_cell)
                .0
                .borrow_mut()
                .remove(index.get());
            if removed {
                mark_dirty_cell(elem_cell);
            }
            return removed;
        }
        if self.shape().is_shared() {
            if self.shape().lookup(key).is_none() {
                return false;
            }
            self.convert_to_dictionary_in(Some(key), heap);
            return true;
        }
        self.remove_dictionary_in(key, heap)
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

    /// Sets an existing dense indexed slot without allocating.
    #[inline]
    pub(crate) fn set_dense_property(&mut self, index: u32, value: &JsValue) -> bool {
        let Some(elem_cell) = cell_header(self.cell.cell_ptr()).elements_ptr() else {
            return false;
        };
        let ok = ElementsBox::from_cell(elem_cell)
            .0
            .borrow_mut()
            .set_dense_property(index, value);
        if ok {
            mark_dirty_cell(elem_cell);
        }
        ok
    }

    /// Pushes `value` onto dense indexed storage, lazily allocating [`ElementsBox`] in `heap`.
    #[inline]
    pub(crate) fn push_dense_in(&mut self, value: &JsValue, heap: &mut Heap) -> bool {
        let elem_cell = self.ensure_elements_box_in(heap);
        let ok = ElementsBox::from_cell(elem_cell)
            .0
            .borrow_mut()
            .push_dense(value);
        if ok {
            mark_dirty_cell(elem_cell);
        }
        ok
    }

    /// Replaces indexed properties with a dense [`JsValue`] vector inside `heap`.
    pub(crate) fn override_indexed_properties_in(
        &mut self,
        properties: ThinVec<JsValue>,
        heap: &mut Heap,
    ) {
        if properties.is_empty() {
            let cell = self.cell.cell_ptr();
            cell_header(cell).set_elements(cell, RawValue::NULL);
            return;
        }
        let elem_cell = self.ensure_elements_box_in(heap);
        *ElementsBox::from_cell(elem_cell).0.borrow_mut() =
            IndexedProperties::from_dense_js_value(properties);
        mark_dirty_cell(elem_cell);
    }

    /// Converts this object's indexed properties to sparse storage inside `heap`.
    pub(crate) fn transform_to_sparse_in(&mut self, heap: &mut Heap) {
        let elem_cell = self.ensure_elements_box_in(heap);
        ElementsBox::from_cell(elem_cell)
            .0
            .borrow_mut()
            .transform_to_sparse();
        mark_dirty_cell(elem_cell);
    }

    /// Runs `f` on an existing [`IndexedProperties`] cell if allocated (returns `None` if empty).
    pub(crate) fn with_existing_indexed_mut<R>(
        &mut self,
        f: impl FnOnce(&mut IndexedProperties) -> R,
    ) -> Option<R> {
        let elem_cell = cell_header(self.cell.cell_ptr()).elements_ptr()?;
        let out = f(&mut ElementsBox::from_cell(elem_cell).0.borrow_mut());
        mark_dirty_cell(elem_cell);
        Some(out)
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
            let cell = DictProperties::alloc_in(Vec::new(), heap);
            let root = TempRoot::new(cell);
            populate_dict_entries(root.cell_ptr(), rooted);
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
    }

    // ---- Internal shared/dictionary transition helpers ----

    fn ensure_elements_box_in(&mut self, heap: &mut Heap) -> CellPtr {
        if let Some(existing) = cell_header(self.cell.cell_ptr()).elements_ptr() {
            return existing;
        }
        let obj_root = TempRoot::new(self.cell.cell_ptr());
        let elem_cell = ElementsBox::alloc_in(IndexedProperties::default(), heap);
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        cell_header(live_obj).set_elements(live_obj, raw_from_opt_cell(Some(elem_cell)));
        elem_cell
    }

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
            if slot.attributes != attributes {
                if shape.shape_cell().transition_count >= TRANSITION_COUNT_MAX {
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
            out_slot.index = slot.index;
            out_slot.attributes =
                (out_slot.attributes & SlotAttributes::INLINE_CACHE_BITS) | attributes;
            return true;
        }

        let count = shape.property_count();
        if count >= SHARED_PROPERTY_LIMIT
            || shape.shape_cell().transition_count >= TRANSITION_COUNT_MAX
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
        let (idx, existed, attrs_changed) = DictProperties::insert_or_update(
            dict_cell,
            key.clone(),
            attributes,
            packed.to_traced(),
        );
        let new_len = u32::try_from(DictProperties::len(dict_cell)).expect("dict len fits in u32");
        if !existed {
            let shape_ptr = cell_shape_ptr(self.cell.cell_ptr());
            ShapeView::from_cell(shape_ptr)
                .shape_cell()
                .property_count
                .set(new_len);
        } else if attrs_changed {
            self.reallocate_dictionary_shape_in(dict_cell, new_len, heap);
        }
        out_slot.index = idx;
        out_slot.attributes =
            (out_slot.attributes & SlotAttributes::INLINE_CACHE_BITS) | attributes;
        existed
    }

    fn remove_dictionary_in(&mut self, key: &PropertyKey, heap: &mut Heap) -> bool {
        let Some(dict_cell) = cell_header(self.cell.cell_ptr()).slots_ptr() else {
            return false;
        };
        if !DictProperties::remove(dict_cell, key) {
            return false;
        }
        let new_len = u32::try_from(DictProperties::len(dict_cell)).expect("dict len fits in u32");
        self.reallocate_dictionary_shape_in(dict_cell, new_len, heap);
        true
    }

    fn ensure_dict_cell_in(&mut self, heap: &mut Heap) -> CellPtr {
        if let Some(existing) = cell_header(self.cell.cell_ptr()).slots_ptr() {
            return existing;
        }
        let obj_root = TempRoot::new(self.cell.cell_ptr());
        let dict_cell = DictProperties::alloc_in(Vec::new(), heap);
        self.cell.refresh(&obj_root);
        let live_obj = obj_root.cell_ptr();
        let raw = raw_from_opt_cell(Some(dict_cell));
        cell_header(live_obj).set_slots(live_obj, raw);
        let shape_ptr = cell_shape_ptr(live_obj);
        ShapeView::from_cell(shape_ptr)
            .shape_cell()
            .set_descriptors(shape_ptr, raw);
        dict_cell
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
            let cell = DictProperties::alloc_in(Vec::new(), heap);
            let root = TempRoot::new(cell);
            populate_dict_entries(root.cell_ptr(), rooted);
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

// ---- Low-level slot read/write helpers ----

#[inline]
fn read_slot_raw_inner(cell: CellPtr, shape: ShapeView<'_>, logical_idx: u32) -> TracedValue {
    if shape.is_unique() {
        let dict = cell_header(cell)
            .slots_ptr()
            .expect("dictionary property access requires DictProperties cell");
        return DictProperties::get_entry(dict, logical_idx as usize)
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
            .expect("dictionary property write requires DictProperties cell");
        let ok = DictProperties::set_value(dict, logical_idx as usize, val);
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

fn populate_dict_entries(
    dict_cell: CellPtr,
    rooted: Vec<(PropertyKey, SlotAttributes, RootedSlotVal)>,
) {
    let mut inner = DictProperties::from_cell(dict_cell).0.borrow_mut();
    let mut has_obj = false;
    inner.entries.reserve(rooted.len());
    inner.map.reserve(rooted.len());
    for (idx, (key, attributes, val)) in rooted.into_iter().enumerate() {
        let traced = val.into_traced();
        has_obj |= traced.is_object();
        let idx_u32 = u32::try_from(idx).expect("dictionary index fits in u32");
        inner.map.insert(key.clone(), idx_u32);
        inner.entries.push(DictEntry {
            key,
            attributes,
            value: traced,
        });
    }
    inner.version = u32::try_from(inner.entries.len()).unwrap_or(u32::MAX);
    drop(inner);
    if has_obj {
        mark_dirty_cell(dict_cell);
    }
}
