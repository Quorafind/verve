//! The inline cache for a property that an assignment creates: `this.x = v` on an object that has
//! no `x`, which is how a constructor builds an object.
//!
//! With prototype `ValidityCell` cascading invalidation, hits validate in two comparisons
//! (receiver shape match + direct prototype validity) across arbitrary prototype chain depth.

use boa_heap::{CellPtr, Trace};

use crate::{
    JsObject, JsValue,
    heap::HeapRefCell,
    object::{
        ErasedObjectData, cell_try_borrow, cell_vtable,
        internal_methods::{InternalObjectMethods, ORDINARY_INTERNAL_METHODS},
        prototype::{WeakValidityCell, ensure_valid_cell},
        shape::{Shape, ShapeView, WeakShape, slot::Slot, v2::TempRoot},
    },
    property::PropertyKey,
};

/// Maximum number of distinct receiver shapes remembered by a site before stopping.
const CAPACITY: usize = 4;
const MAX_PROTO_CHAIN_DEPTH: usize = 1024;

/// Whether `vtable` runs the ordinary object's property internal methods.
pub(crate) fn has_ordinary_property_methods(vtable: &InternalObjectMethods) -> bool {
    std::ptr::fn_addr_eq(
        vtable.__get_own_property__,
        ORDINARY_INTERNAL_METHODS.__get_own_property__,
    ) && std::ptr::fn_addr_eq(
        vtable.__get_prototype_of__,
        ORDINARY_INTERNAL_METHODS.__get_prototype_of__,
    ) && std::ptr::fn_addr_eq(
        vtable.__define_own_property__,
        ORDINARY_INTERNAL_METHODS.__define_own_property__,
    ) && std::ptr::fn_addr_eq(vtable.__set__, ORDINARY_INTERNAL_METHODS.__set__)
}

/// One way a site added a property: the receiver's `from` shape, `to` shape, slot index, and the
/// direct prototype's [`WeakValidityCell`] covering the entire ancestor chain.
#[derive(Clone, Debug)]
pub(crate) struct AddEntry {
    from: WeakShape,
    to: WeakShape,
    proto_validity: Option<WeakValidityCell>,
    /// The index of the new property in the storage: the storage's length before the insert.
    index: u32,
}

impl Trace for AddEntry {
    #[inline]
    fn trace(&self, visitor: &mut boa_heap::Visitor) {
        visitor.note_weak_container();
        self.from.trace(visitor);
        self.to.trace(visitor);
        self.proto_validity.trace(visitor);
    }
}

/// Confirms every prototype in the chain from `direct_proto` uses ordinary property methods.
fn prototype_chain_is_ordinary(direct_proto: CellPtr) -> bool {
    let mut current = Some(direct_proto);
    for _ in 0..MAX_PROTO_CHAIN_DEPTH {
        let Some(proto_cell) = current else {
            return true;
        };
        if !has_ordinary_property_methods(cell_vtable(proto_cell)) {
            return false;
        }
        let Ok(object) = cell_try_borrow::<ErasedObjectData>(proto_cell) else {
            return false;
        };
        current = object.shape().prototype_ptr();
    }
    false
}

/// The adds a site has seen.
#[derive(Clone, Debug, Default)]
pub(crate) struct AddCache {
    entries: HeapRefCell<Vec<AddEntry>>,
    /// Whether the site has seen too many shapes: it records no more.
    full: std::cell::Cell<bool>,
}

impl Trace for AddCache {
    #[inline]
    fn trace(&self, visitor: &mut boa_heap::Visitor) {
        visitor.note_weak_container();
        self.entries.trace(visitor);
    }
}

