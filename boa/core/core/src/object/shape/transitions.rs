//! Compact weak property and prototype transition tables for [`super::ShapeCell`].
//!
//! Over 90% of shapes in linear property-addition chains have a single outgoing transition; storing
//! single transitions inline (and small fan-outs in a compact `Vec`) avoids allocating a
//! `Box<FxHashMap>` per shape while preserving weak GC pruning semantics.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::RefCell;

use boa_heap::{CellPtr, Heap, Trace, Visitor, WeakSlot, collection_epoch, weak_slot_ref};
use boa_jit_abi::ElementsKind;
use rustc_hash::FxHashMap;

use crate::object::cell::cell_header;
use crate::property::PropertyKey;

use super::{MAX_SHAPE_BRANCHES, SlotAttributes};

const SMALL_TRANSITION_LIMIT: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum TransitionKey {
    AddProperty(PropertyKey, SlotAttributes),
    ChangeAttributes(PropertyKey, SlotAttributes),
    ElementsKind(ElementsKind),
}

/// Controls whether a shape transition preserves or replaces the parent prototype.
#[derive(Debug, Clone, Copy)]
pub enum ProtoOverride {
    Keep,
    Set(Option<CellPtr>),
}

#[derive(Debug, Default)]
enum PropertyTransitionStorage {
    #[default]
    Empty,
    Single(TransitionKey, WeakSlot),
    Small(Vec<(TransitionKey, WeakSlot)>),
    Map(Box<FxHashMap<TransitionKey, WeakSlot>>),
}

#[derive(Debug, Default)]
struct PropertyTransitions {
    storage: PropertyTransitionStorage,
    insertions_since_prune: u8,
}

impl PropertyTransitions {
    fn len(&self) -> usize {
        match &self.storage {
            PropertyTransitionStorage::Empty => 0,
            PropertyTransitionStorage::Single(_, _) => 1,
            PropertyTransitionStorage::Small(entries) => entries.len(),
            PropertyTransitionStorage::Map(map) => map.len(),
        }
    }

    fn retain_live(&mut self) {
        match &mut self.storage {
            PropertyTransitionStorage::Empty => {}
            PropertyTransitionStorage::Single(_, slot) => {
                if slot.get().is_none() {
                    self.storage = PropertyTransitionStorage::Empty;
                }
            }
            PropertyTransitionStorage::Small(entries) => {
                entries.retain(|(_, slot)| slot.get().is_some());
                if entries.is_empty() {
                    self.storage = PropertyTransitionStorage::Empty;
                } else if entries.len() == 1
                    && let Some((k, v)) = entries.pop()
                {
                    self.storage = PropertyTransitionStorage::Single(k, v);
                }
            }
            PropertyTransitionStorage::Map(map) => {
                map.retain(|_, slot| slot.get().is_some());
                if map.is_empty() {
                    self.storage = PropertyTransitionStorage::Empty;
                }
            }
        }
    }

    fn lookup(&mut self, key: &TransitionKey) -> Option<CellPtr> {
        let mut saw_dead = false;
        let hit = match &self.storage {
            PropertyTransitionStorage::Empty => None,
            PropertyTransitionStorage::Single(k, slot) if k == key => {
                let hit = slot.get();
                saw_dead = hit.is_none();
                hit
            }
            PropertyTransitionStorage::Single(_, _) => None,
            PropertyTransitionStorage::Small(entries) => {
                if let Some((_, slot)) = entries.iter().find(|(k, _)| k == key) {
                    let hit = slot.get();
                    saw_dead = hit.is_none();
                    hit
                } else {
                    None
                }
            }
            PropertyTransitionStorage::Map(map) => {
                if let Some(slot) = map.get(key) {
                    let hit = slot.get();
                    saw_dead = hit.is_none();
                    hit
                } else {
                    None
                }
            }
        };
        if saw_dead {
            self.insertions_since_prune = 0;
            self.retain_live();
        }
        hit
    }

    fn insert(&mut self, key: TransitionKey, target: CellPtr) {
        let prev = self.insertions_since_prune;
        self.insertions_since_prune = prev.wrapping_add(1);
        if prev == u8::MAX {
            self.retain_live();
        }
        let slot = WeakSlot::new(Some(target));
        match &mut self.storage {
            PropertyTransitionStorage::Empty => {
                self.storage = PropertyTransitionStorage::Single(key, slot);
            }
            PropertyTransitionStorage::Single(existing_key, existing_slot)
                if *existing_key == key =>
            {
                *existing_slot = slot;
            }
            PropertyTransitionStorage::Single(_, _) => {
                let PropertyTransitionStorage::Single(old_key, old_slot) =
                    core::mem::take(&mut self.storage)
                else {
                    unreachable!();
                };
                self.storage =
                    PropertyTransitionStorage::Small(vec![(old_key, old_slot), (key, slot)]);
            }
            PropertyTransitionStorage::Small(entries) => {
                if let Some((_, existing_slot)) = entries.iter_mut().find(|(k, _)| *k == key) {
                    *existing_slot = slot;
                } else if entries.len() < SMALL_TRANSITION_LIMIT {
                    entries.push((key, slot));
                } else {
                    let mut map =
                        FxHashMap::with_capacity_and_hasher(entries.len() + 1, Default::default());
                    for (k, v) in entries.drain(..) {
                        map.insert(k, v);
                    }
                    map.insert(key, slot);
                    self.storage = PropertyTransitionStorage::Map(Box::new(map));
                }
            }
            PropertyTransitionStorage::Map(map) => {
                map.insert(key, slot);
            }
        }
    }

