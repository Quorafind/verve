//! Alignment of tracks and final positioning of items
use super::types::{GridItem, GridTrack};
use crate::compute::common::alignment::{
    apply_alignment_fallback, compute_alignment_offset, place_out_of_flow, resolve_self_alignment_safety,
    ContainingAxis,
};
use crate::compute::common::baseline::BaselineGroup;
use crate::geometry::{AbstractAxis, InBothAbsAxis, Line, Point, Rect, Size};
use crate::style::{
    AlignContent, AlignItems, AlignItemsKeyword, AlignSelf, AvailableSpace, CoreStyle, GridItemStyle,
    Position,
};
use crate::tree::{Layout, LayoutPartialTreeExt, NodeId, SizingMode};
use crate::util::sys::{f32_max, Vec};
use crate::util::{MaybeMath, MaybeResolve, ResolveOrZero};

use crate::compute::common::content_size::{ContentEdges, ContentExtent};
use crate::{BoxSizing, Direction, LayoutGridContainer};

/// Align the grid tracks within the grid according to the align-content (rows) or
/// justify-content (columns) property. This only does anything if the size of the
/// grid is not equal to the size of the grid container in the axis being aligned.
pub(super) fn align_tracks(
    grid_container_content_box_size: f32,
    padding: Line<f32>,
    border: Line<f32>,
    tracks: &mut [GridTrack],
    track_alignment_style: AlignContent,
    axis_is_reversed: bool,
) {
    let used_size: f32 = tracks.iter().map(|track| track.base_size).sum();
    let free_space = grid_container_content_box_size - used_size;
    let origin = padding.start + border.start;

    // Count the number of non-collapsed tracks (not counting gutters)
    let num_tracks = tracks.iter().skip(1).step_by(2).filter(|track| !track.is_collapsed).count();

    // Grid layout treats gaps as full tracks rather than applying them at alignment so we
    // simply pass zero here. Grid layout is never reversed.
    let gap = 0.0;
    let layout_is_reversed = false;
    let track_alignment = apply_alignment_fallback(free_space, num_tracks, track_alignment_style);
    let track_alignment = if axis_is_reversed { track_alignment.reversed() } else { track_alignment };

    // If every track is collapsed then no track receives the alignment offset below, but the
    // grid's lines should still be aligned within the container (e.g. at the inline-start edge
    // for RTL), so apply the offset to the origin instead.
    let empty_grid_offset = if num_tracks == 0 {
        compute_alignment_offset(free_space, num_tracks, gap, track_alignment, layout_is_reversed, true)
    } else {
        0.0
    };

    // Compute offsets
    let mut total_offset = origin + empty_grid_offset;
    let mut seen_non_collapsed_track = false;
    tracks.iter_mut().enumerate().for_each(|(i, track)| {
        // Odd tracks are gutters (but slices are zero-indexed, so odd tracks have even indices)
        let is_gutter = i % 2 == 0;
        let is_non_collapsed_track = !is_gutter && !track.is_collapsed;

        // Alignment offsets should be applied only to non-collapsed tracks.
        let is_first = is_non_collapsed_track && !seen_non_collapsed_track;

        let offset = if is_non_collapsed_track {
            compute_alignment_offset(free_space, num_tracks, gap, track_alignment, layout_is_reversed, is_first)
        } else {
            0.0
        };

        track.offset = total_offset + offset;
        total_offset = total_offset + offset + track.base_size;
        if is_non_collapsed_track {
            seen_non_collapsed_track = true;
        }
    });

    // 折叠轨两侧的槽重合。偶数下标存前一轨的结束边，奇数下标存后一轨的起始边。
    if num_tracks < tracks.len() / 2 {
        for index in (1..tracks.len()).step_by(2) {
            if tracks[index].is_collapsed {
                tracks[index + 1].offset = tracks[index - 1].offset;
            }
        }
        for index in (1..tracks.len()).step_by(2).rev() {
            if tracks[index].is_collapsed {
                tracks[index].offset = tracks[(index + 2).min(tracks.len() - 1)].offset;
            }
        }
    }
}

