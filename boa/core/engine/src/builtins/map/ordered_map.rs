//! Implements a map type that preserves insertion order.

use crate::{JsData, JsValue, heap::HeapVal, object::JsObject};
use boa_heap::{Trace, Visitor};
use indexmap::{Equivalent, IndexMap};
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
}
#[derive(PartialEq, Eq, Clone, Debug)]
pub(crate) enum MapKey {
    Key(HeapVal),
    Empty(usize), // Necessary to ensure empty keys are still unique.
}

// This ensures that a MapKey::Key(value) hashes to the same as value. The derived PartialEq implementation still holds.
impl Hash for MapKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Key(v) => v.hash(state),
            Self::Empty(e) => e.hash(state),
        }
    }
}

impl Equivalent<MapKey> for JsValue {
    fn equivalent(&self, key: &MapKey) -> bool {
        match key {
            MapKey::Key(v) => v.equals_js_value(self),
            MapKey::Empty(_) => false,
        }
    }
}

/// A structure wrapping `indexmap::IndexMap`.
#[derive(JsData)]
pub struct OrderedMap<V: MapValue> {
    map: IndexMap<MapKey, Option<V::Slot>, FastMapBuildHasher>,
    lock: Option<Rc<Cell<u32>>>,
    empty_count: usize,
}

impl<V: MapValue> Clone for OrderedMap<V>
where
    V::Slot: Clone,
{
    fn clone(&self) -> Self {
        // The lock counts the iterators of the map this copy was taken from; it says nothing about
        // the copy, which nobody iterates yet. Carrying it over left the copy — `Set.prototype
        // .difference` and its siblings copy a set that may be being iterated — locked for good,
        // and a locked map never compacts.
        Self {
            map: self.map.clone(),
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
        for (k, v) in &self.map {
            if let MapKey::Key(key) = k {
                key.trace(visitor);
            }
            v.trace(visitor);
        }
    }
}

impl<V: MapValue> Debug for OrderedMap<V>
where
    V::Slot: Debug,
{
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        self.map.fmt(formatter)
    }
}

