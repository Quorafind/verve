//! Implements a map type that preserves insertion order with zero-alloc empty state,
//! single-probe tombstone removal, and zero-copy `RawValue` access.

#[cfg(feature = "jit")]
use crate::heap::{ValueTag, raw_same_value_zero};
use crate::{
    JsData, JsValue,
    heap::{HeapVal, RawValue, hash_raw_value},
    object::JsObject,
};
use boa_heap::{Trace, Visitor};
use hashbrown::HashTable;
use std::{
    cell::Cell,
    collections::hash_map::RandomState,
    fmt::Debug,
    hash::{BuildHasher, Hash, Hasher},
    rc::Rc,
};

/// Fast seeded Fx-style hasher with `SplitMix` finalizer for `SwissTable` H2 entropy.
#[derive(Clone, Debug)]
pub(crate) struct FastMapHasher(u64);

impl FastMapHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    fn mix(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FastMapHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let word = u64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            self.mix(word);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let word = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            self.mix(u64::from(word));
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            let word = u16::from_ne_bytes([bytes[0], bytes[1]]);
            self.mix(u64::from(word));
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.mix(u64::from(b));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.mix(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.mix(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.mix(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.mix(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        let mut h = self.0;
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^ (h >> 33)
    }
}

/// Per-collection randomly seeded [`BuildHasher`] producing [`FastMapHasher`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct FastMapBuildHasher {
    seed: u64,
}

impl Default for FastMapBuildHasher {
    #[inline]
    fn default() -> Self {
        thread_local! {
            static NEXT_SEED: Cell<u64> = Cell::new(RandomState::new().hash_one(0u64));
        }
        let seed = NEXT_SEED.with(|s| {
            let next = s.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
            s.set(next);
            next
        });
        Self { seed }
    }
}

impl BuildHasher for FastMapBuildHasher {
    type Hasher = FastMapHasher;

    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastMapHasher(self.seed)
    }
}

impl FastMapBuildHasher {
    #[inline]
    pub(crate) fn hash_raw(self, raw: RawValue) -> u64 {
        let mut h = FastMapHasher(self.seed);
        hash_raw_value(raw, &mut h);
        h.finish()
    }

    #[inline]
    pub(crate) fn hash_js_value(self, value: &JsValue) -> u64 {
        let mut h = FastMapHasher(self.seed);
        value.hash(&mut h);
        h.finish()
    }
}

/// Canonicalizes a raw collection key per ECMAScript `CanonicalizeKeyedCollectionKey` (`-0` -> `+0`).
#[cfg(feature = "jit")]
#[inline]
#[must_use]
pub(crate) fn canonicalize_raw_key(raw: RawValue) -> RawValue {
    if raw.tag() == ValueTag::Float64 && raw.as_f64() == Some(0.0) {
        RawValue::from_i32(0)
    } else {
        raw
    }
}

/// Maps a logical map value type `V` to its in-heap storage slot inside [`OrderedMap`].
pub trait MapValue: Sized {
    /// Underlying storage slot stored in the map.
    type Slot;

    /// Wraps a logical value into its in-heap slot.
    fn into_slot(self) -> Self::Slot;

    /// Unwraps an in-heap slot back into the logical value.
    fn from_slot(slot: Self::Slot) -> Self;

    /// Extracts a logical value from an in-heap slot.
    fn to_value(slot: &Self::Slot) -> Self;

    /// Returns an inert placeholder slot used when overwriting removed tombstones.
    fn empty_slot() -> Self::Slot;
}

impl MapValue for JsValue {
    type Slot = HeapVal;

    #[inline]
    fn into_slot(self) -> Self::Slot {
        HeapVal::from_js_value(self)
    }

    #[inline]
    fn from_slot(slot: Self::Slot) -> Self {
        slot.into_js_value()
    }

    #[inline]
    fn to_value(slot: &Self::Slot) -> Self {
        slot.to_js_value()
    }

    #[inline]
    fn empty_slot() -> Self::Slot {
        HeapVal::undefined()
    }
}

impl MapValue for HeapVal {
    type Slot = Self;

    #[inline]
    fn into_slot(self) -> Self::Slot {
        self
    }

    #[inline]
    fn from_slot(slot: Self::Slot) -> Self {
        slot
    }

    #[inline]
    fn to_value(slot: &Self::Slot) -> Self {
        slot.clone()
    }

    #[inline]
    fn empty_slot() -> Self::Slot {
        Self::undefined()
    }
}

#[cfg(test)]
impl MapValue for i32 {
    type Slot = Self;

    #[inline]
    fn into_slot(self) -> Self::Slot {
        self
    }

    #[inline]
    fn from_slot(slot: Self::Slot) -> Self {
        slot
    }

    #[inline]
    fn to_value(slot: &Self::Slot) -> Self {
        *slot
    }

    #[inline]
    fn empty_slot() -> Self::Slot {
        0
    }
}

/// Dense entry storing the precomputed 64-bit key hash alongside `(key, value)`.
///
/// Tombstones store `key = HeapVal::hole()` (an internal sentinel never exposed to JS) and an
/// inert `empty_slot()` value, keeping `size_of::<MapEntry<HeapVal>>() == 24` with zero overhead
/// over `Option<(HeapVal, HeapVal)>` while making `HashTable` growth rehashes O(1) per entry.
#[derive(Clone, Debug)]
struct MapEntry<S> {
    hash: u64,
    key: HeapVal,
    val: S,
}

const _: () = {
    assert!(size_of::<MapEntry<HeapVal>>() == 24);
};

impl<S> MapEntry<S> {
    #[inline]
    fn is_live(&self) -> bool {
        !self.key.is_hole()
    }
}

/// Insertion-ordered hash map backed by `hashbrown::HashTable<usize>` + dense `Vec<MapEntry<S>>`.
///
/// Empty maps perform zero heap allocations; removals leave in-place `HOLE` tombstones in
/// `entries` without occupying hash buckets.
#[derive(JsData)]
pub struct OrderedMap<V: MapValue> {
    table: HashTable<usize>,
    entries: Vec<MapEntry<V::Slot>>,
    hasher: FastMapBuildHasher,
    lock: Option<Rc<Cell<u32>>>,
    empty_count: usize,
}

impl<V: MapValue> Clone for OrderedMap<V>
where
    V::Slot: Clone,
{
    fn clone(&self) -> Self {
        // The lock counts the iterators of the map this copy was taken from; it says nothing about
        // the copy, which nobody iterates yet. Carrying it over left the copy locked for good.
        Self {
            table: self.table.clone(),
            entries: self.entries.clone(),
            hasher: self.hasher,
            lock: None,
            empty_count: self.empty_count,
        }
    }
}

impl<V: MapValue> Trace for OrderedMap<V>
where
    V::Slot: Trace,
{
    fn trace(&self, visitor: &mut Visitor) {
        for entry in &self.entries {
            if entry.is_live() {
                entry.key.trace(visitor);
                entry.val.trace(visitor);
            }
        }
    }
}

impl<V: MapValue> Debug for OrderedMap<V>
where
    V::Slot: Debug,
{
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        formatter
            .debug_map()
            .entries(
                self.entries
                    .iter()
                    .filter(|e| e.is_live())
                    .map(|e| (&e.key, &e.val)),
            )
            .finish()
    }
}

