//! Ephemeron-backed weak key-value table [`HeapWeakMap`] for JS `WeakMap` and `WeakSet`.

#![forbid(unsafe_code)]

use core::cell::RefCell;
use core::fmt;
use std::collections::HashMap;

use boa_jit_abi::RawValue;

use crate::gc::Visitor;
use crate::raw::{CellPtr, EphemeronValueSlot, WeakSlot, ephemeron_value_slot_ref, weak_slot_ref};
use crate::trace::Trace;

/// Maximum entry slot count kept on the zero-allocation linear scan fast path before building the
/// stable identity-hash index.
const INDEX_THRESHOLD: usize = 16;

#[derive(Debug)]
struct WeakMapEntry {
    hash: u32,
    key: WeakSlot,
    value: EphemeronValueSlot,
}

#[derive(Default)]
struct WeakMapStorage {
    entries: Vec<WeakMapEntry>,
    /// Optional O(1) index mapping move-stable 32-bit identity hashes to slot indices in `entries`.
    /// Because moving GC updates `WeakSlot` in place without changing `hash` or slot indices, no
    /// rehash is ever needed after relocation.
    index: Option<HashMap<u32, Vec<usize>>>,
    /// Vacated slot indices (already removed from `index`) available for O(1) reuse when indexed.
    free_slots: Vec<usize>,
    /// Conservative flag tracking whether any entry was inserted under `hash == 0` via the
    /// legacy unhashed `insert` API.
    has_unhashed: bool,
}

fn index_push(index: &mut HashMap<u32, Vec<usize>>, hash: u32, idx: usize) {
    index.entry(hash).or_default().push(idx);
}

fn index_remove(index: &mut HashMap<u32, Vec<usize>>, hash: u32, idx: usize) {
    if let Some(bucket) = index.get_mut(&hash) {
        if let Some(pos) = bucket.iter().position(|&slot| slot == idx) {
            bucket.swap_remove(pos);
        }
        if bucket.is_empty() {
            index.remove(&hash);
        }
    }
}

