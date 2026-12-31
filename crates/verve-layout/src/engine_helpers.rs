//! Pure layout-engine helpers: display-list assembly, box-rect tables, inline placement lists,
//! scroll alignment, and marker rereads.

use std::collections::HashMap;
use std::sync::Arc;

use verve_dom::{Align, NodeId, Rect, Snapshot};

use crate::controls;
use crate::display_list::DisplayList;
use crate::fonts::FontRegistry;
use crate::inline::query::{self, Placement};
use crate::layout::{Laid, line_axes};
use crate::measure::TextMeasurer;
use crate::paint::{self, EditableCaret, Text};
use crate::place::{Placed, ScrollMap};
use crate::props::BoxProps;
use crate::svg::{self, Drawing};
use crate::trace;
use crate::tree::{BoxTree, Builder};
use crate::value::{Units, pixels};

/// Whether `old` -> `new` only changes a box's `opacity` while staying strictly translucent
/// (`< 1.0`), so existing `PaintItem::PushOpacity` items can be patched in place without rebuilding
/// the display list.
pub(crate) fn opacity_change_only(
    old: &BoxProps,
    new: &BoxProps,
    old_snap: &Snapshot,
    new_snap: &Snapshot,
    node: NodeId,
) -> bool {
    old.opacity < 1.
        && new.opacity < 1.
        && old.picture().map(|p| p.kind) == new.picture().map(|p| p.kind)
        && crate::impact::Impact::between(old_snap.styles.style(node), new_snap.styles.style(node))
            == crate::impact::Impact::Composite
}

/// Whether `old` -> `new` only advances a same-size `<canvas>` generation key without changing
/// any CSS paint/composite style on `node`.
pub(crate) fn canvas_frame_only(
    old: &BoxProps,
    new: &BoxProps,
    old_snap: &Snapshot,
    new_snap: &Snapshot,
    node: NodeId,
) -> bool {
    if crate::impact::Impact::between(old_snap.styles.style(node), new_snap.styles.style(node))
        != crate::impact::Impact::None
    {
        return false;
    }
    let (Some(a), Some(b)) = (old.picture(), new.picture()) else {
        return false;
    };
    let (crate::replaced::ReplacedKind::Picture(ka), crate::replaced::ReplacedKind::Picture(kb)) =
        (a.kind, b.kind)
    else {
        return false;
    };
    let slot = crate::images::canvas_slot(ka);
    slot.is_some()
        && slot == crate::images::canvas_slot(kb)
        && a.natural == b.natural
        && a.fit == b.fit
        && a.position == b.position
}

/// Whether a box's looks are all that change between two props, and in a way the painter's chunks
/// do not depend on: not whether the box is a group of its own (opacity) and not an outline,
/// which is painted at the end of the stacking context it is in.
pub(crate) fn calm(old: &BoxProps, new: &BoxProps) -> bool {
    // A box that clips cuts its descendants by its rounded corners, which are in their chunks.
    let clip_kept = !old.clips() || old.paint.same_corners(&new.paint);
    clip_kept
        && old.opacity == new.opacity
        && old.z_index == new.z_index
        && old.isolated == new.isolated
        && old.contains_fixed == new.contains_fixed
        && old.transform() == new.transform()
        && old.paint.blend_mode == new.paint.blend_mode
        && old.paint.filters() == new.paint.filters()
        && old.paint.backdrop_filters() == new.paint.backdrop_filters()
        && old.paint.mask().is_none()
        && new.paint.mask().is_none()
        && old.paint.clip_path() == new.paint.clip_path()
        && old.paint.clip_shape().is_none()
        && new.paint.clip_shape().is_none()
        && old.input.visible == new.input.visible
        && old.paint.outline().is_none()
        && new.paint.outline().is_none()
}