/// Final geometry and baseline metrics returned by [`align_and_position_item`].
pub(super) struct PositionedItem {
    /// Where its border box would be if `position: relative` did not move it.
    pub position: Point<f32>,
    /// The size of its border box.
    pub size: Size<f32>,
    /// Natural first baselines relative to item's border box.
    pub first_baselines: Point<Option<f32>>,
    /// Natural last baselines relative to item's border box.
    pub last_baselines: Point<Option<f32>>,
    /// Resolved item margins.
    pub margin: Rect<f32>,
}

/// Align and size a grid item into it's final position, and count it in the `extent` of what is in
/// the container
#[allow(clippy::too_many_arguments)]
pub(super) fn align_and_position_item(
    tree: &mut impl LayoutGridContainer,
    node: NodeId,
    order: u32,
    grid_area: Rect<f32>,
    container_alignment_styles: InBothAbsAxis<Option<AlignItems>>,
    baselines: Point<Option<(BaselineGroup, f32)>>,
    axis_dirs: InBothAbsAxis<Direction>,
    container_is_vertical: bool,
    (extent, edges): (&mut ContentExtent, &ContentEdges),
) -> PositionedItem {
    tree.set_grid_area(node, grid_area);
    let grid_area_size = Size {
        width: f32_max(0.0, grid_area.right - grid_area.left),
        height: f32_max(0.0, grid_area.bottom - grid_area.top),
    };

    let style = tree.get_grid_child_style(node);

    let overflow = style.overflow();
    let scrollbar_size = super::super::common::scrollbar_gutter(&style, false).sum_axes();
    let aspect_ratio = style.aspect_ratio();
    // Resolve writing-mode-relative self-start/self-end keywords against the item's own
    // writing mode and direction along both physical axes.
    let item_wm = style.writing_mode();
    let item_direction = style.direction();
    let item_dir_x = item_wm.physical_x_direction(item_direction);
    let item_dir_y = item_wm.physical_y_direction(item_direction);
    let resolve_x = |align: AlignItems| align.resolve_self_relative(item_dir_x, axis_dirs.horizontal, true);
    let resolve_y = |align: AlignItems| align.resolve_self_relative(item_dir_y, axis_dirs.vertical, true);
    let justify_self = style.justify_self().map(resolve_x);
    let align_self = style.align_self().map(resolve_y);
    let container_alignment_styles = InBothAbsAxis {
        horizontal: container_alignment_styles.horizontal.map(resolve_x),
        vertical: container_alignment_styles.vertical.map(resolve_y),
    };

    let position = style.position();
    let inset_horizontal = style
        .inset()
        .horizontal_components()
        .map(|size| size.resolve_to_option(grid_area_size.width, |val, basis| tree.calc(val, basis)));
    let inset_vertical = style
        .inset()
        .vertical_components()
        .map(|size| size.resolve_to_option(grid_area_size.height, |val, basis| tree.calc(val, basis)));
    // CSS Box Model 3 / Grid 1: percentage margins, padding, and borders resolve against the
    // containing block's inline size (`width` in horizontal writing modes, `height` in vertical).
    let inline_basis = if container_is_vertical { grid_area_size.height } else { grid_area_size.width };
    let padding = style.padding().map(|p| p.resolve_or_zero(Some(inline_basis), |val, basis| tree.calc(val, basis)));
    let border = style.border().map(|p| p.resolve_or_zero(Some(inline_basis), |val, basis| tree.calc(val, basis)));
    let padding_border_size = (padding + border).sum_axes();

    let box_sizing_adjustment =
        if style.box_sizing() == BoxSizing::ContentBox { padding_border_size } else { Size::ZERO };

    let inherent_size = style
        .size()
        .maybe_resolve(grid_area_size, |val, basis| tree.calc(val, basis))
        .maybe_add(box_sizing_adjustment);
    let min_size = style
        .min_size()
        .maybe_resolve(grid_area_size, |val, basis| tree.calc(val, basis))
        .maybe_add(box_sizing_adjustment)
        .or(padding_border_size.map(Some))
        .maybe_max(padding_border_size)
        .maybe_apply_aspect_ratio(aspect_ratio);
    let max_size = style
        .max_size()
        .maybe_resolve(grid_area_size, |val, basis| tree.calc(val, basis))
        .maybe_apply_aspect_ratio(aspect_ratio)
        .maybe_add(box_sizing_adjustment);

    // Resolve default alignment styles if they are set on neither the parent or the node itself
    // 默认对齐仍需考虑比例传递，但不能把传递结果当成显式尺寸。
    let ratio_size = inherent_size.maybe_apply_aspect_ratio(aspect_ratio);
    let alignment_styles = InBothAbsAxis {
        horizontal: justify_self.or(container_alignment_styles.horizontal).unwrap_or_else(|| {
            if style.has_intrinsic_ratio() || ratio_size.width.is_some() {
                AlignSelf::START
            } else {
                AlignSelf::STRETCH
            }
        }),
        vertical: align_self.or(container_alignment_styles.vertical).unwrap_or_else(|| {
            if style.has_intrinsic_ratio() || ratio_size.height.is_some() || aspect_ratio.is_some() {
                AlignSelf::START
            } else {
                AlignSelf::STRETCH
            }
        }),
    };

    // Both horizontal and vertical margins resolve against the inline size of the grid area.
    let margin =
        style.margin().map(|margin| margin.resolve_to_option(inline_basis, |val, basis| tree.calc(val, basis)));

    let grid_area_minus_item_margins_size = Size {
        width: grid_area_size.width.maybe_sub(margin.left).maybe_sub(margin.right),
        height: grid_area_size.height.maybe_sub(margin.top).maybe_sub(margin.bottom),
    };

    // If node is absolutely positioned and width is not set explicitly, then deduce it
    // from left, right and container_content_box if both are set.
    let width = inherent_size.width.or_else(|| {
        // Apply width derived from both the left and right properties of an absolutely
        // positioned element being set
        if position == Position::Absolute && matches!(justify_self, None | Some(AlignSelf::STRETCH)) {
            if let (Some(left), Some(right)) = (inset_horizontal.start, inset_horizontal.end) {
                return Some(f32_max(grid_area_minus_item_margins_size.width - left - right, 0.0));
            }
        }

        // Apply width based on stretch alignment if:
        //  - Alignment style is "stretch"
        //  - The node is not absolutely positioned
        //  - The node does not have auto margins in this axis.
        if margin.left.is_some()
            && margin.right.is_some()
            && alignment_styles.horizontal == AlignSelf::STRETCH
            && position != Position::Absolute
        {
            return Some(grid_area_minus_item_margins_size.width);
        }

        None
    });

    let height = inherent_size.height.or_else(|| {
        if position == Position::Absolute && matches!(align_self, None | Some(AlignSelf::STRETCH)) {
            if let (Some(top), Some(bottom)) = (inset_vertical.start, inset_vertical.end) {
                return Some(f32_max(grid_area_minus_item_margins_size.height - top - bottom, 0.0));
            }
        }

        // Apply height based on stretch alignment if:
        //  - Alignment style is "stretch"
        //  - The node is not absolutely positioned
        //  - The node does not have auto margins in this axis.
        if margin.top.is_some()
            && margin.bottom.is_some()
            && alignment_styles.vertical == AlignSelf::STRETCH
            && position != Position::Absolute
        {
            return Some(grid_area_minus_item_margins_size.height);
        }

        None
    });
    // Stretch both auto axes before transferring a size through the preferred ratio.
    let Size { width, height } = Size { width, height }.maybe_apply_aspect_ratio(aspect_ratio);

    // Clamp size by min and max width/height
    let Size { width, height } = Size { width, height }.maybe_clamp(min_size, max_size);

    // Layout node
    drop(style);

    let size = if position == Position::Absolute && (width.is_none() || height.is_none()) {
        tree.measure_child_size_both(
            node,
            Size { width, height },
            grid_area_size.map(Option::Some),
            grid_area_minus_item_margins_size.map(AvailableSpace::Definite),
            SizingMode::InherentSize,
            Line::FALSE,
        )
        .map(Some)
    } else {
        Size { width, height }
    };

    let layout_output = tree.perform_child_layout(
        node,
        size,
        grid_area_size.map(Option::Some),
        grid_area_minus_item_margins_size.map(AvailableSpace::Definite),
        SizingMode::InherentSize,
        Line::FALSE,
    );

    // Resolve final size
    let Size { width, height } = size.unwrap_or(layout_output.size).maybe_clamp(min_size, max_size);

    let (x, x_margin, x_offset) = align_item_within_area(
        Line { start: grid_area.left, end: grid_area.right },
        (justify_self, alignment_styles.horizontal),
        width,
        position,
        inset_horizontal,
        margin.horizontal_components(),
        baselines.x,
        ContainingAxis {
            is_reversed: axis_dirs.horizontal.is_rtl(),
            is_block_axis: container_is_vertical,
            scrolls: edges.scrolls,
        },
    );
    let (y, y_margin, y_offset) = align_item_within_area(
        Line { start: grid_area.top, end: grid_area.bottom },
        (align_self, alignment_styles.vertical),
        height,
        position,
        inset_vertical,
        margin.vertical_components(),
        baselines.y,
        ContainingAxis {
            is_reversed: axis_dirs.vertical.is_rtl(),
            is_block_axis: !container_is_vertical,
            scrolls: edges.scrolls,
        },
    );

    let resolved_margin = Rect { left: x_margin.start, right: x_margin.end, top: y_margin.start, bottom: y_margin.end };

    let layout = Layout {
        order,
        location: Point { x, y },
        size: Size { width, height },
        #[cfg(feature = "content_size")]
        content_size: layout_output.content_size,
        scrollbar_size,
        padding,
        border,
        margin: resolved_margin,
    };
    tree.set_unrounded_layout(node, &layout);
    if position == Position::Absolute {
        extent.add(edges, &layout, overflow);
    } else {
        extent.add_in_flow(edges, &layout, overflow, Point { x: x_offset, y: y_offset });
    }

    PositionedItem {
        position: Point { x: x - x_offset, y: y - y_offset },
        size: Size { width, height },
        first_baselines: layout_output.first_baselines,
        last_baselines: layout_output.last_baselines,
        margin: resolved_margin,
    }
}

