//! Cutting a display list into chunks and keeping what is the same.
//!
//! The painter says where chunks begin ([`crate::paint::Mark`]); this fixes their extents and
//! gives each a revision. A chunk whose items are equal to those of the chunk with the same name in
//! the list before keeps that chunk's revision, so whoever caches by revision (the shell's plan,
//! the trace) sees what did not change without comparing items itself.

use std::sync::Arc;

use verve_dom::fxhash::FxHashMap;
use verve_dom::{NodeId, Rect};

use crate::display_list::{Chunk, ChunkId, DisplayList, PaintItem, PaintItems};
use crate::engine::next_revision;
use crate::paint::Effect;

/// Streaming chunk assembler invoked at every painter chunk boundary so only one chunk's
/// `PaintItem`s live in a mutable `Vec` at a time instead of duplicating the whole display list.
pub(crate) struct ChunkAssembler<'a> {
    before: Option<&'a DisplayList>,
    old: &'a [Chunk],
    old_segs: &'a [Arc<[PaintItem]>],
    old_aligned: bool,
    known: Option<FxHashMap<ChunkId, usize>>,
    named: FxHashMap<(NodeId, u8), u32>,
    segments: Vec<Arc<[PaintItem]>>,
    chunks: Vec<Chunk>,
    offset: usize,
    rebuilt: usize,
    reused: usize,
    cur_node: NodeId,
    cur_phase: u8,
    cur_open: Arc<Vec<Effect>>,
    cur_skip_safe: bool,
}

impl<'a> ChunkAssembler<'a> {
    pub(crate) fn new(root: NodeId, before: Option<&'a DisplayList>) -> Self {
        let old = before.map_or(&[][..], DisplayList::chunks);
        let old_segs = before.map_or(&[][..], |b| b.items.segments());
        let old_aligned = !old.is_empty() && old.len() == old_segs.len();
        let cap = old.len();
        Self {
            before,
            old,
            old_segs,
            old_aligned,
            known: None,
            named: FxHashMap::with_capacity_and_hasher(cap, Default::default()),
            segments: Vec::with_capacity(cap),
            chunks: Vec::with_capacity(cap),
            offset: 0,
            rebuilt: 0,
            reused: 0,
            cur_node: root,
            cur_phase: 255,
            cur_open: Arc::default(),
            cur_skip_safe: false,
        }
    }

    #[inline]
    pub(crate) fn chunks_len(&self) -> usize {
        self.chunks.len()
    }

    #[inline]
    pub(crate) fn set_current_skip_safe(&mut self, safe: bool) {
        self.cur_skip_safe = safe;
    }

    fn lookup_old(&mut self, id: ChunkId) -> Option<usize> {
        if self.old.is_empty() {
            return None;
        }
        if self
            .old
            .get(self.chunks.len())
            .is_some_and(|chunk| chunk.id == id)
        {
            return Some(self.chunks.len());
        }
        let old = self.old;
        self.known
            .get_or_insert_with(|| {
                old.iter()
                    .enumerate()
                    .map(|(i, chunk)| (chunk.id, i))
                    .collect()
            })
            .get(&id)
            .copied()
    }

    /// Returns whether `before` contains a chunk with `id`.
    pub(crate) fn has_old_chunk(&mut self, id: ChunkId) -> bool {
        self.lookup_old(id).is_some()
    }

    /// If `before` has a `skip_safe` chunk matching `id` and `open`, and a following chunk whose
    /// `entry` records the exact exit effect stack, returns `(old_idx, exit_entry)`.
    pub(crate) fn find_reusable_chunk(
        &mut self,
        id: ChunkId,
        open: &[Effect],
    ) -> Option<(usize, Arc<Vec<Effect>>)> {
        if !self.old_aligned {
            return None;
        }
        if self.named.get(&(id.node, id.phase)).copied().unwrap_or(0) != id.ordinal {
            return None;
        }
        let idx = self.lookup_old(id)?;
        let chunk = self.old.get(idx)?;
        if !chunk.skip_safe || *chunk.entry != open {
            return None;
        }
        let next = self.old.get(idx + 1)?;
        Some((idx, Arc::clone(&next.entry)))
    }

