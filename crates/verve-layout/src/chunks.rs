//! Cutting a display list into chunks and keeping what is the same.
//!
//! The painter says where chunks begin ([`crate::paint::Mark`]); this fixes their extents and
//! gives each a revision. A chunk whose items are equal to those of the chunk with the same name in
//! the list before keeps that chunk's revision, so whoever caches by revision (the shell's plan,
//! the trace) sees what did not change without comparing items itself.

use std::collections::HashMap;

use verve_dom::{NodeId, Rect};

use crate::display_list::{Chunk, ChunkId, DisplayList, PaintItem};
use crate::engine::next_revision;
use crate::paint::Mark;

/// The chunks of `items`, cut at `marks` (in order of item), with the revisions of those of
/// `before` that are the same; and how many got a new revision and how many kept theirs. `root`
/// names the chunk before the first mark.
pub(crate) fn assemble(
    items: &[PaintItem],
    marks: &[Mark],
    root: NodeId,
    before: Option<&DisplayList>,
) -> (Vec<Chunk>, usize, usize) {
    let old: &[Chunk] = before.map_or(&[], DisplayList::chunks);
    // A list made again after a change that moved nothing in it has its chunks in the order it
    // had them, so each is found where it was; the map is for what is not.
    let mut known: Option<HashMap<ChunkId, &Chunk>> = None;
    let mut starts = vec![(0, root, 255)];
    starts.extend(marks.iter().map(|mark| (mark.at, mark.node, mark.phase)));
    let mut named: HashMap<(NodeId, u8), u32> = HashMap::with_capacity(starts.len());
    let mut chunks = Vec::with_capacity(starts.len());
    let (mut rebuilt, mut reused) = (0, 0);
    for (n, &(from, node, phase)) in starts.iter().enumerate() {
        let to = starts.get(n + 1).map_or(items.len(), |next| next.0);
        // A mark with nothing after it before the next is no chunk.
        if from >= to {
            continue;
        }
        let ordinal = named.entry((node, phase)).or_insert(0);
        let id = ChunkId {
            node,
            phase,
            ordinal: *ordinal,
        };
        *ordinal += 1;
        let body = &items[from..to];
        let found = old
            .get(chunks.len())
            .filter(|chunk| chunk.id == id)
            .or_else(|| {
                known
                    .get_or_insert_with(|| old.iter().map(|chunk| (chunk.id, chunk)).collect())
                    .get(&id)
                    .copied()
            });
        let same = found
            .filter(|chunk| before.is_some_and(|list| list.items[chunk.range.clone()] == *body));
        // The items are the same, so are the revision and where they draw.
        let (revision, bounds, cullable) = match same {
            Some(old) => {
                reused += 1;
                (old.revision, old.bounds, old.cullable)
            }
            None => {
                rebuilt += 1;
                let (bounds, cullable) = measure(body);
                (next_revision(), bounds, cullable)
            }
        };
        chunks.push(Chunk {
            id,
            revision,
            range: from..to,
            bounds,
            cullable,
        });
    }
    (chunks, rebuilt, reused)
}

/// Where `body` draws, and whether it can be skipped whole (see [`Chunk::cullable`]).
fn measure(body: &[PaintItem]) -> (Option<Rect>, bool) {
    let mut depth = 0_usize;
    let mut cullable = true;
    let mut bounds: Option<Rect> = None;
    for item in body {
        match item {
            PaintItem::PushClip { .. } | PaintItem::PushOpacity(_) => depth += 1,
            PaintItem::PushScroll { .. } | PaintItem::PopScroll => cullable = false,
            PaintItem::PopClip | PaintItem::PopOpacity => match depth.checked_sub(1) {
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