/// Align and size a grid item along a single axis. `own` is the alignment of the item itself, if it has one, and
/// `alignment_style` the one it has when it is in the flow.
#[allow(clippy::too_many_arguments)]
pub(super) fn align_item_within_area(
    grid_area: Line<f32>,
    (own, alignment_style): (Option<AlignSelf>, AlignSelf),
    resolved_size: f32,
    position: Position,
    inset: Line<Option<f32>>,
    margin: Line<Option<f32>>,
    baseline: Option<(BaselineGroup, f32)>,
    axis: ContainingAxis,
) -> (f32, Line<f32>, f32) {
    let is_reversed = axis.is_reversed;
    // Calculate grid area dimension in the axis
    let non_auto_margin = Line { start: margin.start.unwrap_or(0.0), end: margin.end.unwrap_or(0.0) };
    let grid_area_size = f32_max(grid_area.end - grid_area.start, 0.0);
    if let (Position::Absolute, Line { start: Some(start), end: Some(end) }) = (position, inset) {
        let inset = Line { start, end };
        let (offset, margin) = place_out_of_flow(grid_area_size, inset, margin, resolved_size, own, axis);
        return (grid_area.start + offset, margin, 0.0);
    }
    let free_space = f32_max(grid_area_size - resolved_size - non_auto_margin.sum(), 0.0);

    // Expand auto margins to fill available space
    let auto_margin_count = margin.start.is_none() as u8 + margin.end.is_none() as u8;
    let auto_margin_size = if auto_margin_count > 0 { free_space / auto_margin_count as f32 } else { 0.0 };
    let resolved_margin =
        Line { start: margin.start.unwrap_or(auto_margin_size), end: margin.end.unwrap_or(auto_margin_size) };

    let overflows = resolved_size + non_auto_margin.sum() > grid_area_size;
    let alignment_keyword = resolve_self_alignment_safety(alignment_style, overflows);

    // A baseline is shared at the edge of the area its group stands at, or, when there is no one
    // to share it with, the item is where `start` or `end` puts it.
    let baseline = baseline.filter(|_| {
        position != Position::Absolute
            && matches!(alignment_keyword, AlignItemsKeyword::Baseline | AlignItemsKeyword::LastBaseline)
    });

    // Compute offset in the axis
    let alignment_based_offset = match alignment_keyword {
        AlignItemsKeyword::Baseline | AlignItemsKeyword::LastBaseline if baseline.is_some() => match baseline {
            Some((group, shim)) if group.at_end => grid_area_size - resolved_size - resolved_margin.end - shim,
            Some((_, shim)) => resolved_margin.start + shim,
            None => 0.0,
        },
        AlignItemsKeyword::Start
        | AlignItemsKeyword::FlexStart
        | AlignItemsKeyword::Stretch
        | AlignItemsKeyword::Baseline => {
            if is_reversed {
                grid_area_size - resolved_size - resolved_margin.end
            } else {
                resolved_margin.start
            }
        }
        AlignItemsKeyword::End | AlignItemsKeyword::FlexEnd | AlignItemsKeyword::LastBaseline => {
            if is_reversed {
                resolved_margin.start
            } else {
                grid_area_size - resolved_size - resolved_margin.end
            }
        }
        AlignItemsKeyword::Center => {
            (grid_area_size - resolved_size + resolved_margin.start - resolved_margin.end) / 2.0
        }
        // SelfStart/SelfEnd are resolved to Start/End against the item's own direction in
        // `align_and_position_item`.
        AlignItemsKeyword::SelfStart | AlignItemsKeyword::SelfEnd => unreachable!(),
    };

    let offset_within_area = if position == Position::Absolute {
        match (inset.start, inset.end) {
            (Some(start), _) => start + non_auto_margin.start,
            (None, Some(end)) => grid_area_size - end - resolved_size - non_auto_margin.end,
            (None, None) => alignment_based_offset,
        }
    } else {
        alignment_based_offset
    };

    let start = grid_area.start + offset_within_area;
    let mut relative_offset = 0.0;
    if position == Position::Relative {
        let relative_inset = if is_reversed {
            inset.end.map(|pos| -pos).or(inset.start)
        } else {
            inset.start.or(inset.end.map(|pos| -pos))
        };
        relative_offset = relative_inset.unwrap_or(0.0);
    }

    (start + relative_offset, resolved_margin, relative_offset)
}

