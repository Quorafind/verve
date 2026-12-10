//! Cutting a display list into chunks and keeping what is the same.
//!
//! The painter says where chunks begin ([`crate::paint::Mark`]); this fixes their extents and
//! gives each a revision. A chunk whose items are equal to those of the chunk with the same name in
//! the list before keeps that chunk's revision, so whoever caches by revision (the shell's plan,
//! the trace) sees what did not change without comparing items itself.

use std::collections::HashMap;
use std::sync::Arc;

use verve_dom::{NodeId, Rect};

use crate::display_list::{Chunk, ChunkId, DisplayList, PaintItem, PaintItems};
use crate::engine::next_revision;
use crate::paint::{Effect, Mark};

/// The chunks of `items`, cut at `marks` (in order of item), with the revisions of those of
/// `before` that are the same; and how many got a new revision and how many kept theirs. `root`
/// names the chunk before the first mark. Unchanged chunks share their `Arc<[PaintItem]>` slice
/// directly with `before`.
pub(crate) fn assemble(
    items: Vec<PaintItem>,
    marks: &[Mark],
    root: NodeId,
    before: Option<&DisplayList>,
) -> (PaintItems, Vec<Chunk>, usize, usize) {
    let old: &[Chunk] = before.map_or(&[], DisplayList::chunks);
    let old_segs = before.map_or(&[][..], |b| b.items.segments());
    let old_aligned = !old.is_empty() && old.len() == old_segs.len();
    // A list made again after a change that moved nothing in it has its chunks in the order it
    // had them, so each is found where it was; the map is for what is not.
    let mut known: Option<HashMap<ChunkId, usize>> = None;
    let nothing: Arc<Vec<Effect>> = Arc::default();
    let mut starts = vec![(0, root, 255, &nothing)];
    starts.extend(
        marks
            .iter()
            .map(|mark| (mark.at, mark.node, mark.phase, &mark.open)),
    );
    let total_items = items.len();
    let mut named: HashMap<(NodeId, u8), u32> = HashMap::with_capacity(starts.len());
    let mut chunks = Vec::with_capacity(starts.len());
    let mut segments: Vec<Arc<[PaintItem]>> = Vec::with_capacity(starts.len());
    let mut drain = items.into_iter();
    let (mut rebuilt, mut reused) = (0, 0);
    for (n, &(from, node, phase, open)) in starts.iter().enumerate() {
        let to = starts.get(n + 1).map_or(total_items, |next| next.0);
        // A mark with nothing after it before the next is no chunk.
        if from >= to {
            continue;
        }
        let body: Vec<PaintItem> = drain.by_ref().take(to - from).collect();
        let ordinal = named.entry((node, phase)).or_insert(0);
        let id = ChunkId {
            node,
            phase,
            ordinal: *ordinal,
        };
        *ordinal += 1;
        let found_idx = old
            .get(chunks.len())
            .filter(|chunk| chunk.id == id)
            .map(|_| chunks.len())
            .or_else(|| {
                known
                    .get_or_insert_with(|| {
                        old.iter()
                            .enumerate()
                            .map(|(i, chunk)| (chunk.id, i))
                            .collect()
                    })
                    .get(&id)
                    .copied()
            });
        let matched = found_idx.and_then(|idx| {
            let old_slice = before?.chunk_items(idx)?;
            (old_slice == body.as_slice()).then_some(idx)
        });
        // The items are the same, so are the revision, bounds and Arc slice.
        let (revision, bounds, cullable, seg) = match matched {
            Some(idx) => {
                reused += 1;
                let prev = &old[idx];
                let seg = if old_aligned {
                    Arc::clone(&old_segs[idx])
                } else {
                    Arc::from(body)
                };
                (prev.revision, prev.bounds, prev.cullable, seg)
            }
            None => {
                rebuilt += 1;
                let (bounds, cullable) = measure(&body);
                (next_revision(), bounds, cullable, Arc::from(body))
            }
        };
        segments.push(seg);
        chunks.push(Chunk {
            id,
            revision,
            range: from..to,
            bounds,
            cullable,
            entry: Arc::clone(open),
        });
    }
    (PaintItems::from_segments(segments), chunks, rebuilt, reused)
}

/// `before`, with the chunks `changed` names (by place, with the items they have now) made again
/// and the rest shared via `Arc<[PaintItem]>` without copying their items.
pub(crate) fn splice(
    before: &DisplayList,
    changed: Vec<(usize, Vec<PaintItem>)>,
) -> (PaintItems, Vec<Chunk>, usize, usize) {
    let mut changed = changed.into_iter().peekable();
    let before_chunks = before.chunks();
    let before_segs = before.items.segments();
    let aligned = before_chunks.len() == before_segs.len();
    let mut segments: Vec<Arc<[PaintItem]>> = Vec::with_capacity(before_chunks.len());
    let mut chunks = Vec::with_capacity(before_chunks.len());
    let (mut rebuilt, mut reused) = (0, 0);
    let mut offset = 0usize;
    for (at, chunk) in before_chunks.iter().enumerate() {
        let was_opt = before.chunk_items(at);
        let now = changed
            .next_if(|(place, _)| *place == at)
            .map(|(_, now)| now);
        let (revision, bounds, cullable, seg) = match (now, was_opt) {
            (Some(now), Some(was)) if now.as_slice() != was => {
                rebuilt += 1;
                let (bounds, cullable) = measure(&now);
                (next_revision(), bounds, cullable, Arc::from(now))
            }
            (Some(now), None) => {
                rebuilt += 1;
                let (bounds, cullable) = measure(&now);
                (next_revision(), bounds, cullable, Arc::from(now))
            }
            _ => {
                reused += 1;
                let seg = if aligned {
                    Arc::clone(&before_segs[at])
                } else if let Some(was) = was_opt {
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
    (PaintItems::from_segments(segments), chunks, rebuilt, reused)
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
