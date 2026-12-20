//! Implements a set type that preserves insertion order with zero-alloc empty state,
//! single-probe tombstone removal, and zero-copy `RawValue` access.

use crate::{
    JsData, JsValue, builtins::map::ordered_map::FastMapBuildHasher, heap::HeapVal,
    object::JsObject,
};
#[cfg(feature = "jit")]
use crate::{
    builtins::map::ordered_map::canonicalize_raw_key,
    heap::{RawValue, raw_same_value_zero},
};
use boa_heap::{Trace, Visitor};
use hashbrown::HashTable;
use std::{cell::Cell, fmt::Debug, rc::Rc};

/// Insertion-ordered hash set backed by `hashbrown::HashTable<usize>` + dense `Vec<Option<HeapVal>>`.
#[derive(JsData)]
pub struct OrderedSet {
    table: HashTable<usize>,
    entries: Vec<Option<HeapVal>>,
    hasher: FastMapBuildHasher,
    lock: Option<Rc<Cell<u32>>>,
    empty_count: usize,
}

impl Default for OrderedSet {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for OrderedSet {
    fn clone(&self) -> Self {
        // See `OrderedMap::clone`: the source's iterators are not the copy's, and a copy that
        // carried the lock over could never compact.
        Self {
            table: self.table.clone(),
            entries: self.entries.clone(),
            hasher: self.hasher,
            lock: None,
            empty_count: self.empty_count,
        }
    }
}

impl Trace for OrderedSet {
    fn trace(&self, visitor: &mut Visitor) {
        for v in self.entries.iter().flatten() {
            v.trace(visitor);
        }
    }
}

impl Debug for OrderedSet {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        formatter
            .debug_set()
            .entries(self.entries.iter().flatten())
            .finish()
    }
}

impl OrderedSet {
    /// Creates a new empty `OrderedSet` with zero heap allocations.
    #[must_use]
    pub fn new() -> Self {
        Self {
            table: HashTable::new(),
            entries: Vec::new(),
            hasher: FastMapBuildHasher::default(),
            lock: None,
            empty_count: 0,
        }
    }