impl WeakMapStorage {
    fn build_index(&mut self) {
        let mut map: HashMap<u32, Vec<usize>> = HashMap::with_capacity(self.entries.len());
        self.free_slots.clear();
        self.has_unhashed = false;
        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.key.get().is_some() {
                if entry.hash == 0 {
                    self.has_unhashed = true;
                }
                index_push(&mut map, entry.hash, idx);
            } else {
                self.free_slots.push(idx);
            }
        }
        self.index = Some(map);
    }

    fn find_in_bucket(&self, hash: u32, key: CellPtr) -> Option<usize> {
        let index = self.index.as_ref()?;
        let bucket = index.get(&hash)?;
        bucket
            .iter()
            .copied()
            .find(|&idx| self.entries[idx].key.get() == Some(key))
    }

    fn find_hashed(&self, key: CellPtr, hash: u32) -> Option<usize> {
        if self.index.is_some() {
            if let Some(idx) = self.find_in_bucket(hash, key) {
                return Some(idx);
            }
            if hash != 0 && self.has_unhashed {
                return self.find_in_bucket(0, key);
            }
            None
        } else {
            self.entries.iter().position(|e| e.key.get() == Some(key))
        }
    }

    /// Probes the bucket for `hash`, lazily recycling GC-cleared slots into `free_slots`.
    fn probe_and_prune_bucket(&mut self, hash: u32, key: CellPtr) -> Option<usize> {
        let index = self.index.as_mut()?;
        let bucket = index.get_mut(&hash)?;
        let mut found = None;
        let mut i = 0;
        while i < bucket.len() {
            let idx = bucket[i];
            match self.entries[idx].key.get() {
                Some(existing) if existing == key => {
                    found = Some(idx);
                    i += 1;
                }
                Some(_) => {
                    i += 1;
                }
                None => {
                    bucket.swap_remove(i);
                    self.entries[idx].hash = 0;
                    self.free_slots.push(idx);
                }
            }
        }
        if bucket.is_empty() {
            index.remove(&hash);
        }
        found
    }

    fn insert_linear(&mut self, key: CellPtr, hash: u32, value: RawValue) -> Option<RawValue> {
        let mut free_idx = None;
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            match entry.key.get() {
                Some(existing) if existing == key => {
                    let prev = entry.value.get();
                    entry.value.set(value);
                    if hash != 0 && entry.hash == 0 {
                        entry.hash = hash;
                    }
                    return Some(prev);
                }
                None if free_idx.is_none() => free_idx = Some(idx),
                Some(_) | None => {}
            }
        }
        if let Some(idx) = free_idx {
            self.entries[idx].hash = hash;
            self.entries[idx].key.set(Some(key));
            self.entries[idx].value.set(value);
            return None;
        }
        self.entries.push(WeakMapEntry {
            hash,
            key: WeakSlot::new(Some(key)),
            value: EphemeronValueSlot::new(value),
        });
        None
    }

    fn alloc_indexed_slot(&mut self, key: CellPtr, hash: u32, value: RawValue) {
        let idx = if let Some(free_idx) = self.free_slots.pop() {
            self.entries[free_idx].hash = hash;
            self.entries[free_idx].key.set(Some(key));
            self.entries[free_idx].value.set(value);
            free_idx
        } else {
            let new_idx = self.entries.len();
            self.entries.push(WeakMapEntry {
                hash,
                key: WeakSlot::new(Some(key)),
                value: EphemeronValueSlot::new(value),
            });
            new_idx
        };
        if hash == 0 {
            self.has_unhashed = true;
        }
        if let Some(index) = self.index.as_mut() {
            index_push(index, hash, idx);
        }
    }

    fn insert_hashed(&mut self, key: CellPtr, hash: u32, value: RawValue) -> Option<RawValue> {
        if self.index.is_none() {
            let prev = self.insert_linear(key, hash, value);
            if self.entries.len() > INDEX_THRESHOLD {
                self.build_index();
            }
            return prev;
        }

        if let Some(idx) = self.probe_and_prune_bucket(hash, key) {
            let prev = self.entries[idx].value.get();
            self.entries[idx].value.set(value);
            return Some(prev);
        }

        if hash != 0
            && self.has_unhashed
            && let Some(idx) = self.probe_and_prune_bucket(0, key)
        {
            let prev = self.entries[idx].value.get();
            self.entries[idx].value.set(value);
            self.entries[idx].hash = hash;
            if let Some(index) = self.index.as_mut() {
                index_remove(index, 0, idx);
                index_push(index, hash, idx);
            }
            return Some(prev);
        }

        self.alloc_indexed_slot(key, hash, value);
        None
    }

    fn insert_unhashed(&mut self, key: CellPtr, value: RawValue) -> Option<RawValue> {
        if self.index.is_none() {
            let prev = self.insert_linear(key, 0, value);
            if self.entries.len() > INDEX_THRESHOLD {
                self.build_index();
            }
            return prev;
        }

        if let Some(entry) = self.entries.iter().find(|e| e.key.get() == Some(key)) {
            let prev = entry.value.get();
            entry.value.set(value);
            return Some(prev);
        }

        self.alloc_indexed_slot(key, 0, value);
        None
    }

    fn remove_slot(&mut self, idx: usize) -> RawValue {
        if let Some(index) = self.index.as_mut() {
            let entry = &mut self.entries[idx];
            let prev = entry.value.get();
            let old_hash = entry.hash;
            entry.key.set(None);
            entry.value.set(RawValue::HOLE);
            entry.hash = 0;
            index_remove(index, old_hash, idx);
            self.free_slots.push(idx);
            prev
        } else {
            self.entries.swap_remove(idx).value.get()
        }
    }

    fn remove_hashed(&mut self, key: CellPtr, hash: u32) -> Option<RawValue> {
        let idx = if self.index.is_some() {
            self.probe_and_prune_bucket(hash, key).or_else(|| {
                if hash != 0 && self.has_unhashed {
                    self.probe_and_prune_bucket(0, key)
                } else {
                    None
                }
            })?
        } else {
            self.entries.iter().position(|e| e.key.get() == Some(key))?
        };
        Some(self.remove_slot(idx))
    }
}

/// Ephemeron-based mapping from weak [`CellPtr`] keys to arbitrary [`RawValue`] values.
///
/// During GC marking, a value's object target is kept alive only if its key is also marked live;
/// once a key is collected, GC clears the entry automatically and [`HeapWeakMap::compact`] or
/// subsequent insertions reclaim the vacated slot.
///
/// Callers with a move-stable 32-bit identity hash per key should prefer the `*_hashed` APIs
/// ([`Self::insert_hashed`], [`Self::get_hashed`], [`Self::contains_key_hashed`],
/// [`Self::remove_hashed`]) for O(1) lookups that remain valid across moving GC without rehashing.
#[derive(Default)]
pub struct HeapWeakMap {
    storage: RefCell<WeakMapStorage>,
    on_value_drop: Option<fn(RawValue)>,
}

impl HeapWeakMap {
    /// Creates an empty [`HeapWeakMap`] without a value drop callback.
    #[must_use]
    pub const fn new() -> Self {
        Self::new_inner(None)
    }

    /// Creates an empty [`HeapWeakMap`] that invokes `on_drop` for each non-`HOLE` value
    /// discarded when its key is collected by GC or when this map itself is dropped.
    ///
    /// Mutating methods that return a previous value ([`Self::insert`], [`Self::insert_hashed`],
    /// [`Self::remove`], [`Self::remove_hashed`]) return ownership to the caller without invoking
    /// `on_drop`.
    #[must_use]
    pub const fn with_value_drop(on_drop: fn(RawValue)) -> Self {
        Self::new_inner(Some(on_drop))
    }

