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
            let parent = node.flat_parent()?;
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
            let props = &tree.boxes[at].props;
            if props.opacity < 1.
                || props.transform().is_some()
                || !props.paint.filters().is_empty()
                || !props.paint.backdrop_filters().is_empty()
                || props.paint.blend_mode != crate::effects::BlendMode::Normal
                || props.paint.clip_shape().is_some()
                || props.paint.clip_text
                || props.paint.border_image().is_some()
                || props.hides_content()
            {
                return false;
            }
            up = tree.boxes[at].flat_parent();
        }
        let mut stack = vec![top];
        while let Some(at) = stack.pop() {
            if self.is_chunk_parent(at)
                || tree.boxes[at].props.draws_itself
                || tree.boxes[at].props.hides_content()
            {
                return false;
            }
            stack.extend(tree.children(at).iter().map(|&c| c as usize));
        }
        true
    }

    /// Whether every box inside `top` is painted in the normal flow of the one above it, as part
    /// of `top`'s own chunks: no float, no positioned box, no stacking context. The text of such
    /// a block is the chunk `(top, 2, 0)`; a positioned box inside has text in another chunk of
    /// the same name (ordinal 1, or 0 when the flow has no text), which this must not mistake.
    fn is_flow_only(&self, top: usize) -> bool {
        let mut stack = vec![top];
        while let Some(at) = stack.pop() {
            for &child in self.tree.children(at) {
                let child = child as usize;
                if self.kind(child) != Kind::Flow || self.tree.boxes[child].props.float {
                    return false;
                }
                stack.push(child);
            }
        }
        true
    }
}

/// Whether items hold a picture or a rasterised gradient, which the list's tables are keyed to.
fn pictured(items: &[PaintItem]) -> bool {
    items.iter().any(|item| match item {
        PaintItem::Image { .. }
        | PaintItem::Video { .. }
        | PaintItem::BorderImage(_)
        | PaintItem::PushTextClip { .. } => true,
        PaintItem::Box(item) => item
            .extra_fills()
            .iter()
            .any(|fill| matches!(fill, Fill::Raster(_) | Fill::Picture { .. })),
        PaintItem::PushMask(mask) => mask.layers.iter().any(|layer| {
            (layer.fills.iter()).any(|fill| matches!(fill, Fill::Raster(_) | Fill::Picture { .. }))
        }),
        _ => false,
    })
}

/// The items that the chunks holding the boxes `looks` (whose looks changed, and nothing else
/// did) are made of now, by the chunk's place in `before`. `None` when any of them is not a chunk
/// that can be made alone. With `text`, the text of each block is made again too (its chunk
/// `(top, 2, 0)`): for boxes whose lines or places changed, not only their looks.
pub(crate) fn repaint(
    mut painter: Painter<'_>,
    looks: &[usize],
    before: &DisplayList,
    text: bool,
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
        if !painter.is_plain(top) || (text && !painter.is_flow_only(top)) {
            return None;
        }
        let node = painter.tree.boxes[top].node;
        let id = ChunkId {
            node,
            phase: 0,
            ordinal: 0,
        };
        let at = chunks.iter().position(|chunk| chunk.id == id)?;
        let next = chunks.get(at + 1)?;
        if before.chunk_items(at).is_none_or(pictured) {
            return None;
        }
        painter.open = chunks[at].entry.to_vec();
        painter.paint_box(top);
        let mut floats = Vec::new();
        let mut holders = Vec::new();
        if !painter.tree.boxes[top].props.hides_content() {
            holders.push((top, Some(top)));
            painter.flow(top, Some(top), &mut floats, &mut holders);
        }
        // What the whole painter would leave for later, or for the tables, is not made here.
        let alone = floats.is_empty()
            && painter.outlines.is_empty()
            && painter.rasters.is_empty()
            && painter.vectors.is_empty()
            && !painter.saw_mark
            && painter.open == *next.entry
            && !painter.items.is_empty()
            && !pictured(&painter.items);
        if !alone {
            return None;
        }
        out.push((at, std::mem::take(&mut painter.items)));
        if text {
            out.extend(painter.text_chunk(node, &holders, before)?);
        }
    }
    // The boxes are in the order of their index, the chunks in the order of the list (`order`,
    // z-index and positioned children paint out of tree order): `splice` walks the list.
    out.sort_by_key(|(at, _)| *at);
    out.dedup_by_key(|(at, _)| *at);
    Some(out)
}

impl Painter<'_> {
    /// The text chunk `(node, 2, 0)` of the block `node`, painted again from the `holders` in it
    /// (its own box and the boxes in its flow, in tree order). `None` when it cannot be made
    /// alone; `Some` of nothing when it is not there and has nothing to paint; a chunk that would
    /// come out empty, or appear where there was none, is `None` as well.
    fn text_chunk(
        &mut self,
        node: verve_dom::NodeId,
        holders: &[(usize, Option<usize>)],
        before: &DisplayList,
    ) -> Option<Option<(usize, Vec<PaintItem>)>> {
        let chunks = before.chunks();
        let id = ChunkId {
            node,
            phase: 2,
            ordinal: 0,
        };
        let found = chunks.iter().position(|chunk| chunk.id == id);
        if let Some(at) = found {
            self.open = chunks[at].entry.to_vec();
        }
        for &(holder, _) in holders {
            self.inline_content(holder);
        }
        let items = std::mem::take(&mut self.items);
        let alone = self.rasters.is_empty()
            && self.vectors.is_empty()
            && !self.saw_mark
            && self.outlines.is_empty()
            && !pictured(&items);
        match found {
            None if items.is_empty() => Some(None),
            Some(at) if alone && !items.is_empty() => {
                let next = chunks.get(at + 1)?;
                (self.open == *next.entry && before.chunk_items(at).is_some_and(|s| !pictured(s)))
                    .then_some(Some((at, items)))
            }
            _ => None,
        }
    }
}
