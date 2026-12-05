use arrayvec::ArrayVec;
use itertools::Itertools;
use std::{cell::Cell, fmt};

use boa_heap::{CellPtr, Trace, WeakSlot, weak_slot_ref};

use crate::{
    Context, JsObject, JsString, JsValue,
    heap::HeapRefCell,
    object::{
        ErasedObjectData, PropertiesView, cell_try_borrow, cell_vtable,
        prototype::{WeakValidityCell, ensure_valid_cell},
        shape::{
            ShapeView, WeakShape,
            slot::{Slot, SlotAttributes},
            v2::TempRoot,
        },
    },
    property::PropertyKey,
};

mod add;
#[cfg(test)]
mod tests;

pub(crate) use add::{AddCache, has_ordinary_property_methods};

pub(crate) const PIC_CAPACITY: usize = 4;
const MAX_PROTO_CHAIN_DEPTH: usize = 1024;

/// A cached shape-to-slot mapping for a polymorphic inline cache.
///
/// Prototype hits validate in two comparisons: receiver shape match + direct prototype
/// [`WeakValidityCell`] validity, supporting arbitrary prototype chain depth.
#[derive(Debug)]
pub(crate) struct CacheEntry {
    /// Weak reference to the receiver's shape.
    pub(crate) shape: WeakShape,
    /// Holder object that owns the property on a prototype hit (`None` for own properties).
    pub(crate) holder: Option<WeakSlot>,
    /// Validity cell on the receiver's direct prototype (`None` for own properties).
    pub(crate) proto_validity: Option<WeakValidityCell>,
    pub(crate) slot: Slot,
}

impl Clone for CacheEntry {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            shape: self.shape.clone(),
            holder: self.holder.as_ref().map(|h| WeakSlot::new(h.get())),
            proto_validity: self.proto_validity.clone(),
            slot: self.slot,
        }
    }
}

impl Trace for CacheEntry {
    #[inline]
    fn trace(&self, visitor: &mut boa_heap::Visitor) {
        visitor.note_weak_container();
        self.shape.trace(visitor);
        if let Some(ref holder) = self.holder {
            visitor.visit_weak_slot(weak_slot_ref(holder));
        }
        self.proto_validity.trace(visitor);
    }
}

/// What reading a cache entry for a receiver found.
enum Read {
    /// The slot's value.
    Value(JsValue),
    /// The prototype chain validity cell was invalidated or holder died: the entry is stale.
    Stale,
    /// The storage cannot be read (borrowed, or out of range): a miss that leaves the entry alone.
    Unreadable,
}

impl CacheEntry {
    /// Reads the entry's slot for a receiver of `shape` whose own properties are `receiver`.
    #[inline]
    fn read(&self, shape: ShapeView<'_>, receiver: PropertiesView<'_>, for_set: bool) -> Read {
        let accessor = self.slot.attributes.is_accessor_descriptor();
        let Some(validity) = &self.proto_validity else {
            if for_set && !accessor {
                if shape.is_prototype_or_watched() {
                    return Read::Stale;
                }
                return if receiver.has_live_slot(self.slot.index) {
                    Read::Value(JsValue::undefined())
                } else {
                    Read::Unreadable
                };
            }
            return if receiver.has_live_slot(self.slot.index) {
                Read::Value(receiver.get_slot_for_ic(self.slot, for_set))
            } else {
                Read::Unreadable
            };
        };

        // Second comparison: O(1) validity check on the receiver's direct prototype.
        if !validity.is_valid() {
            return Read::Stale;
        }
        let Some(holder_cell) = self.holder.as_ref().and_then(WeakSlot::get) else {
            return Read::Stale;
        };
        let Ok(holder) = cell_try_borrow::<ErasedObjectData>(holder_cell) else {
            return Read::Unreadable;
        };
        let props = holder.properties();
        if props.has_live_slot(self.slot.index) {
            Read::Value(props.get_slot_for_ic(self.slot, for_set))
        } else {
            Read::Unreadable
        }
    }
}