    /// Seals any accumulated items prior to this point and appends `old[idx]` verbatim via
    /// `Arc::clone` without painting or comparing its items.
    pub(crate) fn emit_reused(&mut self, items: &mut Vec<PaintItem>, idx: usize) {
        self.seal(items, false);
        let prev = &self.old[idx];
        let seg = Arc::clone(&self.old_segs[idx]);
        let from = self.offset;
        let to = from + seg.len();
        self.offset = to;
        let ordinal = self.named.entry((prev.id.node, prev.id.phase)).or_insert(0);
        *ordinal += 1;
        self.reused += 1;
        self.segments.push(seg);
        self.chunks.push(Chunk {
            id: prev.id,
            revision: prev.revision,
            range: from..to,
            bounds: prev.bounds,
            cullable: prev.cullable,
            skip_safe: prev.skip_safe,
            entry: Arc::clone(&prev.entry),
        });
        self.cur_skip_safe = false;
    }

    /// Seals the items accumulated since the previous mark (if non-empty) and begins a new chunk.
    pub(crate) fn mark(
        &mut self,
        items: &mut Vec<PaintItem>,
        next_node: NodeId,
        next_phase: u8,
        next_open: Arc<Vec<Effect>>,
    ) {
        self.seal(items, false);
        self.cur_node = next_node;
        self.cur_phase = next_phase;
        self.cur_open = next_open;
        self.cur_skip_safe = false;
    }

    /// Seals the trailing chunk and returns the assembled segmented [`PaintItems`] and chunks.
    pub(crate) fn finish(
        mut self,
        items: &mut Vec<PaintItem>,
    ) -> (PaintItems, Vec<Chunk>, usize, usize) {
        self.seal(items, true);
        (
            PaintItems::from_segments(self.segments),
            self.chunks,
            self.rebuilt,
            self.reused,
        )
    }

    fn seal(&mut self, items: &mut Vec<PaintItem>, is_final: bool) {
        if items.is_empty() {
            return;
        }
        let from = self.offset;
        let to = from + items.len();
        self.offset = to;

        let ordinal = self
            .named
            .entry((self.cur_node, self.cur_phase))
            .or_insert(0);
        let id = ChunkId {
            node: self.cur_node,
            phase: self.cur_phase,
            ordinal: *ordinal,
        };
        *ordinal += 1;

        let found_idx = self.lookup_old(id);
        let matched = found_idx.and_then(|idx| {
            let old_slice = self.before?.chunk_items(idx)?;
            (old_slice == items.as_slice()).then_some(idx)
        });
        let (revision, bounds, cullable, seg) = match matched {
            Some(idx) => {
                self.reused += 1;
                let prev = &self.old[idx];
                let seg = if self.old_aligned {
                    if is_final {
                        *items = Vec::new();
                    } else {
                        items.clear();
                    }
                    Arc::clone(&self.old_segs[idx])
                } else if is_final {
                    Arc::from(std::mem::take(items))
                } else {
                    Arc::from_iter(items.drain(..))
                };
                (prev.revision, prev.bounds, prev.cullable, seg)
            }
            None => {
                self.rebuilt += 1;
                let (bounds, cullable) = measure(items);
                let seg = if is_final {
                    Arc::from(std::mem::take(items))
                } else {
                    Arc::from_iter(items.drain(..))
                };
                (next_revision(), bounds, cullable, seg)
            }
        };
        if !is_final && items.capacity() > 4096 {
            items.shrink_to_fit();
        }
        let skip_safe = self.cur_skip_safe;
        self.cur_skip_safe = false;
        self.segments.push(seg);
        self.chunks.push(Chunk {
            id,
            revision,
            range: from..to,
            bounds,
            cullable,
            skip_safe,
            entry: Arc::clone(&self.cur_open),
        });
    }
}

