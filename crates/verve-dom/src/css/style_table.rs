//! Persistent chunked copy-on-write dense style table keyed by [`NodeId`].
//!
//! Each chunk stores up to 256 slots indexed by the low 24-bit arena slot index and verified
//! against the full 32-bit [`NodeId`] (including generation) so reused arena slots never alias
//! stale styles. Cloning the table for a [`crate::Snapshot`] clones only one `Arc` per 256 nodes,
//! and mutating a single node copies at most one 4 KiB chunk.

use std::sync::Arc;

use super::style::Style;
use crate::dom::{INDEX_MASK, NodeId};

const CHUNK_SHIFT: usize = 8;
const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
const CHUNK_MASK: usize = CHUNK_SIZE - 1;

#[derive(Clone, Default)]
struct Entry {
    id: NodeId,
    style: Option<Arc<Style>>,
}

/// Persistent chunked copy-on-write table mapping [`NodeId`] to `Arc<Style>`.
#[derive(Clone, Default)]
pub(crate) struct StyleTable {
    chunks: Vec<Option<Arc<Vec<Entry>>>>,
    len: usize,
}

impl StyleTable {
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.len = 0;
    }

    #[inline]
    pub(crate) fn get(&self, id: NodeId) -> Option<&Arc<Style>> {
        let index = (id & INDEX_MASK) as usize;
        let chunk = self.chunks.get(index >> CHUNK_SHIFT)?.as_deref()?;
        let entry = chunk.get(index & CHUNK_MASK)?;
        if entry.id == id {
            entry.style.as_ref()
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn contains_key(&self, id: NodeId) -> bool {
        self.get(id).is_some()
    }

    /// Inserts or replaces the style for `id`.
    ///
    /// Returns immediately without triggering copy-on-write when `id` already maps to the exact
    /// same `Arc<Style>` allocation.
    pub(crate) fn insert(&mut self, id: NodeId, style: Arc<Style>) {
        if let Some(current) = self.get(id)
            && Arc::ptr_eq(current, &style)
        {
            return;
        }
        let index = (id & INDEX_MASK) as usize;
        let chunk_idx = index >> CHUNK_SHIFT;
        let offset = index & CHUNK_MASK;
        if chunk_idx >= self.chunks.len() {
            self.chunks.resize_with(chunk_idx + 1, || None);
        }
        let chunk_arc = self.chunks[chunk_idx].get_or_insert_with(|| {
            let mut entries = Vec::with_capacity((offset + 1).max(16).min(CHUNK_SIZE));
            entries.resize_with(offset + 1, Entry::default);
            Arc::new(entries)
        });
        let chunk = Arc::make_mut(chunk_arc);
        if offset >= chunk.len() {
            chunk.resize_with(offset + 1, Entry::default);
        }
        let entry = &mut chunk[offset];
        if entry.style.is_none() {
            self.len += 1;
        }
        entry.id = id;
        entry.style = Some(style);
    }

    /// Removes the style for `id`, avoiding copy-on-write when `id` is absent.
    pub(crate) fn remove(&mut self, id: NodeId) {
        if !self.contains_key(id) {
            return;
        }
        let index = (id & INDEX_MASK) as usize;
        let chunk_idx = index >> CHUNK_SHIFT;
        let offset = index & CHUNK_MASK;
        if let Some(chunk_arc) = self.chunks.get_mut(chunk_idx).and_then(Option::as_mut) {
            let chunk = Arc::make_mut(chunk_arc);
            if let Some(entry) = chunk.get_mut(offset)
                && entry.id == id
                && entry.style.take().is_some()
            {
                self.len -= 1;
            }
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (NodeId, &Arc<Style>)> + '_ {
        self.chunks
            .iter()
            .flatten()
            .flat_map(|chunk| chunk.iter())
            .filter_map(|entry| entry.style.as_ref().map(|style| (entry.id, style)))
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &Arc<Style>> + '_ {
        self.chunks
            .iter()
            .flatten()
            .flat_map(|chunk| chunk.iter())
            .filter_map(|entry| entry.style.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style_with(color: &str) -> Arc<Style> {
        let mut s = Style::new();
        s.insert("color".into(), color.into());
        Arc::new(s)
    }

    #[test]
    fn cow_isolation_and_generation_checks() {
        let mut table = StyleTable::default();
        assert!(table.is_empty());

        let red = style_with("red");
        let blue = style_with("blue");
        let id_gen0 = 5u32;
        let id_gen1 = (1u32 << 24) | 5u32;
        let far_id = 1029u32;

        table.insert(id_gen0, Arc::clone(&red));
        table.insert(far_id, Arc::clone(&blue));
        assert_eq!(table.len, 2);
        assert_eq!(table.get(id_gen0), Some(&red));
        assert_eq!(table.get(id_gen1), None);
        assert_eq!(table.get(far_id), Some(&blue));

        let snap = table.clone();
        // Same-Arc insert must preserve chunk sharing.
        table.insert(far_id, Arc::clone(&blue));
        assert!(Arc::ptr_eq(
            table.chunks[far_id as usize >> CHUNK_SHIFT]
                .as_ref()
                .expect("chunk"),
            snap.chunks[far_id as usize >> CHUNK_SHIFT]
                .as_ref()
                .expect("snap chunk"),
        ));

        // Overwriting with a new generation updates cleanly without affecting the snapshot.
        table.insert(id_gen1, Arc::clone(&blue));
        assert_eq!(table.len, 2);
        assert_eq!(table.get(id_gen0), None);
        assert_eq!(table.get(id_gen1), Some(&blue));
        assert_eq!(snap.get(id_gen0), Some(&red));
        assert_eq!(snap.get(id_gen1), None);

        // Removing a stale generation is a no-op; removing the live generation decrements len.
        table.remove(id_gen0);
        assert_eq!(table.len, 2);
        table.remove(id_gen1);
        assert_eq!(table.len, 1);
        assert_eq!(table.get(id_gen1), None);
        assert_eq!(snap.get(id_gen0), Some(&red));

        let entries: Vec<_> = table.iter().map(|(id, _)| id).collect();
        assert_eq!(entries, vec![far_id]);
    }
}
