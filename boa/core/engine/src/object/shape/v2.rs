//! One-word heap-allocated [`ShapeCell`], prefix-shared [`DescriptorArrayData`], and weak
//! transition table for JIT v2 objects (`docs/jit-v2/02-objects.md`).
//!
//! `ShapeCell` stores a static [`CellHeader`] at `+0` and `instance_kind: &'static CellKind` at
//! `+8` (`SHAPE_INSTANCE_KIND_OFFSET`), matching `boa_heap`'s `HEAP_SHAPE_BIT` protocol.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]
// J3-A1 foundation module wired into engine objects in J3-A2/J3-B.
#![allow(dead_code)]

use core::any::TypeId;
use core::cell::{Cell, RefCell};
use core::mem::{align_of, offset_of, size_of};
use core::sync::atomic::{AtomicU32, Ordering};
use std::collections::HashMap;

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, HeapCell, RawGlobalSlot,
    RawValue, SHAPE_INSTANCE_KIND_OFFSET, SizeRule, Trace, Visitor, WeakSlot, cell_prefix_ref,
    cell_ptr_from_raw_value, drop_raw_global, managed_payload_ref, mark_dirty_cell,
    raw_global_cell_ptr, raw_global_from_cell, raw_value_slot_ref, weak_slot_ref,
};
use boa_jit_abi::{ElementsKind, InstanceType, ShapeFlags};

use crate::property::{Attribute, PropertyKey};

const LINEAR_LOOKUP_LIMIT: usize = 8;
const INITIAL_SLACK_COUNT: u8 = 7;

static NEXT_SHAPE_ID: AtomicU32 = AtomicU32::new(1);

