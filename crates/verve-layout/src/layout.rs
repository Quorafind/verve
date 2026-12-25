//! Laying the boxes out and reading where taffy put them.
//!
//! Positions here are in document space: each box's border box from the origin of the initial
//! containing block, before any scrolling, sticking or `transform`. [`crate::place`] turns them
//! into what is on the screen.

use std::collections::HashMap;

use taffy::style_helpers::length;
use taffy::{
    GridPlacement, GridTemplateComponent, MaxTrackSizingFunction, MinMax, MinTrackSizingFunction,
    RepetitionCount,
};
use verve_dom::Rect;

use crate::inline::Ifc;
use crate::layout_tree::LayoutTree;
use crate::measure::TextMeasurer;
use crate::props::{AnchorSide, Display, Follow, Position, VerticalPadding, default_svg_box};
use crate::tree::{BoxTree, TreeFeatures};

/// Where taffy put each box, by box index.
pub(crate) struct Laid {
    pub origin: Vec<[f32; 2]>,
    pub size: Vec<[f32; 2]>,
    /// Top, right, bottom, left.
    pub border: Vec<[f32; 4]>,
    pub padding: Vec<[f32; 4]>,
    /// The size of what a box holds, scrolled to the end: taffy's content size.
    pub extent: Vec<[f32; 2]>,
}

impl Laid {
    /// The padding box's size: what a scroll container shows of its content.
    pub(crate) fn client(&self, index: usize) -> [f32; 2] {
        let [top, right, bottom, left] = self.border[index];
        let [width, height] = self.size[index];
        [
            (width - left - right).max(0.),
            (height - top - bottom).max(0.),
        ]
    }

    /// `scrollWidth` and `scrollHeight` of a box: its content, and never less than what it shows.
    pub(crate) fn scroll_size(&self, index: usize) -> [f32; 2] {
        let client = self.client(index);
        let extent = self.extent[index];
        [extent[0].max(client[0]), extent[1].max(client[1])]
    }
}

/// Lays the tree out, puts right what taffy gets wrong (a percentage `padding-top`), places the
/// boxes that follow a ghost where it stood, and reads the result.
pub(crate) fn settle(tree: &mut BoxTree, measurer: &dyn TextMeasurer) -> Laid {
    let count = tree.boxes.len();
    let mut laid = Laid {
        origin: Vec::with_capacity(count),
        size: Vec::with_capacity(count),
        border: Vec::with_capacity(count),
        padding: Vec::with_capacity(count),
        extent: Vec::with_capacity(count),
    };
    settle_into(tree, measurer, &mut laid);
    laid
}

