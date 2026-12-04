use std::fmt::Debug;

use boa_heap::Trace;
use rustc_hash::FxHashMap;

use crate::heap::{HeapBox, HeapObj, HeapRefCell, HeapWeakBox, HeapWeakObj, gc_collection_epoch};
use crate::object::{JsObject, JsPrototype};

use super::{Inner as SharedShapeInner, TransitionKey};

/// Entry stored inside a hash bucket of the weak prototype transition table.
#[derive(Debug, Trace)]
struct ProtoEntry {
    weak_proto: HeapWeakObj,
    shape: HeapWeakBox<SharedShapeInner>,
}

impl ProtoEntry {
    fn is_alive(&self) -> bool {
        self.weak_proto.is_alive() && self.shape.is_upgradable()
    }

    /// Verifies that this weak key is still alive and refers to the exact same object as `target`.
    fn matches(&self, target: &JsObject) -> bool {
        self.weak_proto
            .upgrade()
            .is_some_and(|live| JsObject::equals(&live, target))
    }

    /// Verifies that this weak key is still alive and refers to the exact same object as `target`.
    fn matches_heap(&self, target: &HeapObj) -> bool {
        self.weak_proto
            .upgrade()
            .is_some_and(|live| target.equals_js_object(&live))
    }
}

/// Result of a read-only probe into [`PrototypeTransitionMap`].
enum ProbeOutcome {
    Hit(HeapWeakBox<SharedShapeInner>),
    MissClean,
    MissWithDead,
}

/// Maps property transition keys to weak [`SharedShapeInner`] targets.
#[derive(Debug, Trace)]
struct TransitionMap<T: Debug + Trace> {
    map: FxHashMap<T, HeapWeakBox<SharedShapeInner>>,

    /// Counts insertions since the last prune operation; wraps every 256 insertions.
    insertion_count_since_prune: u8,
}

impl<T: Debug + Trace> Default for TransitionMap<T> {
    fn default() -> Self {
        Self {
            map: FxHashMap::default(),
            insertion_count_since_prune: 0,
        }
    }
}

impl<T: Debug + Trace> TransitionMap<T> {
    fn get_and_increment_count(&mut self) -> u8 {
        let result = self.insertion_count_since_prune;
        self.insertion_count_since_prune = self.insertion_count_since_prune.wrapping_add(1);
        result
    }
}

/// Maps move-stable 32-bit prototype identity hashes to buckets of weak prototype transition
/// entries, alongside a dedicated slot for the `null` prototype.
#[derive(Debug, Trace)]
struct PrototypeTransitionMap {
    null_transition: Option<HeapWeakBox<SharedShapeInner>>,
    buckets: FxHashMap<u32, Vec<ProtoEntry>>,
    insertion_count_since_prune: u8,
    last_prune_epoch: u64,
}

impl Default for PrototypeTransitionMap {
    fn default() -> Self {
        Self {
            null_transition: None,
            buckets: FxHashMap::default(),
            insertion_count_since_prune: 0,
            last_prune_epoch: gc_collection_epoch(),
        }
    }
}

impl PrototypeTransitionMap {
    fn get_and_increment_count(&mut self) -> u8 {
        let result = self.insertion_count_since_prune;
        self.insertion_count_since_prune = self.insertion_count_since_prune.wrapping_add(1);
        result
    }

    fn retain_live(&mut self, epoch: u64) {
        self.last_prune_epoch = epoch;
        if self
            .null_transition
            .as_ref()
            .is_some_and(|shape| !shape.is_upgradable())
        {
            self.null_transition = None;
        }
        self.buckets.retain(|_, bucket| {
            bucket.retain(ProtoEntry::is_alive);
            !bucket.is_empty()
        });
    }

    fn prune_target(&mut self, target_hash: Option<u32>) {
        match target_hash {
            None => {
                if self
                    .null_transition
                    .as_ref()
                    .is_some_and(|shape| !shape.is_upgradable())
                {
                    self.null_transition = None;
                }
            }
            Some(hash) => {
                if let Some(bucket) = self.buckets.get_mut(&hash) {
                    bucket.retain(ProtoEntry::is_alive);
                    if bucket.is_empty() {
                        self.buckets.remove(&hash);
                    }
                }
            }
        }
    }

    fn probe_fast(&self, key: &JsPrototype, target_hash: Option<u32>) -> ProbeOutcome {
        match (key, target_hash) {
            (None, _) => match self.null_transition.as_ref() {
                None => ProbeOutcome::MissClean,
                Some(shape) if shape.is_upgradable() => ProbeOutcome::Hit(shape.clone()),
                Some(_) => ProbeOutcome::MissWithDead,
            },
            (Some(target), Some(hash)) => {
                let Some(bucket) = self.buckets.get(&hash) else {
                    return ProbeOutcome::MissClean;
                };
                let mut saw_dead = false;
                for entry in bucket {
                    if !entry.is_alive() {
                        saw_dead = true;
                    } else if entry.matches(target) {
                        return ProbeOutcome::Hit(entry.shape.clone());
                    }
                }
                if saw_dead {
                    ProbeOutcome::MissWithDead
                } else {
                    ProbeOutcome::MissClean
                }
            }
            (Some(_), None) => ProbeOutcome::MissClean,
        }
    }

    fn lookup_live(
        &self,
        key: &JsPrototype,
        target_hash: Option<u32>,
    ) -> Option<HeapWeakBox<SharedShapeInner>> {
        match self.probe_fast(key, target_hash) {
            ProbeOutcome::Hit(shape) => Some(shape),
            ProbeOutcome::MissClean | ProbeOutcome::MissWithDead => None,
        }
    }