/// Physical storage location of a named property described by a [`ShapeCell`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SlotLocation {
    InObject(u16),
    OutOfObject(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PropertyKind {
    Data,
    Accessor,
}

impl PropertyKind {
    const fn slot_width(self) -> u32 {
        match self {
            Self::Data => 1,
            Self::Accessor => 2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FieldRepr {
    None,
    Int32,
    Number,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Constness {
    Const,
    Mutable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PropertyDetails {
    pub(crate) location: SlotLocation,
    pub(crate) attributes: Attribute,
    pub(crate) kind: PropertyKind,
    pub(crate) repr: FieldRepr,
    pub(crate) constness: Constness,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DescriptorEntry {
    pub(crate) key: PropertyKey,
    pub(crate) details: PropertyDetails,
}

/// Prefix-shared property descriptor table (`<= 8` linear scan, `> 8` lazy hash index).
#[derive(Debug, Default)]
pub(crate) struct DescriptorArrayData {
    entries: RefCell<Vec<DescriptorEntry>>,
    index: RefCell<Option<HashMap<PropertyKey, u32>>>,
}

impl Trace for DescriptorArrayData {
    fn trace(&self, _visitor: &mut Visitor) {}
}

impl DescriptorArrayData {
    fn alloc_in(entries: Vec<DescriptorEntry>, heap: &mut Heap) -> CellPtr {
        heap.alloc_managed_raw(Self {
            entries: RefCell::new(entries),
            index: RefCell::new(None),
        })
    }

    fn lookup(&self, key: &PropertyKey, count: u32) -> Option<PropertyDetails> {
        let limit = count as usize;
        let entries = self.entries.borrow();
        debug_assert!(limit <= entries.len());
        if limit <= LINEAR_LOOKUP_LIMIT {
            return entries[..limit]
                .iter()
                .find(|entry| &entry.key == key)
                .map(|entry| entry.details);
        }
        let mut index_opt = self.index.borrow_mut();
        let index = index_opt.get_or_insert_with(|| {
            entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| u32::try_from(i).ok().map(|idx| (e.key.clone(), idx)))
                .collect()
        });
        let &found = index.get(key)?;
        (found < count).then(|| entries[found as usize].details)
    }

    fn try_append_shared(&self, expected_len: u32, entry: &DescriptorEntry) -> bool {
        let mut entries = self.entries.borrow_mut();
        if entries.len() != expected_len as usize {
            return false;
        }
        entries.push(entry.clone());
        if let Some(ref mut index) = *self.index.borrow_mut() {
            index.insert(entry.key.clone(), expected_len);
        }
        true
    }

    fn next_slot_location(&self, count: u32, inobj_cap: u16, kind: PropertyKind) -> SlotLocation {
        let entries = self.entries.borrow();
        let (mut in_used, mut out_used) = (0u32, 0u32);
        for entry in &entries[..count as usize] {
            let w = entry.details.kind.slot_width();
            match entry.details.location {
                SlotLocation::InObject(idx) => in_used = in_used.max(u32::from(idx) + w),
                SlotLocation::OutOfObject(idx) => out_used = out_used.max(idx + w),
            }
        }
        if in_used + kind.slot_width() <= u32::from(inobj_cap) {
            SlotLocation::InObject(u16::try_from(in_used).expect("in-object slot fits in u16"))
        } else {
            SlotLocation::OutOfObject(out_used)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TransitionKey {
    AddProperty(PropertyKey, Attribute, PropertyKind),
    ChangeAttributes(PropertyKey, Attribute, PropertyKind),
    ElementsKind(ElementsKind),
}

#[derive(Debug)]
enum TransitionsStore {
    Single(TransitionKey, WeakSlot),
    Table(HashMap<TransitionKey, WeakSlot>),
}

#[derive(Debug)]
struct TransitionsData(RefCell<TransitionsStore>);

impl Trace for TransitionsData {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.note_weak_container();
        match &*self.0.borrow() {
            TransitionsStore::Single(_, target) => visitor.visit_weak_slot(weak_slot_ref(target)),
            TransitionsStore::Table(map) => {
                for slot in map.values() {
                    visitor.visit_weak_slot(weak_slot_ref(slot));
                }
            }
        }
    }
}

impl TransitionsData {
    fn alloc_single_in(key: TransitionKey, target: CellPtr, heap: &mut Heap) -> CellPtr {
        heap.alloc_managed_raw(Self(RefCell::new(TransitionsStore::Single(
            key,
            WeakSlot::new(Some(target)),
        ))))
    }

    fn lookup(&self, key: &TransitionKey) -> Option<CellPtr> {
        match &*self.0.borrow() {
            TransitionsStore::Single(k, target) => (k == key).then(|| target.get())?,
            TransitionsStore::Table(map) => map.get(key).and_then(WeakSlot::get),
        }
    }

    fn insert(&self, key: TransitionKey, target: CellPtr) {
        let mut store = self.0.borrow_mut();
        match &mut *store {
            TransitionsStore::Single(prev_key, prev_target) => {
                if *prev_key == key || prev_target.get().is_none() {
                    *prev_key = key;
                    prev_target.set(Some(target));
                    return;
                }
                let mut map = HashMap::with_capacity(4);
                let old_key = core::mem::replace(prev_key, key.clone());
                if let Some(prev) = prev_target.get() {
                    map.insert(old_key, WeakSlot::new(Some(prev)));
                }
                map.insert(key, WeakSlot::new(Some(target)));
                *store = TransitionsStore::Table(map);
            }
            TransitionsStore::Table(map) => {
                map.insert(key, WeakSlot::new(Some(target)));
            }
        }
    }
}

struct TempRoot(RawGlobalSlot);

impl TempRoot {
    fn new(cell: CellPtr) -> Self {
        Self(raw_global_from_cell(cell))
    }

    fn cell_ptr(&self) -> CellPtr {
        raw_global_cell_ptr(self.0).expect("TempRoot cell must remain live")
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = drop_raw_global(self.0);
    }
}

/// One-word heap-allocated shape descriptor referenced directly from JS objects' `+0` header word.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ShapeCell {
    pub(crate) header: CellHeader,
    pub(crate) instance_kind: &'static CellKind,
    pub(crate) prototype: Cell<RawValue>,
    pub(crate) parent: Cell<RawValue>,
    pub(crate) descriptors: Cell<RawValue>,
    pub(crate) transitions: Cell<RawValue>,
    pub(crate) flags: Cell<ShapeFlags>,
    pub(crate) property_count: u32,
    pub(crate) id: u32,
    pub(crate) inobject_start: u16,
    pub(crate) inobject_capacity: Cell<u16>,
    pub(crate) instance_words: Cell<u16>,
    pub(crate) instance_type: InstanceType,
    pub(crate) elements_kind: ElementsKind,
    pub(crate) construction_counter: Cell<u8>,
}

const _: () = {
    assert!(offset_of!(ShapeCell, header) == 0);
    assert!(offset_of!(ShapeCell, instance_kind) == SHAPE_INSTANCE_KIND_OFFSET);
    assert!(align_of::<ShapeCell>() == CELL_ALIGN);
    assert!(size_of::<ShapeCell>().is_multiple_of(CELL_ALIGN));
};

impl HeapCell for ShapeCell {
    fn cell_header(&self) -> CellHeader {
        self.header
    }
}

fn trace_shape_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by GC on a live, initialized `ShapeCell`.
    let shape = unsafe { cell_prefix_ref::<ShapeCell>(cell.cell_ptr()) };
    visitor.visit_raw_value_slot(raw_value_slot_ref(&shape.prototype));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&shape.parent));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&shape.descriptors));
    visitor.visit_raw_value_slot(raw_value_slot_ref(&shape.transitions));
}

static SHAPE_CELL_KIND: CellKind = CellKind {
    name: "ShapeCell",
    size: SizeRule::Fixed(size_of::<ShapeCell>()),
    trace: trace_shape_cell,
    finalize: None,
    type_id: TypeId::of::<ShapeCell>,
};

static SHAPE_CELL_SHAPE: CellShape = CellShape {
    kind: &SHAPE_CELL_KIND,
};

fn raw_from_opt_cell(cell: Option<CellPtr>) -> RawValue {
    cell.map_or(RawValue::NULL, |p| {
        p.to_raw_value().expect("live cell fits in 48-bit RawValue")
    })
}

fn borrow_descriptors<'a>(cell: CellPtr) -> &'a DescriptorArrayData {
    // SAFETY: `cell` is a live `ManagedCell<DescriptorArrayData>` while no GC runs.
    unsafe { managed_payload_ref::<DescriptorArrayData>(cell) }
}

fn borrow_transitions<'a>(cell: CellPtr) -> &'a TransitionsData {
    // SAFETY: `cell` is a live `ManagedCell<TransitionsData>` while no GC runs.
    unsafe { managed_payload_ref::<TransitionsData>(cell) }
}

impl ShapeCell {
    /// Borrows a live, non-forwarded [`ShapeCell`] from its [`CellPtr`].
    ///
    /// # Safety
    /// Caller guarantees `cell` is a live, non-forwarded `ShapeCell` and no GC runs during `'a`.
    #[inline]
    #[must_use]
    pub(crate) unsafe fn from_cell<'a>(cell: CellPtr) -> &'a Self {
        // SAFETY: Forwarded from caller; `cell_prefix_ref` validates header, alignment, and size.
        unsafe { cell_prefix_ref::<Self>(cell) }
    }

    #[must_use]
    pub(crate) fn root_in(
        instance_kind: &'static CellKind,
        instance_type: InstanceType,
        elements_kind: ElementsKind,
        inobject_start: u16,
        inobject_capacity: u16,
        prototype: Option<CellPtr>,
        heap: &mut Heap,
    ) -> CellPtr {
        let proto_root = prototype.map(TempRoot::new);
        let desc_root = TempRoot::new(DescriptorArrayData::alloc_in(Vec::new(), heap));
        let instance_words = inobject_start
            .checked_add(inobject_capacity)
            .expect("ShapeCell instance_words overflow");
        heap.alloc_fixed(
            &SHAPE_CELL_SHAPE,
            Self {
                header: CellHeader::new(&SHAPE_CELL_SHAPE),
                instance_kind,
                prototype: Cell::new(raw_from_opt_cell(
                    proto_root.as_ref().map(TempRoot::cell_ptr),
                )),
                parent: Cell::new(RawValue::NULL),
                descriptors: Cell::new(raw_from_opt_cell(Some(desc_root.cell_ptr()))),
                transitions: Cell::new(RawValue::NULL),
                flags: Cell::new(ShapeFlags::STABLE),
                property_count: 0,
                id: NEXT_SHAPE_ID.fetch_add(1, Ordering::Relaxed),
                inobject_start,
                inobject_capacity: Cell::new(inobject_capacity),
                instance_words: Cell::new(instance_words),
                instance_type,
                elements_kind,
                construction_counter: Cell::new(INITIAL_SLACK_COUNT),
            },
        )
    }

    #[inline]
    #[must_use]
    pub(crate) fn instance_byte_size(&self) -> usize {
        usize::from(self.instance_words.get()) * CELL_ALIGN
    }

    #[must_use]
    pub(crate) fn lookup(&self, key: &PropertyKey) -> Option<PropertyDetails> {
        if self.property_count == 0 {
            return None;
        }
        let desc_ptr = cell_ptr_from_raw_value(self.descriptors.get())?;
        borrow_descriptors(desc_ptr).lookup(key, self.property_count)
    }

    #[inline]
    #[must_use]
    pub(crate) fn descriptors_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.descriptors.get())
    }

    fn lookup_transition(&self, key: &TransitionKey) -> Option<CellPtr> {
        borrow_transitions(cell_ptr_from_raw_value(self.transitions.get())?).lookup(key)
    }

    #[must_use]
    pub(crate) fn transition_add_property_in(
        shape: CellPtr,
        key: PropertyKey,
        attributes: Attribute,
        kind: PropertyKind,
        heap: &mut Heap,
    ) -> CellPtr {
        let trans_key = TransitionKey::AddProperty(key.clone(), attributes, kind);
        // SAFETY: `shape` is a live `ShapeCell` and no GC occurs during lookup.
        let p = unsafe { Self::from_cell(shape) };
        if let Some(hit) = p.lookup_transition(&trans_key) {
            return hit;
        }
        let count = p.property_count;
        let desc = borrow_descriptors(p.descriptors_ptr().expect("ShapeCell descriptors"));
        let entry = DescriptorEntry {
            key,
            details: PropertyDetails {
                location: desc.next_slot_location(count, p.inobject_capacity.get(), kind),
                attributes,
                kind,
                repr: FieldRepr::None,
                constness: Constness::Const,
            },
        };
        let parent_root = TempRoot::new(shape);
        let desc_root = if desc.try_append_shared(count, &entry) {
            None
        } else {
            let mut cloned = desc.entries.borrow()[..count as usize].to_vec();
            cloned.push(entry);
            Some(TempRoot::new(DescriptorArrayData::alloc_in(cloned, heap)))
        };
        Self::finish_transition_in(
            &parent_root,
            desc_root.as_ref(),
            count + 1,
            None,
            trans_key,
            heap,
        )
    }

    #[must_use]
    pub(crate) fn transition_change_attributes_in(
        shape: CellPtr,
        key: &PropertyKey,
        attributes: Attribute,
        kind: PropertyKind,
        heap: &mut Heap,
    ) -> CellPtr {
        let trans_key = TransitionKey::ChangeAttributes(key.clone(), attributes, kind);
        // SAFETY: `shape` is a live `ShapeCell` and no GC occurs during lookup.
        let p = unsafe { Self::from_cell(shape) };
        if let Some(hit) = p.lookup_transition(&trans_key) {
            return hit;
        }
        let count = p.property_count;
        let desc = borrow_descriptors(p.descriptors_ptr().expect("ShapeCell descriptors"));
        let mut cloned = desc.entries.borrow()[..count as usize].to_vec();
        let target = cloned
            .iter_mut()
            .find(|entry| &entry.key == key)
            .expect("transition_change_attributes_in requires an existing key");
        (target.details.attributes, target.details.kind) = (attributes, kind);
        let parent_root = TempRoot::new(shape);
        let desc_root = TempRoot::new(DescriptorArrayData::alloc_in(cloned, heap));
        Self::finish_transition_in(&parent_root, Some(&desc_root), count, None, trans_key, heap)
    }

    #[must_use]
    pub(crate) fn transition_elements_kind_in(
        shape: CellPtr,
        elements_kind: ElementsKind,
        heap: &mut Heap,
    ) -> CellPtr {
        let trans_key = TransitionKey::ElementsKind(elements_kind);
        // SAFETY: `shape` is a live `ShapeCell` and no GC occurs during lookup.
        let p = unsafe { Self::from_cell(shape) };
        if p.elements_kind == elements_kind {
            return shape;
        }
        if let Some(hit) = p.lookup_transition(&trans_key) {
            return hit;
        }
        let count = p.property_count;
        let parent_root = TempRoot::new(shape);
        Self::finish_transition_in(
            &parent_root,
            None,
            count,
            Some(elements_kind),
            trans_key,
            heap,
        )
    }

    fn finish_transition_in(
        parent_root: &TempRoot,
        new_desc: Option<&TempRoot>,
        property_count: u32,
        new_elements_kind: Option<ElementsKind>,
        trans_key: TransitionKey,
        heap: &mut Heap,
    ) -> CellPtr {
        let parent_ptr = parent_root.cell_ptr();
        // SAFETY: `parent_root` keeps the parent `ShapeCell` live across allocations.
        let p = unsafe { Self::from_cell(parent_ptr) };
        let desc_raw = new_desc.map_or_else(
            || p.descriptors.get(),
            |r| raw_from_opt_cell(Some(r.cell_ptr())),
        );
        let child = heap.alloc_fixed(
            &SHAPE_CELL_SHAPE,
            Self {
                header: CellHeader::new(&SHAPE_CELL_SHAPE),
                instance_kind: p.instance_kind,
                prototype: Cell::new(p.prototype.get()),
                parent: Cell::new(raw_from_opt_cell(Some(parent_ptr))),
                descriptors: Cell::new(desc_raw),
                transitions: Cell::new(RawValue::NULL),
                flags: Cell::new(p.flags.get().union(ShapeFlags::STABLE)),
                property_count,
                id: NEXT_SHAPE_ID.fetch_add(1, Ordering::Relaxed),
                inobject_start: p.inobject_start,
                inobject_capacity: Cell::new(p.inobject_capacity.get()),
                instance_words: Cell::new(p.instance_words.get()),
                instance_type: p.instance_type,
                elements_kind: new_elements_kind.unwrap_or(p.elements_kind),
                construction_counter: Cell::new(0),
            },
        );
        let child_root = TempRoot::new(child);
        Self::record_transition(parent_root, &child_root, trans_key, heap);
        child_root.cell_ptr()
    }

    fn record_transition(
        parent_root: &TempRoot,
        child_root: &TempRoot,
        trans_key: TransitionKey,
        heap: &mut Heap,
    ) {
        let parent_ptr = parent_root.cell_ptr();
        // SAFETY: `parent_root` keeps the parent `ShapeCell` live and non-forwarded.
        let parent = unsafe { Self::from_cell(parent_ptr) };
        parent
            .flags
            .set(parent.flags.get().difference(ShapeFlags::STABLE));
        if let Some(trans_ptr) = cell_ptr_from_raw_value(parent.transitions.get()) {
            borrow_transitions(trans_ptr).insert(trans_key, child_root.cell_ptr());
            return;
        }
        let trans_cell = TransitionsData::alloc_single_in(trans_key, child_root.cell_ptr(), heap);
        let live_parent = parent_root.cell_ptr();
        // SAFETY: `parent_root` tracks the relocated parent `ShapeCell` after allocation.
        unsafe { Self::from_cell(live_parent) }
            .transitions
            .set(raw_from_opt_cell(Some(trans_cell)));
        mark_dirty_cell(live_parent);
    }
}