/// Like [`settle`], reusing `laid`'s existing vector allocations on incremental updates.
pub(crate) fn settle_into(tree: &mut BoxTree, measurer: &dyn TextMeasurer, laid: &mut Laid) {
    let features = tree.features;
    if features.has(TreeFeatures::SUBGRID) {
        let _ = resolve_subgrids(tree);
        tree.invalidate_room_fits();
    }
    if features.has(TreeFeatures::INTRINSIC_HEIGHT) {
        resolve_intrinsic_height_alignment(tree);
        tree.invalidate_room_fits();
    }
    if features.has(TreeFeatures::INTRINSIC_WIDTH) && crate::sizing::apply_margin_trim(tree) {
        tree.invalidate_room_fits();
    }
    tree.compute(measurer);
    read_into(tree, laid);
    if features.has(TreeFeatures::MULTICOL) && resolve_multicol(tree, laid) {
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if features.has(TreeFeatures::PERCENT_PADDING) && resolve_percent_padding(tree, laid) {
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if features.has(TreeFeatures::INTRINSIC_WIDTH)
        && crate::sizing::size_intrinsic_widths(tree, laid, measurer)
    {
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if features.has(TreeFeatures::INTRINSIC_WIDTH) && crate::sizing::fit_table_captions(tree, laid)
    {
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if features.has(TreeFeatures::OUT_OF_FLOW)
        && features.has(TreeFeatures::ROW_FLEX_AUTO_W)
        && size_shrink_to_fit_flex(tree, laid, measurer)
    {
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if features.has(TreeFeatures::ANCHOR)
        && features.has(TreeFeatures::OUT_OF_FLOW)
        && resolve_anchor_positions(tree, laid)
    {
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if features.has(TreeFeatures::OUT_OF_FLOW) && resolve_abs_vertical_auto_margins(tree, laid) {
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if features.has(TreeFeatures::FOLLOW) && scale_ratio_heights(tree, laid) {
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if features.has(TreeFeatures::GHOSTS) && follow_ghosts(tree, laid) {
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
    if tree.floats && !tree.skip_float_dirty && hoist_floats(tree, laid) {
        tree.compute(measurer);
        read_into(tree, laid);
    }
}

/// Attempts an O(subtree) settle for an isolated fixed-size container `container` whose old
/// descendants `old_start..old_end` were spliced to `new_len` new boxes. On success, updates
/// `laid` in place without touching any box outside `container..old_start + new_len`.
pub(crate) fn try_settle_subtree(
    tree: &mut BoxTree,
    measurer: &dyn TextMeasurer,
    container: usize,
    old_start: usize,
    old_end: usize,
    new_len: usize,
    laid: &mut Laid,
) -> bool {
    const GLOBAL_PASSES: u16 = TreeFeatures::SUBGRID
        | TreeFeatures::MULTICOL
        | TreeFeatures::PERCENT_PADDING
        | TreeFeatures::INTRINSIC_WIDTH
        | TreeFeatures::ROW_FLEX_AUTO_W
        | TreeFeatures::ANCHOR
        | TreeFeatures::FOLLOW
        | TreeFeatures::GHOSTS
        | TreeFeatures::INTRINSIC_HEIGHT
        | TreeFeatures::CIS_AUTO;
    if tree.features.has(GLOBAL_PASSES) || tree.floats {
        return false;
    }
    let new_end = old_start + new_len;
    if tree.features.has(TreeFeatures::OUT_OF_FLOW) {
        let needs_abs_auto = (old_start..new_end).any(|idx| {
            let node = &tree.boxes[idx];
            if !node.props.position.is_out_of_flow() {
                return false;
            }
            tree.taffy.style(node.taffy).is_ok_and(|s| {
                !s.inset.top.is_auto()
                    && !s.inset.bottom.is_auto()
                    && (s.margin.top.is_auto() || s.margin.bottom.is_auto())
            })
        });
        if needs_abs_auto {
            return false;
        }
    }
    if !tree.compute_subtree(container, new_end, measurer) {
        return false;
    }
    laid.origin
        .splice(old_start..old_end, std::iter::repeat_n([0.; 2], new_len));
    laid.size
        .splice(old_start..old_end, std::iter::repeat_n([0.; 2], new_len));
    laid.border
        .splice(old_start..old_end, std::iter::repeat_n([0.; 4], new_len));
    laid.padding
        .splice(old_start..old_end, std::iter::repeat_n([0.; 4], new_len));
    laid.extent
        .splice(old_start..old_end, std::iter::repeat_n([0.; 2], new_len));
    for index in container..new_end {
        write_box_laid(tree, laid, index);
    }
    true
}

/// Puts the floats that follow a run of text before it or after it, as its lines say.
///
/// The tree has each such float after the run's anonymous box (it is met after the text, and
/// taffy puts a float where the flow has got to). Chromium floats it at the top of the line it is
/// met on when it fits beside that line, else just under the line. For a run of one line this is
/// known once the lines are: when the line and the floats together fit in the width, the floats
/// go before the box, so the text sits beside them; else they stay after it, under the line. A run
/// of more lines keeps them after it, a line lower than Chromium has them when they are met on
/// the last line (a known gap: the anchor's line is not worked out). Only taffy's order of the
/// children is changed; the boxes' order, which paint and hit order follow, is not. Answers
/// whether any order changed.
fn hoist_floats(tree: &mut BoxTree, laid: &Laid) -> bool {
    if !tree.floats {
        return false;
    }
    let mut moves: Vec<(
        usize,
        taffy::NodeId,
        taffy::NodeId,
        Vec<taffy::NodeId>,
        bool,
    )> = Vec::new();
    for (parent, node) in tree.boxes.iter().enumerate() {
        let children = tree.children(parent);
        if node.props.display.is_flex_or_grid() || children.len() < 2 {
            continue;
        }
        let [_, right, _, left] = laid.border[parent];
        let [_, pad_right, _, pad_left] = laid.padding[parent];
        let room = laid.size[parent][0] - left - right - pad_left - pad_right;
        let floated = |child: usize| {
            let props = &tree.boxes[child].props;
            props.float && !props.position.is_out_of_flow()
        };
        let mut at = 0;
        while at < children.len() {
            let holder = children[at] as usize;
            at += 1;
            let lines = match &tree.inline[holder] {
                Some(lines) if tree.boxes[holder].anonymous => lines,
                _ => continue,
            };
            let group: Vec<usize> = children[at..]
                .iter()
                .map(|&c| c as usize)
                .take_while(|child| floated(*child))
                .collect();
            if group.is_empty() {
                continue;
            }
            at += group.len();
            let wide: f32 = group.iter().map(|f| margin_box_width(tree, laid, *f)).sum();
            let before = lines.lines.len() == 1 && lines.width + wide <= room + 0.01;
            let list = group.iter().map(|f| tree.boxes[*f].taffy).collect();
            moves.push((parent, node.taffy, tree.boxes[holder].taffy, list, before));
        }
    }
    let mut changed = false;
    for (parent_box, parent, holder, group, before) in moves {
        let Ok(mut order) = tree.taffy.children(parent) else {
            continue;
        };
        let (Some(at_holder), Some(at_float)) = (
            order.iter().position(|id| *id == holder),
            order.iter().position(|id| *id == group[0]),
        ) else {
            continue;
        };
        if (at_float < at_holder) == before {
            continue;
        }
        order.retain(|id| !group.contains(id));
        let Some(at_holder) = order.iter().position(|id| *id == holder) else {
            continue;
        };
        let put = if before { at_holder } else { at_holder + 1 };
        order.splice(put..put, group);
        if tree.taffy.set_children(parent, &order).is_ok() {
            if !tree.hoisted_parents.contains(&parent_box) {
                tree.hoisted_parents.push(parent_box);
            }
            changed = true;
        }
    }
    changed
}

/// The width of a box's margin box, a margin in pixels counting and any other not.
fn margin_box_width(tree: &BoxTree, laid: &Laid, index: usize) -> f32 {
    let margin = |value: taffy::LengthPercentageAuto| {
        let raw = value.into_raw();
        if raw.tag() == taffy::CompactLength::LENGTH_TAG {
            raw.value()
        } else {
            0.
        }
    };
    let sides = tree.style_of(index).map_or(0., |style| {
        margin(style.margin.left) + margin(style.margin.right)
    });
    laid.size[index][0] + sides
}

fn read_box_parts(
    tree: &BoxTree,
    laid: &Laid,
    index: usize,
) -> ([f32; 2], [f32; 2], [f32; 4], [f32; 4], [f32; 2]) {
    let node = &tree.boxes[index];
    let Ok(layout) = tree.taffy.layout(node.taffy) else {
        return ([0.; 2], [0.; 2], [0.; 4], [0.; 4], [0.; 2]);
    };
    let at = match (tree.atom_at.get(&(index as u32)).copied(), node.parent()) {
        // An atomic inline is where its line put it, in the content box of its block, moved
        // by its `left`/`top` when it is relative (taffy laid it out alone, so it did not).
        (Some(inside), Some(parent)) => {
            let [top, _, _, left] = laid.border[parent];
            let [pad_top, _, _, pad_left] = laid.padding[parent];
            let from = laid.origin[parent];
            let moved = offset_of(tree, index);
            [
                from[0] + left + pad_left + inside[0] + moved[0],
                from[1] + top + pad_top + inside[1] + moved[1],
            ]
        }
        _ => {
            let base = node.parent().map_or([0.; 2], |parent| laid.origin[parent]);
            [base[0] + layout.location.x, base[1] + layout.location.y]
        }
    };
    let b = layout.border;
    let p = layout.padding;
    let lowered = lowering(node.props.centre, layout);
    (
        at,
        [layout.size.width, layout.size.height],
        [b.top, b.right, b.bottom, b.left],
        [p.top + lowered, p.right, p.bottom, p.left],
        scroll_extent(tree, index, layout),
    )
}

fn write_box_laid(tree: &BoxTree, laid: &mut Laid, index: usize) {
    let (origin, size, border, padding, extent) = read_box_parts(tree, laid, index);
    laid.origin[index] = origin;
    laid.size[index] = size;
    laid.border[index] = border;
    laid.padding[index] = padding;
    laid.extent[index] = extent;
}

fn read_into(tree: &BoxTree, laid: &mut Laid) {
    laid.origin.clear();
    laid.size.clear();
    laid.border.clear();
    laid.padding.clear();
    laid.extent.clear();
    for index in 0..tree.boxes.len() {
        let (origin, size, border, padding, extent) = read_box_parts(tree, laid, index);
        laid.origin.push(origin);
        laid.size.push(size);
        laid.border.push(border);
        laid.padding.push(padding);
        laid.extent.push(extent);
    }
}

/// How far down a field that centres its one line (see `centred_line`) puts it: half the room a
/// box taller than the line has over. Room of half a pixel or less is not used and the line stays
/// on the top edge (Verve's choice, so that a field that fits its line is as it was).
pub(crate) fn lowering(centre: Option<f32>, layout: &taffy::Layout) -> f32 {
    let (b, p) = (layout.border, layout.padding);
    let free = centre.map_or(0., |line| {
        layout.size.height - b.top - b.bottom - p.top - p.bottom - line
    });
    if free > 0.5 { free / 2. } else { 0. }
}

/// What a box can scroll to, in its padding box's coordinates. As Chromium has it (Electron
/// 39.8.10): the far edge of what is in it, and in a scroll container the end padding after it
/// when that edge is past the padding box, but not after what a relative offset moved. Taffy adds
/// the end padding always, so it is taken off the extent and put back where it belongs.
fn scroll_extent(tree: &BoxTree, index: usize, layout: &taffy::Layout) -> [f32; 2] {
    let node = &tree.boxes[index];
    let (b, p) = (layout.border, layout.padding);
    let end = [p.right, p.bottom];
    let reach = [
        layout.size.width - b.left - b.right,
        layout.size.height - b.top - b.bottom,
    ];
    // A control's own content size is how big it is made to look, not what is in it.
    let seen = if node.props.draws_itself {
        [0.; 2]
    } else {
        [layout.content_size.width, layout.content_size.height]
    };
    let mut far = [seen[0] - end[0], seen[1] - end[1]];
    if let Some(lines) = &tree.inline[index] {
        far[0] = far[0].max(p.left + lines.width);
        far[1] = far[1].max(p.top + lines.height);
    }
    let moved = shifted_children(tree, index, layout);
    let mut extent = [0.; 2];
    for axis in 0..2 {
        let flow = moved.map_or(far[axis], |(flow, _)| flow[axis]);
        // The end padding follows what is past the padding box in a scroll container only.
        let padded = if node.props.clips() && flow > reach[axis] {
            flow + end[axis]
        } else {
            flow
        };
        extent[axis] = padded.max(moved.map_or(0., |(_, shifted)| shifted[axis]));
    }
    extent
}

/// Where the children of a box that has a relative child that is offset end, as they lie in the
/// flow and as they are offset, in the padding box's coordinates; `None` when none is offset.
fn shifted_children(
    tree: &BoxTree,
    index: usize,
    layout: &taffy::Layout,
) -> Option<([f32; 2], [f32; 2])> {
    if !tree.features.has(TreeFeatures::RELATIVE) {
        return None;
    }
    let children = tree.children(index);
    if !children
        .iter()
        .any(|&c| offset_of(tree, c as usize) != [0.; 2])
    {
        return None;
    }
    let (mut flow, mut shifted) = ([0.; 2], [0.; 2]);
    for &child in children {
        let child = child as usize;
        let Ok(at) = tree.taffy.layout(tree.boxes[child].taffy) else {
            continue;
        };
        let offset = offset_of(tree, child);
        let far = [
            at.location.x + at.size.width - layout.border.left,
            at.location.y + at.size.height - layout.border.top,
        ];
        for axis in 0..2 {
            shifted[axis] = f32::max(shifted[axis], far[axis]);
            flow[axis] = f32::max(flow[axis], far[axis] - offset[axis]);
        }
    }
    Some((flow, shifted))
}

/// How far a relative box is moved from where it lies in the flow, by its `left`/`right` and
/// `top`/`bottom` given in pixels (a percentage or `auto` moves it by nothing here).
fn offset_of(tree: &BoxTree, index: usize) -> [f32; 2] {
    let node = &tree.boxes[index];
    if node.props.position != Position::Relative {
        return [0.; 2];
    }
    let Some(style) = tree.style_of(index) else {
        return [0.; 2];
    };
    let pixels = |value: taffy::LengthPercentageAuto| {
        let raw = value.into_raw();
        (raw.tag() == taffy::CompactLength::LENGTH_TAG).then(|| raw.value())
    };
    let inset = style.inset;
    [
        pixels(inset.left)
            .or_else(|| pixels(inset.right).map(|r| -r))
            .unwrap_or(0.),
        pixels(inset.top)
            .or_else(|| pixels(inset.bottom).map(|b| -b))
            .unwrap_or(0.),
    ]
}

/// A percentage `padding-top` or `padding-bottom` is of the containing block's width, which taffy
/// 0.13 takes from its height in a block's list of items. Each such padding is turned into pixels
/// from the width laid out the first time. Answers whether any box changed.
fn resolve_percent_padding(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut changed = false;
    for (node, shares) in tree
        .boxes
        .iter()
        .map(|node| (node, node.props.padding_percent))
        .filter(|(_, shares)| *shares != [None; 2])
    {
        // In-flow grid items resolve percentage padding against their grid area's inline size,
        // which Taffy computes directly in grid track sizing and alignment.
        if !node.props.position.is_out_of_flow()
            && node.parent().is_some_and(|parent| {
                matches!(
                    tree.boxes[parent].props.display,
                    Display::Grid | Display::InlineGrid
                )
            })
        {
            continue;
        }
        let basis = node.parent().map_or(tree.viewport.0, |parent| {
            let [_, right, _, left] = laid.border[parent];
            let [_, pad_right, _, pad_left] = laid.padding[parent];
            let inner = laid.size[parent][0] - left - right;
            if node.props.position.is_out_of_flow() {
                inner
            } else {
                inner - pad_left - pad_right
            }
        });
        let resolve_side = |side: VerticalPadding| match side {
            VerticalPadding::Percent(share) => (share * basis).max(0.),
            VerticalPadding::Calc(idx) => node
                .props
                .calcs()
                .get(idx as usize)
                .map_or(0., |expr| expr.eval(basis))
                .max(0.),
        };
        let Ok(current) = tree.taffy.style(node.taffy) else {
            continue;
        };
        let mut style = current.clone();
        if let Some(side) = shares[0] {
            style.padding.top = length(resolve_side(side));
        }
        if let Some(side) = shares[1] {
            style.padding.bottom = length(resolve_side(side));
        }
        if style != *current {
            changed |= tree.taffy.set_style(node.taffy, style).is_ok();
        }
    }
    changed
}

fn resolve_lpa(taffy: &LayoutTree<Ifc>, dim: taffy::LengthPercentageAuto, basis: f32) -> f32 {
    taffy.resolve_compact(dim.into_raw(), basis).unwrap_or(0.)
}

fn resolve_opt_dim(taffy: &LayoutTree<Ifc>, dim: taffy::Dimension, basis: f32) -> Option<f32> {
    taffy.resolve_compact(dim.into_raw(), basis)
}

/// CSS Flexbox 1 §9.4 / Grid 1 §10.4: an item whose vertical size is an intrinsic keyword
/// (`fit-content` / `min-content` / `max-content`) is not `auto`, so cross-axis `stretch` must
/// not compress or expand it to the container's height.
fn resolve_intrinsic_height_alignment(tree: &mut BoxTree) {
    for index in 0..tree.boxes.len() {
        let node = &tree.boxes[index];
        if node.props.intrinsic_height.is_none() || node.props.position.is_out_of_flow() {
            continue;
        }
        let Some(parent) = node.parent() else {
            continue;
        };
        let parent_display = tree.boxes[parent].props.display;
        let is_grid = matches!(parent_display, Display::Grid | Display::InlineGrid);
        let is_flex = matches!(parent_display, Display::Flex | Display::InlineFlex);
        if !is_grid && !is_flex {
            continue;
        }
        let Ok(parent_style) = tree.taffy.style(tree.boxes[parent].taffy) else {
            continue;
        };
        if is_flex
            && !matches!(
                parent_style.flex_direction,
                taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse
            )
        {
            continue;
        }
        let parent_stretches = matches!(
            parent_style.align_items,
            None | Some(taffy::AlignItems::STRETCH)
        );
        let taffy_node = node.taffy;
        let Ok(current) = tree.taffy.style(taffy_node) else {
            continue;
        };
        let self_stretches = current.align_self == Some(taffy::AlignItems::STRETCH)
            || (current.align_self.is_none() && parent_stretches);
        if !self_stretches {
            continue;
        }
        let mut style = current.clone();
        style.align_self = Some(if is_grid {
            taffy::AlignItems::START
        } else {
            taffy::AlignItems::FLEX_START
        });
        let _ = tree.taffy.set_style(taffy_node, style);
    }
}

/// Out-of-flow shrink-to-fit containers that hold a row flex box with a definite-basis growing
/// item (`flex: 1 0 0`), which Taffy 0.13 collapses under `AvailableSpace::Definite`.
fn shrink_to_fit_flex_roots(tree: &BoxTree) -> Vec<usize> {
    let mut roots = Vec::new();
    for (index, node) in tree.boxes.iter().enumerate() {
        let Ok(style) = tree.taffy.style(node.taffy) else {
            continue;
        };
        if style.display != taffy::Display::Flex
            || !matches!(
                style.flex_direction,
                taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse
            )
            || !style.size.width.is_auto()
        {
            continue;
        }
        let has_growing_basis = tree.children(index).iter().any(|&child| {
            let child = child as usize;
            tree.taffy.style(tree.boxes[child].taffy).is_ok_and(|cs| {
                let raw = cs.flex_basis.into_raw();
                !tree.boxes[child].props.position.is_out_of_flow()
                    && cs.flex_grow > 0.
                    && (matches!(
                        raw.tag(),
                        taffy::CompactLength::LENGTH_TAG | taffy::CompactLength::PERCENT_TAG
                    ) || raw.is_calc())
            })
        });
        if !has_growing_basis {
            continue;
        }
        let mut at = Some(index);
        while let Some(cur) = at {
            let cur_node = &tree.boxes[cur];
            let Ok(cur_style) = tree.taffy.style(cur_node.taffy) else {
                break;
            };
            if cur_node.props.position.is_out_of_flow() {
                if cur_style.size.width.is_auto()
                    && (cur_style.inset.left.is_auto() || cur_style.inset.right.is_auto())
                    && !roots.contains(&cur)
                {
                    roots.push(cur);
                }
                break;
            }
            if !cur_style.size.width.is_auto() {
                break;
            }
            at = cur_node.parent();
        }
    }
    roots
}

/// Taffy 0.13's `determine_container_main_size` under `AvailableSpace::Definite` sums
/// `flex_basis.max(explicit_min_size)` instead of running CSS Flexbox §9.9.1 intrinsic sizing,
/// collapsing shrink-to-fit out-of-flow menus/popovers whose row flex items use `flex: 1 0 0`.
/// Re-measure such shrink-to-fit out-of-flow containers under `MinContent`/`MaxContent` (where
/// taffy runs §9.9.1) and apply the CSS 2.1 §10.3.7 shrink-to-fit width.
fn size_shrink_to_fit_flex(tree: &mut BoxTree, laid: &Laid, measurer: &dyn TextMeasurer) -> bool {
    let roots = shrink_to_fit_flex_roots(tree);
    if roots.is_empty() {
        return false;
    }
    let mut changed = false;
    for root in roots {
        let taffy_node = tree.boxes[root].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let orig = tree.style_of(root).unwrap_or(&current);
        let cb_w = tree.boxes[root].parent().map_or(tree.viewport.0, |parent| {
            let [_, br, _, bl] = laid.border[parent];
            (laid.size[parent][0] - bl - br).max(0.)
        });
        let left_in = resolve_lpa(&tree.taffy, orig.inset.left, cb_w);
        let right_in = resolve_lpa(&tree.taffy, orig.inset.right, cb_w);
        let margin_h = resolve_lpa(&tree.taffy, orig.margin.left, cb_w)
            + resolve_lpa(&tree.taffy, orig.margin.right, cb_w);
        let avail = (cb_w - left_in - right_in - margin_h).max(0.);

        tree.layout_alone(root, taffy::AvailableSpace::MinContent, measurer);
        let min_w = tree.border_width(taffy_node);
        tree.layout_alone(root, taffy::AvailableSpace::MaxContent, measurer);
        let max_w = tree.border_width(taffy_node);
        let mut fit = max_w.min(avail).max(min_w);

        let [_, br, _, bl] = laid.border[root];
        let [_, pr, _, pl] = laid.padding[root];
        let extra = if current.box_sizing == taffy::BoxSizing::BorderBox {
            0.
        } else {
            bl + br + pl + pr
        };
        if let Some(max_lim) = resolve_opt_dim(&tree.taffy, current.max_size.width, cb_w) {
            fit = fit.min(max_lim + extra);
        }
        if let Some(min_lim) = resolve_opt_dim(&tree.taffy, current.min_size.width, cb_w) {
            fit = fit.max(min_lim + extra);
        }
        let target = if current.box_sizing == taffy::BoxSizing::BorderBox {
            fit
        } else {
            (fit - bl - br - pl - pr).max(0.)
        };
        let mut style = current.clone();
        style.size.width = length(target);
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

/// Resolves `grid-template-columns: subgrid` / `grid-template-rows: subgrid` by slicing the
/// parent grid's explicit tracks over the subgrid's placed span (CSS Grid Layout Level 2).
fn resolve_subgrids(tree: &mut BoxTree) -> bool {
    let mut changed = false;
    for index in 0..tree.boxes.len() {
        let subgrid = tree.boxes[index].props.subgrid;
        if subgrid == [false; 2] {
            continue;
        }
        let Some(parent) = tree.boxes[index].parent() else {
            continue;
        };
        if !matches!(
            tree.boxes[parent].props.display,
            crate::props::Display::Grid | crate::props::Display::InlineGrid
        ) {
            continue;
        }
        let Ok(parent_style) = tree.taffy.style(tree.boxes[parent].taffy).cloned() else {
            continue;
        };
        let taffy_node = tree.boxes[index].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let mut style = current.clone();
        if subgrid[0] {
            let expanded = expand_grid_tracks(&parent_style.grid_template_columns);
            let (s, e) = subgrid_slice_range(&current.grid_column, expanded.len());
            if e > s {
                style.grid_template_columns = expanded[s..e]
                    .iter()
                    .copied()
                    .map(GridTemplateComponent::Single)
                    .collect();
                if style.gap.width.into_raw().value() == 0. {
                    style.gap.width = parent_style.gap.width;
                }
            }
        }
        if subgrid[1] {
            let expanded = expand_grid_tracks(&parent_style.grid_template_rows);
            let (s, e) = subgrid_slice_range(&current.grid_row, expanded.len());
            if e > s {
                style.grid_template_rows = expanded[s..e]
                    .iter()
                    .copied()
                    .map(GridTemplateComponent::Single)
                    .collect();
                if style.gap.height.into_raw().value() == 0. {
                    style.gap.height = parent_style.gap.height;
                }
            }
        }
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

fn expand_grid_tracks(
    components: &[GridTemplateComponent<String>],
) -> Vec<taffy::TrackSizingFunction> {
    let mut out = Vec::new();
    for comp in components {
        match comp {
            GridTemplateComponent::Single(track) => out.push(*track),
            GridTemplateComponent::Repeat(rep) => {
                if let RepetitionCount::Count(n) = rep.count {
                    for _ in 0..n {
                        out.extend(rep.tracks.iter().copied());
                    }
                } else {
                    out.extend(rep.tracks.iter().copied());
                }
            }
        }
    }
    out
}

fn subgrid_slice_range(line: &taffy::Line<GridPlacement<String>>, total: usize) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let resolve_line = |p: &GridPlacement<String>| -> Option<usize> {
        match p {
            GridPlacement::Line(l) => {
                let raw = l.as_i16();
                if raw > 0 {
                    Some((raw as usize).saturating_sub(1).min(total))
                } else if raw < 0 {
                    Some(((total as i32 + 1) + i32::from(raw)).clamp(0, total as i32) as usize)
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    let span_of = |p: &GridPlacement<String>| -> Option<usize> {
        match p {
            GridPlacement::Span(n) => Some(*n as usize),
            _ => None,
        }
    };
    let start = resolve_line(&line.start).unwrap_or(0);
    let end = resolve_line(&line.end)
        .or_else(|| span_of(&line.end).map(|s| (start + s).min(total)))
        .or_else(|| span_of(&line.start).map(|s| (start + s).min(total)))
        .unwrap_or(total);
    if end > start {
        (start, end)
    } else {
        (0, total)
    }
}

/// Resolves CSS Multi-column containers (`column-count` / `column-width` / `column-gap`) into
/// balanced equal-width grid columns sized against each container's available inline width.
fn resolve_multicol(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut changed = false;
    for index in 0..tree.boxes.len() {
        let Some(mc) = tree.boxes[index].props.multicol() else {
            continue;
        };
        let [_, br, _, bl] = laid.border[index];
        let [_, pr, _, pl] = laid.padding[index];
        let avail_w = (laid.size[index][0] - bl - br - pl - pr).max(0.);
        let cols = match (mc.count, mc.width) {
            (Some(n), None) => (n as usize).max(1),
            (None, Some(w)) => {
                if avail_w > 0. {
                    ((avail_w + mc.gap) / (w + mc.gap)).floor().max(1.) as usize
                } else {
                    1
                }
            }
            (Some(n), Some(w)) => {
                let by_w = if avail_w > 0. {
                    ((avail_w + mc.gap) / (w + mc.gap)).floor().max(1.) as usize
                } else {
                    1
                };
                by_w.min((n as usize).max(1))
            }
            (None, None) => continue,
        };
        let flow_children: Vec<usize> = tree
            .children(index)
            .iter()
            .map(|&c| c as usize)
            .filter(|&c| !tree.boxes[c].props.position.is_out_of_flow())
            .collect();
        let has_span_all = flow_children
            .iter()
            .any(|&c| tree.boxes[c].props.column_span_all);
        let rows = if has_span_all {
            // Segment children around `column-span: all` headings, placing spanning blocks across
            // all columns `1 / span cols` and balancing each surrounding group across columns.
            let mut cursor_row = 1i16;
            let mut seg_start = 0usize;
            while seg_start < flow_children.len() {
                let is_span = |c: usize| tree.boxes[c].props.column_span_all;
                if is_span(flow_children[seg_start]) {
                    let child_taffy = tree.boxes[flow_children[seg_start]].taffy;
                    if let Ok(mut cs) = tree.taffy.style(child_taffy).cloned() {
                        cs.grid_column = taffy::Line {
                            start: GridPlacement::Line(1.into()),
                            end: GridPlacement::Span(cols as u16),
                        };
                        cs.grid_row = taffy::Line {
                            start: GridPlacement::Line(cursor_row.into()),
                            end: GridPlacement::Span(1),
                        };
                        changed |= tree.taffy.set_style(child_taffy, cs).is_ok();
                    }
                    cursor_row += 1;
                    seg_start += 1;
                    continue;
                }
                let mut seg_end = seg_start;
                while seg_end < flow_children.len() && !is_span(flow_children[seg_end]) {
                    seg_end += 1;
                }
                let seg_len = seg_end - seg_start;
                let seg_rows = seg_len.div_ceil(cols).max(1);
                for (k, &child_idx) in flow_children[seg_start..seg_end].iter().enumerate() {
                    let col = (k / seg_rows).min(cols - 1) as i16 + 1;
                    let row = cursor_row + (k % seg_rows) as i16;
                    let child_taffy = tree.boxes[child_idx].taffy;
                    if let Ok(mut cs) = tree.taffy.style(child_taffy).cloned() {
                        cs.grid_column = taffy::Line {
                            start: GridPlacement::Line(col.into()),
                            end: GridPlacement::Span(1),
                        };
                        cs.grid_row = taffy::Line {
                            start: GridPlacement::Line(row.into()),
                            end: GridPlacement::Span(1),
                        };
                        changed |= tree.taffy.set_style(child_taffy, cs).is_ok();
                    }
                }
                cursor_row += seg_rows as i16;
                seg_start = seg_end;
            }
            (cursor_row - 1).max(1) as usize
        } else {
            flow_children.len().div_ceil(cols).max(1)
        };
        let taffy_node = tree.boxes[index].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let mut style = current.clone();
        let col_track = GridTemplateComponent::Single(MinMax {
            min: MinTrackSizingFunction::length(0.),
            max: MaxTrackSizingFunction::fr(1.),
        });
        let row_track = GridTemplateComponent::Single(MinMax {
            min: MinTrackSizingFunction::auto(),
            max: MaxTrackSizingFunction::auto(),
        });
        style.grid_template_columns = vec![col_track; cols];
        style.grid_template_rows = vec![row_track; rows];
        style.grid_auto_flow = if has_span_all {
            taffy::GridAutoFlow::Row
        } else {
            taffy::GridAutoFlow::Column
        };
        style.gap.width = length(mc.gap);
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

/// Resolves CSS Anchor Positioning (`anchor-name`, `position-anchor`, `anchor()`) insets
fn anchor_edge_coord(anc: Rect, side: AnchorSide, is_vert: bool) -> f32 {
    if is_vert {
        match side {
            AnchorSide::Top | AnchorSide::Start | AnchorSide::Left => anc.y,
            AnchorSide::Bottom | AnchorSide::End | AnchorSide::Right => anc.y + anc.height,
            AnchorSide::Center => anc.y + anc.height * 0.5,
            AnchorSide::Percent(p) => anc.y + anc.height * p,
        }
    } else {
        match side {
            AnchorSide::Left | AnchorSide::Start | AnchorSide::Top => anc.x,
            AnchorSide::Right | AnchorSide::End | AnchorSide::Bottom => anc.x + anc.width,
            AnchorSide::Center => anc.x + anc.width * 0.5,
            AnchorSide::Percent(p) => anc.x + anc.width * p,
        }
    }
}

fn apply_anchor_insets(
    spec: &crate::props::AnchorSpec,
    anchors: &HashMap<String, Rect>,
    cb: Rect,
    style: &mut taffy::Style,
) -> (bool, bool) {
    let (mut resolved_x, mut resolved_y) = (false, false);
    for (side_idx, opt) in spec.insets.iter().enumerate() {
        let Some(inset) = opt else { continue };
        let target_name = inset
            .anchor_name
            .as_deref()
            .or(spec.position_anchor.as_deref());
        let resolved_px = if let Some(&anc) = target_name.and_then(|n| anchors.get(n)) {
            let edge = anchor_edge_coord(anc, inset.side, side_idx == 0 || side_idx == 2);
            Some(match side_idx {
                0 => edge - cb.y,
                1 => (cb.x + cb.width) - edge,
                2 => (cb.y + cb.height) - edge,
                _ => edge - cb.x,
            })
        } else {
            inset.fallback
        };
        if let Some(px) = resolved_px {
            match side_idx {
                0 => {
                    style.inset.top = length(px);
                    resolved_y = true;
                }
                1 => {
                    style.inset.right = length(px);
                    resolved_x = true;
                }
                2 => {
                    style.inset.bottom = length(px);
                    resolved_y = true;
                }
                _ => {
                    style.inset.left = length(px);
                    resolved_x = true;
                }
            }
        }
    }
    (resolved_x, resolved_y)
}

/// against the anchor boxes' laid-out rectangles and updates out-of-flow inset styles.
fn resolve_anchor_positions(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut anchors: HashMap<String, Rect> = HashMap::new();
    let mut targets: Vec<usize> = Vec::new();
    for (i, node) in tree.boxes.iter().enumerate() {
        let Some(spec) = node.props.anchor() else {
            continue;
        };
        if let Some(name) = &spec.anchor_name {
            let ([x, y], [w, h]) = (laid.origin[i], laid.size[i]);
            anchors.insert(name.clone(), Rect::new(x, y, w, h));
        }
        if node.props.position.is_out_of_flow() && spec.insets.iter().any(Option::is_some) {
            targets.push(i);
        }
    }
    if targets.is_empty() {
        return false;
    }
    let mut changed = false;
    for index in targets {
        let Some(spec) = tree.boxes[index].props.anchor().cloned() else {
            continue;
        };
        let cb = match tree.boxes[index].parent() {
            None => Rect::new(0., 0., tree.viewport.0, tree.viewport.1),
            Some(parent) => {
                let ([bt, _, _, bl], [cw, ch]) = (laid.border[parent], laid.client(parent));
                Rect::new(
                    laid.origin[parent][0] + bl,
                    laid.origin[parent][1] + bt,
                    cw,
                    ch,
                )
            }
        };
        let taffy_node = tree.boxes[index].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let mut style = current.clone();
        let (resolved_x, resolved_y) = apply_anchor_insets(&spec, &anchors, cb, &mut style);
        if resolved_x {
            tree.boxes[index].follows_ghost[0] = false;
        }
        if resolved_y {
            tree.boxes[index].follows_ghost[1] = false;
        }
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

/// Taffy's block layout ignores `margin-top: auto` / `margin-bottom: auto` on an out-of-flow box
/// even when both `top` and `bottom` insets are definite (CSS 2.1 §10.6.4). Resolve those vertical
/// auto margins against the containing block's padding-box height so `top: 0; bottom: 0; margin: auto`
/// centres vertically. Answers whether any box changed.
fn resolve_abs_vertical_auto_margins(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut changed = false;
    for (index, node) in tree.boxes.iter().enumerate() {
        if !node.props.position.is_out_of_flow()
            || node
                .parent()
                .is_some_and(|p| tree.boxes[p].props.display.is_flex_or_grid())
        {
            continue;
        }
        let Ok(current) = tree.taffy.style(node.taffy) else {
            continue;
        };
        if current.inset.top.is_auto()
            || current.inset.bottom.is_auto()
            || (!current.margin.top.is_auto() && !current.margin.bottom.is_auto())
        {
            continue;
        }
        let (cb_w, cb_h) = node.parent().map_or(tree.viewport, |parent| {
            let [bt, br, bb, bl] = laid.border[parent];
            (
                (laid.size[parent][0] - bl - br).max(0.),
                (laid.size[parent][1] - bt - bb).max(0.),
            )
        });
        let top_in = resolve_lpa(&tree.taffy, current.inset.top, cb_h);
        let bottom_in = resolve_lpa(&tree.taffy, current.inset.bottom, cb_h);
        let top_auto = current.margin.top.is_auto();
        let bottom_auto = current.margin.bottom.is_auto();
        let fixed_margin = if top_auto {
            0.
        } else {
            resolve_lpa(&tree.taffy, current.margin.top, cb_w)
        } + if bottom_auto {
            0.
        } else {
            resolve_lpa(&tree.taffy, current.margin.bottom, cb_w)
        };
        let free = cb_h - top_in - bottom_in - laid.size[index][1] - fixed_margin;
        let mut style = current.clone();
        match (top_auto, bottom_auto) {
            (true, true) => {
                style.margin.top = length(free / 2.);
                style.margin.bottom = length(free / 2.);
            }
            (true, false) => style.margin.top = length(free),
            (false, true) => style.margin.bottom = length(free),
            (false, false) => continue,
        }
        if style != *current {
            changed |= tree.taffy.set_style(node.taffy, style).is_ok();
        }
    }
    changed
}

/// A picture keeps its ratio against the side that was not given. With a width given, the height
/// is the used width (after `max-width` and the like) over the ratio; with a height given, the
/// width is the used height times the ratio; with neither, the picture's own size is cut by the
/// limits on both sides as CSS 2.1 (10.4) has it. The limits on the side worked out apply after.
/// Answers whether any box changed.
fn scale_ratio_heights(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut changed = false;
    for (index, node) in tree.boxes.iter().enumerate() {
        if node.props.follow == Follow::Nothing {
            continue;
        }
        let Ok(mut style) = tree.taffy.style(node.taffy).cloned() else {
            continue;
        };
        let [top, right, bottom, left] = laid.border[index];
        let [pad_top, pad_right, pad_bottom, pad_left] = laid.padding[index];
        let around = [
            left + right + pad_left + pad_right,
            top + bottom + pad_top + pad_bottom,
        ];
        let content = [
            (laid.size[index][0] - around[0]).max(0.),
            (laid.size[index][1] - around[1]).max(0.),
        ];
        let wanted = match node.props.follow {
            Follow::Height(ratio, true) => {
                let outer_h = (laid.size[index][0] / ratio).max(around[1]);
                [content[0], outer_h - around[1]]
            }
            Follow::Height(ratio, false) => [content[0], content[0] / ratio],
            Follow::Width(ratio, true) => {
                let outer_w = (laid.size[index][1] * ratio).max(around[0]);
                [outer_w - around[0], content[1]]
            }
            Follow::Width(ratio, false) => [content[1] * ratio, content[1]],
            Follow::Natural(size, border_box_ratio) => {
                // A percentage limit is of the content width of the block the picture is in.
                let basis = node.parent().map(|parent| {
                    let [_, right, _, left] = laid.border[parent];
                    let [_, pad_right, _, pad_left] = laid.padding[parent];
                    (laid.size[parent][0] - left - right - pad_left - pad_right).max(0.)
                });
                let basis_h = node.parent().and_then(|parent| {
                    let p_style = tree.style_of(parent)?;
                    let parent_definite = !p_style.size.height.is_auto()
                        || Some(parent) == tree.html
                        || tree.boxes[parent].props.position.is_out_of_flow();
                    if !parent_definite {
                        return None;
                    }
                    let [bt, _, bb, _] = laid.border[parent];
                    let [pt, _, pb, _] = laid.padding[parent];
                    Some((laid.size[parent][1] - bt - bb - pt - pb).max(0.))
                });
                let border_box = style.box_sizing == taffy::BoxSizing::BorderBox;
                let resolve_limit = |dim: taffy::Dimension, share: Option<f32>| {
                    let raw = dim.into_raw();
                    if raw.is_calc() {
                        Some(tree.taffy.resolve_calc(raw.calc_value(), share?))
                    } else if raw.tag() == taffy::CompactLength::LENGTH_TAG {
                        Some(raw.value())
                    } else if raw.tag() == taffy::CompactLength::PERCENT_TAG {
                        Some(raw.value() * share?)
                    } else {
                        None
                    }
                };
                if border_box_ratio {
                    let ratio = size[0] / size[1];
                    let min_o = [
                        resolve_limit(style.min_size.width, basis)
                            .map_or(around[0], |v| v.max(around[0])),
                        resolve_limit(style.min_size.height, basis_h)
                            .map_or(around[1], |v| v.max(around[1])),
                    ];
                    let max_o = [
                        resolve_limit(style.max_size.width, basis).map(|v| v.max(around[0])),
                        resolve_limit(style.max_size.height, basis_h).map(|v| v.max(around[1])),
                    ];
                    let outer_base = [
                        (size[0] + around[0]).max(around[0]),
                        ((size[0] + around[0]) / ratio).max(around[1]),
                    ];
                    let outer = constrain(outer_base, [Some(min_o[0]), Some(min_o[1])], max_o);
                    [
                        (outer[0] - around[0]).max(0.),
                        (outer[1] - around[1]).max(0.),
                    ]
                } else {
                    let limit = |dim: taffy::Dimension, share: Option<f32>, side: usize| {
                        let px = resolve_limit(dim, share)?;
                        Some((px - if border_box { around[side] } else { 0. }).max(0.))
                    };
                    constrain(
                        size,
                        [
                            limit(style.min_size.width, basis, 0),
                            limit(style.min_size.height, basis_h, 1),
                        ],
                        [
                            limit(style.max_size.width, basis, 0),
                            limit(style.max_size.height, basis_h, 1),
                        ],
                    )
                }
            }
            Follow::SvgAuto(ratio) => {
                if node.atomic {
                    continue;
                }
                match (content[0] > 0.01, content[1] > 0.01) {
                    (true, true) => continue,
                    (true, false) => [content[0], content[0] / ratio],
                    (false, true) => [content[1] * ratio, content[1]],
                    (false, false) => default_svg_box(ratio),
                }
            }
            Follow::Nothing => continue,
        };
        if (content[0] - wanted[0]).abs() <= 0.01 && (content[1] - wanted[1]).abs() <= 0.01 {
            continue;
        }
        let border_box = style.box_sizing == taffy::BoxSizing::BorderBox;
        let sized = |px: f32, side: usize| length(if border_box { px + around[side] } else { px });
        if (content[0] - wanted[0]).abs() > 0.01 {
            style.size.width = sized(wanted[0], 0);
        }
        if (content[1] - wanted[1]).abs() > 0.01 {
            style.size.height = sized(wanted[1], 1);
        }
        changed |= tree.taffy.set_style(node.taffy, style).is_ok();
    }
    changed
}

/// The size of a picture of `natural` size with no width or height given, held between the
/// limits `min` and `max` of each side (`None` for a side without one) while keeping its ratio,
/// by the table of CSS 2.1, 10.4.
fn constrain(natural: [f32; 2], min: [Option<f32>; 2], max: [Option<f32>; 2]) -> [f32; 2] {
    let [w, h] = natural;
    let min = min.map(|limit| limit.unwrap_or(0.));
    let max = max.map(|limit| limit.unwrap_or(f32::INFINITY));
    let (min_w, min_h, max_w, max_h) = (min[0], min[1], max[0], max[1]);
    let (wide, narrow) = (w > max_w, w < min_w);
    let (tall, short) = (h > max_h, h < min_h);
    let by_width = |width: f32| [width, width * h / w];
    let by_height = |height: f32| [height * w / h, height];
    let cut_wide = || {
        let [width, height] = by_width(max_w);
        [width, height.max(min_h)]
    };
    let cut_tall = || {
        let [width, height] = by_height(max_h);
        [width.max(min_w), height]
    };
    let raise_narrow = || {
        let [width, height] = by_width(min_w);
        [width, height.min(max_h)]
    };
    let raise_short = || {
        let [width, height] = by_height(min_h);
        [width.min(max_w), height]
    };
    match (wide, narrow, tall, short) {
        (true, _, true, _) => {
            if max_w / w <= max_h / h {
                cut_wide()
            } else {
                cut_tall()
            }
        }
        (_, true, _, true) => {
            if min_w / w <= min_h / h {
                raise_short()
            } else {
                raise_narrow()
            }
        }
        (_, true, true, _) => [min_w, max_h],
        (true, _, _, true) => [max_w, min_h],
        (true, ..) => cut_wide(),
        (_, true, ..) => raise_narrow(),
        (_, _, true, _) => cut_tall(),
        (_, _, _, true) => raise_short(),
        _ => natural,
    }
}

/// Computes the inline hypothetical static position at the end of the preceding anonymous IFC
/// line box when an out-of-flow box originally had an inline-level `display` (CSS 2.1 §10.3.7).
fn inline_static_origin(
    tree: &BoxTree,
    laid: &Laid,
    flat: usize,
    index: usize,
) -> Option<[f32; 2]> {
    let siblings = tree.children(flat);
    let pos = siblings.iter().position(|&c| c as usize == index)?;
    let prev = siblings[..pos]
        .iter()
        .rev()
        .map(|&c| c as usize)
        .find(|&sib| !tree.boxes[sib].props.position.is_out_of_flow())?;
    if !tree.boxes[prev].anonymous {
        return None;
    }
    let lines = tree.inline[prev].as_ref()?;
    let last = lines.lines.last()?;
    let end_x = last
        .fragments
        .iter()
        .map(|frag| match frag {
            crate::inline::Fragment::Text(t) => t.x + t.width,
            crate::inline::Fragment::Atomic { rect, .. } => rect.x + rect.width,
        })
        .fold(0.0_f32, f32::max);
    let [bt, _, _, bl] = laid.border[prev];
    let [pt, _, _, pl] = laid.padding[prev];
    Some([
        laid.origin[prev][0] + bl + pl + end_x,
        laid.origin[prev][1] + bt + pt + last.rect.y,
    ])
}

/// An absolute box laid out in its containing block, with no inset on an axis, is put where it
/// would have stood in its flat parent: its inset becomes the distance from the containing block's
/// padding box (or grid area for positioned grid descendants) to the ghost it left. Answers
/// whether any box moved.
fn follow_ghosts(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut moved = false;
    for index in 0..tree.boxes.len() {
        let node = &tree.boxes[index];
        let (Some(ghost), Some(flat)) = (node.ghost(), node.flat_parent()) else {
            continue;
        };
        let Ok(stand_in) = tree.taffy.layout(ghost) else {
            continue;
        };
        let (location, margin) = (stand_in.location, stand_in.margin);
        let Ok(current) = tree.taffy.style(node.taffy) else {
            continue;
        };
        let mut style = current.clone();
        let at = if node.props.inline_static_pos {
            inline_static_origin(tree, laid, flat, index).unwrap_or([
                laid.origin[flat][0] + location.x,
                laid.origin[flat][1] + location.y,
            ])
        } else {
            [
                laid.origin[flat][0] + location.x,
                laid.origin[flat][1] + location.y,
            ]
        };
        let cb_origin = match (
            node.parent(),
            tree.taffy.abspos_grid_area_origin(node.taffy),
        ) {
            (Some(parent), Some([gx, gy])) => {
                [laid.origin[parent][0] + gx, laid.origin[parent][1] + gy]
            }
            (Some(parent), None) => [
                laid.origin[parent][0] + laid.border[parent][3],
                laid.origin[parent][1] + laid.border[parent][0],
            ],
            (None, _) => [0., 0.],
        };
        if node.follows_ghost[0] {
            style.inset.left = length(at[0] - cb_origin[0] - margin.left);
        }
        if node.follows_ghost[1] {
            style.inset.top = length(at[1] - cb_origin[1] - margin.top);
        }
        if style != *current {
            let target = node.taffy;
            moved |= tree.taffy.set_style(target, style).is_ok();
        }
    }
    moved
}

/// The boxes that make the page's scrollable content: those no clipping box (but the root
/// element) and no fixed box is above. Which they are depends on the styles and not on the
/// layout, so it stays as it is while the boxes' places change.
pub(crate) fn counted_boxes(tree: &BoxTree) -> Vec<usize> {
    let mut counts = vec![true; tree.boxes.len()];
    let mut counted = Vec::new();
    for (index, node) in tree.boxes.iter().enumerate() {
        let inherited = node.parent().is_none_or(|parent| {
            counts[parent] && (!tree.boxes[parent].props.clips() || Some(parent) == tree.html)
        });
        counts[index] = inherited && node.props.position != Position::Fixed;
        if counts[index] {
            counted.push(index);
        }
    }
    counted
}

/// How far the `counted` boxes reach, at least the viewport.
pub(crate) fn extent_of(tree: &BoxTree, laid: &Laid, counted: &[usize]) -> [f32; 2] {
    let mut extent = [tree.viewport.0, tree.viewport.1];
    for &index in counted {
        extent[0] = extent[0].max(laid.origin[index][0] + laid.size[index][0]);
        extent[1] = extent[1].max(laid.origin[index][1] + laid.size[index][1]);
    }
    extent
}

#[cfg(test)]
mod ratio_tests {
    use super::constrain;

    // The sizes are what Electron 39.8.10 (Chromium 142) laid out at DPR 1 for a 40x20 picture.
    #[test]
    fn a_picture_between_limits_keeps_its_ratio_as_chromium_laid_it_out() {
        let none = [None, None];
        let natural = [40., 20.];
        assert_eq!(constrain(natural, none, [Some(10.), None]), [10., 5.]);
        assert_eq!(constrain(natural, none, [None, Some(10.)]), [20., 10.]);
        assert_eq!(constrain(natural, [None, Some(40.)], none), [80., 40.]);
        assert_eq!(constrain(natural, none, [Some(10.), Some(4.)]), [8., 4.]);
        assert_eq!(constrain(natural, none, [None, None]), natural);
    }
}
