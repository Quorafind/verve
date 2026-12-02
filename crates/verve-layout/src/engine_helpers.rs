//! Pure layout-engine helpers: display-list assembly, box-rect tables, inline placement lists,
//! scroll alignment, and marker rereads.

use std::collections::HashMap;
use std::sync::Arc;

use verve_dom::{Align, NodeId, Rect, Snapshot};

use crate::chunks;
use crate::display_list::DisplayList;
use crate::fonts::FontRegistry;
use crate::inline::query::{self, Placement};
use crate::layout::Laid;
use crate::measure::TextMeasurer;
use crate::paint::{self, Text};
use crate::place::{Placed, Scrollers};
use crate::props::BoxProps;
use crate::svg::{self, Drawing};
use crate::trace;
use crate::tree::{BoxTree, Builder};

/// Whether a box's looks are all that change between two props, and in a way the painter's chunks
/// do not depend on: not whether the box is a group of its own (opacity) and not an outline,
/// which is painted at the end of the stacking context it is in.
pub(crate) fn calm(old: &BoxProps, new: &BoxProps) -> bool {
    // A box that clips cuts its descendants by its rounded corners, which are in their chunks.
    let clip_kept = !old.clips() || old.paint.same_corners(&new.paint);
    clip_kept
        && old.opacity == new.opacity
        && old.paint.mask.is_none()
        && new.paint.mask.is_none()
        && old.paint.clip_path == new.paint.clip_path
        && old.input.visible == new.input.visible
        && old.paint.outline.is_none()
        && new.paint.outline.is_none()
}

pub(crate) fn list_for(
    tree: &BoxTree,
    laid: &Laid,
    scrollers: &Scrollers,
    placed: &Placed,
    text: &Text,
    drawings: &HashMap<usize, Drawing>,
    before: Option<&DisplayList>,
) -> (DisplayList, usize, usize) {
    let _span = trace::span("layout", "display_list");
    let paint::Painted {
        items,
        rasters,
        vectors,
        marks,
    } = paint::build(tree, laid, placed, text, drawings);
    let root = tree
        .html
        .filter(|html| placed.frame[*html])
        .map(|html| tree.boxes[html].node);
    let first = tree.html.map_or(0, |html| tree.boxes[html].node);
    let (chunks, rebuilt, reused) = chunks::assemble(&items, &marks, first, before);
    let scrolls = scroll_table(
        tree,
        scrollers
            .boxes
            .iter()
            .map(|&index| (index, placed.offset[index], placed.frame[index])),
    );
    let list = DisplayList {
        revision: 0,
        items: items.into(),
        rasters: rasters.into(),
        vectors: vectors.into(),
        root,
        chunks: chunks.into(),
        scrolls,
    };
    (list, rebuilt, reused)
}

/// Whether `built` differs from `old` in chunks, item count, or scroll table.
pub(crate) fn list_changed(built: &DisplayList, old: &DisplayList) -> bool {
    let old_chunks = old.chunks();
    built.chunks.len() != old_chunks.len()
        || built.items.len() != old.items.len()
        || built.scrolls != old.scrolls
        || built
            .chunks
            .iter()
            .zip(old_chunks)
            .any(|(now, was)| now.id != was.id || now.revision != was.revision)
}

/// How far each frame is scrolled, by node, from each scroll container's box, offset and whether
/// it is a frame.
pub(crate) fn scroll_table(
    tree: &BoxTree,
    containers: impl Iterator<Item = (usize, [f32; 2], bool)>,
) -> HashMap<NodeId, [f32; 2]> {
    containers
        .filter(|(_, _, frame)| *frame)
        .map(|(index, offset, _)| (tree.boxes[index].node, offset))
        .collect()
}