#[cfg(test)]
mod tests {
    use core::slice;

    use boa_heap::{
        CellKind, CellPtr, CellRef, Heap, SizeRule, Trace, Visitor, cell_ptr_from_raw_value,
        raw_value_slot_ref, untyped_cell_type_id,
    };
    use boa_jit_abi::{ElementsKind, INOBJECT_SLOTS_OFFSET, InstanceType, ObjectFlags};

    use super::*;
    use crate::heap::TracedValue;
    use crate::object::header::ObjectHeader;
    use crate::object::slots::SlotArray;
    use crate::{Context, JsBigInt, JsString, js_string};

    const INOBJ_START_WORDS: u16 = 4;
    const INOBJ_SLOTS: u16 = 4;

    fn ordinary_v2_size(cell: CellRef<'_>) -> usize {
        let shape = cell.heap_shape().expect("heap shape");
        // SAFETY: `shape` is a live (or evacuated) `ShapeCell`.
        unsafe { ShapeCell::from_cell(shape) }.instance_byte_size()
    }

    unsafe fn inobject_slots<'a>(cell: CellPtr, count: usize) -> &'a [TracedValue] {
        // SAFETY: `cell` holds `count` initialized `TracedValue` slots at 8-byte-aligned offset 32.
        #[allow(clippy::cast_ptr_alignment)]
        unsafe {
            slice::from_raw_parts(
                cell.as_ptr()
                    .add(INOBJECT_SLOTS_OFFSET)
                    .cast::<TracedValue>(),
                count,
            )
        }
    }

