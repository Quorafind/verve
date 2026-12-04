//! Ephemeron-backed weak key-value table [`HeapWeakMap`] for JS `WeakMap` and `WeakSet`.

#![forbid(unsafe_code)]

use core::cell::RefCell;
use core::fmt;

use boa_jit_abi::RawValue;

use crate::gc::Visitor;
use crate::raw::{CellPtr, EphemeronValueSlot, WeakSlot, ephemeron_value_slot_ref, weak_slot_ref};
use crate::trace::Trace;

#[derive(Debug)]
struct WeakMapEntry {
    key: WeakSlot,
    value: EphemeronValueSlot,
}

/// Ephemeron-based mapping from weak [`CellPtr`] keys to arbitrary [`RawValue`] values.
///
/// During GC marking, a value's object target is kept alive only if its key is also marked live;
/// once a key is collected, GC clears the entry automatically and [`HeapWeakMap::compact`] or
/// subsequent insertions reclaim the vacated slot.
#[derive(Default)]
pub struct HeapWeakMap {
    entries: RefCell<Vec<WeakMapEntry>>,
}

impl HeapWeakMap {
    /// Creates an empty [`HeapWeakMap`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: RefCell::new(Vec::new()),
        }
    }

    /// Inserts or updates the mapping for `key`, returning the previous value if present.
    pub fn insert(&self, key: CellPtr, value: RawValue) -> Option<RawValue> {
        let mut entries = self.entries.borrow_mut();
        let mut free_idx = None;
        for (idx, entry) in entries.iter().enumerate() {
            match entry.key.get() {
                Some(existing) if existing == key => {
                    let prev = entry.value.get();
                    entry.value.set(value);
                    return Some(prev);
                }
                None if free_idx.is_none() => free_idx = Some(idx),
                Some(_) | None => {}
            }
        }
        if let Some(idx) = free_idx {
            entries[idx].key.set(Some(key));
            entries[idx].value.set(value);
            return None;
        }
        entries.push(WeakMapEntry {
            key: WeakSlot::new(Some(key)),
            value: EphemeronValueSlot::new(value),
        });
        None
    }

    /// Looks up the value currently associated with `key`, if any.
    #[must_use]
    pub fn get(&self, key: CellPtr) -> Option<RawValue> {
        self.entries
            .borrow()
            .iter()
            .find(|e| e.key.get() == Some(key))
            .map(|e| e.value.get())
    }

    /// Returns `true` if `key` is currently present in the map.
    #[must_use]
    pub fn contains_key(&self, key: CellPtr) -> bool {
        self.entries
            .borrow()
            .iter()
            .any(|e| e.key.get() == Some(key))
    }

    /// Removes `key` from the map, returning its associated value if it existed.
    pub fn remove(&self, key: CellPtr) -> Option<RawValue> {
        let mut entries = self.entries.borrow_mut();
        let idx = entries.iter().position(|e| e.key.get() == Some(key))?;
        Some(entries.swap_remove(idx).value.get())
    }

    /// Returns the number of currently live entries in the map.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .borrow()
            .iter()
            .filter(|e| e.key.get().is_some())
            .count()
    }

    /// Returns `true` if the map currently contains no live entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Removes all cleared dead entries from backing storage and shrinks excess capacity.
    pub fn compact(&self) {
        let mut entries = self.entries.borrow_mut();
        entries.retain(|e| e.key.get().is_some());
        if entries.capacity() > 16 && entries.len() * 4 <= entries.capacity() {
            let target = entries.len().max(8);
            entries.shrink_to(target);
        }
    }

    /// Returns the raw backing slot count (including cleared slots not yet compacted).
    #[must_use]
    pub fn raw_slot_count(&self) -> usize {
        self.entries.borrow().len()
    }
}

impl Trace for HeapWeakMap {
    fn trace(&self, visitor: &mut Visitor) {
        visitor.note_weak_container();
        let entries = self.entries.borrow();
        for entry in entries.iter() {
            if entry.key.get().is_some() {
                visitor.visit_ephemeron_value(
                    weak_slot_ref(&entry.key),
                    ephemeron_value_slot_ref(&entry.value),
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