pub(crate) fn list_for(
    tree: &BoxTree,
    laid: &Laid,
    offsets: &ScrollMap,
    placed: &Placed,
    text: &Text,
    drawings: &HashMap<usize, Drawing>,
    before: Option<&DisplayList>,
) -> (DisplayList, usize, usize) {
    list_for_with_skip(tree, laid, offsets, placed, text, drawings, before, None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn list_for_with_skip(
    tree: &BoxTree,
    laid: &Laid,
    offsets: &ScrollMap,
    placed: &Placed,
    text: &Text,
    drawings: &HashMap<usize, Drawing>,
    before: Option<&DisplayList>,
    clean_skip: Option<paint::CleanSkip>,
) -> (DisplayList, usize, usize) {
    let _span = trace::span("layout", "display_list");
    let paint::Painted {
        items,
        chunks,
        rebuilt,
        reused,
        rasters,
        vectors,
    } = paint::build_with_skip(tree, laid, placed, text, drawings, before, clean_skip);
    let root = tree
        .html
        .filter(|html| placed.is_frame(*html))
        .map(|html| tree.boxes[html].node);
    // 纯滚动会复用旧的绘制坐标；延迟重建列表时，回放偏移必须来自当前帧。
    let scrolls = scroll_table(
        tree,
        offsets
            .iter()
            .map(|(&index, &(offset, frame))| (index as usize, offset, frame)),
    );
    let sticky_scrolls = if placed.has_static_sticky {
        sticky_scrollers(tree, placed)
    } else {
        Vec::new()
    };
    let list = DisplayList {
        revision: 0,
        items,
        rasters: rasters.into(),
        vectors: vectors.into(),
        root,
        chunks: chunks.into(),
        scrolls,
        sticky_scrolls: sticky_scrolls.into(),
        baked_scrolls: HashMap::new(),
    };
    (list, rebuilt, reused)
}

/// Scroll-frame nodes that enclose at least one statically baked `position: sticky` box.
fn sticky_scrollers(tree: &BoxTree, placed: &Placed) -> Vec<NodeId> {
    let mut out = Vec::new();
    for (index, node) in tree.boxes.iter().enumerate() {
        if node.props.position != crate::props::Position::Sticky
            || placed.dynamic_sticky_of(index).is_some()
        {
            continue;
        }
        let mut at = node.parent();
        let mut found = None;
        while let Some(cur) = at {
            if Some(cur) != tree.html && tree.boxes[cur].props.is_scroll_container() {
                if placed.is_frame(cur) {
                    found = Some(tree.boxes[cur].node);
                }
                break;
            }
            at = tree.boxes[cur].parent();
        }
        if found.is_none()
            && let Some(html) = tree.html
            && placed.is_frame(html)
        {
            found = Some(tree.boxes[html].node);
        }
        if let Some(scroller) = found
            && !out.contains(&scroller)
        {
            out.push(scroller);
        }
    }
    out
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
            let [top, _, _, left] = laid.around_lines(index);
            Some(Placement {
                holder: index,
                origin: [rect.x + left, rect.y + top],
                layout,
                bounds: rect,
                axes: line_axes(tree, laid, index),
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

/// Like [`aligned`], flipping `Start` and `End` when `reversed` is true (e.g. `direction: rtl` or
/// `writing-mode: vertical-rl`).
pub(crate) fn aligned_in(
    align: Align,
    start: f32,
    length: f32,
    port: f32,
    current: f32,
    reversed: bool,
) -> f32 {
    let physical = if reversed {
        match align {
            Align::Start => Align::End,
            Align::End => Align::Start,
            other => other,
        }
    } else {
        align
    };
    aligned(physical, start, length, port, current)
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

/// Whether keyboard focus currently sits inside a connected `contenteditable` editing host that
/// does not paint its own native form-control caret (`<input>` / `<textarea>`).
pub(crate) fn is_editable_focus(snapshot: &Snapshot) -> bool {
    let dom = &snapshot.dom;
    let Some(focused) = dom.focused.filter(|id| dom.is_connected(*id)) else {
        return false;
    };
    let Some(host) = dom.editing_host(focused) else {
        return false;
    };
    !controls::draws_itself(snapshot, host)
}

/// Computes the collapsed caret inside a focused `contenteditable` host for painting, or `None`
/// when there is no editable focus, the selection is expanded, or `caret-color` is transparent.
pub(crate) fn editable_caret(
    snapshot: &Snapshot,
    measurer: &dyn TextMeasurer,
    tree: &BoxTree,
    selection: Option<((NodeId, usize), (NodeId, usize))>,
) -> Option<EditableCaret> {
    if !is_editable_focus(snapshot) {
        return None;
    }
    let dom = &snapshot.dom;
    let focused = dom.focused?;
    let host = dom.editing_host(focused)?;
    let (start, end) = selection?;
    if start != end || dom.editing_host(start.0) != Some(host) {
        return None;
    }
    let style_node = match dom.get(start.0) {
        Some(found) if found.is_element() => start.0,
        _ => dom.parent_element(start.0).unwrap_or(host),
    };
    let color = controls::look(snapshot, style_node).caret;
    if color[3] <= 0. {
        return None;
    }
    let text_pos = if dom.get(start.0).is_some_and(|n| n.is_text()) {
        Some(start)
    } else {
        query::text_position(snapshot, start, true)
            .or_else(|| query::text_position(snapshot, start, false))
    };
    if let Some((text_node, offset)) = text_pos
        && let Some((box_index, rect)) =
            query::caret_in_tree(snapshot, measurer, tree, text_node, offset)
    {
        return Some(EditableCaret {
            box_index,
            node: focused,
            rect,
            color,
        });
    }
    let (box_index, rect) = caret_fallback(snapshot, tree, start, style_node)?;
    Some(EditableCaret {
        box_index,
        node: focused,
        rect,
        color,
    })
}

/// Fallback caret box for an empty line (`<div class="cm-line"><br></div>`) or empty editable
/// block where no shaped text fragment exists at the collapsed selection boundary.
fn caret_fallback(
    snapshot: &Snapshot,
    tree: &BoxTree,
    (node, offset): (NodeId, usize),
    style_node: NodeId,
) -> Option<(usize, Rect)> {
    let dom = &snapshot.dom;
    let mut at = Some(node);
    let box_index = loop {
        let cur = at?;
        if let Some(index) = tree.box_of(cur) {
            break index;
        }
        at = dom.flat_parent(cur);
    };
    let units = Units::new(16., 16., snapshot.viewport);
    let font_size = snapshot
        .style(style_node, "font-size")
        .and_then(|t| pixels(t, &units))
        .unwrap_or(16.)
        .max(1.);
    let line_units = Units::new(font_size, 16., snapshot.viewport);
    let fallback_h = snapshot
        .style(style_node, "line-height")
        .and_then(|t| {
            let trimmed = t.trim();
            if let Ok(mult) = trimmed.parse::<f32>() {
                Some(font_size * mult)
            } else {
                pixels(trimmed, &line_units)
            }
        })
        .unwrap_or(font_size * 1.2)
        .max(font_size);
    if let Some(layout) = tree.inline[box_index].as_ref()
        && !layout.lines.is_empty()
    {
        let line = if offset > 0 && offset >= dom.flat_children(node).len() {
            layout.lines.last()?
        } else {
            layout.lines.first()?
        };
        let height = if line.rect.height > 0. {
            line.rect.height
        } else {
            fallback_h
        };
        return Some((box_index, Rect::new(line.rect.x, line.rect.y, 0., height)));
    }
    Some((box_index, Rect::new(0., 0., 0., fallback_h)))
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
