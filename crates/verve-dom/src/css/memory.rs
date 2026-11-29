//! What the computed styles take, for a host's memory trace.

use std::collections::HashSet;
use std::sync::Arc;

use super::cascade::{Computed, Style};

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
fn bytes_of(style: &Style) -> u64 {
    let pair = 2 * std::mem::size_of::<String>() as u64 + 1;
    style
        .iter()
        .map(|(k, v)| pair + (k.len() + v.len()) as u64 + 16)
        .sum::<u64>()
        + 48
}

/// A hash of a map's contents that does not depend on its iteration order.
pub(super) fn content_hash(style: &Style) -> u64 {
    style
        .iter()
        .map(|(key, value)| {
            mix(
                mix(bytes_hash(key.as_bytes()), 0x9e37_79b9),
                bytes_hash(value.as_bytes()),
            )
        })
        .fold(style.len() as u64, u64::wrapping_add)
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
        let mut out = StyleMemory::default();
        for style in self.styles.values() {
            out.nodes += 1;
            if !seen.insert(Arc::as_ptr(style)) {
                continue;
            }
            out.maps += 1;
            out.entries += style.len() as u64;
            let bytes = bytes_of(style);
            out.bytes += bytes;
            if contents.insert((content_hash(style), style.len())) {
                out.distinct += 1;
                out.distinct_bytes += bytes;
            }
        }
        out
    }
}
