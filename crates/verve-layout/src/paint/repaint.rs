//! Painting again the chunks that boxes whose looks changed are in, and nothing else.
//!
//! A box under a scroll container or the page is painted in the chunk of the block of that
//! container it is in (see [`super::Mark`]): `paint_box` of the block, then everything in the
//! block's normal flow. Each chunk records the effects (clips, scroll frames) that are open where
//! it begins, so one can be painted alone, and its items put in the place of the old ones, when
//! what comes out closes what the next chunk finds open. Anything this cannot say it did the way
//! the whole painter does (an opacity group, a float, an outline, a gradient or a picture, a
//! control, a scroll container inside) is `None`, and the page is painted whole.

use super::{Kind, Painter};
use crate::display_list::{ChunkId, DisplayList, Fill, PaintItem};

impl Painter<'_> {
    /// The block under a chunk parent that holds the box `index`, when the box is painted in that
    /// block's chunk: each box from it to the block is in the normal flow of the one above and is
    /// no float.
    fn top_of(&self, index: usize) -> Option<usize> {
        let mut at = index;
        loop {
            let node = &self.tree.boxes[at];
            if self.kind(at) != Kind::Flow || node.props.float {
                return None;
            }
            let parent = node.flat_parent?;
            if self.is_chunk_parent(parent) {
                return Some(at);
            }
            at = parent;
        }
    }

    /// Whether the chunk of the block `top` is made by a plain walk: it is no anonymous box, no
    /// box above it is an opacity group, and no box in it is a chunk parent or a control.
    fn is_plain(&self, top: usize) -> bool {
        let tree = self.tree;
        if tree.boxes[top].anonymous {
            return false;
        }
        let mut up = Some(top);
        while let Some(at) = up {
            if tree.boxes[at].props.opacity < 1. {
                return false;
            }
            up = tree.boxes[at].flat_parent;
        }
        let mut stack = vec![top];
        while let Some(at) = stack.pop() {
            if self.is_chunk_parent(at) || tree.boxes[at].props.draws_itself {
                return false;
            }
            stack.extend(tree.boxes[at].children.iter().copied());
        }
        true
    }
}

/// Whether items hold a picture or a rasterised gradient, which the list's tables are keyed to.
fn pictured(items: &[PaintItem]) -> bool {
    items.iter().any(|item| match item {
        PaintItem::Image { .. } => true,
        PaintItem::Box { background, .. } => background
            .iter()
            .any(|fill| matches!(fill, Fill::Raster(_) | Fill::Picture { .. })),
        _ => false,
    })
}

/// The items that the chunks holding the boxes `looks` (whose looks changed, and nothing else
/// did) are made of now, by the chunk's place in `before`. `None` when any of them is not a chunk
/// that can be made alone.
pub(crate) fn repaint(
    mut painter: Painter<'_>,
    looks: &[usize],
    before: &DisplayList,
) -> Option<Vec<(usize, Vec<PaintItem>)>> {
    let chunks = before.chunks();
    let mut tops = Vec::new();
    for &index in looks {
        tops.push(painter.top_of(index)?);
    }
    tops.sort_unstable();
    tops.dedup();
    let mut out: Vec<(usize, Vec<PaintItem>)> = Vec::new();
    for top in tops {
        if !painter.is_plain(top) {
            return None;
        }
        let id = ChunkId {
            node: painter.tree.boxes[top].node,
            phase: 0,
            ordinal: 0,
        };
        let at = chunks.iter().position(|chunk| chunk.id == id)?;
        let next = chunks.get(at + 1)?;
        if pictured(&before.items[chunks[at].range.clone()]) {
            return None;
        }
        painter.open = chunks[at].entry.to_vec();
        painter.paint_box(top);
        let mut floats = Vec::new();
        painter.flow(top, &mut floats, &mut Vec::new());
        // What the whole painter would leave for later, or for the tables, is not made here.
        let alone = floats.is_empty()
            && painter.outlines.is_empty()
            && painter.rasters.is_empty()
            && painter.vectors.is_empty()
            && painter.marks.is_empty()
            && painter.open == *next.entry
            && !pictured(&painter.items);
        if !alone {
            return None;
        }
        out.push((at, std::mem::take(&mut painter.items)));
    }
    // The boxes are in the order of their index, the chunks in the order of the list (`order`,
    // z-index and positioned children paint out of tree order): `splice` walks the list.
    out.sort_by_key(|(at, _)| *at);
    out.dedup_by_key(|(at, _)| *at);
    Some(out)
}