pub(crate) fn rects_of(
    tree: &BoxTree,
    laid: &Laid,
    placed: &Placed,
    spans: &HashMap<NodeId, Vec<Rect>>,
    drawings: Option<&HashMap<usize, Drawing>>,
) -> HashMap<NodeId, Rect> {
    let mut rects: HashMap<NodeId, Rect> = spans
        .iter()
        .filter_map(|(node, lines)| {
            let first = *lines.first()?;
            Some((*node, lines.iter().fold(first, |all, line| all.union(line))))
        })
        .collect();
    rects.extend(
        tree.boxes
            .iter()
            .zip(&placed.rect)
            .filter(|(node, _)| !node.anonymous)
            .map(|(node, rect)| (node.node, *rect)),
    );
    if let Some(drawings) = drawings {
        rects.extend(svg::client_rects(laid, placed, drawings));
    }
    rects
}

/// The lines of every block of inline content, in the places `rect_of` says its box is.
pub(crate) fn placements(
    tree: &BoxTree,
    laid: &Laid,
    rect_of: impl Fn(usize) -> Rect,
) -> Vec<Placement> {
    tree.holders
        .iter()
        .filter_map(|&index| {
            let layout = tree.inline[index].clone()?;
            let rect = rect_of(index);
            let [top, _, _, left] = laid.border[index];
            let [pad_top, _, _, pad_left] = laid.padding[index];
            Some(Placement {
                holder: index,
                origin: [rect.x + left + pad_left, rect.y + top + pad_top],
                layout,
                bounds: rect,
            })
        })
        .collect()
}

/// The border box of an inline element on each of its lines in layout coordinates.
pub(crate) fn layout_lines(tree: &BoxTree, laid: &Laid) -> HashMap<NodeId, Vec<Rect>> {
    let blocks = placements(tree, laid, |index| {
        let [x, y] = laid.origin[index];
        Rect::new(x, y, laid.size[index][0], laid.size[index][1])
    });
    query::span_rects(&blocks)
}

/// The scroll offset that lines a box of `length` at `start` (from the start of the scrollport,
/// which is `port` long) up as `align` asks, given the offset `current`.
pub(crate) fn aligned(align: Align, start: f32, length: f32, port: f32, current: f32) -> f32 {
    match align {
        Align::Start => current + start,
        Align::Center => current + start + (length - port) / 2.,
        Align::End => current + start + length - port,
        Align::Nearest if start < 0. => current + start,
        Align::Nearest if start + length > port && length <= port => {
            current + start + length - port
        }
        Align::Nearest if start + length > port && start > 0. => current + start,
        Align::Nearest => current,
    }
}

/// The offset closest to `current` that is at most `most` and at least `least`: a caret already
/// in sight moves nothing.
pub(crate) fn nearest_scroll(current: f32, most: f32, least: f32) -> f32 {
    if current > most {
        most
    } else if current < least {
        least
    } else {
        current
    }
}

/// Reads the outside markers of the items `looks` again: a repaint of an item may change the
/// colour of its marker.
pub(crate) fn reread_markers(
    tree: &mut BoxTree,
    snapshot: &Snapshot,
    measurer: &Arc<dyn TextMeasurer>,
    fonts: &FontRegistry,
    looks: &[usize],
) {
    if tree.markers.is_empty() {
        return;
    }
    let mut cache = crate::cache::LayoutCache::default();
    let builder = Builder::scratch(snapshot, measurer, fonts, &mut cache);
    for &index in looks {
        if tree.markers.contains_key(&index) {
            match builder.outside_marker(tree.boxes[index].node) {
                Some(marker) => {
                    tree.markers.insert(index, marker);
                }
                None => {
                    tree.markers.remove(&index);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_scrolls_the_least_that_shows_the_box() {
        // A 20 long box at 150 in a port of 100, scrolled to 0: nearest brings its end in.
        assert_eq!(aligned(Align::Nearest, 150., 20., 100., 0.), 70.);
        // Already in sight: nothing.
        assert_eq!(aligned(Align::Nearest, 10., 20., 100., 30.), 30.);
        // Above the port: its start comes down to the edge.
        assert_eq!(aligned(Align::Nearest, -15., 20., 100., 30.), 15.);
        assert_eq!(aligned(Align::Start, 150., 20., 100., 0.), 150.);
        assert_eq!(aligned(Align::Center, 150., 20., 100., 0.), 110.);
        assert_eq!(aligned(Align::End, 150., 20., 100., 0.), 70.);
    }
}
