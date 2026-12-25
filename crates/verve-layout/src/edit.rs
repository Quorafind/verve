//! A text edit under one frame: what moved when blocks were laid out again, and what the
//! document's tables are told of it.
//!
//! The engine reads the lines of the blocks that were edited again, lays the tree out, and compares
//! the new places with the old ones ([`changed_boxes`]). When almost nothing moved, the places the
//! painter reads are kept, only the chunks of the blocks are painted again, and the rects, the
//! fragments and the extents that changed are handed to whoever keeps tables of them as [`Edits`],
//! so that nobody works out the boxes of the whole page for a letter.

use std::collections::HashSet;
use std::sync::Arc;

use verve_dom::{NodeId, Rect};

use crate::inline::InlineLayout;
use crate::inline::query::{self, Placement};
use crate::layout::Laid;
use crate::place::screen_of;
use crate::tree::BoxTree;

/// Past this many boxes moved, a page is laid out the whole way: it is no edit in a line.
const MOVED_AT_MOST: usize = 256;

/// What an update changed in the tables of the boxes' geometry, for whoever keeps those tables
/// (the document's rects, fragments and extents): each entry replaces the one the table has, and
/// the nodes in `gone` have none any more.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Edits {
    /// The border box of each element that moved, in viewport coordinates, and the box of each
    /// inline element on its lines when they changed.
    pub rects: Vec<(NodeId, Rect)>,
    /// `[scrollWidth, scrollHeight]` of each element that has a new one.
    pub scroll_extents: Vec<(NodeId, [f32; 2])>,
    /// The border boxes of each inline element that has content on a line, one for each line, for
    /// those whose lines changed.
    pub fragments: Vec<(NodeId, Vec<Rect>)>,
    /// Inline elements that had boxes on a line of an edited block and have none now.
    pub gone: Vec<NodeId>,
}

/// The boxes whose geometry is not what it was.
pub(crate) struct Changed {
    /// Those whose origin, size, border or padding changed.
    pub moved: Vec<usize>,
    /// Those that are no scroll container and only have another extent.
    pub extents: Vec<usize>,
}

/// The boxes `now` has other than `was` has, or `None` when too many moved, or one that scrolls
/// has another extent (its offsets and the page's content would change).
pub(crate) fn changed_boxes(was: &Laid, now: &Laid, tree: &BoxTree) -> Option<Changed> {
    if was.origin.len() != now.origin.len() {
        return None;
    }
    let mut changed = Changed {
        moved: Vec::new(),
        extents: Vec::new(),
    };
    for index in 0..now.origin.len() {
        if was.origin[index] != now.origin[index]
            || was.size[index] != now.size[index]
            || was.border[index] != now.border[index]
            || was.padding[index] != now.padding[index]
        {
            changed.moved.push(index);
            if changed.moved.len() > MOVED_AT_MOST {
                return None;
            }
        } else if was.extent[index] != now.extent[index] {
            if crate::place::scrolls(tree, index) {
                return None;
            }
            changed.extents.push(index);
        }
    }
    Some(changed)
}

/// The lines of the block `index`, placed with its border box at `at` on the screen.
pub(crate) fn placement(
    tree: &BoxTree,
    laid: &Laid,
    index: usize,
    at: [f32; 2],
) -> Option<Placement> {
    let size = laid.size[index];
    let rect = Rect::new(at[0], at[1], size[0], size[1]);
    let [top, right, _, left] = laid.border[index];
    let [pad_top, pad_right, _, pad_left] = laid.padding[index];
    let props = &tree.boxes[index].props;
    Some(Placement {
        holder: index,
        origin: [rect.x + left + pad_left, rect.y + top + pad_top],
        layout: tree.inline[index].clone()?,
        bounds: rect,
        vertical: props.is_vertical_writing_mode(),
        vertical_rl: props.is_vertical_rl(),
        content_width: (rect.width - left - right - pad_left - pad_right).max(0.),
    })
}

/// The inline elements that have a box on a line of `layout`.
fn spanned(layout: &InlineLayout) -> impl Iterator<Item = NodeId> + '_ {
    layout
        .lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|span| span.node))
}

/// Whether two blocks have the lines they had: the same, or equal.
pub(crate) fn same_lines(was: &Option<Arc<InlineLayout>>, now: &Option<Arc<InlineLayout>>) -> bool {
    match (was, now) {
        (None, None) => true,
        (Some(was), Some(now)) => Arc::ptr_eq(was, now) || was == now,
        _ => false,
    }
}

/// What the tables are told after `changed` moved and the blocks `relaid` have other lines than
/// the ones in `was` (by box). `None` when a place cannot be told without placing the page (a
/// sticky box on the way).
pub(crate) fn edits_of(
    tree: &BoxTree,
    laid: &Laid,
    offsets: &crate::place::ScrollMap,
    changed: &Changed,
    (relaid, prior_changes): (&[usize], &[(usize, Option<Arc<InlineLayout>>)]),
) -> Option<Edits> {
    let mut edits = Edits::default();
    let has_box = |node: NodeId| {
        tree.box_of(node)
            .is_some_and(|index| !tree.boxes[index].anonymous)
    };
    for &index in changed.moved.iter().chain(&changed.extents) {
        let node = &tree.boxes[index];
        if node.anonymous {
            continue;
        }
        edits
            .scroll_extents
            .push((node.node, laid.scroll_size(index)));
    }
    for &index in &changed.moved {
        let node = &tree.boxes[index];
        if !node.anonymous {
            let at = screen_of(tree, laid, offsets, index)?;
            let size = laid.size[index];
            edits
                .rects
                .push((node.node, Rect::new(at[0], at[1], size[0], size[1])));
        }
    }
    // The blocks whose lines are not where they were: the ones with other lines, and the ones moved.
    let mut blocks: Vec<usize> = relaid.to_vec();
    blocks.extend(
        changed
            .moved
            .iter()
            .copied()
            .filter(|index| tree.holders.binary_search(index).is_ok()),
    );
    blocks.sort_unstable();
    blocks.dedup();
    let (mut before, mut after): (HashSet<NodeId>, HashSet<NodeId>) = Default::default();
    let mut placements = Vec::with_capacity(blocks.len());
    for index in blocks {
        // An inline element around a block has lines in the anonymous blocks on both sides of
        // it, and one of them may be outside the set. An anonymous block with no inline element
        // in its lines (the text of an inline-flex box, which moves with it) has no such element.
        let prev_layout: Option<&InlineLayout> = prior_changes
            .iter()
            .find(|(i, _)| *i == index)
            .map_or(tree.inline[index].as_deref(), |(_, p)| p.as_deref());
        let lines = prev_layout.into_iter().chain(tree.inline[index].as_deref());
        if tree.boxes[index].anonymous && lines.flat_map(spanned).next().is_some() {
            return None;
        }
        before.extend(prev_layout.into_iter().flat_map(spanned));
        let at = screen_of(tree, laid, offsets, index)?;
        placements.extend(placement(tree, laid, index, at));
    }
    // One call for all of them, as the whole layout makes: it joins the lines of an element
    // across blocks.
    for (node, rects) in query::span_rects(&placements) {
        after.insert(node);
        if !has_box(node) {
            let first = *rects.first()?;
            edits
                .rects
                .push((node, rects.iter().fold(first, |all, line| all.union(line))));
        }
        edits.fragments.push((node, rects));
    }
    // An inline element a block lost the lines of: with a box of its own, it keeps its rect.
    edits.gone = before
        .difference(&after)
        .copied()
        .filter(|node| !has_box(*node))
        .collect();
    edits.gone.sort_unstable();
    Some(edits)
}