    fn ordinary_v2_trace(cell: CellRef<'_>, visitor: &mut Visitor) {
        let ptr = cell.cell_ptr();
        let shape = cell.heap_shape().expect("heap shape");
        // SAFETY: `ptr` and `shape` are live during STW GC trace.
        let cap = usize::from(
            unsafe { ShapeCell::from_cell(shape) }
                .inobject_capacity
                .get(),
        );
        // SAFETY: `ptr` begins with an initialized `ObjectHeader`.
        unsafe { ObjectHeader::from_cell(ptr) }.trace(visitor);
        // SAFETY: `ptr` holds `cap` initialized in-object slots at offset 32.
        for slot in unsafe { inobject_slots(ptr, cap) } {
            slot.trace(visitor);
        }
    }

    fn ordinary_v2_finalize(cell: CellRef<'_>) {
        let ptr = cell.cell_ptr();
        let shape = cell.heap_shape().expect("heap shape");
        // SAFETY: `shape` remains readable during finalization before sweep.
        let cap = usize::from(
            unsafe { ShapeCell::from_cell(shape) }
                .inobject_capacity
                .get(),
        );
        // SAFETY: Releases external RC leaves in `0..cap`.
        for slot in unsafe { inobject_slots(ptr, cap) } {
            slot.clear();
        }
    }

