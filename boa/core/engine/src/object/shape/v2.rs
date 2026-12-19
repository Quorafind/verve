//! One-word heap-allocated [`ShapeCell`], prefix-shared [`DescriptorArrayData`], and weak
//! property/prototype transition tables for JIT v2 objects (`docs/jit-v2/02-objects.md`).
//!
//! Every named property occupies exactly 1 slot (`PropertyKind::slot_width() == 1`); accessors
//! store an [`AccessorPair`](crate::object::cell::AccessorPair) cell in that slot.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::any::TypeId;
use core::cell::{Cell, RefCell};
use core::mem::{align_of, offset_of, size_of};
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, HeapCell, RawGlobalSlot,
    RawValue, SHAPE_INSTANCE_KIND_OFFSET, SizeRule, Trace, Visitor, WeakSlot, cell_prefix_ref,
    cell_ptr_from_raw_value, collection_epoch, drop_raw_global, managed_payload_ref,
    mark_dirty_cell, raw_global_cell_ptr, raw_global_from_cell, raw_value_slot_ref, weak_slot_ref,
};
use boa_jit_abi::{ElementsKind, InstanceType, ShapeFlags};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::JsString;
use crate::object::cell::{
    ARRAY_OBJECT_CELL_KIND, FUNCTION_OBJECT_CELL_KIND, ORDINARY_INOBJECT_START_WORDS,
    ORDINARY_OBJECT_CELL_KIND, cell_header,
};
use crate::object::dictionary::NameDictionary;
use crate::object::prototype::ensure_prototype_object;
use crate::object::{JsPrototype, cell_to_js_object};
use crate::property::PropertyKey;

use super::slot::{Slot, SlotAttributes};

const LINEAR_LOOKUP_LIMIT: usize = 8;
const INITIAL_SLACK_COUNT: u8 = 7;

/// Maximum shared transition depth or property count before switching an object to dictionary mode.
pub(crate) const TRANSITION_COUNT_MAX: u16 = 1024;
pub(crate) const SHARED_PROPERTY_LIMIT: u32 = 1020;
/// Maximum outgoing property branches from a single shared shape before switching to dictionary mode.
pub(crate) const MAX_SHAPE_BRANCHES: usize = 64;

static NEXT_SHAPE_ID: AtomicU32 = AtomicU32::new(1);

/// Physical storage location of a named property described by a [`ShapeCell`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum SlotLocation {
    InObject(u16),
    OutOfObject(u32),
}