/// `before`, with the chunks `changed` names (by place, with the items they have now) made again
/// and the rest shared via `Arc<[PaintItem]>` without copying their items.
pub(crate) fn splice(
    before: &DisplayList,
    mut changed: Vec<(usize, Vec<PaintItem>)>,
) -> (PaintItems, Arc<Vec<Chunk>>, usize, usize) {
    let before_chunks = before.chunks();
    // 局部重绘可能生成完全相同的指令。先核对候选块，避免复制整页的分段表和块表。
    changed.retain(|(at, items)| before.chunk_items(*at) != Some(items.as_slice()));
    if changed.is_empty() {
        return (
            before.items.clone(),
            Arc::clone(&before.chunks),
            0,
            before_chunks.len(),
        );
    }
    let mut changed = changed.into_iter().peekable();
    let before_segs = before.items.segments();
    let aligned = before_chunks.len() == before_segs.len();
    let mut segments: Vec<Arc<[PaintItem]>> = Vec::with_capacity(before_chunks.len());
    let mut chunks = Vec::with_capacity(before_chunks.len());
    let (mut rebuilt, mut reused) = (0, 0);
    let mut offset = 0usize;
    for (at, chunk) in before_chunks.iter().enumerate() {
        let now = changed
            .next_if(|(place, _)| *place == at)
            .map(|(_, now)| now);
        let (revision, bounds, cullable, seg) = match now {
            Some(now) => {
                rebuilt += 1;
                let (bounds, cullable) = measure(&now);
                (next_revision(), bounds, cullable, Arc::from(now))
            }
            None => {
                reused += 1;
                let seg = if aligned {
                    Arc::clone(&before_segs[at])
                } else if let Some(was) = before.chunk_items(at) {
                    Arc::from(was.to_vec())
                } else {
                    Arc::from(
                        chunk
                            .range
                            .clone()
                            .filter_map(|i| before.items.get(i).cloned())
                            .collect::<Vec<_>>(),
                    )
                };
                (chunk.revision, chunk.bounds, chunk.cullable, seg)
            }
        };
        let next_offset = offset + seg.len();
        segments.push(seg);
        chunks.push(Chunk {
            range: offset..next_offset,
            revision,
            bounds,
            cullable,
            ..chunk.clone()
        });
        offset = next_offset;
    }
    (
        PaintItems::from_segments(segments),
        chunks.into(),
        rebuilt,
        reused,
    )
}

/// Where `body` draws, and whether it can be skipped whole (see [`Chunk::cullable`]).
fn measure(body: &[PaintItem]) -> (Option<Rect>, bool) {
    let mut depth = 0_usize;
    let mut cullable = true;
    let mut bounds: Option<Rect> = None;
    for item in body {
        match item {
            PaintItem::PushClip { .. }
            | PaintItem::PushOpacity { .. }
            | PaintItem::PushMask(_)
            | PaintItem::PushFilter(_)
            | PaintItem::PushBlendMode(_)
            | PaintItem::PushTextClip { .. } => {
                depth += 1;
            }
            PaintItem::PushScroll { .. }
            | PaintItem::PopScroll
            | PaintItem::PushSticky(_)
            | PaintItem::PopSticky
            | PaintItem::PushTransform(_)
            | PaintItem::PopTransform => cullable = false,
            PaintItem::PopClip
            | PaintItem::PopOpacity
            | PaintItem::PopMask
            | PaintItem::PopFilter
            | PaintItem::PopBlendMode
            | PaintItem::PopTextClip => match depth.checked_sub(1) {
                Some(less) => depth = less,
                None => cullable = false,
            },
            other => {
                if let Some(extent) = other.extent() {
                    bounds = Some(bounds.map_or(extent, |all| all.union(&extent)));
                }
            }
        }
    }
    (bounds, cullable && depth == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splice_shares_identical_tables_and_rebuilds_only_changed_chunks() {
        let group = |node, opacity| {
            vec![
                PaintItem::PushOpacity { node, opacity },
                PaintItem::PopOpacity,
            ]
        };
        let mut assembler = ChunkAssembler::new(1, None);
        assembler.mark(&mut group(1, 0.5), 2, 0, Arc::default());
        let (items, chunks, _, _) = assembler.finish(&mut group(2, 0.5));
        let before = DisplayList {
            items,
            chunks: chunks.into(),
            ..DisplayList::default()
        };
        let (items, chunks, rebuilt, reused) = splice(&before, vec![(1, group(2, 0.5))]);
        assert_eq!((rebuilt, reused), (0, 2));
        assert!(items.ptr_eq(&before.items));
        assert!(Arc::ptr_eq(&chunks, &before.chunks));

        let (items, chunks, rebuilt, reused) =
            splice(&before, vec![(0, group(1, 0.5)), (1, group(2, 0.6))]);
        assert_eq!((rebuilt, reused), (1, 1));
        assert_eq!(chunks[0], before.chunks[0]);
        assert_ne!(chunks[1].revision, before.chunks[1].revision);
        assert_eq!(items.segments()[1].as_ref(), group(2, 0.6).as_slice());
    }
}