impl<V: MapValue> Default for OrderedMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V: MapValue> OrderedMap<V> {
    /// Creates a new empty `OrderedMap` with zero heap allocations.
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

    /// Creates a new empty `OrderedMap` with the specified capacity.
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

    /// Return the number of key-value pairs in the map, including empty values.
    ///
    /// Computes in **O(1)** time.
    #[must_use]
    pub fn full_len(&self) -> usize {
        self.entries.len()
    }

    /// Gets the number of key-value pairs in the map, not including empty values.
    ///
    /// Computes in **O(1)** time.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len() - self.empty_count
    }

    /// Returns true if the map contains no elements.
    ///
    /// Computes in **O(1)** time.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Insert a key-value pair in the map.
    ///
    /// Computes in **O(1)** time (amortized average).
    pub fn insert(&mut self, key: JsValue, value: V) -> Option<V> {
        let hash = self.hasher.hash_js_value(&key);
        if self.entries.is_empty() {
            self.entries.reserve(8);
            self.table.reserve(8, |&i| self.entries[i].hash);
        }
        let entries = &mut self.entries;
        match self.table.entry(
            hash,
            |&i| {
                let e = &entries[i];
                e.hash == hash && e.is_live() && e.key.equals_js_value(&key)
            },
            |&i| entries[i].hash,
        ) {
            hashbrown::hash_table::Entry::Occupied(occ) => {
                let idx = *occ.get();
                let prev = std::mem::replace(&mut entries[idx].val, value.into_slot());
                Some(V::from_slot(prev))
            }
            hashbrown::hash_table::Entry::Vacant(vac) => {
                let new_idx = entries.len();
                entries.push(MapEntry {
                    hash,
                    key: HeapVal::from_js_value(key),
                    val: value.into_slot(),
                });
                vac.insert(new_idx);
                None
            }
        }
    }

    /// Remove the key-value pair equivalent to `key` and return its value.
    ///
    /// Computes in **O(1)** time (single hash probe, amortized average).
    pub fn remove(&mut self, key: &JsValue) -> Option<V> {
        if self.table.is_empty() {
            return None;
        }
        let hash = self.hasher.hash_js_value(key);
        let entries = &self.entries;
        let entry = self
            .table
            .find_entry(hash, |&i| {
                let e = &entries[i];
                e.hash == hash && e.is_live() && e.key.equals_js_value(key)
            })
            .ok()?;
        let (idx, _) = entry.remove();
        let slot = &mut self.entries[idx];
        slot.hash = 0;
        slot.key = HeapVal::hole();
        let removed_val = std::mem::replace(&mut slot.val, V::empty_slot());
        self.empty_count += 1;
        self.compact();
        Some(V::from_slot(removed_val))
    }

    /// Removes all elements from the map and resets the counter of empty entries.
    pub fn clear(&mut self) {
        self.table.clear();
        if self.lock_count() == 0 {
            self.entries.clear();
            self.entries.shrink_to_fit();
            self.empty_count = 0;
            return;
        }

        for slot in &mut self.entries {
            slot.hash = 0;
            slot.key = HeapVal::hole();
            slot.val = V::empty_slot();
        }
        self.empty_count = self.entries.len();
    }

    /// Return the value stored for `key`, if it is present, else `None`.
    ///
    /// Computes in **O(1)** time (average).
    #[must_use]
    pub fn get(&self, key: &JsValue) -> Option<V> {
        if self.table.is_empty() {
            return None;
        }
        let hash = self.hasher.hash_js_value(key);
        let &idx = self.table.find(hash, |&i| {
            let e = &self.entries[i];
            e.hash == hash && e.is_live() && e.key.equals_js_value(key)
        })?;
        Some(V::to_value(&self.entries[idx].val))
    }

    /// Get a key-value pair by index.
    ///
    /// Valid indices are `0 <= index < self.full_len()`.
    #[must_use]
    pub fn get_index(&self, index: usize) -> Option<(JsValue, V)> {
        let e = self.entries.get(index)?;
        e.is_live()
            .then(|| (e.key.to_js_value(), V::to_value(&e.val)))
    }

    /// Return an iterator over the key-value pairs of the map, in their order.
    pub fn iter(&self) -> impl Iterator<Item = (JsValue, V)> {
        self.entries
            .iter()
            .filter(|e| e.is_live())
            .map(|e| (e.key.to_js_value(), V::to_value(&e.val)))
    }

    /// Return `true` if an equivalent to `key` exists in the map.
    #[must_use]
    pub fn contains_key(&self, key: &JsValue) -> bool {
        if self.table.is_empty() {
            return false;
        }
        let hash = self.hasher.hash_js_value(key);
        self.table
            .find(hash, |&i| {
                let e = &self.entries[i];
                e.hash == hash && e.is_live() && e.key.equals_js_value(key)
            })
            .is_some()
    }

    #[inline]
    fn lock_count(&self) -> u32 {
        self.lock.as_ref().map_or(0, |l| l.get())
    }

    /// Returns a shared handle to this map's iterator lock counter for safe `Drop` without
    /// borrowing the map during GC finalization.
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

    /// Removes tombstones once they outnumber live entries (amortized O(1) per `remove`).
    fn compact(&mut self) {
        if self.lock_count() == 0 && self.empty_count * 2 > self.entries.len() {
            self.drop_tombstones();
        }
    }

    pub(crate) fn drop_tombstones(&mut self) {
        if self.empty_count == 0 {
            return;
        }
        self.entries.retain(MapEntry::is_live);
        self.empty_count = 0;
        self.table.clear();
        let entries = &self.entries;
        for (idx, entry) in entries.iter().enumerate() {
            self.table
                .insert_unique(entry.hash, idx, |&i| entries[i].hash);
        }
    }
}

