//! Variable-length in-heap open-addressing [`NameDictionary`] backing store (`docs/jit-v2/02-objects.md`).
//! Layout (`#[repr(C)]`, 8B aligned): 32B header + `[Cell<u32>; bucket_cap]` + `[NameDictEntry; entry_cap]`.
//! Hashing uses content/symbol IDs, never raw pointer addresses (100% moving-GC safe).

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use core::cell::Cell;
use core::hash::{Hash, Hasher};
use core::mem::{align_of, offset_of, size_of};
use core::slice;

use boa_heap::{
    CELL_ALIGN, CellHeader, CellKind, CellPtr, CellRef, CellShape, Heap, RawValue, SizeRule, Trace,
    ValueTag, Visitor, cell_prefix_ref, mark_dirty_cell, untyped_cell_type_id,
};
use rustc_hash::FxHasher;

use crate::JsString;
use crate::heap::TracedValue;
use crate::property::PropertyKey;
use crate::value::inner::{
    clone_string_leaf, clone_symbol_leaf, pack_string_leaf, pack_symbol_leaf,
    release_external_leaf, retain_external_leaf, with_string_leaf_str,
};

use super::shape::slot::{Slot, SlotAttributes};
use super::shape::v2::TempRoot;

const MIN_BUCKET_CAP: u32 = 8;
const BUCKET_EMPTY: u32 = u32::MAX;
const BUCKET_TOMBSTONE: u32 = u32::MAX - 1;
const HEADER_SIZE: usize = 32;

#[repr(C)]
struct NameDictionaryHeader {
    header: CellHeader,
    bucket_cap: u32,
    entry_cap: u32,
    len: Cell<u32>,
    live_count: Cell<u32>,
    version: Cell<u32>,
    _pad: u32,
}

#[repr(C)]
struct NameDictEntry {
    key: Cell<RawValue>,
    value: TracedValue,
    hash: Cell<u32>,
    attributes: Cell<u32>,
}

/// Byte offset of `NameDictionaryHeader::version` (`Cell<u32>`).
#[cfg_attr(
    not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
    allow(dead_code)
)]
pub const NAME_DICT_VERSION_OFFSET: usize = offset_of!(NameDictionaryHeader, version);

const _: () = {
    assert!(
        size_of::<NameDictionaryHeader>() == HEADER_SIZE
            && HEADER_SIZE == boa_jit_abi::NAME_DICT_HEADER_SIZE
            && align_of::<NameDictionaryHeader>() == CELL_ALIGN
    );
    assert!(
        offset_of!(NameDictionaryHeader, bucket_cap) == boa_jit_abi::NAME_DICT_BUCKET_CAP_OFFSET
            && offset_of!(NameDictionaryHeader, entry_cap) == 12
            && offset_of!(NameDictionaryHeader, len) == boa_jit_abi::NAME_DICT_LEN_OFFSET
            && NAME_DICT_VERSION_OFFSET == 24
    );
    assert!(
        size_of::<NameDictEntry>() == boa_jit_abi::NAME_DICT_ENTRY_SIZE
            && align_of::<NameDictEntry>() == CELL_ALIGN
            && offset_of!(NameDictEntry, key) == boa_jit_abi::NAME_DICT_ENTRY_KEY_OFFSET
            && offset_of!(NameDictEntry, value) == boa_jit_abi::NAME_DICT_ENTRY_VALUE_OFFSET
            && offset_of!(NameDictEntry, attributes) == boa_jit_abi::NAME_DICT_ENTRY_ATTRS_OFFSET
            && ((SlotAttributes::GET.bits() | SlotAttributes::SET.bits()) as u32)
                == boa_jit_abi::SLOT_ATTR_ACCESSOR_MASK
    );
};

fn dict_byte_size(bcap: u32, ecap: u32) -> Option<usize> {
    HEADER_SIZE
        .checked_add((bcap as usize).checked_mul(4)?)?
        .checked_add((ecap as usize).checked_mul(size_of::<NameDictEntry>())?)
}