    const fn new_inner(on_value_drop: Option<fn(RawValue)>) -> Self {
        Self {
            storage: RefCell::new(WeakMapStorage {
                entries: Vec::new(),
                index: None,
                free_slots: Vec::new(),
                has_unhashed: false,
            }),
            on_value_drop,
        }
    }

    /// Inserts or updates the mapping for `key`, returning the previous value if present.
    pub fn insert(&self, key: CellPtr, value: RawValue) -> Option<RawValue> {
        self.storage.borrow_mut().insert_unhashed(key, value)
    }

    /// Inserts or updates the mapping for `key` using its move-stable 32-bit identity `hash`,
    /// returning the previous value if present.
    pub fn insert_hashed(&self, key: CellPtr, hash: u32, value: RawValue) -> Option<RawValue> {
        self.storage.borrow_mut().insert_hashed(key, hash, value)
    }

    /// Looks up the value currently associated with `key`, if any.
    #[must_use]
    pub fn get(&self, key: CellPtr) -> Option<RawValue> {
        self.storage
            .borrow()
            .entries
            .iter()
            .find(|e| e.key.get() == Some(key))
            .map(|e| e.value.get())
    }

    /// Looks up the value currently associated with `key` using its move-stable 32-bit identity
    /// `hash`.
    #[must_use]
    pub fn get_hashed(&self, key: CellPtr, hash: u32) -> Option<RawValue> {
        let storage = self.storage.borrow();
        let idx = storage.find_hashed(key, hash)?;
        Some(storage.entries[idx].value.get())
    }

    /// Returns `true` if `key` is currently present in the map.
    #[must_use]
    pub fn contains_key(&self, key: CellPtr) -> bool {
        self.storage
            .borrow()
            .entries
            .iter()
            .any(|e| e.key.get() == Some(key))
    }

    /// Returns `true` if `key` is currently present in the map using its move-stable 32-bit
    /// identity `hash`.
    #[must_use]
    pub fn contains_key_hashed(&self, key: CellPtr, hash: u32) -> bool {
        self.storage.borrow().find_hashed(key, hash).is_some()
    }

    /// Removes `key` from the map, returning its associated value if it existed.
    pub fn remove(&self, key: CellPtr) -> Option<RawValue> {
        let mut storage = self.storage.borrow_mut();
        let idx = storage
            .entries
            .iter()
            .position(|e| e.key.get() == Some(key))?;
        Some(storage.remove_slot(idx))
    }

    /// Removes `key` from the map using its move-stable 32-bit identity `hash`, returning its
    /// associated value if it existed.
    pub fn remove_hashed(&self, key: CellPtr, hash: u32) -> Option<RawValue> {
        self.storage.borrow_mut().remove_hashed(key, hash)
    }

    /// Returns the number of currently live entries in the map.
    #[must_use]
    pub fn len(&self) -> usize {
        self.storage
            .borrow()
            .entries
            .iter()
            .filter(|e| e.key.get().is_some())
            .count()
    }

    /// Returns `true` if the map currently contains no live entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes all cleared dead entries from backing storage, shrinks excess capacity, and
    /// rebuilds (or drops, if small) the identity-hash index.
    pub fn compact(&self) {
        let mut storage = self.storage.borrow_mut();
        storage.entries.retain(|e| e.key.get().is_some());
        if storage.entries.capacity() > INDEX_THRESHOLD
            && storage.entries.len() * 4 <= storage.entries.capacity()
        {
            let target = storage.entries.len().max(8);
            storage.entries.shrink_to(target);
        }
        storage.free_slots.clear();
        storage.index = None;
        storage.has_unhashed = false;
        if storage.entries.len() > INDEX_THRESHOLD {
            storage.build_index();
        }
    }

    /// Returns the raw backing slot count (including cleared slots not yet compacted).
    #[must_use]
    pub fn raw_slot_count(&self) -> usize {
        self.storage.borrow().entries.len()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_indexed(&self) -> bool {
        self.storage.borrow().index.is_some()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn bucket_count(&self) -> usize {
        self.storage.borrow().index.as_ref().map_or(0, HashMap::len)
    }
}

impl Drop for HeapWeakMap {
    fn drop(&mut self) {
        let Some(on_drop) = self.on_value_drop else {
            return;
        };
        let storage = self.storage.get_mut();
        for entry in &storage.entries {
            if entry.key.get().is_some() {
                entry.key.set(None);
                let val = entry.value.get();
                entry.value.set(RawValue::HOLE);
                if !val.is_hole() {
                    on_drop(val);
                }
            }
        }
    }
}

impl Trace for HeapWeakMap {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.note_weak_container();
        let storage = self.storage.borrow();
        for entry in &storage.entries {
            if entry.key.get().is_some() {
                visitor.visit_ephemeron_value_with_drop(
                    weak_slot_ref(&entry.key),
                    ephemeron_value_slot_ref(&entry.value),
                    self.on_value_drop,
                );
            }
        }
    }
}

impl fmt::Debug for HeapWeakMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HeapWeakMap(live={}, slots={})",
            self.len(),
            self.raw_slot_count()
        )
    }
}
