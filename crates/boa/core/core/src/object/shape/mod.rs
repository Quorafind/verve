//! Unified single-track heap [`ShapeCell`] handles ([`Shape`], [`HeapShape`], [`WeakShape`],
//! [`ShapeView`]) and [`RootShape`].

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

mod root_shape;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod shared_shape {
    #[doc(hidden)]
    pub mod template;
}
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod slot;
#[doc(hidden)]
#[allow(
    missing_docs,
    missing_debug_implementations,
    missing_copy_implementations,
    unreachable_pub
)]
pub mod v2;

pub use root_shape::RootShape;

use core::cell::Cell;
use core::fmt::{self, Debug};
use core::marker::PhantomData;
use core::mem::{align_of, size_of};

use boa_heap::{
    CellPtr, Heap, RawGlobalSlot, RawValue, Trace, Visitor, WeakSlot, cell_ptr_from_raw_value,
    clone_raw_global, drop_raw_global, raw_global_cell_ptr, raw_global_from_cell,
    raw_value_slot_ref, weak_slot_ref,
};
use boa_jit_abi::ElementsKind;

use crate::JsString;
use crate::property::PropertyKey;

use self::slot::Slot;
#[cfg(test)]
use self::slot::SlotAttributes;
use self::v2::{ShapeCell, TempRoot};
use super::JsPrototype;

/// Public alias kept for API compatibility; all shapes use unified [`ShapeCell`].
pub type SharedShape = Shape;

/// Zero-overhead borrowed view of a live [`ShapeCell`] valid while no GC runs.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct ShapeView<'a> {
    ptr: CellPtr,
    _life: PhantomData<&'a ShapeCell>,
}

impl Debug for ShapeView<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ShapeView").field(&self.ptr).finish()
    }
}