/// An inline cache entry for a property access.
#[derive(Clone, Debug)]
pub(crate) struct InlineCache {
    /// The property that is accessed.
    pub(crate) name: JsString,

    /// Multiple cached shape-to-slot entries.
    pub(crate) entries: HeapRefCell<ArrayVec<CacheEntry, PIC_CAPACITY>>,

    /// Whether this access site has seen too many shapes and should no longer be cached.
    pub(crate) megamorphic: Cell<bool>,

    /// The properties this site has created, for a set.
    pub(crate) adds: AddCache,
}

impl Trace for InlineCache {
    #[inline]
    fn trace(&self, visitor: &mut boa_heap::Visitor) {
        visitor.note_weak_container();
        self.name.trace(visitor);
        self.entries.trace(visitor);
        self.adds.trace(visitor);
    }
}

impl fmt::Display for InlineCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "(name:{} entries:", self.name.display_escaped())?;

        if self.megamorphic.get() {
            return write!(f, "(megamorphic))");
        }

        let entries = self.entries.borrow();
        let entries = entries.iter().map(|e| e.shape.to_addr_usize()).format(", ");

        write!(f, "({entries:#x}))")
    }
}

#[inline]
fn slot_descriptor_attrs(slot: Slot) -> SlotAttributes {
    slot.attributes & !SlotAttributes::INLINE_CACHE_BITS
}

/// Resolves the holder along an ordinary prototype chain of arbitrary depth and verifies `slot`.
fn resolve_prototype_holder(
    direct_proto: CellPtr,
    key: &PropertyKey,
    slot: Slot,
) -> Option<CellPtr> {
    let mut current = Some(direct_proto);
    for _ in 0..MAX_PROTO_CHAIN_DEPTH {
        let proto_cell = current?;
        if !has_ordinary_property_methods(cell_vtable(proto_cell)) {
            return None;
        }
        let proto = cell_try_borrow::<ErasedObjectData>(proto_cell).ok()?;
        let proto_shape = proto.shape();
        if let Some(found) = proto_shape.lookup(key) {
            let matches = found.index == slot.index
                && slot_descriptor_attrs(found) == slot_descriptor_attrs(slot);
            return matches.then_some(proto_cell);
        }
        current = proto_shape.prototype_ptr();
    }
    None
}

impl InlineCache {
    pub(crate) fn new(name: JsString) -> Self {
        Self {
            name,
            entries: HeapRefCell::new(ArrayVec::new()),
            megamorphic: Cell::new(false),
            adds: AddCache::default(),
        }
    }

    /// Records `slot` for `object` into the current frame's IC at `ic_idx` without holding any
    /// object or cache borrow across `ValidityCell` allocation.
    pub(crate) fn record_in_frame(
        ic_idx: usize,
        object: &JsObject,
        slot: Slot,
        for_set: bool,
        context: &mut Context,
    ) {
        if context.vm.frame().code_block.ic[ic_idx].megamorphic.get() {
            return;
        }
        let name = context.vm.frame().code_block.ic[ic_idx].name.clone();
        let shape_cell = object.borrow().shape().cell_ptr();
        if let Some(entry) =
            Self::prepare_entry(&name, shape_cell, slot, for_set, &mut context.heap)
        {
            context.vm.frame().code_block.ic[ic_idx].push_entry(entry);
        }
    }