    fn trace_slots(&self, visitor: &mut Visitor) {
        match &self.storage {
            PropertyTransitionStorage::Empty => {}
            PropertyTransitionStorage::Single(_, slot) => {
                visitor.visit_weak_slot(weak_slot_ref(slot));
            }
            PropertyTransitionStorage::Small(entries) => {
                for (_, slot) in entries {
                    visitor.visit_weak_slot(weak_slot_ref(slot));
                }
            }
            PropertyTransitionStorage::Map(map) => {
                for slot in map.values() {
                    visitor.visit_weak_slot(weak_slot_ref(slot));
                }
            }
        }
    }

    fn collect_live_targets(&self, out: &mut Vec<CellPtr>) {
        match &self.storage {
            PropertyTransitionStorage::Empty => {}
            PropertyTransitionStorage::Single(_, slot) => {
                if let Some(cell) = slot.get() {
                    out.push(cell);
                }
            }
            PropertyTransitionStorage::Small(entries) => {
                out.extend(entries.iter().filter_map(|(_, slot)| slot.get()));
            }
            PropertyTransitionStorage::Map(map) => {
                out.extend(map.values().filter_map(WeakSlot::get));
            }
        }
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

    fn entry_count(&self) -> usize {
        let null_count = usize::from(self.null_target.is_some());
        let bucket_count: usize = self.buckets.values().map(Vec::len).sum();
        null_count + bucket_count
    }
}

#[derive(Debug, Default)]
struct TransitionsInner {
    properties: PropertyTransitions,
    prototypes: Option<Box<ProtoTransitions>>,
}

#[derive(Debug, Default)]
pub(super) struct TransitionsData(RefCell<TransitionsInner>);

impl Trace for TransitionsData {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.note_weak_container();
        let inner = self.0.borrow();
        inner.properties.trace_slots(visitor);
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
    pub(super) fn alloc_in(heap: &mut Heap) -> CellPtr {
        heap.alloc_managed_raw(Self::default())
    }

    pub(super) fn lookup_property(&self, key: &TransitionKey) -> Option<CellPtr> {
        self.0.borrow_mut().properties.lookup(key)
    }

    pub(super) fn insert_property(&self, key: TransitionKey, target: CellPtr) {
        self.0.borrow_mut().properties.insert(key, target);
    }

    pub(super) fn lookup_prototype(&self, proto: Option<CellPtr>) -> Option<CellPtr> {
        let mut inner = self.0.borrow_mut();
        inner.prototypes.as_mut()?.lookup(proto)
    }

    pub(super) fn insert_prototype(&self, proto: Option<CellPtr>, target: CellPtr) {
        let mut inner = self.0.borrow_mut();
        inner
            .prototypes
            .get_or_insert_with(Box::default)
            .insert(proto, target);
    }

    pub(super) fn live_property_branch_count(&self) -> usize {
        let mut inner = self.0.borrow_mut();
        if inner.properties.len() >= MAX_SHAPE_BRANCHES {
            inner.properties.retain_live();
        }
        inner.properties.len()
    }

    /// Drops dead weak transition entries and shrinks excess `Vec`/`FxHashMap` backing capacity.
    pub(super) fn prune_and_shrink(&self) {
        let Ok(mut inner) = self.0.try_borrow_mut() else {
            return;
        };
        inner.properties.retain_live();
        match &mut inner.properties.storage {
            PropertyTransitionStorage::Small(entries) => entries.shrink_to_fit(),
            PropertyTransitionStorage::Map(map) => map.shrink_to_fit(),
            PropertyTransitionStorage::Empty | PropertyTransitionStorage::Single(..) => {}
        }
        if let Some(ref mut protos) = inner.prototypes {
            if protos
                .null_target
                .as_ref()
                .is_some_and(|slot| slot.get().is_none())
            {
                protos.null_target = None;
            }
            protos.buckets.retain(|_, list| {
                list.retain(|e| e.weak_proto.get().is_some() && e.target.get().is_some());
                list.shrink_to_fit();
                !list.is_empty()
            });
            protos.buckets.shrink_to_fit();
            if protos.null_target.is_none() && protos.buckets.is_empty() {
                inner.prototypes = None;
            }
        }
    }

    pub(super) fn collect_live_targets(&self, out: &mut Vec<CellPtr>) {
        let inner = self.0.borrow();
        inner.properties.collect_live_targets(out);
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

    #[cfg(test)]
    pub(super) fn property_counts(&self) -> (usize, u8) {
        let inner = self.0.borrow();
        (
            inner.properties.len(),
            inner.properties.insertions_since_prune,
        )
    }

    pub(super) fn prototype_counts(&self) -> (usize, u8) {
        let inner = self.0.borrow();
        inner
            .prototypes
            .as_ref()
            .map_or((0, 0), |p| (p.entry_count(), p.insertions_since_prune))
    }
}
