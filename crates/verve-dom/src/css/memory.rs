//! What the computed styles take, for a host's memory trace.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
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
        .map(|entry| {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            entry.hash(&mut hasher);
            hasher.finish()
        })
        .fold(style.len() as u64, u64::wrapping_add)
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