impl<V: MapValue> Default for OrderedMap<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V: MapValue> OrderedMap<V> {
    /// Creates a new empty `OrderedMap`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            map: IndexMap::with_hasher(FastMapBuildHasher::default()),
            lock: None,
            empty_count: 0,
        }
    }

    /// Creates a new empty `OrderedMap` with the specified capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            map: IndexMap::with_capacity_and_hasher(capacity, FastMapBuildHasher::default()),
            lock: None,
            empty_count: 0,
        }
    }

    /// Return the number of key-value pairs in the map, including empty values.
    ///
    /// Computes in **O(1)** time.
    #[must_use]
    pub fn full_len(&self) -> usize {
        self.map.len()
    }

    /// Gets the number of key-value pairs in the map, not including empty values.
    ///
    /// Computes in **O(1)** time.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len() - self.empty_count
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
    /// If an equivalent key already exists in the map: the key remains and
    /// retains in its place in the order, its corresponding value is updated
    /// with `value` and the older value is returned inside `Some(_)`.
    ///
    /// If no equivalent key existed in the map: the new key-value pair is
    /// inserted, last in order, and `None` is returned.
    ///
    /// Computes in **O(1)** time (amortized average).
    pub fn insert(&mut self, key: JsValue, value: V) -> Option<V> {
        self.map
            .insert(
                MapKey::Key(HeapVal::from_js_value(key)),
                Some(value.into_slot()),
            )
            .flatten()
            .map(V::from_slot)
    }

    /// Remove the key-value pair equivalent to `key` and return
    /// its value.
    ///
    /// The pair is replaced by a tombstone, so the entries after it keep their place in the
    /// order; [`full_len`][Self::full_len] counts the tombstones, [`len`][Self::len] does not.
    ///
    /// Return `None` if `key` is not in map.
    ///
    /// Computes in **O(1)** time (amortized average).
    pub fn remove(&mut self, key: &JsValue) -> Option<V> {
        let idx = self.map.get_index_of(key)?;

        // `shift_remove` moves every entry after the removed one, which made deleting half the
        // keys of a map quadratic. A tombstone leaves a hole instead, O(1); the iterators skip
        // it, so the order they see is the same.
        self.map.insert(MapKey::Empty(self.empty_count), None);
        self.empty_count += 1;
        let value = self
            .map
            .swap_remove_index(idx)
            .and_then(|(_, v)| v)
            .map(V::from_slot);
        self.compact();
        value
    }

    /// Removes all elements from the map and resets the counter of
    /// empty entries.
    ///
    /// An iterator holds the lock and reads entries by index, and the specification only empties
    /// each entry's key and value rather than removing it, so a locked map keeps the length and
    /// replaces every entry with a tombstone: the iterator keeps counting from where it was and
    /// goes on to see entries inserted after the `clear()`.
    pub fn clear(&mut self) {
        if self.lock_count() == 0 {
            self.map.clear();
            self.map.shrink_to_fit();
            self.empty_count = 0;
            return;
        }

        let len = self.map.len();
        self.map = IndexMap::with_capacity_and_hasher(len, FastMapBuildHasher::default());
        for index in 0..len {
            self.map.insert(MapKey::Empty(index), None);
        }
        self.empty_count = len;
    }

    /// Return the value stored for `key`, if it is present,
    /// else `None`.
    ///
    /// Computes in **O(1)** time (average).
    pub fn get(&self, key: &JsValue) -> Option<V> {
        self.map.get(key).and_then(Option::as_ref).map(V::to_value)
    }

    /// Get a key-value pair by index.
    ///
    /// Valid indices are `0 <= index < self.full_len()`.
    ///
    /// Computes in O(1) time.
    #[must_use]
    pub fn get_index(&self, index: usize) -> Option<(JsValue, V)> {
        if let (MapKey::Key(key), Some(value)) = self.map.get_index(index)? {
            Some((key.to_js_value(), V::to_value(value)))
        } else {
            None
        }
    }

    /// Return an iterator over the key-value pairs of the map, in their order
    pub fn iter(&self) -> impl Iterator<Item = (JsValue, V)> {
        self.map.iter().filter_map(|o| {
            if let (MapKey::Key(key), Some(value)) = o {
                Some((key.to_js_value(), V::to_value(value)))
            } else {
                None
            }
        })
    }

    /// Return `true` if an equivalent to `key` exists in the map.
    ///
    /// Computes in **O(1)** time (average).
    #[must_use]
    pub fn contains_key(&self, key: &JsValue) -> bool {
        self.map.contains_key(key)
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
    ///
    /// This allows objects to be removed from the map during iteration without affecting the indexes until the iteration has completed.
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

    /// Removes the tombstones once they outnumber the entries that are left.
    ///
    /// Compaction is O(n) and halves the map, so it is paid for by the deletions that filled the
    /// tombstones — amortized O(1) per `remove`. An iterator reads entries by index and holds the
    /// lock, so the compaction waits for it to be released; an iterator that runs to its end
    /// releases it in `next`, which is what lets a `for…of` or an `Array.from` be followed by
    /// deletions that compact.
    fn compact(&mut self) {
        if self.lock_count() == 0 && self.empty_count * 2 > self.map.len() {
            self.drop_tombstones();
        }
    }

    pub(crate) fn drop_tombstones(&mut self) {
        self.map.retain(|k, _| matches!(k, MapKey::Key(_)));
        self.empty_count = 0;
    }
}

pub(crate) struct MapLock<'a, V: MapValue + 'static>(&'a JsObject<OrderedMap<V>>)
where
    V::Slot: Trace + 'static;

impl<'a, V: MapValue + 'static> MapLock<'a, V>
where
    V::Slot: Trace + 'static,
{
    pub(crate) fn new(js_object: &'a JsObject<OrderedMap<V>>) -> Self {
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