    static ORDINARY_V2_KIND: CellKind = CellKind {
        name: "TestOrdinaryObject64",
        size: SizeRule::Dynamic(ordinary_v2_size),
        trace: ordinary_v2_trace,
        finalize: Some(ordinary_v2_finalize),
        type_id: untyped_cell_type_id,
    };

    fn alloc_ordinary_64(shape: CellPtr, empty_slots: SlotArray, heap: &mut Heap) -> CellPtr {
        heap.alloc_heap_shaped_raw(shape, 64, |base| {
            // SAFETY: `base` is 8-byte aligned and writable for 64 bytes.
            #[allow(clippy::cast_ptr_alignment)]
            unsafe {
                ObjectHeader::init_fields_raw(
                    base,
                    empty_slots.to_raw_value(),
                    RawValue::NULL,
                    ObjectFlags::EMPTY,
                );
                let inobj = base.add(INOBJECT_SLOTS_OFFSET).cast::<TracedValue>();
                for i in 0..usize::from(INOBJ_SLOTS) {
                    inobj.add(i).write(TracedValue::undefined());
                }
            }
        })
    }

    fn set_named_property(
        obj_root: &Cell<RawValue>,
        key: &PropertyKey,
        val: TracedValue,
        heap: &mut Heap,
    ) -> PropertyDetails {
        let obj = cell_ptr_from_raw_value(obj_root.get()).expect("live obj");
        // SAFETY: `obj` is a live 64B `TestOrdinaryObject`.
        let shape_ptr = unsafe { ObjectHeader::from_cell(obj) }.shape_ptr();
        let new_shape = ShapeCell::transition_add_property_in(
            shape_ptr,
            key.clone(),
            Attribute::all(),
            PropertyKind::Data,
            heap,
        );
        let obj = cell_ptr_from_raw_value(obj_root.get()).expect("live obj");
        // SAFETY: `new_shape` and `obj` are live.
        let details = unsafe { ShapeCell::from_cell(new_shape) }
            .lookup(key)
            .expect("newly added key");
        // SAFETY: `obj` is live; `set_shape` triggers write barrier.
        let hdr = unsafe { ObjectHeader::from_cell(obj) };
        hdr.set_shape(obj, new_shape);
        match details.location {
            SlotLocation::InObject(idx) => {
                let is_obj = val.is_object();
                // SAFETY: `idx < INOBJ_SLOTS`.
                let slots = unsafe { inobject_slots(obj, usize::from(INOBJ_SLOTS)) };
                drop(slots[usize::from(idx)].replace(val));
                if is_obj {
                    mark_dirty_cell(obj);
                }
            }
            SlotLocation::OutOfObject(idx) => {
                let cur = SlotArray::from_raw_value(hdr.slots_raw()).expect("SlotArray");
                if idx >= cur.capacity() {
                    let grown = SlotArray::grow_in(cur, idx + 1, heap);
                    let live_obj = cell_ptr_from_raw_value(obj_root.get()).expect("obj");
                    // SAFETY: `live_obj` is live; `set_slots` triggers write barrier.
                    unsafe { ObjectHeader::from_cell(live_obj) }
                        .set_slots(live_obj, grown.to_raw_value());
                    grown.set(idx, val);
                } else {
                    cur.set(idx, val);
                }
            }
        }
        details
    }