fn name_dictionary_size(cell: CellRef<'_>) -> usize {
    // SAFETY: `bucket_cap` and `entry_cap` (`u32`) live at 4-byte-aligned offsets 8 and 12.
    #[allow(clippy::cast_ptr_alignment)]
    let (bcap, ecap) = unsafe {
        let w = cell.as_ptr().cast::<u32>();
        (w.add(2).read(), w.add(3).read())
    };
    dict_byte_size(bcap, ecap).expect("NameDictionaryCell byte size fits in usize")
}

/// # Safety
/// Caller guarantees `cell` is a live, non-forwarded `NameDictionaryCell` immobile for `'a`.
unsafe fn dict_parts<'a>(
    cell: CellPtr,
) -> (
    &'a NameDictionaryHeader,
    &'a [Cell<u32>],
    &'a [NameDictEntry],
) {
    // SAFETY: Caller guarantees `cell` is a live `NameDictionaryCell`.
    let hdr = unsafe { cell_prefix_ref::<NameDictionaryHeader>(cell) };
    let bcap = hdr.bucket_cap as usize;
    // SAFETY: Buffer holds `HEADER_SIZE + bcap * 4 + entry_cap * 24` initialized bytes.
    #[allow(clippy::cast_ptr_alignment)]
    unsafe {
        let base = cell.as_ptr();
        (
            hdr,
            slice::from_raw_parts(base.add(HEADER_SIZE).cast::<Cell<u32>>(), bcap),
            slice::from_raw_parts(
                base.add(HEADER_SIZE + bcap * 4).cast::<NameDictEntry>(),
                hdr.entry_cap as usize,
            ),
        )
    }
}

fn trace_name_dictionary_cell(cell: CellRef<'_>, visitor: &mut Visitor) {
    // SAFETY: Invoked by STW GC on a live `NameDictionaryCell`.
    let (hdr, _, entries) = unsafe { dict_parts(cell.cell_ptr()) };
    for e in &entries[..hdr.len.get() as usize] {
        if !e.key.get().is_hole() {
            e.value.trace(visitor);
        }
    }
}

fn finalize_name_dictionary_cell(cell: CellRef<'_>) {
    // SAFETY: Invoked at most once on a dead/tearing-down `NameDictionaryCell`.
    let (hdr, _, entries) = unsafe { dict_parts(cell.cell_ptr()) };
    for e in &entries[..hdr.len.get() as usize] {
        let old_key = e.key.replace(RawValue::HOLE);
        if !old_key.is_hole() {
            release_external_leaf(old_key);
        }
        if !e.value.is_hole() {
            drop(e.value.replace(TracedValue::hole()));
        }
    }
}

pub static NAME_DICTIONARY_CELL_KIND: CellKind = CellKind {
    name: "NameDictionaryCell",
    size: SizeRule::Dynamic(name_dictionary_size),
    trace: trace_name_dictionary_cell,
    finalize: Some(finalize_name_dictionary_cell),
    type_id: untyped_cell_type_id,
};
static NAME_DICTIONARY_CELL_SHAPE: CellShape = CellShape {
    kind: &NAME_DICTIONARY_CELL_KIND,
};

#[allow(clippy::cast_possible_truncation)]
fn hash_key(key: &PropertyKey) -> u32 {
    let v = match key {
        PropertyKey::String(s) => {
            let mut h = FxHasher::default();
            s.hash(&mut h);
            h.finish()
        }
        PropertyKey::Symbol(sym) => sym.hash().wrapping_mul(0x9E37_79B9_7F4A_7C15),
        PropertyKey::Index(idx) => u64::from(idx.get()).wrapping_mul(0x9E37_79B9),
    };
    (v as u32) ^ ((v >> 32) as u32)
}

fn pack_key(key: PropertyKey) -> RawValue {
    match key {
        PropertyKey::String(s) => pack_string_leaf(s),
        PropertyKey::Symbol(sym) => pack_symbol_leaf(sym),
        PropertyKey::Index(idx) => pack_string_leaf(idx.get().into()),
    }
}

fn key_matches(raw: RawValue, target: &PropertyKey) -> bool {
    match (raw.tag(), target) {
        (ValueTag::String, PropertyKey::String(s)) => {
            with_string_leaf_str(raw, |k| k == s.as_str()).unwrap_or(false)
        }
        (ValueTag::Symbol, PropertyKey::Symbol(sym)) => {
            clone_symbol_leaf(raw).as_ref() == Some(sym)
        }
        _ => false,
    }
}

