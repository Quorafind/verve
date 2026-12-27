//! What the computed styles take, for a host's memory trace.

use std::collections::HashSet;
use std::sync::Arc;

use super::cascade::{Computed, Style};
use crate::fxhash::FxHashMap;

/// What a table of computed styles holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StyleMemory {
    /// Nodes with a style.
    pub nodes: u64,
    /// Different maps by identity: what is allocated.
    pub maps: u64,
    /// Different maps by content: what sharing equal ones would allocate.
    pub distinct: u64,
    /// Entries in all the maps (by identity), and about the bytes they take.
    pub entries: u64,
    pub bytes: u64,
    /// The bytes of the distinct maps (by content), what sharing equal ones would keep.
    pub distinct_bytes: u64,
}

/// About what a map costs: its table, and a pair of `String`s with their text for each entry.
fn bytes_of(map: &FxHashMap<String, String>) -> u64 {
    let pair = 2 * std::mem::size_of::<String>() as u64 + 1;
    map.iter()
        .map(|(k, v)| pair + (k.len() + v.len()) as u64 + 16)
        .sum::<u64>()
        + 48
}

/// A hash of one property: its name and its value.
pub(super) fn pair_hash(key: &[u8], value: &[u8]) -> u64 {
    mix(mix(bytes_hash(key), 0x9e37_79b9), bytes_hash(value))
}

/// A fast hash of some bytes, eight at a time (a style of a theme has thousands of entries, and
/// this runs for each of them on every element).
fn bytes_hash(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut hash = bytes.len() as u64;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_le_bytes(chunk.try_into().expect("eight bytes"));
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
    }
    let mut last = 0u64;
    for (at, byte) in chunks.remainder().iter().enumerate() {
        last |= u64::from(*byte) << (8 * at);
    }
    (hash.rotate_left(5) ^ last).wrapping_mul(K)
}

/// Two hashes made one, so that `(a, b)` and `(b, a)` differ.
fn mix(a: u64, b: u64) -> u64 {
    (a.rotate_left(23) ^ b).wrapping_mul(0x517c_c1b7_2722_0a95)
}

impl Computed {
    /// What the styles hold, counted by identity and by content. Changes nothing.
    pub fn memory(&self) -> StyleMemory {
        let mut seen: HashSet<*const Style> = HashSet::new();
        let mut contents: HashSet<(u64, usize)> = HashSet::new();
        let mut shared: HashSet<usize> = HashSet::new();
        let mut out = StyleMemory::default();
        for style in self.styles.values() {
            out.nodes += 1;
            if !seen.insert(Arc::as_ptr(style)) {
                continue;
            }
            out.maps += 1;
            // 样式重挂变量后仍可共享普通属性表，每张非空表只计一次。
            let own = style.own();
            let bytes = if !own.is_empty() && shared.insert(std::ptr::from_ref(own) as usize) {
                out.entries += own.len() as u64;
                bytes_of(own)
            } else {
                0
            };
            style.visit_inherited_layer(|at, entries, inh_bytes| {
                if shared.insert(at) {
                    out.entries += entries;
                    out.bytes += inh_bytes;
                    out.distinct_bytes += inh_bytes;
                }
            });
            style.visit_custom_layers(|at, entries, custom_bytes| {
                if shared.insert(at) {
                    out.entries += entries;
                    out.bytes += custom_bytes;
                    out.distinct_bytes += custom_bytes;
                }
            });
            out.bytes += bytes;
            if contents.insert((style.content_hash(), style.len())) {
                out.distinct += 1;
                out.distinct_bytes += bytes;
            }
        }
        out
    }
}