    fn get_named_property(obj: CellPtr, key: &PropertyKey) -> Option<TracedValue> {
        // SAFETY: `obj` and its `ShapeCell` are live.
        let hdr = unsafe { ObjectHeader::from_cell(obj) };
        // SAFETY: `hdr.shape_ptr()` is a live `ShapeCell`.
        let details = unsafe { ShapeCell::from_cell(hdr.shape_ptr()) }.lookup(key)?;
        match details.location {
            SlotLocation::InObject(idx) => {
                // SAFETY: `idx < INOBJ_SLOTS`.
                let slots = unsafe { inobject_slots(obj, usize::from(INOBJ_SLOTS)) };
                Some(slots[usize::from(idx)].clone())
            }
            SlotLocation::OutOfObject(idx) => {
                Some(SlotArray::from_raw_value(hdr.slots_raw())?.get(idx))
            }
        }
    }

    fn run_moving_gc_rounds(
        context: &mut Context,
        obj1_slot: &Cell<RawValue>,
        obj2_slot: &Cell<RawValue>,
    ) {
        for round in 0..4u32 {
            let prev1 = cell_ptr_from_raw_value(obj1_slot.get()).expect("prev1");
            let prev2 = cell_ptr_from_raw_value(obj2_slot.get()).expect("prev2");
            // SAFETY: `prev1` is live before GC.
            let prev_shape = unsafe { ObjectHeader::from_cell(prev1) }.shape_ptr();
            let mut rv = Visitor::new();
            rv.visit_raw_value_slot(raw_value_slot_ref(obj1_slot));
            rv.visit_raw_value_slot(raw_value_slot_ref(obj2_slot));
            context.trace_heap_roots(&mut rv);
            if round % 2 == 0 {
                context.heap_mut().collect_minor_with_roots_visitor(&rv);
            } else {
                context.heap_mut().collect_with_roots_visitor(&rv);
                let now1 = cell_ptr_from_raw_value(obj1_slot.get()).expect("now1");
                let now2 = cell_ptr_from_raw_value(obj2_slot.get()).expect("now2");
                // SAFETY: `now1` is live right after full moving GC.
                let now_shape = unsafe { ObjectHeader::from_cell(now1) }.shape_ptr();
                assert_ne!(now1, prev1);
                assert_ne!(now2, prev2);
                assert_ne!(now_shape, prev_shape);
            }
            assert!(context.heap().verify_with_visitor(&rv).is_ok());
        }
    }