#[allow(clippy::cast_possible_truncation)]
fn attrs_from_u32(bits: u32) -> SlotAttributes {
    SlotAttributes::from_bits_truncate(bits as u8)
}

/// Handle to a variable-length in-heap `NameDictionaryCell`.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameDictionary(CellPtr);

impl NameDictionary {
    pub fn alloc_for_count_in(min_entries: u32, heap: &mut Heap) -> Self {
        let min_bcap =
            u32::try_from((u64::from(min_entries.max(1)) * 4).div_ceil(3)).unwrap_or(u32::MAX / 2);
        let bcap = min_bcap
            .checked_next_power_of_two()
            .unwrap_or(1u32 << 30)
            .max(MIN_BUCKET_CAP);
        let ecap = (bcap / 4) * 3;
        let total = dict_byte_size(bcap, ecap).expect("NameDictionaryCell size overflow");
        Self(
            heap.alloc_dynamic_raw(&NAME_DICTIONARY_CELL_SHAPE, total, |base| {
                // SAFETY: `base` is 8-byte aligned and writable for `total` bytes.
                #[allow(clippy::cast_ptr_alignment)]
                unsafe {
                    base.cast::<NameDictionaryHeader>()
                        .write(NameDictionaryHeader {
                            header: CellHeader::new(&NAME_DICTIONARY_CELL_SHAPE),
                            bucket_cap: bcap,
                            entry_cap: ecap,
                            len: Cell::new(0),
                            live_count: Cell::new(0),
                            version: Cell::new(0),
                            _pad: 0,
                        });
                    let buckets = base.add(HEADER_SIZE).cast::<Cell<u32>>();
                    for i in 0..bcap as usize {
                        buckets.add(i).write(Cell::new(BUCKET_EMPTY));
                    }
                    let entries = base
                        .add(HEADER_SIZE + bcap as usize * 4)
                        .cast::<NameDictEntry>();
                    for i in 0..ecap as usize {
                        entries.add(i).write(NameDictEntry {
                            key: Cell::new(RawValue::HOLE),
                            value: TracedValue::hole(),
                            hash: Cell::new(0),
                            attributes: Cell::new(0),
                        });
                    }
                }
            }),
        )
    }