    #[cfg(test)]
    fn entry_count(&self) -> usize {
        let null_count = usize::from(self.null_transition.is_some());
        let bucket_count: usize = self.buckets.values().map(Vec::len).sum();
        null_count + bucket_count
    }
}

/// The internal representation of [`ForwardTransition`].
#[derive(Default, Debug, Trace)]
struct Inner {
    properties: Option<Box<TransitionMap<TransitionKey>>>,
    prototypes: Option<Box<PrototypeTransitionMap>>,
}

/// Holds a forward reference to a previously created transition.
///
/// Both property and prototype transitions hold weak references so unreachable shapes and
/// prototype objects can be garbage collected without leaking.
#[derive(Default, Debug)]
pub(super) struct ForwardTransition {
    inner: HeapRefCell<Inner>,
}

impl Trace for ForwardTransition {
    #[inline]
    fn trace(&self, visitor: &mut boa_heap::Visitor) {
        visitor.note_weak_container();
        self.inner.trace(visitor);
    }
}

impl ForwardTransition {
    /// Insert a property transition.
    pub(super) fn insert_property(&self, key: TransitionKey, value: &HeapBox<SharedShapeInner>) {
        let mut this = self.inner.borrow_mut();
        let properties = this.properties.get_or_insert_with(Box::default);

        if properties.get_and_increment_count() == u8::MAX {
            properties.map.retain(|_, v| v.is_upgradable());
        }

        properties.map.insert(key, value.downgrade());
    }

    /// Insert a prototype transition keyed weakly by the prototype's stable identity hash.
    pub(super) fn insert_prototype(
        &self,
        key: Option<&HeapObj>,
        value: &HeapBox<SharedShapeInner>,
    ) {
        let mut this = self.inner.borrow_mut();
        let prototypes = this.prototypes.get_or_insert_with(Box::default);
        let epoch = gc_collection_epoch();

        if prototypes.get_and_increment_count() == u8::MAX || prototypes.last_prune_epoch != epoch {
            prototypes.retain_live(epoch);
        }

        let weak_shape = value.downgrade();
        let Some(proto) = key else {
            prototypes.null_transition = Some(weak_shape);
            return;
        };

        let hash = proto.identity_hash();
        let bucket = prototypes.buckets.entry(hash).or_default();
        bucket.retain(ProtoEntry::is_alive);
        if let Some(existing) = bucket.iter_mut().find(|entry| entry.matches_heap(proto)) {
            existing.shape = weak_shape;
        } else {
            bucket.push(ProtoEntry {
                weak_proto: proto.downgrade(),
                shape: weak_shape,
            });
        }
    }

    /// Get a property transition, returning [`None`] if absent.
    pub(super) fn get_property(
        &self,
        key: &TransitionKey,
    ) -> Option<HeapWeakBox<SharedShapeInner>> {
        let this = self.inner.borrow();
        let transitions = this.properties.as_ref()?;
        transitions.map.get(key).cloned()
    }

    /// Get a prototype transition, lazily pruning dead weak keys after GC collections or
    /// stale bucket entries.
    pub(super) fn get_prototype(&self, key: &JsPrototype) -> Option<HeapWeakBox<SharedShapeInner>> {
        let epoch = gc_collection_epoch();

        let (needs_epoch_prune, target_hash) = {
            let this = self.inner.borrow();
            let transitions = this.prototypes.as_ref()?;
            let hash = key.as_ref().map(JsObject::identity_hash);
            if transitions.last_prune_epoch == epoch {
                match transitions.probe_fast(key, hash) {
                    ProbeOutcome::Hit(shape) => return Some(shape),
                    ProbeOutcome::MissClean => return None,
                    ProbeOutcome::MissWithDead => (false, hash),
                }
            } else {
                (true, hash)
            }
        };

        let mut this = self.inner.borrow_mut();
        let transitions = this.prototypes.as_deref_mut()?;
        if needs_epoch_prune {
            transitions.retain_live(epoch);
        } else {
            transitions.prune_target(target_hash);
            return None;
        }

        transitions.lookup_live(key, target_hash)
    }

    /// Prunes the property [`HeapWeakBox`] entries that have been garbage collected.
    pub(super) fn prune_property_transitions(&self) {
        let mut this = self.inner.borrow_mut();
        let Some(transitions) = this.properties.as_deref_mut() else {
            return;
        };

        transitions.insertion_count_since_prune = 0;
        transitions.map.retain(|_, v| v.is_upgradable());
    }

    /// Prunes prototype entries whose weak prototype key or target shape has been collected.
    pub(super) fn prune_prototype_transitions(&self) {
        let mut this = self.inner.borrow_mut();
        let Some(transitions) = this.prototypes.as_deref_mut() else {
            return;
        };

        transitions.insertion_count_since_prune = 0;
        transitions.retain_live(gc_collection_epoch());
    }

    #[cfg(test)]
    pub(crate) fn property_transitions_count(&self) -> (usize, u8) {
        let this = self.inner.borrow();
        this.properties.as_ref().map_or((0, 0), |transitions| {
            (
                transitions.map.len(),
                transitions.insertion_count_since_prune,
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn prototype_transitions_count(&self) -> (usize, u8) {
        let this = self.inner.borrow();
        this.prototypes.as_ref().map_or((0, 0), |transitions| {
            (
                transitions.entry_count(),
                transitions.insertion_count_since_prune,
            )
        })
    }
}
