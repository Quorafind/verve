use std::fmt::Debug;

use boa_gc::{Finalize, Trace};
use rustc_hash::FxHashMap;

use crate::heap::{HeapBox, HeapRefCell, HeapWeakBox, HeapWeakObj, gc_collection_epoch};
use crate::object::{JsObject, JsPrototype};

use super::{Inner as SharedShapeInner, TransitionKey};

/// Weak prototype identity key used by [`ForwardTransition`] so prototype transition caches
/// never retain strong references to unreachable prototype objects.
#[derive(Debug, Clone, Trace, Finalize)]
enum WeakProtoKey {
    /// Represents the `null` prototype (`None`).
    Null,
    /// Weak reference paired with the prototype's immutable allocation address for O(1) indexing.
    Object { addr: usize, weak: HeapWeakObj },
}

impl WeakProtoKey {
    fn proto_addr(prototype: &JsPrototype) -> usize {
        prototype.as_ref().map_or(0, |obj| {
            std::ptr::from_ref(obj.as_ref()).cast::<()>() as usize
        })
    }

    fn from_heap_prototype(prototype: Option<&crate::heap::HeapObj>) -> Self {
        match prototype {
            None => Self::Null,
            Some(obj) => Self::Object {
                addr: obj.addr(),
                weak: obj.downgrade(),
            },
        }
    }

    const fn addr(&self) -> usize {
        match self {
            Self::Null => 0,
            Self::Object { addr, .. } => *addr,
        }
    }

    fn is_alive(&self) -> bool {
        match self {
            Self::Null => true,
            Self::Object { weak, .. } => weak.is_alive(),
        }
    }

    /// Verifies that this weak key is still alive and refers to the exact same prototype as `proto`.
    ///
    /// Guards against allocator address reuse (ABA) by upgrading the weak handle and checking
    /// object identity.
    fn matches_prototype(&self, proto: &JsPrototype) -> bool {
        match (self, proto) {
            (Self::Null, None) => true,
            (Self::Object { weak, .. }, Some(target)) => weak
                .upgrade()
                .is_some_and(|live| JsObject::equals(&live, target)),
            _ => false,
        }
    }
}

/// Entry stored in the weak prototype transition map.
#[derive(Debug, Trace, Finalize)]
struct PrototypeTransition {
    key: WeakProtoKey,
    shape: HeapWeakBox<SharedShapeInner>,
}

impl PrototypeTransition {
    fn is_alive(&self) -> bool {
        self.key.is_alive() && self.shape.is_upgradable()
    }
}

/// Maps property transition keys to weak [`SharedShapeInner`] targets.
#[derive(Debug, Trace, Finalize)]
struct TransitionMap<T: Debug + Trace + Finalize> {
    map: FxHashMap<T, HeapWeakBox<SharedShapeInner>>,

    /// Counts insertions since the last prune operation; wraps every 256 insertions.
    insertion_count_since_prune: u8,
}

impl<T: Debug + Trace + Finalize> Default for TransitionMap<T> {
    fn default() -> Self {
        Self {
            map: FxHashMap::default(),
            insertion_count_since_prune: 0,
        }
    }
}

impl<T: Debug + Trace + Finalize> TransitionMap<T> {
    fn get_and_increment_count(&mut self) -> u8 {
        let result = self.insertion_count_since_prune;
        self.insertion_count_since_prune = self.insertion_count_since_prune.wrapping_add(1);
        result
    }
}

/// Maps prototype addresses to weak prototype transition entries.
#[derive(Debug, Trace, Finalize)]
struct PrototypeTransitionMap {
    map: FxHashMap<usize, PrototypeTransition>,
    insertion_count_since_prune: u8,
    last_prune_epoch: u64,
}

impl Default for PrototypeTransitionMap {
    fn default() -> Self {
        Self {
            map: FxHashMap::default(),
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
        self.map.retain(|_, entry| entry.is_alive());
    }
}

/// The internal representation of [`ForwardTransition`].
#[derive(Default, Debug, Trace, Finalize)]
struct Inner {
    properties: Option<Box<TransitionMap<TransitionKey>>>,
    prototypes: Option<Box<PrototypeTransitionMap>>,
}

/// Holds a forward reference to a previously created transition.
///
/// Both property and prototype transitions hold weak references so unreachable shapes and
/// prototype objects can be garbage collected without leaking.
#[derive(Default, Debug, Trace, Finalize)]
pub(super) struct ForwardTransition {
    inner: HeapRefCell<Inner>,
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

    /// Insert a prototype transition keyed weakly by prototype identity.
    pub(super) fn insert_prototype(
        &self,
        key: Option<&crate::heap::HeapObj>,
        value: &HeapBox<SharedShapeInner>,
    ) {
        let mut this = self.inner.borrow_mut();
        let prototypes = this.prototypes.get_or_insert_with(Box::default);
        let epoch = gc_collection_epoch();

        if prototypes.get_and_increment_count() == u8::MAX || prototypes.last_prune_epoch != epoch {
            prototypes.retain_live(epoch);
        }

        let weak_key = WeakProtoKey::from_heap_prototype(key);
        let addr = weak_key.addr();
        prototypes.map.insert(
            addr,
            PrototypeTransition {
                key: weak_key,
                shape: value.downgrade(),
            },
        );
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
    /// stale address collisions.
    pub(super) fn get_prototype(&self, key: &JsPrototype) -> Option<HeapWeakBox<SharedShapeInner>> {
        let addr = WeakProtoKey::proto_addr(key);
        let epoch = gc_collection_epoch();

        let (needs_epoch_prune, stale_addr) = {
            let this = self.inner.borrow();
            let transitions = this.prototypes.as_ref()?;
            if transitions.last_prune_epoch == epoch {
                let entry = transitions.map.get(&addr)?;
                if entry.key.matches_prototype(key) {
                    return Some(entry.shape.clone());
                }
                (false, true)
            } else {
                (true, false)
            }
        };

        let mut this = self.inner.borrow_mut();
        let transitions = this.prototypes.as_deref_mut()?;
        if needs_epoch_prune {
            transitions.retain_live(epoch);
        } else if stale_addr {
            transitions.map.remove(&addr);
            return None;
        }

        let entry = transitions.map.get(&addr)?;
        if entry.key.matches_prototype(key) {
            Some(entry.shape.clone())
        } else {
            transitions.map.remove(&addr);
            None
        }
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
                transitions.map.len(),
                transitions.insertion_count_since_prune,
            )
        })
    }
}