/// Moves the items that share a baseline along `axis` so that it is one: each by as much as its
/// ascent is less than the longest in its group. Answers whether any is not where it was.
pub(super) fn shim_baselines(items: &mut [GridItem], axis: AbstractAxis) -> bool {
    let ascent = |item: &GridItem| match axis {
        AbstractAxis::Block => item.baseline_ascents.y,
        AbstractAxis::Inline => item.baseline_ascents.x,
    };
    let mut changed = false;
    for group in baseline_groups(items, axis) {
        let furthest = group.iter().map(|&index| ascent(&items[index])).fold(f32::NEG_INFINITY, f32_max);
        for index in group {
            let item = &mut items[index];
            let new = furthest - ascent(item);
            let shim = match axis {
                AbstractAxis::Block => &mut item.baseline_shims.y,
                AbstractAxis::Inline => &mut item.baseline_shims.x,
            };
            changed |= (*shim - new).abs() > 0.01;
            *shim = new;
        }
    }
    changed
}

/// The indexes of the items that share a baseline along `axis`: those that stand at the same edge
/// of the same track. One that is alone there has none to share.
pub(super) fn baseline_groups(items: &[GridItem], axis: AbstractAxis) -> Vec<Vec<usize>> {
    let mut placed: Vec<((bool, i16), usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let at_end = item.baseline_group(axis)?.at_end;
            let lines = item.placement(axis);
            Some(((at_end, if at_end { lines.end.0 } else { lines.start.0 }), index))
        })
        .collect();
    placed.sort_by_key(|&(key, _)| key);
    placed
        .chunk_by(|(a, _), (b, _)| a == b)
        .filter(|group| group.len() > 1)
        .map(|group| group.iter().map(|&(_, index)| index).collect())
        .collect()
}