impl SlotLocation {
    #[inline]
    #[must_use]
    pub(crate) const fn logical_index(self, inobj_cap: u16) -> u32 {
        match self {
            Self::InObject(idx) => idx as u32,
            Self::OutOfObject(idx) => (inobj_cap as u32) + idx,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PropertyKind {
    Data,
    Accessor,
}

impl PropertyKind {
    #[inline]
    pub(crate) const fn slot_width(self) -> u32 {
        let _ = self;
        1
    }

    #[inline]
    pub(crate) const fn from_slot_attributes(attrs: SlotAttributes) -> Self {
        if attrs.is_accessor_descriptor() {
            Self::Accessor
        } else {
            Self::Data
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(crate) enum FieldRepr {
    None,
    Int32,
    Number,
    Any,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(crate) enum Constness {
    Const,
    Mutable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(crate) struct PropertyDetails {
    pub(crate) location: SlotLocation,
    pub(crate) attributes: SlotAttributes,
    pub(crate) kind: PropertyKind,
    pub(crate) repr: FieldRepr,
    pub(crate) constness: Constness,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DescriptorEntry {
    pub(crate) key: PropertyKey,
    pub(crate) details: PropertyDetails,
}

/// Prefix-shared property descriptor table (`<= 8` linear scan, `> 8` deterministic lazy hash index).
#[derive(Debug, Default)]
pub(crate) struct DescriptorArrayData {
    entries: RefCell<Vec<DescriptorEntry>>,
    index: RefCell<Option<FxHashMap<PropertyKey, u32>>>,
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

    fn next_slot_location(count: u32, inobj_cap: u16, kind: PropertyKind) -> SlotLocation {
        let width = kind.slot_width();
        debug_assert_eq!(width, 1);
        let cap = u32::from(inobj_cap);
        if count < cap {
            SlotLocation::InObject(u16::try_from(count).expect("in-object slot fits in u16"))
        } else {
            SlotLocation::OutOfObject(count - cap)
        }
    }

    fn keys(&self, count: u32) -> Vec<PropertyKey> {
        let entries = self.entries.borrow();
        let slice = &entries[..count as usize];
        slice
            .iter()
            .map(|e| &e.key)
            .filter(|k| matches!(k, PropertyKey::String(_)))
            .chain(
                slice
                    .iter()
                    .map(|e| &e.key)
                    .filter(|k| matches!(k, PropertyKey::Symbol(_))),
            )
            .cloned()
            .collect()
    }

    fn collect_enumerable_string_keys(&self, count: u32, out: &mut Vec<JsString>) {
        let entries = self.entries.borrow();
        for entry in &entries[..count as usize] {
            if entry.details.attributes.enumerable()
                && let PropertyKey::String(s) = &entry.key
            {
                out.push(s.clone());
            }
        }
    }

    fn has_enumerable_string_key(&self, count: u32) -> bool {
        let entries = self.entries.borrow();
        entries[..count as usize].iter().any(|entry| {
            entry.details.attributes.enumerable() && matches!(entry.key, PropertyKey::String(_))
        })
    }

    pub(crate) fn snapshot_prefix(&self, count: u32) -> Vec<DescriptorEntry> {
        self.entries.borrow()[..count as usize].to_vec()
    }

    #[inline]
    pub(crate) fn borrow_entries(&self, count: u32) -> core::cell::Ref<'_, [DescriptorEntry]> {
        core::cell::Ref::map(self.entries.borrow(), |v| &v[..count as usize])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TransitionKey {
    AddProperty(PropertyKey, SlotAttributes),
    ChangeAttributes(PropertyKey, SlotAttributes),
    ElementsKind(ElementsKind),
}

/// Controls whether a shape transition preserves or replaces the parent prototype.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ProtoOverride {
    Keep,
    Set(Option<CellPtr>),
}

#[derive(Debug, Default)]
struct PropertyTransitions {
    map: FxHashMap<TransitionKey, WeakSlot>,
    insertions_since_prune: u8,
}

impl PropertyTransitions {
    fn insert(&mut self, key: TransitionKey, target: CellPtr) {
        let prev = self.insertions_since_prune;
        self.insertions_since_prune = prev.wrapping_add(1);
        if prev == u8::MAX {
            self.map.retain(|_, v| v.get().is_some());
        }
        self.map.insert(key, WeakSlot::new(Some(target)));
    }
}

#[derive(Debug)]
struct ProtoEntry {
    weak_proto: WeakSlot,
    target: WeakSlot,
}

impl ProtoEntry {
    #[inline]
    fn is_alive(&self) -> bool {
        self.weak_proto.get().is_some() && self.target.get().is_some()
    }
}

#[derive(Debug)]
struct ProtoTransitions {
    null_target: Option<WeakSlot>,
    buckets: FxHashMap<u32, Vec<ProtoEntry>>,
    insertions_since_prune: u8,
    last_prune_epoch: u64,
}

impl Default for ProtoTransitions {
    fn default() -> Self {
        Self {
            null_target: None,
            buckets: FxHashMap::default(),
            insertions_since_prune: 0,
            last_prune_epoch: collection_epoch(),
        }
    }
}

impl ProtoTransitions {
    fn retain_live(&mut self, epoch: u64) {
        self.last_prune_epoch = epoch;
        if self.null_target.as_ref().is_some_and(|s| s.get().is_none()) {
            self.null_target = None;
        }
        self.buckets.retain(|_, bucket| {
            bucket.retain(ProtoEntry::is_alive);
            !bucket.is_empty()
        });
    }

    fn lookup(&mut self, proto: Option<CellPtr>) -> Option<CellPtr> {
        let epoch = collection_epoch();
        if self.last_prune_epoch != epoch {
            self.retain_live(epoch);
        }
        let Some(target_proto) = proto else {
            let hit = self.null_target.as_ref().and_then(WeakSlot::get);
            if hit.is_none() {
                self.null_target = None;
            }
            return hit;
        };
        let hash = cell_header(target_proto).identity_hash();
        let bucket = self.buckets.get_mut(&hash)?;
        let mut saw_dead = false;
        let mut found = None;
        for entry in bucket.iter() {
            match (entry.weak_proto.get(), entry.target.get()) {
                (Some(p), Some(shape)) if p == target_proto => {
                    found = Some(shape);
                    break;
                }
                (Some(_), Some(_)) => {}
                _ => saw_dead = true,
            }
        }
        if saw_dead {
            bucket.retain(ProtoEntry::is_alive);
            if bucket.is_empty() {
                self.buckets.remove(&hash);
            }
        }
        found
    }

    fn insert(&mut self, proto: Option<CellPtr>, target: CellPtr) {
        let epoch = collection_epoch();
        let prev = self.insertions_since_prune;
        self.insertions_since_prune = prev.wrapping_add(1);
        if prev == u8::MAX || self.last_prune_epoch != epoch {
            self.retain_live(epoch);
        }
        let weak_target = WeakSlot::new(Some(target));
        let Some(proto_cell) = proto else {
            self.null_target = Some(weak_target);
            return;
        };
        let hash = cell_header(proto_cell).identity_hash();
        let bucket = self.buckets.entry(hash).or_default();
        bucket.retain(ProtoEntry::is_alive);
        if let Some(existing) = bucket
            .iter_mut()
            .find(|entry| entry.weak_proto.get() == Some(proto_cell))
        {
            existing.target = weak_target;
        } else {
            bucket.push(ProtoEntry {
                weak_proto: WeakSlot::new(Some(proto_cell)),
                target: weak_target,
            });
        }
    }

    #[cfg(test)]
    fn entry_count(&self) -> usize {
        let null_count = usize::from(self.null_target.is_some());
        let bucket_count: usize = self.buckets.values().map(Vec::len).sum();
        null_count + bucket_count
    }
}

#[derive(Debug, Default)]
struct TransitionsInner {
    properties: Option<Box<PropertyTransitions>>,
    prototypes: Option<Box<ProtoTransitions>>,
}

#[derive(Debug, Default)]
struct TransitionsData(RefCell<TransitionsInner>);

impl Trace for TransitionsData {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.note_weak_container();
        let inner = self.0.borrow();
        if let Some(ref props) = inner.properties {
            for slot in props.map.values() {
                visitor.visit_weak_slot(weak_slot_ref(slot));
            }
        }
        if let Some(ref protos) = inner.prototypes {
            if let Some(ref null_slot) = protos.null_target {
                visitor.visit_weak_slot(weak_slot_ref(null_slot));
            }
            for bucket in protos.buckets.values() {
                for entry in bucket {
                    visitor.visit_weak_slot(weak_slot_ref(&entry.weak_proto));
                    visitor.visit_weak_slot(weak_slot_ref(&entry.target));
                }
            }
        }
    }
}

impl TransitionsData {
    fn alloc_in(heap: &mut Heap) -> CellPtr {
        heap.alloc_managed_raw(Self::default())
    }

    fn lookup_property(&self, key: &TransitionKey) -> Option<CellPtr> {
        let mut inner = self.0.borrow_mut();
        let props = inner.properties.as_mut()?;
        let hit = props.map.get(key).and_then(WeakSlot::get);
        if hit.is_none() && props.map.contains_key(key) {
            props.insertions_since_prune = 0;
            props.map.retain(|_, v| v.get().is_some());
        }
        hit
    }

    fn insert_property(&self, key: TransitionKey, target: CellPtr) {
        let mut inner = self.0.borrow_mut();
        inner
            .properties
            .get_or_insert_with(Box::default)
            .insert(key, target);
    }

    fn lookup_prototype(&self, proto: Option<CellPtr>) -> Option<CellPtr> {
        let mut inner = self.0.borrow_mut();
        inner.prototypes.as_mut()?.lookup(proto)
    }

    fn insert_prototype(&self, proto: Option<CellPtr>, target: CellPtr) {
        let mut inner = self.0.borrow_mut();
        inner
            .prototypes
            .get_or_insert_with(Box::default)
            .insert(proto, target);
    }

    fn live_property_branch_count(&self) -> usize {
        let mut inner = self.0.borrow_mut();
        let Some(props) = inner.properties.as_mut() else {
            return 0;
        };
        if props.map.len() >= MAX_SHAPE_BRANCHES {
            props.map.retain(|_, v| v.get().is_some());
        }
        props.map.len()
    }

    fn collect_live_targets(&self, out: &mut Vec<CellPtr>) {
        let inner = self.0.borrow();
        if let Some(ref props) = inner.properties {
            out.extend(props.map.values().filter_map(WeakSlot::get));
        }
        if let Some(ref protos) = inner.prototypes {
            out.extend(protos.null_target.as_ref().and_then(WeakSlot::get));
            out.extend(
                protos
                    .buckets
                    .values()
                    .flatten()
                    .filter_map(|e| e.target.get()),
            );
        }
    }
}

/// RAII temporary global root keeping a [`CellPtr`] live and relocated across heap allocations.
pub(crate) struct TempRoot(RawGlobalSlot);

impl TempRoot {
    #[inline]
    #[must_use]
    pub(crate) fn new(cell: CellPtr) -> Self {
        Self(raw_global_from_cell(cell))
    }

    #[inline]
    #[must_use]
    pub(crate) fn cell_ptr(&self) -> CellPtr {
        raw_global_cell_ptr(self.0).expect("TempRoot cell must remain live")
    }
}

impl Drop for TempRoot {
    #[inline]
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
    /// Shared/prototype fast shape: `ManagedCell<DescriptorArrayData>`.
    /// Dictionary shape: mirrors `ObjectHeader::slots` (`NameDictionaryCell` or `NULL`).
    pub(crate) descriptors: Cell<RawValue>,
    pub(crate) transitions: Cell<RawValue>,
    /// `ManagedCell<ProtoInfo>` for `PROTOTYPE_SHAPE` or `WATCHED` shapes (`NULL` otherwise).
    pub(crate) proto_info: Cell<RawValue>,
    pub(crate) flags: Cell<ShapeFlags>,
    pub(crate) property_count: Cell<u32>,
    pub(crate) id: u32,
    pub(crate) inobject_start: u16,
    pub(crate) inobject_capacity: Cell<u16>,
    pub(crate) instance_words: Cell<u16>,
    pub(crate) transition_count: u16,
    pub(crate) instance_type: InstanceType,
    pub(crate) elements_kind: ElementsKind,
    pub(crate) construction_counter: Cell<u8>,
}

/// Byte offset of `ShapeCell::instance_type` (`u8`) readable directly by JIT IC guards.
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub(crate) const SHAPE_INSTANCE_TYPE_OFFSET: usize = offset_of!(ShapeCell, instance_type);
/// Byte offset of `ShapeCell::elements_kind` (`u8`) readable directly by JIT IC guards.
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub(crate) const SHAPE_ELEMENTS_KIND_OFFSET: usize = offset_of!(ShapeCell, elements_kind);

const _: () = {
    assert!(SHAPE_INSTANCE_TYPE_OFFSET == boa_jit_abi::SHAPE_INSTANCE_TYPE_OFFSET);
    assert!(SHAPE_ELEMENTS_KIND_OFFSET == boa_jit_abi::SHAPE_ELEMENTS_KIND_OFFSET);
};

const _: () = {
    assert!(offset_of!(ShapeCell, header) == 0);
    assert!(offset_of!(ShapeCell, instance_kind) == SHAPE_INSTANCE_KIND_OFFSET);
    assert!(offset_of!(ShapeCell, prototype) == 16);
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
    visitor.visit_raw_value_slot(raw_value_slot_ref(&shape.proto_info));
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

#[inline]
pub(crate) fn raw_from_opt_cell(cell: Option<CellPtr>) -> RawValue {
    cell.map_or(RawValue::NULL, |p| {
        p.to_raw_value().expect("live cell fits in 48-bit RawValue")
    })
}

#[inline]
pub(crate) fn borrow_descriptors<'a>(cell: CellPtr) -> &'a DescriptorArrayData {
    // SAFETY: `cell` is a live `ManagedCell<DescriptorArrayData>` while no GC runs.
    unsafe { managed_payload_ref::<DescriptorArrayData>(cell) }
}

#[inline]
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
        if let Some(ref p) = proto_root {
            let _ = ensure_prototype_object(p.cell_ptr(), heap);
        }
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
                proto_info: Cell::new(RawValue::NULL),
                flags: Cell::new(ShapeFlags::STABLE),
                property_count: Cell::new(0),
                id: NEXT_SHAPE_ID.fetch_add(1, Ordering::Relaxed),
                inobject_start,
                inobject_capacity: Cell::new(inobject_capacity),
                instance_words: Cell::new(instance_words),
                transition_count: 0,
                instance_type,
                elements_kind,
                construction_counter: Cell::new(INITIAL_SLACK_COUNT),
            },
        )
    }

    /// Allocates a fresh unique dictionary-mode [`ShapeCell`] (`ShapeFlags::DICTIONARY`),
    /// optionally carrying inherited `PROTOTYPE_SHAPE`/`WATCHED` flags and `proto_info`.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn unique_in(
        instance_kind: &'static CellKind,
        instance_type: InstanceType,
        elements_kind: ElementsKind,
        inobject_start: u16,
        inobject_capacity: u16,
        prototype: Option<CellPtr>,
        dict_cell: Option<CellPtr>,
        property_count: u32,
        extra_flags: ShapeFlags,
        proto_info: Option<CellPtr>,
        heap: &mut Heap,
    ) -> CellPtr {
        let proto_root = prototype.map(TempRoot::new);
        let dict_root = dict_cell.map(TempRoot::new);
        let info_root = proto_info.map(TempRoot::new);
        if let Some(ref p) = proto_root {
            let _ = ensure_prototype_object(p.cell_ptr(), heap);
        }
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
                descriptors: Cell::new(raw_from_opt_cell(
                    dict_root.as_ref().map(TempRoot::cell_ptr),
                )),
                transitions: Cell::new(RawValue::NULL),
                proto_info: Cell::new(raw_from_opt_cell(
                    info_root.as_ref().map(TempRoot::cell_ptr),
                )),
                flags: Cell::new(ShapeFlags::DICTIONARY.union(extra_flags)),
                property_count: Cell::new(property_count),
                id: NEXT_SHAPE_ID.fetch_add(1, Ordering::Relaxed),
                inobject_start,
                inobject_capacity: Cell::new(inobject_capacity),
                instance_words: Cell::new(instance_words),
                transition_count: 0,
                instance_type,
                elements_kind,
                construction_counter: Cell::new(0),
            },
        )
    }

    #[must_use]
    pub(crate) fn unique_ordinary_in(prototype: Option<CellPtr>, heap: &mut Heap) -> CellPtr {
        Self::unique_fixed_in(
            &ORDINARY_OBJECT_CELL_KIND,
            InstanceType::Ordinary,
            ElementsKind::Empty,
            ORDINARY_INOBJECT_START_WORDS,
            prototype,
            heap,
        )
    }

    #[must_use]
    pub(crate) fn unique_fixed_in(
        kind: &'static CellKind,
        itype: InstanceType,
        ekind: ElementsKind,
        start: u16,
        prototype: Option<CellPtr>,
        heap: &mut Heap,
    ) -> CellPtr {
        Self::unique_in(
            kind,
            itype,
            ekind,
            start,
            0,
            prototype,
            None,
            0,
            ShapeFlags::EMPTY,
            None,
            heap,
        )
    }

    /// Allocates a new dictionary [`ShapeCell`] inheriting `old_shape`'s instance layout and
    /// prototype (or replacing the prototype when `override_proto` is `Some`), moving
    /// `dict_cell` onto the new shape and detaching it from `old_shape` if `old_shape` was a
    /// dictionary shape so weak caches and dead entries never retain stale storage.
    #[must_use]
    pub(crate) fn clone_as_new_dictionary_in(
        old_shape: CellPtr,
        override_proto: ProtoOverride,
        dict_cell: Option<CellPtr>,
        property_count: u32,
        heap: &mut Heap,
    ) -> CellPtr {
        Self::clone_as_new_dictionary_with_kind_in(
            old_shape,
            override_proto,
            dict_cell,
            property_count,
            None,
            heap,
        )
    }

    /// Clones a shared fast-mode [`ShapeCell`] into an exclusive non-shared fast-mode shape
    /// (with a private copy of its descriptor prefix) carrying `extra_flags` and `proto_info`.
    #[must_use]
    pub(crate) fn clone_as_exclusive_in(
        old_shape: CellPtr,
        extra_flags: ShapeFlags,
        proto_info: Option<CellPtr>,
        heap: &mut Heap,
    ) -> CellPtr {
        let old_root = TempRoot::new(old_shape);
        let info_root = proto_info.map(TempRoot::new);
        // SAFETY: `old_shape` is live under no-GC.
        let (count, snapshot) = {
            let old = unsafe { Self::from_cell(old_shape) };
            let count = old.property_count.get();
            let snap = old.descriptors_ptr().map_or_else(Vec::new, |ptr| {
                borrow_descriptors(ptr).snapshot_prefix(count)
            });
            (count, snap)
        };
        let desc_root = TempRoot::new(DescriptorArrayData::alloc_in(snapshot, heap));
        let child = Self::alloc_child_shape_in(
            &old_root,
            Some(&desc_root),
            count,
            None,
            ProtoOverride::Keep,
            heap,
        );
        // SAFETY: `child` was just allocated; set exclusive metadata before publishing.
        let c = unsafe { Self::from_cell(child) };
        c.parent.set(RawValue::NULL);
        c.flags.set(
            c.flags
                .get()
                .difference(ShapeFlags::STABLE)
                .union(extra_flags),
        );
        c.proto_info.set(raw_from_opt_cell(
            info_root.as_ref().map(TempRoot::cell_ptr),
        ));
        child
    }

    #[must_use]
    fn clone_as_new_dictionary_with_kind_in(
        old_shape: CellPtr,
        override_proto: ProtoOverride,
        dict_cell: Option<CellPtr>,
        property_count: u32,
        override_elements_kind: Option<ElementsKind>,
        heap: &mut Heap,
    ) -> CellPtr {
        let old_root = TempRoot::new(old_shape);
        let dict_root = dict_cell.map(TempRoot::new);
        // SAFETY: `old_shape` is live.
        let (kind, itype, ekind, start, proto_raw, extra_flags, info_ptr) = {
            let old = unsafe { Self::from_cell(old_shape) };
            let keep_flags = ShapeFlags::from_bits_retain(
                old.flags.get().bits()
                    & (ShapeFlags::PROTOTYPE_SHAPE.bits() | ShapeFlags::WATCHED.bits()),
            );
            (
                old.instance_kind,
                old.instance_type,
                override_elements_kind.unwrap_or(old.elements_kind),
                old.inobject_start,
                old.prototype.get(),
                keep_flags,
                old.proto_info_ptr(),
            )
        };
        let proto = match override_proto {
            ProtoOverride::Keep => cell_ptr_from_raw_value(proto_raw),
            ProtoOverride::Set(p) => p,
        };
        let fresh = Self::unique_in(
            kind,
            itype,
            ekind,
            start,
            0,
            proto,
            dict_root.as_ref().map(TempRoot::cell_ptr),
            property_count,
            extra_flags,
            info_ptr,
            heap,
        );
        // SAFETY: `old_root` keeps the previous `ShapeCell` live after allocation.
        let old_live = unsafe { Self::from_cell(old_root.cell_ptr()) };
        if old_live.is_dictionary() {
            old_live.descriptors.set(RawValue::NULL);
        }
        fresh
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_dictionary(&self) -> bool {
        self.flags.get().contains(ShapeFlags::DICTIONARY)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_shared(&self) -> bool {
        !self.is_dictionary()
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_prototype_shape(&self) -> bool {
        self.flags.get().contains(ShapeFlags::PROTOTYPE_SHAPE)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_watched(&self) -> bool {
        self.flags.get().contains(ShapeFlags::WATCHED)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_prototype_or_watched(&self) -> bool {
        const MASK: u32 = ShapeFlags::PROTOTYPE_SHAPE.bits() | ShapeFlags::WATCHED.bits();
        (self.flags.get().bits() & MASK) != 0
    }

    /// Returns `true` when this shape is owned exclusively by a single object (never cached in
    /// shared transition trees).
    #[inline]
    #[must_use]
    pub(crate) fn is_exclusive(&self) -> bool {
        const MASK: u32 = ShapeFlags::DICTIONARY.bits()
            | ShapeFlags::PROTOTYPE_SHAPE.bits()
            | ShapeFlags::WATCHED.bits();
        (self.flags.get().bits() & MASK) != 0
    }

    #[inline]
    #[must_use]
    pub(crate) fn parent_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.parent.get())
    }

    #[inline]
    #[must_use]
    pub(crate) fn proto_info_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.proto_info.get())
    }

    #[inline]
    pub(crate) fn set_proto_info(&self, owner: CellPtr, raw: RawValue) {
        debug_assert_eq!(ptr::from_ref(self) as usize, owner.addr());
        self.proto_info.set(raw);
        if raw.is_object() {
            mark_dirty_cell(owner);
        }
    }

    /// Completes slack tracking for `root`: scans live transitions and tightens unused inline slack.
    pub(crate) fn finish_slack_tracking(root: CellPtr) {
        // SAFETY: `root` is a live `ShapeCell` on the mutator thread; no allocations occur here.
        let initial_cap = {
            let sc = unsafe { Self::from_cell(root) };
            sc.construction_counter.set(0);
            if !sc.is_ordinary_kind() || sc.is_dictionary() {
                return;
            }
            sc.inobject_capacity.get()
        };
        let (mut visited, mut seen, mut stack, mut max_used) =
            (Vec::new(), FxHashSet::default(), vec![root], 0u16);
        while let Some(cur_ptr) = stack.pop() {
            if !seen.insert(cur_ptr) {
                continue;
            }
            // SAFETY: `cur_ptr` came from `root` or a live `WeakSlot` in `TransitionsData`.
            let sc = unsafe { Self::from_cell(cur_ptr) };
            if sc.is_dictionary() || !sc.is_ordinary_kind() {
                continue;
            }
            visited.push(cur_ptr);
            max_used = max_used.max(
                u16::try_from(sc.property_count.get())
                    .unwrap_or(u16::MAX)
                    .min(initial_cap),
            );
            if let Some(trans_ptr) = cell_ptr_from_raw_value(sc.transitions.get()) {
                borrow_transitions(trans_ptr).collect_live_targets(&mut stack);
            }
        }
        if max_used >= initial_cap {
            return;
        }
        let new_words = ORDINARY_INOBJECT_START_WORDS + max_used;
        for shape_ptr in visited {
            // SAFETY: Every `shape_ptr` is a live `ShapeCell` on the mutator thread.
            let sc = unsafe { Self::from_cell(shape_ptr) };
            sc.inobject_capacity.set(max_used);
            sc.instance_words.set(new_words);
            sc.construction_counter.set(0);
        }
    }

    pub(crate) fn exceeds_branch_limit(
        &self,
        is_add: bool,
        key: &PropertyKey,
        attributes: SlotAttributes,
    ) -> bool {
        if self.is_exclusive() {
            return false;
        }
        let Some(ptr) = cell_ptr_from_raw_value(self.transitions.get()) else {
            return false;
        };
        let trans = borrow_transitions(ptr);
        let tkey = if is_add {
            TransitionKey::AddProperty(key.clone(), attributes)
        } else {
            TransitionKey::ChangeAttributes(key.clone(), attributes)
        };
        trans.lookup_property(&tkey).is_none()
            && trans.live_property_branch_count() >= MAX_SHAPE_BRANCHES
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_array_kind(&self) -> bool {
        ptr::eq(self.instance_kind, &raw const ARRAY_OBJECT_CELL_KIND)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_ordinary_kind(&self) -> bool {
        ptr::eq(self.instance_kind, &raw const ORDINARY_OBJECT_CELL_KIND)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_function_kind(&self) -> bool {
        ptr::eq(self.instance_kind, &raw const FUNCTION_OBJECT_CELL_KIND)
    }

    #[inline]
    #[must_use]
    pub(crate) fn property_count(&self) -> u32 {
        self.property_count.get()
    }

    #[inline]
    #[must_use]
    pub(crate) fn unique_property_count(&self) -> u32 {
        if self.is_dictionary() {
            self.property_count.get()
        } else {
            0
        }
    }

    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn instance_byte_size(&self) -> usize {
        usize::from(self.instance_words.get()) * CELL_ALIGN
    }

    #[inline]
    #[must_use]
    pub(crate) fn prototype_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.prototype.get())
    }

    #[inline]
    #[must_use]
    pub(crate) fn prototype(&self) -> JsPrototype {
        self.prototype_ptr().map(cell_to_js_object)
    }

    #[inline]
    #[must_use]
    pub(crate) fn descriptors_ptr(&self) -> Option<CellPtr> {
        cell_ptr_from_raw_value(self.descriptors.get())
    }

    #[inline]
    pub(crate) fn set_descriptors(&self, owner: CellPtr, raw: RawValue) {
        debug_assert_eq!(ptr::from_ref(self) as usize, owner.addr());
        self.descriptors.set(raw);
        if raw.is_object() {
            mark_dirty_cell(owner);
        }
    }

    #[must_use]
    pub(crate) fn lookup(&self, key: &PropertyKey) -> Option<PropertyDetails> {
        if self.is_dictionary() || self.property_count.get() == 0 {
            return None;
        }
        let desc_ptr = self.descriptors_ptr()?;
        borrow_descriptors(desc_ptr).lookup(key, self.property_count.get())
    }

    #[must_use]
    pub(crate) fn lookup_slot(&self, key: &PropertyKey) -> Option<Slot> {
        if self.is_dictionary() {
            return NameDictionary::from_cell(self.descriptors_ptr()?).lookup(key);
        }
        let details = self.lookup(key)?;
        Some(Slot {
            index: details.location.logical_index(self.inobject_capacity.get()),
            attributes: details.attributes,
        })
    }

    #[must_use]
    pub(crate) fn keys(&self) -> Vec<PropertyKey> {
        if self.is_dictionary() {
            return self
                .descriptors_ptr()
                .map_or_else(Vec::new, |ptr| NameDictionary::from_cell(ptr).keys());
        }
        let count = self.property_count.get();
        if count == 0 {
            return Vec::new();
        }
        self.descriptors_ptr()
            .map_or_else(Vec::new, |ptr| borrow_descriptors(ptr).keys(count))
    }

    pub(crate) fn collect_enumerable_string_keys(&self, out: &mut Vec<JsString>) {
        if self.is_dictionary() {
            if let Some(dict) = self.descriptors_ptr() {
                NameDictionary::from_cell(dict).collect_enumerable_string_keys(out);
            }
            return;
        }
        let count = self.property_count.get();
        if count == 0 {
            return;
        }
        if let Some(ptr) = self.descriptors_ptr() {
            borrow_descriptors(ptr).collect_enumerable_string_keys(count, out);
        }
    }

    #[must_use]
    pub(crate) fn has_enumerable_string_key(&self) -> bool {
        if self.is_dictionary() {
            return self
                .descriptors_ptr()
                .is_some_and(|ptr| NameDictionary::from_cell(ptr).has_enumerable_string_key());
        }
        let count = self.property_count.get();
        if count == 0 {
            return false;
        }
        self.descriptors_ptr()
            .is_some_and(|ptr| borrow_descriptors(ptr).has_enumerable_string_key(count))
    }

    fn lookup_property_transition(&self, key: &TransitionKey) -> Option<CellPtr> {
        borrow_transitions(cell_ptr_from_raw_value(self.transitions.get())?).lookup_property(key)
    }

    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    #[must_use]
    pub(crate) fn lookup_add_property_transition(
        &self,
        key: PropertyKey,
        attributes: SlotAttributes,
    ) -> Option<CellPtr> {
        if self.is_exclusive() || self.is_dictionary() {
            return None;
        }
        self.lookup_property_transition(&TransitionKey::AddProperty(key, attributes))
    }

    fn lookup_prototype_transition_raw(&self, proto: Option<CellPtr>) -> Option<CellPtr> {
        borrow_transitions(cell_ptr_from_raw_value(self.transitions.get())?).lookup_prototype(proto)
    }

    #[must_use]
    pub(crate) fn transition_add_property_in(
        shape: CellPtr,
        key: PropertyKey,
        attributes: SlotAttributes,
        heap: &mut Heap,
    ) -> CellPtr {
        let trans_key = TransitionKey::AddProperty(key.clone(), attributes);
        // SAFETY: `shape` is a live `ShapeCell` and no GC occurs during lookup.
        let p = unsafe { Self::from_cell(shape) };
        let exclusive = p.is_exclusive();
        if !exclusive && let Some(hit) = p.lookup_property_transition(&trans_key) {
            return hit;
        }
        let count = p.property_count.get();
        let kind = PropertyKind::from_slot_attributes(attributes);
        let desc = borrow_descriptors(p.descriptors_ptr().expect("ShapeCell descriptors"));
        let entry = DescriptorEntry {
            key,
            details: PropertyDetails {
                location: DescriptorArrayData::next_slot_location(
                    count,
                    p.inobject_capacity.get(),
                    kind,
                ),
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
            let mut cloned = desc.snapshot_prefix(count);
            cloned.push(entry);
            Some(TempRoot::new(DescriptorArrayData::alloc_in(cloned, heap)))
        };
        Self::finish_property_transition_in(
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
        attributes: SlotAttributes,
        heap: &mut Heap,
    ) -> CellPtr {
        let trans_key = TransitionKey::ChangeAttributes(key.clone(), attributes);
        // SAFETY: `shape` is a live `ShapeCell` and no GC occurs during lookup.
        let p = unsafe { Self::from_cell(shape) };
        let exclusive = p.is_exclusive();
        if !exclusive && let Some(hit) = p.lookup_property_transition(&trans_key) {
            return hit;
        }
        let count = p.property_count.get();
        let desc = borrow_descriptors(p.descriptors_ptr().expect("ShapeCell descriptors"));
        let mut cloned = desc.snapshot_prefix(count);
        let target = cloned
            .iter_mut()
            .find(|entry| &entry.key == key)
            .expect("transition_change_attributes_in requires an existing key");
        target.details.attributes = attributes;
        target.details.kind = PropertyKind::from_slot_attributes(attributes);
        let parent_root = TempRoot::new(shape);
        let desc_root = TempRoot::new(DescriptorArrayData::alloc_in(cloned, heap));
        Self::finish_property_transition_in(
            &parent_root,
            Some(&desc_root),
            count,
            None,
            trans_key,
            heap,
        )
    }

    #[must_use]
    pub(crate) fn transition_change_prototype_in(
        shape: CellPtr,
        prototype: Option<CellPtr>,
        heap: &mut Heap,
    ) -> CellPtr {
        let parent_root = TempRoot::new(shape);
        let proto_root = prototype.map(TempRoot::new);
        if let Some(ref p) = proto_root {
            let _ = ensure_prototype_object(p.cell_ptr(), heap);
        }
        let live_shape = parent_root.cell_ptr();
        let live_proto = proto_root.as_ref().map(TempRoot::cell_ptr);
        // SAFETY: `live_shape` is rooted by `parent_root` and no GC occurs during lookup.
        let p = unsafe { Self::from_cell(live_shape) };
        if p.is_dictionary() {
            let dict = p.descriptors_ptr();
            let count = p.property_count.get();
            return Self::clone_as_new_dictionary_in(
                live_shape,
                ProtoOverride::Set(live_proto),
                dict,
                count,
                heap,
            );
        }
        let exclusive = p.is_exclusive();
        if !exclusive && let Some(hit) = p.lookup_prototype_transition_raw(live_proto) {
            return hit;
        }
        let count = p.property_count.get();
        let child = Self::alloc_child_shape_in(
            &parent_root,
            None,
            count,
            None,
            ProtoOverride::Set(live_proto),
            heap,
        );
        if exclusive {
            return child;
        }
        let child_root = TempRoot::new(child);
        Self::record_prototype_transition(
            &parent_root,
            proto_root.as_ref().map(TempRoot::cell_ptr),
            &child_root,
            heap,
        );
        child_root.cell_ptr()
    }

    /// Zero-GC lookup of an existing `ElementsKind` transition child on a non-dictionary shape.
    #[inline]
    #[must_use]
    pub(crate) fn lookup_elements_kind_transition(
        &self,
        elements_kind: ElementsKind,
    ) -> Option<CellPtr> {
        if self.is_dictionary() || self.is_exclusive() {
            return None;
        }
        self.lookup_property_transition(&TransitionKey::ElementsKind(elements_kind))
    }

    #[must_use]
    pub(crate) fn transition_elements_kind_in(
        shape: CellPtr,
        elements_kind: ElementsKind,
        heap: &mut Heap,
    ) -> CellPtr {
        // SAFETY: `shape` is a live `ShapeCell` and no GC occurs during lookup.
        let p = unsafe { Self::from_cell(shape) };
        if p.elements_kind == elements_kind {
            return shape;
        }
        if p.is_dictionary() {
            let dict = p.descriptors_ptr();
            let count = p.property_count.get();
            return Self::clone_as_new_dictionary_with_kind_in(
                shape,
                ProtoOverride::Keep,
                dict,
                count,
                Some(elements_kind),
                heap,
            );
        }
        let exclusive = p.is_exclusive();
        let trans_key = TransitionKey::ElementsKind(elements_kind);
        if !exclusive && let Some(hit) = p.lookup_property_transition(&trans_key) {
            return hit;
        }
        let count = p.property_count.get();
        let parent_root = TempRoot::new(shape);
        Self::finish_property_transition_in(
            &parent_root,
            None,
            count,
            Some(elements_kind),
            trans_key,
            heap,
        )
    }

    fn alloc_child_shape_in(
        parent_root: &TempRoot,
        new_desc: Option<&TempRoot>,
        property_count: u32,
        new_elements_kind: Option<ElementsKind>,
        new_prototype: ProtoOverride,
        heap: &mut Heap,
    ) -> CellPtr {
        let parent_ptr = parent_root.cell_ptr();
        // SAFETY: `parent_root` keeps the parent `ShapeCell` live across allocations.
        let p = unsafe { Self::from_cell(parent_ptr) };
        let desc_raw = new_desc.map_or_else(
            || p.descriptors.get(),
            |r| raw_from_opt_cell(Some(r.cell_ptr())),
        );
        let proto_raw = match new_prototype {
            ProtoOverride::Keep => p.prototype.get(),
            ProtoOverride::Set(proto) => raw_from_opt_cell(proto),
        };
        let next_flags = if p.is_exclusive() {
            p.flags.get().difference(ShapeFlags::STABLE)
        } else {
            p.flags.get().union(ShapeFlags::STABLE)
        };
        heap.alloc_fixed(
            &SHAPE_CELL_SHAPE,
            Self {
                header: CellHeader::new(&SHAPE_CELL_SHAPE),
                instance_kind: p.instance_kind,
                prototype: Cell::new(proto_raw),
                parent: Cell::new(raw_from_opt_cell(Some(parent_ptr))),
                descriptors: Cell::new(desc_raw),
                transitions: Cell::new(RawValue::NULL),
                proto_info: Cell::new(p.proto_info.get()),
                flags: Cell::new(next_flags),
                property_count: Cell::new(property_count),
                id: NEXT_SHAPE_ID.fetch_add(1, Ordering::Relaxed),
                inobject_start: p.inobject_start,
                inobject_capacity: Cell::new(p.inobject_capacity.get()),
                instance_words: Cell::new(p.instance_words.get()),
                transition_count: p.transition_count.saturating_add(1),
                instance_type: p.instance_type,
                elements_kind: new_elements_kind.unwrap_or(p.elements_kind),
                construction_counter: Cell::new(0),
            },
        )
    }

    fn finish_property_transition_in(
        parent_root: &TempRoot,
        new_desc: Option<&TempRoot>,
        property_count: u32,
        new_elements_kind: Option<ElementsKind>,
        trans_key: TransitionKey,
        heap: &mut Heap,
    ) -> CellPtr {
        let child = Self::alloc_child_shape_in(
            parent_root,
            new_desc,
            property_count,
            new_elements_kind,
            ProtoOverride::Keep,
            heap,
        );
        // SAFETY: `parent_root` keeps the parent `ShapeCell` live.
        if unsafe { Self::from_cell(parent_root.cell_ptr()) }.is_exclusive() {
            return child;
        }
        let child_root = TempRoot::new(child);
        let trans_cell = Self::ensure_transitions_in(parent_root, heap);
        borrow_transitions(trans_cell).insert_property(trans_key, child_root.cell_ptr());
        child_root.cell_ptr()
    }

    fn record_prototype_transition(
        parent_root: &TempRoot,
        proto: Option<CellPtr>,
        child_root: &TempRoot,
        heap: &mut Heap,
    ) {
        let proto_root = proto.map(TempRoot::new);
        let trans_cell = Self::ensure_transitions_in(parent_root, heap);
        borrow_transitions(trans_cell).insert_prototype(
            proto_root.as_ref().map(TempRoot::cell_ptr),
            child_root.cell_ptr(),
        );
    }

    fn ensure_transitions_in(parent_root: &TempRoot, heap: &mut Heap) -> CellPtr {
        let parent_ptr = parent_root.cell_ptr();
        // SAFETY: `parent_root` keeps the parent `ShapeCell` live and non-forwarded.
        let parent = unsafe { Self::from_cell(parent_ptr) };
        parent
            .flags
            .set(parent.flags.get().difference(ShapeFlags::STABLE));
        if let Some(trans_ptr) = cell_ptr_from_raw_value(parent.transitions.get()) {
            return trans_ptr;
        }
        let trans_cell = TransitionsData::alloc_in(heap);
        let live_parent = parent_root.cell_ptr();
        // SAFETY: `parent_root` tracks the relocated parent `ShapeCell` after allocation.
        unsafe { Self::from_cell(live_parent) }
            .transitions
            .set(raw_from_opt_cell(Some(trans_cell)));
        mark_dirty_cell(live_parent);
        trans_cell
    }

    #[cfg(test)]
    pub(crate) fn property_transitions_count(&self) -> (usize, u8) {
        let Some(ptr) = cell_ptr_from_raw_value(self.transitions.get()) else {
            return (0, 0);
        };
        let inner = borrow_transitions(ptr).0.borrow();
        inner
            .properties
            .as_ref()
            .map_or((0, 0), |p| (p.map.len(), p.insertions_since_prune))
    }

    #[cfg(test)]
    pub(crate) fn prototype_transitions_count(&self) -> (usize, u8) {
        let Some(ptr) = cell_ptr_from_raw_value(self.transitions.get()) else {
            return (0, 0);
        };
        let inner = borrow_transitions(ptr).0.borrow();
        inner
            .prototypes
            .as_ref()
            .map_or((0, 0), |p| (p.entry_count(), p.insertions_since_prune))
    }

    pub(crate) fn lookup_prototype_transition(&self, proto: Option<CellPtr>) -> Option<CellPtr> {
        self.lookup_prototype_transition_raw(proto)
    }
}

#[cfg(test)]
#[path = "v2_tests.rs"]
mod tests;