impl OrderedMap<JsValue> {
    /// Zero-copy raw entry lookup by dense index without materializing `StringCell`s.
    #[inline]
    #[must_use]
    pub(crate) fn get_index_raw(&self, index: usize) -> Option<(RawValue, RawValue)> {
        let e = self.entries.get(index)?;
        e.is_live().then(|| (e.key.raw(), e.val.raw()))
    }

    /// Zero-copy raw lookup without boxing `JsValue` or materializing `StringCell`s.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn get_raw(&self, key: RawValue) -> Option<RawValue> {
        if self.table.is_empty() {
            return None;
        }
        let key = canonicalize_raw_key(key);
        let hash = self.hasher.hash_raw(key);
        let &idx = self.table.find(hash, |&i| {
            let e = &self.entries[i];
            e.hash == hash && e.is_live() && raw_same_value_zero(e.key.raw(), key)
        })?;
        Some(self.entries[idx].val.raw())
    }

    /// Zero-copy raw membership test without boxing `JsValue` or materializing `StringCell`s.
    #[cfg(feature = "jit")]
    #[inline]
    #[must_use]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn contains_raw(&self, key: RawValue) -> bool {
        if self.table.is_empty() {
            return false;
        }
        let key = canonicalize_raw_key(key);
        let hash = self.hasher.hash_raw(key);
        self.table
            .find(hash, |&i| {
                let e = &self.entries[i];
                e.hash == hash && e.is_live() && raw_same_value_zero(e.key.raw(), key)
            })
            .is_some()
    }

    /// Zero-copy raw insert/update without boxing `JsValue` or materializing `StringCell`s.
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn insert_raw(&mut self, key: RawValue, value: RawValue) {
        let key = canonicalize_raw_key(key);
        let hash = self.hasher.hash_raw(key);
        if self.entries.is_empty() {
            self.entries.reserve(8);
            self.table.reserve(8, |&i| self.entries[i].hash);
        }
        let entries = &mut self.entries;
        match self.table.entry(
            hash,
            |&i| {
                let e = &entries[i];
                e.hash == hash && e.is_live() && raw_same_value_zero(e.key.raw(), key)
            },
            |&i| entries[i].hash,
        ) {
            hashbrown::hash_table::Entry::Occupied(occ) => {
                let idx = *occ.get();
                entries[idx].val = HeapVal::clone_from_raw(value);
            }
            hashbrown::hash_table::Entry::Vacant(vac) => {
                let new_idx = entries.len();
                entries.push(MapEntry {
                    hash,
                    key: HeapVal::clone_from_raw(key),
                    val: HeapVal::clone_from_raw(value),
                });
                vac.insert(new_idx);
            }
        }
    }

    /// Zero-copy raw deletion (single hash probe, in-place tombstone).
    #[cfg(feature = "jit")]
    #[inline]
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn remove_raw(&mut self, key: RawValue) -> bool {
        if self.table.is_empty() {
            return false;
        }
        let key = canonicalize_raw_key(key);
        let hash = self.hasher.hash_raw(key);
        let entries = &self.entries;
        let Ok(entry) = self.table.find_entry(hash, |&i| {
            let e = &entries[i];
            e.hash == hash && e.is_live() && raw_same_value_zero(e.key.raw(), key)
        }) else {
            return false;
        };
        let (idx, _) = entry.remove();
        let slot = &mut self.entries[idx];
        slot.hash = 0;
        slot.key = HeapVal::hole();
        slot.val = HeapVal::undefined();
        self.empty_count += 1;
        self.compact();
        true
    }
}

