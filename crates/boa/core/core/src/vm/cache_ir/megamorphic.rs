//! Fixed-size per-context [`MegamorphicCache`] keyed by stable `(shape_id, key_hash)` (J5-2).
//!
//! Because entries key on `ShapeCell::id` rather than raw object addresses, moving GC never
//! invalidates hashes; every full GC clears the table so dead shapes are never retained.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use boa_heap::{CellPtr, WeakSlot};

use crate::JsString;
use crate::object::prototype::ValidityCell;

/// Direct-mapped cache capacity (power of two).
const CACHE_SIZE: usize = 1024;
const CACHE_MASK: usize = CACHE_SIZE - 1;

/// Property ownership kind recorded in a megamorphic cache entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum MegamorphicKind {
    OwnFixed,
    OwnDynamic,
    ProtoFixed,
    ProtoDynamic,
}

/// Resolved megamorphic property hit returned from [`MegamorphicCache::lookup`].
#[derive(Debug, Clone, Copy)]
pub struct MegamorphicHit {
    pub kind: MegamorphicKind,
    pub holder: Option<CellPtr>,
    pub slot_index: u32,
}

#[derive(Debug)]
struct Entry {
    shape_id: u32,
    key_hash: u64,
    key: JsString,
    kind: MegamorphicKind,
    slot_index: u32,
    shape: WeakSlot,
    holder: WeakSlot,
    validity: WeakSlot,
}

/// Fixed-size direct-mapped megamorphic data-property cache owned by [`Context`](crate::Context).
#[derive(Debug)]
pub struct MegamorphicCache {
    entries: Box<[Option<Entry>]>,
    hits: u64,
    misses: u64,
}

impl Default for MegamorphicCache {
    fn default() -> Self {
        Self::new()
    }
}

impl MegamorphicCache {
    /// Creates an empty 1,024-entry megamorphic cache.
    #[must_use]
    pub fn new() -> Self {
        let mut vec = Vec::with_capacity(CACHE_SIZE);
        vec.resize_with(CACHE_SIZE, || None);
        Self {
            entries: vec.into_boxed_slice(),
            hits: 0,
            misses: 0,
        }
    }

    #[inline]
    fn bucket(shape_id: u32, key_hash: u64) -> usize {
        let mixed = u64::from(shape_id)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(key_hash);
        ((mixed ^ (mixed >> 32)) as usize) & CACHE_MASK
    }

    /// Computes a deterministic 64-bit hash for property key `key`.
    #[inline]
    #[must_use]
    pub fn hash_key(key: &JsString) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for unit in key {
            h ^= u64::from(unit);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    /// Looks up `(shape_cell, shape_id, key)` and validates weak references and prototype validity.
    #[inline]
    pub fn lookup(
        &mut self,
        shape_cell: CellPtr,
        shape_id: u32,
        key: &JsString,
    ) -> Option<MegamorphicHit> {
        let key_hash = Self::hash_key(key);
        let idx = Self::bucket(shape_id, key_hash);
        let Some(entry) = self.entries[idx].as_ref() else {
            self.misses += 1;
            return None;
        };
        if entry.shape_id != shape_id
            || entry.key_hash != key_hash
            || entry.shape.get() != Some(shape_cell)
            || entry.key != *key
        {
            self.misses += 1;
            return None;
        }
        match entry.kind {
            MegamorphicKind::OwnFixed | MegamorphicKind::OwnDynamic => {
                self.hits += 1;
                Some(MegamorphicHit {
                    kind: entry.kind,
                    holder: None,
                    slot_index: entry.slot_index,
                })
            }
            MegamorphicKind::ProtoFixed | MegamorphicKind::ProtoDynamic => {
                let valid = entry
                    .validity
                    .get()
                    .is_some_and(ValidityCell::is_valid_cell);
                let Some(holder) = entry.holder.get().filter(|_| valid) else {
                    self.entries[idx] = None;
                    self.misses += 1;
                    return None;
                };
                self.hits += 1;
                Some(MegamorphicHit {
                    kind: entry.kind,
                    holder: Some(holder),
                    slot_index: entry.slot_index,
                })
            }
        }
    }

    /// Inserts or replaces an own or prototype data-property entry.
    pub fn insert(
        &mut self,
        shape_cell: CellPtr,
        shape_id: u32,
        key: JsString,
        hit: MegamorphicHit,
        validity: Option<CellPtr>,
    ) {
        let key_hash = Self::hash_key(&key);
        let idx = Self::bucket(shape_id, key_hash);
        self.entries[idx] = Some(Entry {
            shape_id,
            key_hash,
            key,
            kind: hit.kind,
            slot_index: hit.slot_index,
            shape: WeakSlot::new(Some(shape_cell)),
            holder: WeakSlot::new(hit.holder),
            validity: WeakSlot::new(validity),
        });
    }

    /// Clears every entry; invoked on every full GC (and minor GC for off-heap safety).
    pub fn clear(&mut self) {
        for slot in &mut self.entries {
            *slot = None;
        }
    }

    /// Collects up to `max` live entries matching `key` for T2 polymorphic megamorphic snapshots.
    ///
    /// Returns an empty `Vec` if more than `max` distinct live shapes are cached for `key`, so
    /// truly megamorphic call sites avoid emitting oversized shape-check chains.
    #[must_use]
    pub fn collect_live_for_key(
        &self,
        key: &JsString,
        max: usize,
    ) -> Vec<(CellPtr, MegamorphicHit, Option<CellPtr>)> {
        let key_hash = Self::hash_key(key);
        let mut out: Vec<(CellPtr, MegamorphicHit, Option<CellPtr>)> = Vec::new();
        for entry in self.entries.iter().flatten() {
            if entry.key_hash != key_hash || entry.key != *key {
                continue;
            }
            let Some(shape) = entry.shape.get() else {
                continue;
            };
            if out.iter().any(|(s, _, _)| *s == shape) {
                continue;
            }
            let (holder, validity) = match entry.kind {
                MegamorphicKind::OwnFixed | MegamorphicKind::OwnDynamic => (None, None),
                MegamorphicKind::ProtoFixed | MegamorphicKind::ProtoDynamic => {
                    let Some(v) = entry
                        .validity
                        .get()
                        .filter(|&vc| ValidityCell::is_valid_cell(vc))
                    else {
                        continue;
                    };
                    let Some(h) = entry.holder.get() else {
                        continue;
                    };
                    (Some(h), Some(v))
                }
            };
            if out.len() >= max {
                return Vec::new();
            }
            out.push((
                shape,
                MegamorphicHit {
                    kind: entry.kind,
                    holder,
                    slot_index: entry.slot_index,
                },
                validity,
            ));
        }
        out
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }
}