impl<'a> ShapeView<'a> {
    #[doc(hidden)]
    #[allow(missing_docs)]
    #[inline]
    #[must_use]
    pub const fn from_cell(ptr: CellPtr) -> Self {
        Self {
            ptr,
            _life: PhantomData,
        }
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[inline]
    #[must_use]
    pub const fn cell_ptr(self) -> CellPtr {
        self.ptr
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn shape_cell(self) -> &'a ShapeCell {
        // SAFETY: `ShapeView<'a>` is created from a live, non-forwarded `ShapeCell` under no-GC.
        unsafe { ShapeCell::from_cell(self.ptr) }
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_shared(self) -> bool {
        self.shape_cell().is_shared()
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn is_unique(self) -> bool {
        self.shape_cell().is_dictionary()
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[inline]
    #[must_use]
    pub fn is_prototype_or_watched(self) -> bool {
        self.shape_cell().is_prototype_or_watched()
    }

    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn is_ordinary_kind(self) -> bool {
        self.shape_cell().is_ordinary_kind()
    }

    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn is_array_kind(self) -> bool {
        self.shape_cell().is_array_kind()
    }

    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn is_function_kind(self) -> bool {
        self.shape_cell().is_function_kind()
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn elements_kind(self) -> ElementsKind {
        self.shape_cell().elements_kind
    }

    #[inline]
    #[must_use]
    pub(crate) fn prototype(self) -> JsPrototype {
        self.shape_cell().prototype()
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn prototype_ptr(self) -> Option<CellPtr> {
        self.shape_cell().prototype_ptr()
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn lookup(self, key: &PropertyKey) -> Option<Slot> {
        self.shape_cell().lookup_slot(key)
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn property_count(self) -> u32 {
        self.shape_cell().property_count()
    }

    #[inline]
    #[must_use]
    pub(crate) fn unique_property_count(self) -> u32 {
        self.shape_cell().unique_property_count()
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn inobject_capacity(self) -> u16 {
        self.shape_cell().inobject_capacity.get()
    }

    #[inline]
    #[must_use]
    pub(crate) fn keys(self) -> Vec<PropertyKey> {
        self.shape_cell().keys()
    }

    #[inline]
    pub(crate) fn collect_enumerable_string_keys(self, out: &mut Vec<JsString>) {
        self.shape_cell().collect_enumerable_string_keys(out);
    }

    #[inline]
    #[must_use]
    pub(crate) fn has_enumerable_string_key(self) -> bool {
        self.shape_cell().has_enumerable_string_key()
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[inline]
    #[must_use]
    pub fn to_addr_usize(self) -> usize {
        self.ptr.addr()
    }

    #[inline]
    #[must_use]
    pub(crate) fn same_heap_shape(self, other: &HeapShape) -> bool {
        self.ptr == other.cell_ptr()
    }

    #[inline]
    #[must_use]
    pub(crate) fn to_shape(self) -> Shape {
        Shape::from_cell_ptr(self.ptr)
    }

    #[inline]
    #[must_use]
    pub(crate) fn to_heap_shape(self) -> HeapShape {
        HeapShape::from_cell_ptr(self.ptr)
    }

    #[inline]
    #[must_use]
    pub(crate) fn downgrade(self) -> WeakShape {
        WeakShape::from_cell_ptr(self.ptr)
    }
}

/// Rooted 8-byte handle (`RawGlobalSlot`) to an in-heap [`ShapeCell`].
#[repr(transparent)]
pub struct Shape {
    slot: RawGlobalSlot,
}

const _: () = {
    assert!(size_of::<Shape>() == 8);
    assert!(align_of::<Shape>() == 8);
};

impl Clone for Shape {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            slot: clone_raw_global(self.slot),
        }
    }
}

impl Drop for Shape {
    #[inline]
    fn drop(&mut self) {
        let _ = drop_raw_global(self.slot);
    }
}

impl Debug for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Shape").field(&self.cell_ptr()).finish()
    }
}

impl Default for Shape {
    #[inline]
    fn default() -> Self {
        crate::object::with_fallback_heap(Self::default_in)
    }
}

impl Shape {
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn from_cell_ptr(cell: CellPtr) -> Self {
        Self {
            slot: raw_global_from_cell(cell),
        }
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn cell_ptr(&self) -> CellPtr {
        raw_global_cell_ptr(self.slot).expect("live Shape must reference a valid ShapeCell")
    }

    #[inline]
    #[must_use]
    pub(crate) fn as_view(&self) -> ShapeView<'_> {
        ShapeView::from_cell(self.cell_ptr())
    }

    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn to_heap_shape(&self) -> HeapShape {
        HeapShape::from_cell_ptr(self.cell_ptr())
    }

    #[inline]
    #[must_use]
    pub(crate) fn downgrade(&self) -> WeakShape {
        WeakShape::from_cell_ptr(self.cell_ptr())
    }

    #[inline]
    #[must_use]
    pub(crate) fn default_in(heap: &mut Heap) -> Self {
        Self::from_cell_ptr(ShapeCell::unique_ordinary_in(None, heap))
    }

    /// Creates a shared root ordinary [`Shape`] in `heap`.
    #[doc(hidden)]
    #[must_use]
    pub fn root_in(heap: &mut Heap) -> Self {
        use crate::object::cell::{
            ORDINARY_INOBJECT_SLOTS, ORDINARY_INOBJECT_START_WORDS, ORDINARY_OBJECT_CELL_KIND,
        };
        use boa_jit_abi::{ElementsKind, InstanceType};
        Self::from_cell_ptr(ShapeCell::root_in(
            &ORDINARY_OBJECT_CELL_KIND,
            InstanceType::Ordinary,
            ElementsKind::Empty,
            ORDINARY_INOBJECT_START_WORDS,
            ORDINARY_INOBJECT_SLOTS as u16,
            None,
            heap,
        ))
    }

    /// Returns `true` if this is a shared transition-tree shape.
    #[inline]
    #[must_use]
    pub fn is_shared(&self) -> bool {
        self.as_view().is_shared()
    }

    /// Returns `true` if this is a unique dictionary-mode shape.
    #[inline]
    #[must_use]
    pub fn is_unique(&self) -> bool {
        self.as_view().is_unique()
    }

    /// Gets the [`JsPrototype`] of this [`Shape`].
    #[inline]
    #[must_use]
    pub fn prototype(&self) -> JsPrototype {
        self.as_view().prototype()
    }

    /// Returns the keys of this [`Shape`]: strings in insertion order followed by symbols.
    #[inline]
    #[must_use]
    pub fn keys(&self) -> Vec<PropertyKey> {
        self.as_view().keys()
    }

    /// Returns the current heap address of the underlying [`ShapeCell`].
    #[inline]
    #[must_use]
    pub fn to_addr_usize(&self) -> usize {
        self.cell_ptr().addr()
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[must_use]
    pub fn change_prototype_transition(&self, prototype: &JsPrototype, heap: &mut Heap) -> Self {
        let proto = prototype.as_ref().map(super::JsObject::cell_ptr);
        Self::from_cell_ptr(ShapeCell::transition_change_prototype_in(
            self.cell_ptr(),
            proto,
            heap,
        ))
    }

    #[cfg(test)]
    pub(crate) fn insert_property_transition(
        &self,
        key: PropertyKey,
        attributes: SlotAttributes,
        heap: &mut Heap,
    ) -> Self {
        Self::from_cell_ptr(ShapeCell::transition_add_property_in(
            self.cell_ptr(),
            key,
            attributes,
            heap,
        ))
    }

    #[cfg(test)]
    pub(crate) fn property_transitions_count(&self) -> (usize, u8) {
        self.as_view().shape_cell().property_transitions_count()
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[must_use]
    pub fn prototype_transitions_count(&self) -> (usize, u8) {
        self.as_view().shape_cell().prototype_transitions_count()
    }

    #[doc(hidden)]
    #[allow(missing_docs)]
    #[must_use]
    pub fn lookup_prototype_transition(&self, prototype: &JsPrototype) -> Option<Self> {
        let proto = prototype.as_ref().map(super::JsObject::cell_ptr);
        self.as_view()
            .shape_cell()
            .lookup_prototype_transition(proto)
            .map(Self::from_cell_ptr)
    }
}

/// In-heap 8-byte relocatable strong reference to a [`ShapeCell`] (zero cycle leak).
#[repr(transparent)]
#[doc(hidden)]
#[allow(missing_docs)]
pub struct HeapShape(Cell<RawValue>);

const _: () = {
    assert!(size_of::<HeapShape>() == 8);
    assert!(align_of::<HeapShape>() == 8);
};

impl Trace for HeapShape {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_raw_value_slot(raw_value_slot_ref(&self.0));
    }
}

impl Clone for HeapShape {
    #[inline]
    fn clone(&self) -> Self {
        Self(Cell::new(self.0.get()))
    }
}

impl Debug for HeapShape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HeapShape").field(&self.0.get()).finish()
    }
}

impl HeapShape {
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn from_cell_ptr(cell: CellPtr) -> Self {
        Self(Cell::new(
            cell.to_raw_value()
                .expect("live ShapeCell fits in 48-bit aligned RawValue"),
        ))
    }

    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn cell_ptr(&self) -> CellPtr {
        cell_ptr_from_raw_value(self.0.get())
            .expect("HeapShape must reference a valid live ShapeCell")
    }

    #[inline]
    #[must_use]
    pub(crate) fn as_view(&self) -> ShapeView<'_> {
        ShapeView::from_cell(self.cell_ptr())
    }

    #[inline]
    #[must_use]
    pub(crate) fn to_addr_usize(&self) -> usize {
        self.cell_ptr().addr()
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_ordinary_kind(&self) -> bool {
        self.as_view().is_ordinary_kind()
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_array_kind(&self) -> bool {
        self.as_view().is_array_kind()
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_function_kind(&self) -> bool {
        self.as_view().is_function_kind()
    }

    #[inline]
    #[must_use]
    pub(crate) fn has_prototype(&self, prototype: &super::JsObject) -> bool {
        self.as_view().prototype_ptr() == Some(prototype.cell_ptr())
    }

    #[inline]
    #[must_use]
    pub(crate) fn keys(&self) -> Vec<PropertyKey> {
        self.as_view().keys()
    }

    #[must_use]
    pub(crate) fn change_prototype_transition(
        &self,
        prototype: &JsPrototype,
        heap: &mut Heap,
    ) -> Self {
        let self_root = TempRoot::new(self.cell_ptr());
        let proto = prototype.as_ref().map(super::JsObject::cell_ptr);
        let next = ShapeCell::transition_change_prototype_in(self_root.cell_ptr(), proto, heap);
        Self::from_cell_ptr(next)
    }
}

/// 8-byte weak reference to a [`ShapeCell`] backed by [`boa_heap::WeakSlot`].
#[repr(transparent)]
#[derive(Debug)]
pub(crate) struct WeakShape(WeakSlot);

const _: () = {
    assert!(size_of::<WeakShape>() == 8);
    assert!(align_of::<WeakShape>() == 8);
};

impl Trace for WeakShape {
    #[inline]
    fn trace(&self, visitor: &mut Visitor) {
        visitor.visit_weak_slot(weak_slot_ref(&self.0));
    }
}

impl Clone for WeakShape {
    #[inline]
    fn clone(&self) -> Self {
        Self(WeakSlot::new(self.0.get()))
    }
}

impl PartialEq for WeakShape {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.get() == other.0.get()
    }
}

impl WeakShape {
    #[inline]
    #[must_use]
    pub(crate) fn from_cell_ptr(cell: CellPtr) -> Self {
        Self(WeakSlot::new(Some(cell)))
    }

    #[inline]
    #[must_use]
    pub(crate) fn points_to(&self, shape: ShapeView<'_>) -> bool {
        self.0.get() == Some(shape.cell_ptr())
    }

    #[inline]
    #[must_use]
    pub(crate) fn upgrade_cell(&self) -> Option<CellPtr> {
        self.0.get()
    }

    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn upgrade(&self) -> Option<Shape> {
        self.0.get().map(Shape::from_cell_ptr)
    }
}

impl From<ShapeView<'_>> for WeakShape {
    #[inline]
    fn from(value: ShapeView<'_>) -> Self {
        value.downgrade()
    }
}

impl From<&Shape> for WeakShape {
    #[inline]
    fn from(value: &Shape) -> Self {
        value.downgrade()
    }
}

#[cfg(test)]
mod tests {
    use boa_heap::{Heap, Visitor};

    use super::*;
    use crate::{JsObject, JsSymbol};

    fn collect(heap: &mut Heap) {
        let visitor = Visitor::new();
        heap.collect_with_roots_visitor(&visitor);
    }

    #[test]
    fn test_prune_property_on_counter_limit() {
        let mut heap = Heap::new();
        let shape = Shape::root_in(&mut heap);
        let attrs =
            SlotAttributes::WRITABLE | SlotAttributes::ENUMERABLE | SlotAttributes::CONFIGURABLE;

        for i in 0..255 {
            assert_eq!(shape.property_transitions_count(), (i, i as u8));
            drop(shape.insert_property_transition(
                PropertyKey::Symbol(JsSymbol::new(None).expect("symbol")),
                attrs,
                &mut heap,
            ));
        }
        assert_eq!(shape.property_transitions_count(), (255, 255));
        collect(&mut heap);

        drop(shape.insert_property_transition(
            PropertyKey::Symbol(JsSymbol::new(None).expect("symbol")),
            attrs,
            &mut heap,
        ));
        assert_eq!(shape.property_transitions_count(), (1, 0));

        drop(shape.insert_property_transition(
            PropertyKey::Symbol(JsSymbol::new(None).expect("symbol")),
            attrs,
            &mut heap,
        ));
        assert_eq!(shape.property_transitions_count(), (2, 1));
    }

    #[test]
    fn test_prune_prototype_on_counter_limit() {
        let mut heap = Heap::new();
        let shape = Shape::root_in(&mut heap);
        assert_eq!(shape.prototype_transitions_count(), (0, 0));

        for i in 0..255 {
            assert_eq!(shape.prototype_transitions_count(), (i, i as u8));
            let proto = JsObject::with_null_proto_in(&mut heap);
            drop(shape.change_prototype_transition(&Some(proto), &mut heap));
        }
        collect(&mut heap);
        assert_eq!(shape.prototype_transitions_count(), (255, 255));

        let proto = JsObject::with_null_proto_in(&mut heap);
        drop(shape.change_prototype_transition(&Some(proto), &mut heap));
        assert_eq!(shape.prototype_transitions_count(), (1, 0));

        let proto = JsObject::with_null_proto_in(&mut heap);
        drop(shape.change_prototype_transition(&Some(proto), &mut heap));
        assert_eq!(shape.prototype_transitions_count(), (2, 1));
    }
}