    pub const fn from_cell(cell: CellPtr) -> Self {
        Self(cell)
    }
    pub const fn cell_ptr(self) -> CellPtr {
        self.0
    }
    pub fn to_raw_value(self) -> RawValue {
        self.0
            .to_raw_value()
            .expect("NameDictionaryCell fits in 48-bit RawValue")
    }
    fn hdr(self) -> &'static NameDictionaryHeader {
        // SAFETY: `self.0` is a live `NameDictionaryCell` while no GC runs.
        unsafe { cell_prefix_ref::<NameDictionaryHeader>(self.0) }
    }
    pub fn len(self) -> u32 {
        self.hdr().len.get()
    }
    pub fn live_count(self) -> u32 {
        self.hdr().live_count.get()
    }
    #[inline]
    #[must_use]
    pub fn version(self) -> u32 {
        self.hdr().version.get()
    }
    #[doc(hidden)]
    #[must_use]
    pub fn bucket_capacity(self) -> u32 {
        self.hdr().bucket_cap
    }

    fn probe(
        buckets: &[Cell<u32>],
        entries: &[NameDictEntry],
        key: &PropertyKey,
        hash: u32,
    ) -> (usize, Option<u32>) {
        let mask = buckets.len() - 1;
        let (mut slot, mut tomb) = ((hash as usize) & mask, None);
        loop {
            match buckets[slot].get() {
                BUCKET_EMPTY => return (tomb.unwrap_or(slot), None),
                BUCKET_TOMBSTONE => {
                    tomb.get_or_insert(slot);
                }
                raw => {
                    let e = &entries[raw as usize];
                    if e.hash.get() == hash && key_matches(e.key.get(), key) {
                        return (slot, Some(raw));
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Returns `(version, value_byte_offset)` for a live own data property in this dictionary,
    /// enabling T2 JIT to read dictionary properties directly after guarding `(dict, version)`.
    #[cfg_attr(
        not(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64"))),
        allow(dead_code)
    )]
    pub fn jit_data_slot_layout(self, key: &PropertyKey) -> Option<(u32, u32)> {
        let slot = self.lookup(key)?;
        if slot.attributes.is_accessor_descriptor() {
            return None;
        }
        let hdr = self.hdr();
        let entry_off = HEADER_SIZE
            .checked_add((hdr.bucket_cap as usize).checked_mul(4)?)?
            .checked_add((slot.index as usize).checked_mul(size_of::<NameDictEntry>())?)?
            .checked_add(offset_of!(NameDictEntry, value))?;
        Some((hdr.version.get(), u32::try_from(entry_off).ok()?))
    }

    pub fn lookup(self, key: &PropertyKey) -> Option<Slot> {
        let hash = hash_key(key);
        // SAFETY: `self.0` is live while probing.
        let (hdr, buckets, entries) = unsafe { dict_parts(self.0) };
        if hdr.live_count.get() == 0 {
            return None;
        }
        let idx = Self::probe(buckets, entries, key, hash).1?;
        Some(Slot {
            index: idx,
            attributes: attrs_from_u32(entries[idx as usize].attributes.get()),
        })
    }

    /// Zero-allocation lookup of a non-index string data property directly by borrowed
    /// [`boa_string::JsStr`] (with optional `key_raw` pointer-identity fast check).
    ///
    /// Returns:
    /// - `Some(Some(raw))` when an own data property matches `target`,
    /// - `Some(None)` when `target` is absent from this dictionary,
    /// - `None` when a matching entry is an accessor descriptor.
    #[doc(hidden)]
    #[inline]
    pub fn lookup_raw_str_data_raw(
        self,
        key_raw: RawValue,
        target: boa_string::JsStr<'_>,
    ) -> Option<Option<RawValue>> {
        // SAFETY: `self.0` is live while probing.
        let (hdr, buckets, entries) = unsafe { dict_parts(self.0) };
        if hdr.live_count.get() == 0 {
            return Some(None);
        }
        // Fast path for tiny dictionaries (<= 4 entries, e.g. `EventEmitter._events`):
        // linear scan over compact `entries[..len]` avoids `FxHasher` and bucket indirection.
        let len = hdr.len.get() as usize;
        if len <= 4 {
            for e in &entries[..len] {
                let k_raw = e.key.get();
                if k_raw.is_hole() {
                    continue;
                }
                if k_raw == key_raw || with_string_leaf_str(k_raw, |k| k == target).unwrap_or(false)
                {
                    if attrs_from_u32(e.attributes.get()).is_accessor_descriptor() {
                        return None;
                    }
                    let val = e.value.raw();
                    return Some((!val.is_hole()).then_some(val));
                }
            }
            return Some(None);
        }
        let mut h = FxHasher::default();
        target.hash(&mut h);
        let v = h.finish();
        #[allow(clippy::cast_possible_truncation)]
        let hash = (v as u32) ^ ((v >> 32) as u32);
        let mask = buckets.len() - 1;
        let mut slot = (hash as usize) & mask;
        loop {
            match buckets[slot].get() {
                BUCKET_EMPTY => return Some(None),
                BUCKET_TOMBSTONE => {}
                raw => {
                    let e = &entries[raw as usize];
                    if e.hash.get() == hash {
                        let k_raw = e.key.get();
                        if k_raw == key_raw
                            || with_string_leaf_str(k_raw, |k| k == target).unwrap_or(false)
                        {
                            if attrs_from_u32(e.attributes.get()).is_accessor_descriptor() {
                                return None;
                            }
                            let val = e.value.raw();
                            return Some((!val.is_hole()).then_some(val));
                        }
                    }
                }
            }
            slot = (slot + 1) & mask;
        }
    }

    /// Zero-allocation lookup of a non-index string data property directly by borrowed [`boa_string::JsStr`].
    #[doc(hidden)]
    #[inline]
    pub fn lookup_str_data_raw(self, target: boa_string::JsStr<'_>) -> Option<Option<RawValue>> {
        self.lookup_raw_str_data_raw(RawValue::HOLE, target)
    }

    fn live_entry(self, idx: u32) -> Option<&'static NameDictEntry> {
        // SAFETY: `self.0` is live under no-GC.
        let (hdr, _, entries) = unsafe { dict_parts(self.0) };
        entries
            .get(idx as usize)
            .filter(|e| idx < hdr.len.get() && !e.key.get().is_hole())
    }

    pub fn get_entry(self, idx: u32) -> Option<(SlotAttributes, TracedValue)> {
        let e = self.live_entry(idx)?;
        Some((attrs_from_u32(e.attributes.get()), e.value.clone()))
    }

    #[inline]
    #[must_use]
    pub fn get_data_value_at(self, idx: u32) -> Option<crate::JsValue> {
        let e = self.live_entry(idx)?;
        if attrs_from_u32(e.attributes.get()).is_accessor_descriptor() {
            return None;
        }
        Some(e.value.to_js_value())
    }

    pub fn set_value(self, idx: u32, val: TracedValue) -> bool {
        let is_gc = val.is_gc_cell();
        let Some(e) = self.live_entry(idx) else {
            return false;
        };
        drop(e.value.replace(val));
        if is_gc {
            mark_dirty_cell(self.0);
        }
        true
    }

    fn append_raw(
        self,
        bucket_slot: usize,
        key_raw: RawValue,
        hash: u32,
        attrs: u32,
        value: TracedValue,
    ) -> u32 {
        let is_gc = value.is_gc_cell();
        // SAFETY: `self.0` is live under no-GC.
        let (hdr, buckets, entries) = unsafe { dict_parts(self.0) };
        let idx = hdr.len.get();
        buckets[bucket_slot].set(idx);
        let e = &entries[idx as usize];
        e.key.set(key_raw);
        drop(e.value.replace(value));
        e.hash.set(hash);
        e.attributes.set(attrs);
        hdr.len.set(idx + 1);
        hdr.live_count.set(hdr.live_count.get() + 1);
        hdr.version.set(hdr.version.get().wrapping_add(1));
        if is_gc {
            mark_dirty_cell(self.0);
        }
        idx
    }

    fn find_empty_bucket(buckets: &[Cell<u32>], hash: u32) -> usize {
        let mask = buckets.len() - 1;
        let mut slot = (hash as usize) & mask;
        while buckets[slot].get() != BUCKET_EMPTY {
            slot = (slot + 1) & mask;
        }
        slot
    }

    pub fn push_unique_unchecked(
        self,
        key: PropertyKey,
        attrs: SlotAttributes,
        value: TracedValue,
    ) -> u32 {
        let hash = hash_key(&key);
        // SAFETY: `self.0` is live under no-GC.
        let (_, buckets, _) = unsafe { dict_parts(self.0) };
        let slot = Self::find_empty_bucket(buckets, hash);
        self.append_raw(slot, pack_key(key), hash, u32::from(attrs.bits()), value)
    }

    /// Allocates a compacted table sized for `min_entries`, copying live entries in insertion order.
    pub fn rehash_in(old: Self, min_entries: u32, heap: &mut Heap) -> Self {
        let old_root = TempRoot::new(old.0);
        let fresh = Self::alloc_for_count_in(min_entries, heap);
        // SAFETY: Both `old_root` and `fresh` are live and immobile while copying.
        let (old_hdr, _, old_entries) = unsafe { dict_parts(old_root.cell_ptr()) };
        let (_, new_buckets, _) = unsafe { dict_parts(fresh.0) };
        for e in &old_entries[..old_hdr.len.get() as usize] {
            let key_raw = e.key.get();
            if !key_raw.is_hole() {
                retain_external_leaf(key_raw);
                let hash = e.hash.get();
                let slot = Self::find_empty_bucket(new_buckets, hash);
                fresh.append_raw(slot, key_raw, hash, e.attributes.get(), e.value.clone());
            }
        }
        fresh
            .hdr()
            .version
            .set(old_hdr.version.get().wrapping_add(1));
        fresh
    }

    /// Inserts or updates `key`, returning `(dict, index, existed, attrs_changed, rehashed)`.
    pub fn insert_or_update_in(
        dict: Self,
        key: PropertyKey,
        attributes: SlotAttributes,
        value: TracedValue,
        heap: &mut Heap,
    ) -> (Self, u32, bool, bool, bool) {
        let hash = hash_key(&key);
        // SAFETY: `dict.0` is live while probing.
        let (hdr, buckets, entries) = unsafe { dict_parts(dict.0) };
        let (bucket_slot, existing) = Self::probe(buckets, entries, &key, hash);
        if let Some(idx) = existing {
            let is_gc = value.is_gc_cell();
            let e = &entries[idx as usize];
            let attrs_changed = attrs_from_u32(e.attributes.get()) != attributes;
            e.attributes.set(u32::from(attributes.bits()));
            drop(e.value.replace(value));
            if attrs_changed {
                hdr.version.set(hdr.version.get().wrapping_add(1));
            }
            if is_gc {
                mark_dirty_cell(dict.0);
            }
            return (dict, idx, true, attrs_changed, false);
        }
        if hdr.len.get() < hdr.entry_cap {
            let idx = dict.append_raw(
                bucket_slot,
                pack_key(key),
                hash,
                u32::from(attributes.bits()),
                value,
            );
            return (dict, idx, false, false, false);
        }
        let val_root = value.as_cell_ptr().map(TempRoot::new);
        let fresh = Self::rehash_in(dict, hdr.live_count.get().saturating_add(1), heap);
        let live_val = val_root.map_or(value, |r| TracedValue::from_cell_ptr(r.cell_ptr()));
        let idx = fresh.push_unique_unchecked(key, attributes, live_val);
        (fresh, idx, false, false, true)
    }

    pub fn remove(self, key: &PropertyKey) -> bool {
        let hash = hash_key(key);
        // SAFETY: `self.0` is live while removing.
        let (hdr, buckets, entries) = unsafe { dict_parts(self.0) };
        if hdr.live_count.get() == 0 {
            return false;
        }
        let (bucket_slot, Some(idx)) = Self::probe(buckets, entries, key, hash) else {
            return false;
        };
        buckets[bucket_slot].set(BUCKET_TOMBSTONE);
        let e = &entries[idx as usize];
        let old_key = e.key.replace(RawValue::HOLE);
        if !old_key.is_hole() {
            release_external_leaf(old_key);
        }
        if !e.value.is_hole() {
            drop(e.value.replace(TracedValue::hole()));
        }
        e.hash.set(0);
        e.attributes.set(0);
        hdr.live_count.set(hdr.live_count.get() - 1);
        hdr.version.set(hdr.version.get().wrapping_add(1));
        true
    }

    /// Returns all live keys: strings in insertion order followed by symbols in insertion order.
    pub fn keys(self) -> Vec<PropertyKey> {
        // SAFETY: `self.0` is live while scanning entries.
        let (hdr, _, entries) = unsafe { dict_parts(self.0) };
        let (mut out, mut syms) = (
            Vec::with_capacity(hdr.live_count.get() as usize),
            Vec::new(),
        );
        for e in &entries[..hdr.len.get() as usize] {
            let raw = e.key.get();
            match raw.tag() {
                ValueTag::String => out.extend(clone_string_leaf(raw).map(PropertyKey::String)),
                ValueTag::Symbol => syms.extend(clone_symbol_leaf(raw).map(PropertyKey::Symbol)),
                _ => {}
            }
        }
        out.extend(syms);
        out
    }

    pub fn has_enumerable_string_key(self) -> bool {
        // SAFETY: `self.0` is live while scanning entries.
        let (hdr, _, entries) = unsafe { dict_parts(self.0) };
        entries[..hdr.len.get() as usize].iter().any(|e| {
            e.key.get().tag() == ValueTag::String && attrs_from_u32(e.attributes.get()).enumerable()
        })
    }

    pub fn collect_enumerable_string_keys(self, out: &mut Vec<JsString>) {
        // SAFETY: `self.0` is live while scanning entries.
        let (hdr, _, entries) = unsafe { dict_parts(self.0) };
        for e in &entries[..hdr.len.get() as usize] {
            let raw = e.key.get();
            if raw.tag() == ValueTag::String && attrs_from_u32(e.attributes.get()).enumerable() {
                out.extend(clone_string_leaf(raw));
            }
        }
    }
}