    fn verify_eight_properties_after_gc(
        context: &Context,
        obj1: CellPtr,
        obj2: CellPtr,
        keys: &[PropertyKey],
        str_val: &JsString,
        big_val: &JsBigInt,
    ) {
        // SAFETY: Both objects are live and share the exact same relocated `ShapeCell`.
        assert_eq!(
            unsafe { ObjectHeader::from_cell(obj1) }.shape_ptr(),
            unsafe { ObjectHeader::from_cell(obj2) }.shape_ptr()
        );
        assert_eq!(
            get_named_property(obj1, &keys[0]).and_then(|v| v.as_i32()),
            Some(10)
        );
        assert_eq!(
            get_named_property(obj1, &keys[1]).and_then(|v| v.as_f64()),
            Some(2.5)
        );
        assert_eq!(
            get_named_property(obj1, &keys[2]).and_then(|v| v.as_string()),
            Some(str_val.clone())
        );
        let child_in = get_named_property(obj1, &keys[3])
            .and_then(|v| v.as_cell_ptr())
            .expect("in");
        assert!(context.heap().is_live(child_in));
        assert_eq!(
            get_named_property(obj1, &keys[4]).and_then(|v| v.as_bool()),
            Some(true)
        );
        assert_eq!(
            get_named_property(obj1, &keys[5]).and_then(|v| v.as_bigint()),
            Some(big_val.clone())
        );
        let child_out = get_named_property(obj1, &keys[6])
            .and_then(|v| v.as_cell_ptr())
            .expect("out");
        assert!(context.heap().is_live(child_out));
        assert_eq!(
            get_named_property(obj1, &keys[7]).and_then(|v| v.as_i32()),
            Some(-77)
        );
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(
                get_named_property(obj2, key).and_then(|v| v.as_i32()),
                Some(i32::try_from(i).expect("i32"))
            );
        }
    }

    #[test]
    fn ordinary_object_64b_eight_properties_and_moving_generational_gc() {
        let mut context = Context::default();
        context.heap_mut().set_generational(true);
        context.heap_mut().set_move_all(true);
        context.heap_mut().set_verify_on_gc(true);

        let empty_slots = context.empty_slot_array;
        let root_shape = ShapeCell::root_in(
            &ORDINARY_V2_KIND,
            InstanceType::Ordinary,
            ElementsKind::Empty,
            INOBJ_START_WORDS,
            INOBJ_SLOTS,
            None,
            context.heap_mut(),
        );
        let obj1_slot = Cell::new(
            alloc_ordinary_64(root_shape, empty_slots, context.heap_mut())
                .to_raw_value()
                .expect("obj1"),
        );
        let obj2_slot = Cell::new(
            alloc_ordinary_64(root_shape, empty_slots, context.heap_mut())
                .to_raw_value()
                .expect("obj2"),
        );
        let child_in = context.heap_mut().alloc_managed_raw(111u64);
        let child_out_slot = Cell::new(
            context
                .heap_mut()
                .alloc_managed_raw(222u64)
                .to_raw_value()
                .expect("child_out"),
        );
        let keys: Vec<PropertyKey> = (0..8)
            .map(|i| PropertyKey::from(JsString::from(format!("prop_{i}"))))
            .collect();
        let str_val = js_string!("v2_shape_string_leaf_value");
        let big_val = JsBigInt::from(987_654_321_i64);

        let in_vals = [
            TracedValue::from_i32(10),
            TracedValue::from_f64(2.5),
            TracedValue::from_string(str_val.clone()),
            TracedValue::from_cell_ptr(child_in),
        ];
        for (i, val) in in_vals.into_iter().enumerate() {
            let d = set_named_property(&obj1_slot, &keys[i], val, context.heap_mut());
            assert_eq!(
                d.location,
                SlotLocation::InObject(u16::try_from(i).expect("u16"))
            );
        }

        let mut rv = Visitor::new();
        for s in [&obj1_slot, &obj2_slot, &child_out_slot] {
            rv.visit_raw_value_slot(raw_value_slot_ref(s));
        }
        context.trace_heap_roots(&mut rv);
        context.heap_mut().collect_minor_with_roots_visitor(&rv);
        let obj1_old = cell_ptr_from_raw_value(obj1_slot.get()).expect("obj1 old");
        assert!(context.heap().is_old(obj1_old));
        // SAFETY: `obj1_old` is live.
        assert_eq!(
            unsafe { ObjectHeader::from_cell(obj1_old) }.slots_ptr(),
            Some(empty_slots.cell_ptr())
        );

        let live_out = cell_ptr_from_raw_value(child_out_slot.get()).expect("child_out");
        let out_vals = [
            TracedValue::from_bool(true),
            TracedValue::from_bigint(big_val.clone()),
            TracedValue::from_cell_ptr(live_out),
            TracedValue::from_i32(-77),
        ];
        for (i, val) in out_vals.into_iter().enumerate() {
            let d = set_named_property(&obj1_slot, &keys[4 + i], val, context.heap_mut());
            assert_eq!(
                d.location,
                SlotLocation::OutOfObject(u32::try_from(i).expect("u32"))
            );
        }
        for (i, key) in keys.iter().enumerate() {
            let v = TracedValue::from_i32(i32::try_from(i).expect("i32"));
            let _ = set_named_property(&obj2_slot, key, v, context.heap_mut());
        }

        run_moving_gc_rounds(&mut context, &obj1_slot, &obj2_slot);
        let obj1_after = cell_ptr_from_raw_value(obj1_slot.get()).expect("obj1");
        let obj2_after = cell_ptr_from_raw_value(obj2_slot.get()).expect("obj2");
        verify_eight_properties_after_gc(
            &context, obj1_after, obj2_after, &keys, &str_val, &big_val,
        );
        context.collect_heap();
        assert!(context.verify_heap().is_ok());
    }

    #[test]
    fn shape_prefix_sharing_lazy_hash_transitions_and_weak_gc() {
        let mut heap = Heap::new();
        heap.set_generational(true);
        heap.set_move_all(true);
        heap.set_verify_on_gc(true);

        let root = ShapeCell::root_in(
            &ORDINARY_V2_KIND,
            InstanceType::Ordinary,
            ElementsKind::Empty,
            INOBJ_START_WORDS,
            INOBJ_SLOTS,
            None,
            &mut heap,
        );
        let keys: Vec<PropertyKey> = (0..12)
            .map(|i| PropertyKey::from(JsString::from(format!("k_{i}"))))
            .collect();
        let mut chain = vec![root];
        for key in &keys {
            let prev = *chain.last().expect("non-empty");
            chain.push(ShapeCell::transition_add_property_in(
                prev,
                key.clone(),
                Attribute::all(),
                PropertyKind::Data,
                &mut heap,
            ));
        }

        let (mid, tip) = (chain[4], chain[12]);
        // SAFETY: All shapes are live; linear chain shares one DescriptorArrayCell by prefix.
        let mid_desc = unsafe {
            let (m, t) = (ShapeCell::from_cell(mid), ShapeCell::from_cell(tip));
            assert_eq!(m.descriptors_ptr(), t.descriptors_ptr());
            for (i, key) in keys.iter().enumerate() {
                assert!(t.lookup(key).is_some());
                assert_eq!(m.lookup(key).is_some(), i < 4);
            }
            m.descriptors_ptr()
        };

        let branch_key = PropertyKey::from(js_string!("branch_only"));
        let branch = ShapeCell::transition_add_property_in(
            mid,
            branch_key.clone(),
            Attribute::all(),
            PropertyKind::Data,
            &mut heap,
        );
        // SAFETY: `branch` cloned the 4-entry prefix into a fresh DescriptorArrayCell.
        unsafe {
            let b = ShapeCell::from_cell(branch);
            assert_ne!(b.descriptors_ptr(), mid_desc);
            assert!(b.lookup(&branch_key).is_some() && b.lookup(&keys[4]).is_none());
        }

        let ro_k0 = ShapeCell::transition_change_attributes_in(
            mid,
            &keys[0],
            Attribute::READONLY | Attribute::ENUMERABLE,
            PropertyKind::Data,
            &mut heap,
        );
        assert_eq!(
            ShapeCell::transition_change_attributes_in(
                mid,
                &keys[0],
                Attribute::READONLY | Attribute::ENUMERABLE,
                PropertyKind::Data,
                &mut heap,
            ),
            ro_k0
        );
        // SAFETY: `mid` retains WRITABLE while `ro_k0` is read-only.
        unsafe {
            assert!(
                ShapeCell::from_cell(mid)
                    .lookup(&keys[0])
                    .expect("k0")
                    .attributes
                    .writable()
            );
            assert!(
                !ShapeCell::from_cell(ro_k0)
                    .lookup(&keys[0])
                    .expect("k0")
                    .attributes
                    .writable()
            );
        }

        let packed =
            ShapeCell::transition_elements_kind_in(mid, ElementsKind::PackedInt32, &mut heap);
        assert_eq!(
            ShapeCell::transition_elements_kind_in(mid, ElementsKind::PackedInt32, &mut heap),
            packed
        );

        let mid_root = Cell::new(mid.to_raw_value().expect("mid raw"));
        let mut rv = Visitor::new();
        rv.visit_raw_value_slot(raw_value_slot_ref(&mid_root));
        heap.collect_with_roots_visitor(&rv);

        assert!(!heap.is_live(branch) && !heap.is_live(ro_k0));
        let relocated_mid = cell_ptr_from_raw_value(mid_root.get()).expect("relocated mid");
        assert_ne!(relocated_mid, mid);
        let recreated = ShapeCell::transition_add_property_in(
            relocated_mid,
            branch_key,
            Attribute::all(),
            PropertyKind::Data,
            &mut heap,
        );
        assert!(heap.is_live(recreated) && heap.verify_with_visitor(&rv).is_ok());
    }
}