#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug)]
pub struct MapLock<'a, V: MapValue + 'static>(&'a JsObject<OrderedMap<V>>)
where
    V::Slot: Trace + 'static;

impl<'a, V: MapValue + 'static> MapLock<'a, V>
where
    V::Slot: Trace + 'static,
{
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn new(js_object: &'a JsObject<OrderedMap<V>>) -> Self {
        js_object.borrow_mut().data_mut().lock();
        Self(js_object)
    }
}

impl<V: MapValue + 'static> Drop for MapLock<'_, V>
where
    V::Slot: Trace + 'static,
{
    fn drop(&mut self) {
        self.0.borrow_mut().data_mut().unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_compacts_once_tombstones_outnumber_the_entries() {
        let mut map = OrderedMap::new();
        for i in 0..100 {
            map.insert(JsValue::new(i), JsValue::new(i));
        }
        for i in 0..60 {
            map.remove(&JsValue::new(i));
        }

        // `full_len` counts the slots of the index map, tombstones included. The 51st deletion left the
        // tombstones outnumbering the entries that were left, so that one dropped them; the nine after
        // it left nine tombstones, in 49 slots for the 40 entries that remain.
        assert_eq!(map.len(), 40);
        assert_eq!(map.full_len(), 49);
        assert_eq!(map.get(&JsValue::new(60)), Some(JsValue::new(60)));
    }

    /// A copy of a map is nobody's iteration: it starts unlocked, so it can compact.
    #[test]
    fn a_copy_of_a_locked_map_can_compact() {
        let mut map = OrderedMap::new();
        for i in 0..100 {
            map.insert(JsValue::new(i), JsValue::new(i));
        }
        map.lock();

        let mut copy = map.clone();
        for i in 0..60 {
            copy.remove(&JsValue::new(i));
        }

        assert_eq!(copy.len(), 40);
        assert_eq!(copy.full_len(), 49);
        map.unlock();
    }
}