impl AddCache {
    /// How many transitions the cache holds.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.borrow().len()
    }

    /// Whether the site has seen too many shapes to be cached.
    #[cfg(test)]
    pub(crate) fn is_full(&self) -> bool {
        self.full.get()
    }

    /// Adds the property `index` slots into the storage of `object` with `value`, if the cache has
    /// the transition for the object's shape and its prototype chain is still valid.
    #[inline]
    pub(crate) fn add(
        &self,
        object: &JsObject,
        value: &JsValue,
        heap: &mut boa_heap::Heap,
    ) -> bool {
        if object.is_prototype_or_watched() {
            return false;
        }
        let Ok(entries) = self.entries.try_borrow() else {
            return false;
        };
        if entries.is_empty() || !has_ordinary_property_methods(object.vtable()) {
            return false;
        }
        let Ok(mut object) = object.try_borrow_mut() else {
            return false;
        };
        if !object.extensible() {
            return false;
        }
        let cur_shape = object.shape();
        let Some(entry) = entries.iter().find(|entry| entry.from.points_to(cur_shape)) else {
            return false;
        };
        if object.properties().slot_count() != entry.index as usize {
            return false;
        }
        if let Some(ref validity) = entry.proto_validity
            && !validity.is_valid()
        {
            return false;
        }
        let Some(to_cell) = entry.to.upgrade_cell() else {
            return false;
        };
        drop(entries);
        object
            .properties_mut()
            .push_shared_slot_in(to_cell, value.clone(), heap);
        true
    }

    /// Prepares an [`AddEntry`] without holding any cache borrow across `ValidityCell` allocation.
    pub(crate) fn prepare_record(
        from: &Shape,
        key: &PropertyKey,
        object: &JsObject,
        heap: &mut boa_heap::Heap,
    ) -> Option<AddEntry> {
        let from_view = from.as_view();
        if !from_view.is_shared()
            || from_view.is_prototype_or_watched()
            || object.is_prototype_or_watched()
        {
            return None;
        }
        let (to_cell, index, direct_proto) = {
            let borrowed = object.try_borrow().ok()?;
            let to = borrowed.shape();
            if !to.is_shared() || to.is_prototype_or_watched() {
                return None;
            }
            let Slot { index, attributes } = to.lookup(key)?;
            if attributes.is_accessor_descriptor()
                || index as usize + 1 != borrowed.properties().slot_count()
            {
                return None;
            }
            let direct_proto = to.prototype_ptr();
            if let Some(proto_cell) = direct_proto
                && !prototype_chain_is_ordinary(proto_cell)
            {
                return None;
            }
            (to.cell_ptr(), index, direct_proto)
        };

        let Some(proto_cell) = direct_proto else {
            return Some(AddEntry {
                from: from.into(),
                to: ShapeView::from_cell(to_cell).into(),
                proto_validity: None,
                index,
            });
        };

        let from_root = TempRoot::new(from_view.cell_ptr());
        let to_root = TempRoot::new(to_cell);
        let proto_root = TempRoot::new(proto_cell);
        let validity_cell = ensure_valid_cell(proto_root.cell_ptr(), heap);
        Some(AddEntry {
            from: ShapeView::from_cell(from_root.cell_ptr()).into(),
            to: ShapeView::from_cell(to_root.cell_ptr()).into(),
            proto_validity: Some(WeakValidityCell::from_cell_ptr(validity_cell)),
            index,
        })
    }

    /// Inserts a prepared [`AddEntry`] into the cache, replacing stale entries for the same `from`.
    pub(crate) fn push_entry(&self, entry: AddEntry) {
        if self.full.get() {
            return;
        }
        let Some(from_cell) = entry.from.upgrade_cell() else {
            return;
        };
        let from_view = ShapeView::from_cell(from_cell);
        let mut entries = self.entries.borrow_mut();
        entries.retain(|existing| !existing.from.points_to(from_view));
        if entries.len() == CAPACITY {
            entries.retain(|existing| {
                existing.from.is_alive()
                    && existing.to.is_alive()
                    && existing
                        .proto_validity
                        .as_ref()
                        .is_none_or(WeakValidityCell::is_valid)
            });
        }
        if entries.len() == CAPACITY {
            self.full.set(true);
            entries.clear();
            return;
        }
        entries.push(entry);
    }
}