    /// Creates a new empty `OrderedSet` with the specified capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            table: HashTable::with_capacity(capacity),
            entries: Vec::with_capacity(capacity),
            hasher: FastMapBuildHasher::default(),
            lock: None,
            empty_count: 0,
        }
    }

    /// Return the number of elements in the set, including empty elements.
    #[must_use]
    pub fn full_len(&self) -> usize {
        self.entries.len()
    }

    /// Return the number of elements in the set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len() - self.empty_count
    }

    /// Returns true if the set contains no elements.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Insert a value in the set.
    ///
    /// Computes in **O(1)** time (amortized average).
    pub fn add(&mut self, value: JsValue) -> bool {
        let hash = self.hasher.hash_js_value(&value);
        let entries = &self.entries;
        if self
            .table
            .find(hash, |&i| {
                entries[i]
                    .as_ref()
                    .is_some_and(|v| v.equals_js_value(&value))
            })
            .is_some()
        {
            return false;
        }
        let new_idx = self.entries.len();
        self.entries.push(Some(HeapVal::from_js_value(value)));
        let hasher = self.hasher;
        let entries = &self.entries;
        self.table.insert_unique(hash, new_idx, |&i| {
            entries[i].as_ref().map_or(0, |v| hasher.hash_raw(v.raw()))
        });
        true
    }

    /// Zero-copy raw insertion without boxing `JsValue` or materializing `StringCell`s.
    #[cfg(feature = "jit")]
    #[inline]
    pub(crate) fn add_raw(&mut self, value: RawValue) -> bool {
        let value = canonicalize_raw_key(value);
        let hash = self.hasher.hash_raw(value);
        let entries = &self.entries;
        if self
            .table
            .find(hash, |&i| {
                entries[i]
                    .as_ref()
                    .is_some_and(|v| raw_same_value_zero(v.raw(), value))
            })
            .is_some()
        {
            return false;
        }
        let new_idx = self.entries.len();
        self.entries.push(Some(HeapVal::clone_from_raw(value)));
        let hasher = self.hasher;
        let entries = &self.entries;
        self.table.insert_unique(hash, new_idx, |&i| {
            entries[i].as_ref().map_or(0, |v| hasher.hash_raw(v.raw()))
        });
        true
    }

    /// Delete the `value` from the set and return true if successful.
    pub fn delete(&mut self, value: &JsValue) -> bool {
        let deleted = self.delete_in_place(value);
        self.compact();
        deleted
    }

    /// Deletes `value` and leaves a tombstone, never compacting.
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn delete_in_place(&mut self, value: &JsValue) -> bool {
        if self.table.is_empty() {
            return false;
        }
        let hash = self.hasher.hash_js_value(value);
        let entries = &self.entries;
        let Ok(entry) = self.table.find_entry(hash, |&i| {
            entries[i]
                .as_ref()
                .is_some_and(|v| v.equals_js_value(value))
        }) else {
            return false;
        };
        let (idx, _) = entry.remove();
        self.entries[idx] = None;
        self.empty_count += 1;
        true
    }

    /// Zero-copy raw deletion (single hash probe, in-place tombstone).
    #[cfg(feature = "jit")]
    #[inline]
    pub(crate) fn delete_raw(&mut self, value: RawValue) -> bool {
        if self.table.is_empty() {
            return false;
        }
        let value = canonicalize_raw_key(value);
        let hash = self.hasher.hash_raw(value);
        let entries = &self.entries;
        let Ok(entry) = self.table.find_entry(hash, |&i| {
            entries[i]
                .as_ref()
                .is_some_and(|v| raw_same_value_zero(v.raw(), value))
        }) else {
            return false;
        };
        let (idx, _) = entry.remove();
        self.entries[idx] = None;
        self.empty_count += 1;
        self.compact();
        true
    }

    /// Removes all elements in the set, preserving index slots while locked.
    pub fn clear(&mut self) {
        self.table.clear();
        if self.lock_count() == 0 {
            self.entries.clear();
            self.entries.shrink_to_fit();
            self.empty_count = 0;
            return;
        }

        for slot in &mut self.entries {
            *slot = None;
        }
        self.empty_count = self.entries.len();
    }

    /// Checks if a given value is present in the set.
    #[must_use]
    pub fn contains(&self, value: &JsValue) -> bool {
        if self.table.is_empty() {
            return false;
        }
        let hash = self.hasher.hash_js_value(value);
        self.table
            .find(hash, |&i| {
                self.entries[i]
                    .as_ref()
                    .is_some_and(|v| v.equals_js_value(value))
            })
            .is_some()
    }

    /// Zero-copy raw membership test.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn contains_raw(&self, value: RawValue) -> bool {
        if self.table.is_empty() {
            return false;
        }
        let value = canonicalize_raw_key(value);
        let hash = self.hasher.hash_raw(value);
        self.table
            .find(hash, |&i| {
                self.entries[i]
                    .as_ref()
                    .is_some_and(|v| raw_same_value_zero(v.raw(), value))
            })
            .is_some()
    }

    /// Get a value by index.
    #[must_use]
    pub fn get_index(&self, index: usize) -> Option<JsValue> {
        self.entries.get(index)?.as_ref().map(HeapVal::to_js_value)
    }

    /// Return an iterator over the values of the set, in their order.
    pub fn iter(&self) -> impl Iterator<Item = JsValue> {
        self.entries.iter().flatten().map(HeapVal::to_js_value)
    }

    #[inline]
    fn lock_count(&self) -> u32 {
        self.lock.as_ref().map_or(0, |l| l.get())
    }

    /// Returns a shared handle to this set's iterator lock counter for safe `Drop` without
    /// borrowing the set during GC finalization.
    pub(crate) fn lock_handle(&mut self) -> Rc<Cell<u32>> {
        Rc::clone(self.lock.get_or_insert_with(|| Rc::new(Cell::new(0))))
    }

    /// Increases the lock counter.
    pub(crate) fn lock(&mut self) {
        let lock = self.lock.get_or_insert_with(|| Rc::new(Cell::new(0)));
        lock.set(lock.get() + 1);
    }

    /// Decreases the lock counter and, if 0, removes all empty entries.
    pub(crate) fn unlock(&mut self) {
        let next = if let Some(lock) = &self.lock {
            let n = lock.get().saturating_sub(1);
            lock.set(n);
            n
        } else {
            0
        };
        if next == 0 {
            self.drop_tombstones();
        }
    }

    /// Removes tombstones once they outnumber live entries.
    fn compact(&mut self) {
        if self.lock_count() == 0 && self.empty_count * 2 > self.entries.len() {
            self.drop_tombstones();
        }
    }

    pub(crate) fn drop_tombstones(&mut self) {
        if self.empty_count == 0 {
            return;
        }
        self.entries.retain(Option::is_some);
        self.empty_count = 0;
        self.table.clear();
        let hasher = self.hasher;
        let entries = &self.entries;
        for (idx, entry) in entries.iter().enumerate() {
            if let Some(v) = entry {
                let h = hasher.hash_raw(v.raw());
                self.table.insert_unique(h, idx, |&i| {
                    entries[i]
                        .as_ref()
                        .map_or(0, |ev| hasher.hash_raw(ev.raw()))
                });
            }
        }
    }
}

#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug)]
pub struct SetLock<'a>(&'a JsObject<OrderedSet>);

impl<'a> SetLock<'a> {
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn new(js_object: &'a JsObject<OrderedSet>) -> Self {
        js_object.borrow_mut().data_mut().lock();
        Self(js_object)
    }
}

impl Drop for SetLock<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().data_mut().unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of a set is nobody's iteration: it starts unlocked, so it can compact. The copies the
    /// set operations take would otherwise be locked for good while `this` is being iterated.
    #[test]
    fn a_copy_of_a_locked_set_can_compact() {
        let mut set = OrderedSet::new();
        for i in 0..100 {
            set.add(JsValue::new(i));
        }
        set.lock();

        let mut copy = set.clone();
        for i in 0..60 {
            copy.delete(&JsValue::new(i));
        }

        assert_eq!(copy.len(), 40);
        assert_eq!(copy.full_len(), 49);
        set.unlock();
    }
}