    /// Builds a [`CacheEntry`] for `shape_cell` and `slot` without holding any cache borrow
    /// across potential heap allocation of a prototype [`ValidityCell`](crate::object::prototype::ValidityCell).
    pub(crate) fn prepare_entry(
        name: &JsString,
        shape_cell: CellPtr,
        slot: Slot,
        for_set: bool,
        heap: &mut boa_heap::Heap,
    ) -> Option<CacheEntry> {
        let shape = ShapeView::from_cell(shape_cell);
        let accessor = slot.attributes.is_accessor_descriptor();
        let in_proto = slot.attributes.contains(SlotAttributes::PROTOTYPE);

        // Never cache direct data writes to prototype or watched objects, nor prototype data slots.
        if for_set && !accessor && (in_proto || shape.is_prototype_or_watched()) {
            return None;
        }

        let key = PropertyKey::from(name.clone());
        if !in_proto {
            let current = shape.lookup(&key)?;
            let matches = current.index == slot.index
                && slot_descriptor_attrs(current) == slot_descriptor_attrs(slot);
            return matches.then(|| CacheEntry {
                shape: shape.into(),
                holder: None,
                proto_validity: None,
                slot,
            });
        }

        // Dictionary receivers can gain own properties in place without changing shape.
        if shape.is_unique() {
            return None;
        }
        let direct_proto = shape.prototype_ptr()?;
        let holder_cell = resolve_prototype_holder(direct_proto, &key, slot)?;

        let shape_root = TempRoot::new(shape_cell);
        let proto_root = TempRoot::new(direct_proto);
        let holder_root = TempRoot::new(holder_cell);
        let validity_cell = ensure_valid_cell(proto_root.cell_ptr(), heap);
        Some(CacheEntry {
            shape: ShapeView::from_cell(shape_root.cell_ptr()).into(),
            holder: Some(WeakSlot::new(Some(holder_root.cell_ptr()))),
            proto_validity: Some(WeakValidityCell::from_cell_ptr(validity_cell)),
            slot,
        })
    }

    /// Inserts a pre-built [`CacheEntry`] into this polymorphic cache.
    pub(crate) fn push_entry(&self, entry: CacheEntry) {
        if self.megamorphic.get() {
            return;
        }
        let mut entries = self.entries.borrow_mut();
        if let Err(err) = entries.try_push(entry) {
            let entry = err.element();
            entries.retain(|e| {
                e.shape.is_alive()
                    && e.proto_validity
                        .as_ref()
                        .is_none_or(WeakValidityCell::is_valid)
            });
            if entries.try_push(entry).is_err() {
                self.megamorphic.set(true);
                entries.clear();
            }
        }
    }

    /// The cached slot for `shape` and its value (see [`CacheEntry::read`]), if the cache has
    /// it, leaving the cache as it is: compiled code's fast path, which falls back to the
    /// interpreter (and [`Self::get`]) on a miss.
    #[cfg(feature = "jit")]
    pub(crate) fn slot_for(
        &self,
        shape: ShapeView<'_>,
        receiver: PropertiesView<'_>,
        for_set: bool,
    ) -> Option<(Slot, JsValue)> {
        if self.megamorphic.get() {
            return None;
        }
        let entries = self.entries.try_borrow().ok()?;
        let entry = entries.iter().find(|entry| entry.shape.points_to(shape))?;
        match entry.read(shape, receiver, for_set) {
            Read::Value(value) => Some((entry.slot, value)),
            Read::Stale | Read::Unreadable => None,
        }
    }

    /// Returns the cached slot for `shape` and its value (see [`CacheEntry::read`]), if the
    /// cache has an entry for the shape that still holds.
    ///
    /// Opportunistically cleans up stale weak shape references on a miss, and the entry of a
    /// prototype that has changed, which the access then records again.
    pub(crate) fn get(
        &self,
        shape: ShapeView<'_>,
        receiver: PropertiesView<'_>,
        for_set: bool,
    ) -> Option<(Slot, JsValue)> {
        if self.megamorphic.get() {
            return None;
        }

        let mut entries = self.entries.borrow_mut();
        let Some(i) = entries
            .iter()
            .position(|entry| entry.shape.points_to(shape))
        else {
            entries.retain(|entry| entry.shape.is_alive());
            return None;
        };
        match entries[i].read(shape, receiver, for_set) {
            Read::Value(value) => Some((entries[i].slot, value)),
            Read::Unreadable => None,
            Read::Stale => {
                entries.swap_remove(i);
                None
            }
        }
    }
}
