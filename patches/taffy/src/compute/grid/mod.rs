//! This module is a partial implementation of the CSS Grid Level 1 specification
//! <https://www.w3.org/TR/css-grid-1>
use crate::geometry::{AbsoluteAxis, AbstractAxis, InBothAbsAxis};
use crate::geometry::{Line, Point, Rect, Size};
use crate::style::{AlignItems, AlignSelf, AvailableSpace, Overflow, Position};
use crate::tree::{Layout, LayoutInput, LayoutOutput, LayoutPartialTreeExt, NodeId, RunMode, SizingMode};
use crate::util::debug::debug_log;
use crate::util::sys::{f32_max, f32_min, GridTrackVec, Vec};
use crate::util::MaybeMath;
use crate::util::{MaybeResolve, ResolveOrZero};
use crate::{
    style_helpers::*, AlignContent, BoxGenerationMode, BoxSizing, CoreStyle, Direction, GridContainerStyle,
    GridItemStyle, JustifyContent, LayoutGridContainer, RequestedAxis,
};
use alignment::{align_and_position_item, align_tracks};
use explicit_grid::{compute_explicit_grid_size_in_axis, initialize_grid_tracks, AutoRepeatStrategy};
use implicit_grid::compute_grid_size_estimate;
use placement::place_grid_items;
use track_sizing::{
    determine_if_item_crosses_flexible_or_intrinsic_tracks, resolve_item_track_indexes, resolve_measured_baseline,
    track_sizing_algorithm,
};
use types::{BaselineMode, CellOccupancyMatrix, GridItem, GridTrack, GridTrackKind, NamedLineResolver, TrackCounts};

pub(crate) use types::{GridCoordinate, GridLine, OriginZeroLine, MAX_GRID_TRACKS, MAX_OZ_LINE, MIN_OZ_LINE};

mod alignment;
mod explicit_grid;
mod implicit_grid;
mod placement;
mod track_sizing;
mod types;
mod util;

/// Grid layout algorithm
/// This consists of a few phases:
///   - Resolving the explicit grid
///   - Placing items (which also resolves the implicit grid)
///   - Track (row/column) sizing
///   - Alignment & Final item placement
pub fn compute_grid_layout<Tree: LayoutGridContainer>(
    tree: &mut Tree,
    node: NodeId,
    inputs: LayoutInput,
) -> LayoutOutput {
    let LayoutInput { known_dimensions, parent_size, available_space, run_mode, .. } = inputs;

    let style = tree.get_grid_container_style(node);
    let direction = style.direction();
    let writing_mode = style.writing_mode();
    let is_vertical = writing_mode.is_vertical();
    let x_dir = writing_mode.physical_x_direction(direction);
    let y_dir = writing_mode.physical_y_direction(direction);
    let axis_dirs = InBothAbsAxis { horizontal: x_dir, vertical: y_dir };

    // 1. Compute "available grid space"
    // https://www.w3.org/TR/css-grid-1/#available-grid-space
    let aspect_ratio = style.aspect_ratio();
    let padding = style.padding().resolve_or_zero(parent_size.width, |val, basis| tree.calc(val, basis));
    let border = style.border().resolve_or_zero(parent_size.width, |val, basis| tree.calc(val, basis));
    let padding_border = padding + border;
    let padding_border_size = padding_border.sum_axes();
    let box_sizing_adjustment =
        if style.box_sizing() == BoxSizing::ContentBox { padding_border_size } else { Size::ZERO };

    let min_size = style
        .min_size()
        .maybe_resolve(parent_size, |val, basis| tree.calc(val, basis))
        .maybe_apply_aspect_ratio(aspect_ratio)
        .maybe_add(box_sizing_adjustment);
    let max_size = style
        .max_size()
        .maybe_resolve(parent_size, |val, basis| tree.calc(val, basis))
        .maybe_apply_aspect_ratio(aspect_ratio)
        .maybe_add(box_sizing_adjustment);
    let preferred_size = if inputs.sizing_mode == SizingMode::InherentSize {
        style
            .size()
            .maybe_resolve(parent_size, |val, basis| tree.calc(val, basis))
            .maybe_apply_aspect_ratio(style.aspect_ratio())
            .maybe_add(box_sizing_adjustment)
    } else {
        Size::NONE
    };

    // Scrollbar gutters are reserved when the `overflow` property is set to `Overflow::Scroll`.
    // However, the axis are switched (transposed) because a node that scrolls vertically needs
    // *horizontal* space to be reserved for a scrollbar
    let scrollbar_gutter = style.overflow().transpose().map(|overflow| match overflow {
        Overflow::Scroll => style.scrollbar_width(),
        _ => 0.0,
    });
    let mut content_box_inset = padding_border;
    content_box_inset.bottom += scrollbar_gutter.y;

    match x_dir {
        Direction::Ltr => content_box_inset.right += scrollbar_gutter.x,
        Direction::Rtl => content_box_inset.left += scrollbar_gutter.x,
    };

    let align_content = style.align_content().unwrap_or(AlignContent::STRETCH);
    let justify_content = style.justify_content().unwrap_or(JustifyContent::STRETCH);
    let align_items = style.align_items();
    let justify_items = style.justify_items();

    // Note: we avoid accessing the grid rows/columns methods more than once as this can
    // cause an expensive-ish computation
    let grid_template_columns = style.grid_template_columns();
    let grid_template_rows = style.grid_template_rows();
    let grid_auto_columns = style.grid_auto_columns();
    let grid_auto_rows = style.grid_auto_rows();

    let constrained_available_space = known_dimensions
        .or(preferred_size)
        .map(|size| size.map(AvailableSpace::Definite))
        .unwrap_or(available_space)
        .maybe_clamp(min_size, max_size)
        .maybe_max(padding_border_size);

    // CSS Grid 1 §11.1 / CSS Sizing 3: `min-content` / `max-content` sizing constraints affect the
    // container's CSS inline axis, whereas in the CSS block axis they behave as `auto` (unconstrained
    // max-content sizing).
    let raw_available_grid_space = Size {
        width: constrained_available_space
            .width
            .map_definite_value(|space| space - content_box_inset.horizontal_axis_sum()),
        height: constrained_available_space
            .height
            .map_definite_value(|space| space - content_box_inset.vertical_axis_sum()),
    };
    let available_grid_space = Size {
        width: if is_vertical && raw_available_grid_space.width == AvailableSpace::MinContent {
            AvailableSpace::MaxContent
        } else {
            raw_available_grid_space.width
        },
        height: if !is_vertical && raw_available_grid_space.height == AvailableSpace::MinContent {
            AvailableSpace::MaxContent
        } else {
            raw_available_grid_space.height
        },
    };

    let outer_node_size =
        known_dimensions.or(preferred_size).maybe_clamp(min_size, max_size).maybe_max(padding_border_size);

    // The track sizing algorithm operates on the grid container's content box, so the min/max sizes
    // (which are border-box sizes) need converting to content-box sizes before being passed to it
    let inner_min_size = min_size.maybe_sub(content_box_inset.sum_axes());
    let inner_max_size = max_size.maybe_sub(content_box_inset.sum_axes());
    let mut inner_node_size = Size {
        width: outer_node_size.width.map(|space| space - content_box_inset.horizontal_axis_sum()),
        height: outer_node_size.height.map(|space| space - content_box_inset.vertical_axis_sum()),
    };

    debug_log!("parent_size", dbg:parent_size);
    debug_log!("outer_node_size", dbg:outer_node_size);
    debug_log!("inner_node_size", dbg:inner_node_size);

    // Short-circuit layout if the container's size is fully determined by the container's size and the run mode
    // is ComputeSize (and thus the container's size is all that we're interested in)
    if run_mode == RunMode::ComputeSize {
        if let Size { width: Some(width), height: Some(height) } = outer_node_size {
            return LayoutOutput::from_outer_size(Size { width, height });
        }

        // We can also short-circuit if the width is known and only the width has been requested.
        if inputs.axis == RequestedAxis::Horizontal {
            if let Some(width) = outer_node_size.width {
                return LayoutOutput::from_outer_size(Size { width, height: 0.0 });
            }
        }
    }

    // Absolutely positioned children do not take part in grid placement and do not create
    // implicit tracks, so they are excluded from the grid size estimate.
    let get_child_styles_iter = |node| {
        tree.child_ids(node).map(|child_node: NodeId| tree.get_grid_child_style(child_node)).filter(|style| {
            style.box_generation_mode() != BoxGenerationMode::None && style.position() != Position::Absolute
        })
    };
    let child_styles_iter = get_child_styles_iter(node);

    // 2. Resolve the explicit grid

    // This is very similar to the inner_node_size except if the inner_node_size is not definite but the node
    // has a min- or max- size style then that will be used in it's place.
    let auto_fit_container_size = outer_node_size
        .or(max_size)
        .or(min_size)
        .maybe_clamp(min_size, max_size)
        .maybe_max(padding_border_size)
        .maybe_sub(content_box_inset.sum_axes());

    // If the grid container has a definite size or max size in the relevant axis:
    //   - then the number of repetitions is the largest possible positive integer that does not cause the grid to overflow the content
    //     box of its grid container.
    // Otherwise, if the grid container has a definite min size in the relevant axis:
    //   - then the number of repetitions is the smallest possible positive integer that fulfills that minimum requirement
    // Otherwise, the specified track list repeats only once.
    let auto_repeat_fit_strategy = outer_node_size.or(max_size).map(|val| match val {
        Some(_) => AutoRepeatStrategy::MaxRepetitionsThatDoNotOverflow,
        None => AutoRepeatStrategy::MinRepetitionsThatDoOverflow,
    });

    // Compute the number of rows and columns in the explicit grid *template*
    // (explicit tracks from grid_areas are computed separately below)
    let (col_auto_repetition_count, grid_template_col_count) = compute_explicit_grid_size_in_axis(
        &style,
        auto_fit_container_size.width,
        auto_repeat_fit_strategy.width,
        |val, basis| tree.calc(val, basis),
        AbsoluteAxis::Horizontal,
    );
    let (row_auto_repetition_count, grid_template_row_count) = compute_explicit_grid_size_in_axis(
        &style,
        auto_fit_container_size.height,
        auto_repeat_fit_strategy.height,
        |val, basis| tree.calc(val, basis),
        AbsoluteAxis::Vertical,
    );

    // type CustomIdent<'a> = <<Tree as LayoutPartialTree>::CoreContainerStyle<'_> as CoreStyle>::CustomIdent;
    let mut name_resolver = NamedLineResolver::new(&style, col_auto_repetition_count, row_auto_repetition_count);

    // Clamp the explicit grid to MAX_GRID_TRACKS tracks in each axis
    // https://www.w3.org/TR/css-grid-1/#overlarge-grids
    let explicit_col_count = grid_template_col_count.max(name_resolver.area_column_count()).min(MAX_GRID_TRACKS);
    let explicit_row_count = grid_template_row_count.max(name_resolver.area_row_count()).min(MAX_GRID_TRACKS);

    name_resolver.set_explicit_column_count(explicit_col_count);
    name_resolver.set_explicit_row_count(explicit_row_count);

    // 3. Implicit Grid: Estimate Track Counts
    // Estimate the number of rows and columns in the implicit grid (= the entire grid)
    // This is necessary as part of placement. Doing it early here is a perf optimisation to reduce allocations.
    let (est_col_counts, est_row_counts) =
        compute_grid_size_estimate(explicit_col_count, explicit_row_count, axis_dirs, child_styles_iter);

    // 4. Grid Item Placement
    // Match items (children) to a definite grid position (row start/end and column start/end position)
    let mut items = Vec::with_capacity(tree.child_count(node));
    let mut cell_occupancy_matrix = CellOccupancyMatrix::with_track_counts(est_col_counts, est_row_counts);
    let in_flow_children_iter = || {
        tree.child_ids(node)
            .enumerate()
            .map(|(index, child_node)| (index, child_node, tree.get_grid_child_style(child_node)))
            .filter(|(_, _, style)| {
                style.box_generation_mode() != BoxGenerationMode::None && style.position() != Position::Absolute
            })
    };
    place_grid_items(
        &mut cell_occupancy_matrix,
        &mut items,
        in_flow_children_iter,
        axis_dirs,
        style.grid_auto_flow(),
        align_items.unwrap_or(AlignItems::STRETCH),
        justify_items.unwrap_or(AlignItems::STRETCH),
        &name_resolver,
    );

    // Extract track counts from previous step (auto-placement can expand the number of tracks)
    let final_col_counts = *cell_occupancy_matrix.track_counts(AbsoluteAxis::Horizontal);
    let final_row_counts = *cell_occupancy_matrix.track_counts(AbsoluteAxis::Vertical);

    // 5. Initialize Tracks
    // Initialize (explicit and implicit) grid tracks (and gutters)
    // This resolves the min and max track sizing functions for all tracks and gutters
    let mut columns = GridTrackVec::new();
    let mut rows = GridTrackVec::new();
    let mut column_track_counts_for_init = final_col_counts;
    if x_dir.is_rtl() && final_col_counts.explicit <= 1 {
        column_track_counts_for_init.negative_implicit = final_col_counts.positive_implicit;
        column_track_counts_for_init.positive_implicit = final_col_counts.negative_implicit;
    }
    initialize_grid_tracks(
        &mut columns,
        column_track_counts_for_init,
        &style,
        AbsoluteAxis::Horizontal,
        col_auto_repetition_count,
        |column_index| {
            let occupancy_index = if x_dir.is_rtl() {
                reversed_track_occupancy_index_for_initialization(column_index, final_col_counts)
            } else {
                column_index
            };
            cell_occupancy_matrix.column_is_occupied(occupancy_index)
        },
    );
    let mut row_track_counts_for_init = final_row_counts;
    if y_dir.is_rtl() && final_row_counts.explicit <= 1 {
        row_track_counts_for_init.negative_implicit = final_row_counts.positive_implicit;
        row_track_counts_for_init.positive_implicit = final_row_counts.negative_implicit;
    }
    initialize_grid_tracks(
        &mut rows,
        row_track_counts_for_init,
        &style,
        AbsoluteAxis::Vertical,
        row_auto_repetition_count,
        |row_index| {
            let occupancy_index = if y_dir.is_rtl() {
                reversed_track_occupancy_index_for_initialization(row_index, final_row_counts)
            } else {
                row_index
            };
            cell_occupancy_matrix.row_is_occupied(occupancy_index)
        },
    );
    if x_dir.is_rtl() {
        reverse_non_gutter_tracks(&mut columns, final_col_counts);
    }
    if y_dir.is_rtl() {
        reverse_non_gutter_tracks(&mut rows, final_row_counts);
    }

    drop(grid_template_rows);
    drop(grid_template_columns);
    drop(grid_auto_rows);
    drop(grid_auto_columns);
    drop(style);

    // 6. Track Sizing

    // Convert grid placements in origin-zero coordinates to indexes into the GridTrack (rows and columns) vectors
    // This computation is relatively trivial, but it requires the final number of negative (implicit) tracks in
    // each axis, and doing it up-front here means we don't have to keep repeating that calculation
    resolve_item_track_indexes(&mut items, final_col_counts, final_row_counts);
    // For each item, and in each axis, determine whether the item crosses any flexible (fr) tracks
    // Record this as a boolean (per-axis) on each item for later use in the track-sizing algorithm
    determine_if_item_crosses_flexible_or_intrinsic_tracks(&mut items, &columns, &rows);

    // Determine if the grid has any baseline aligned items in each axis
    let has_col_baseline_item = items.iter().any(|item| item.baseline_mode(AbstractAxis::Inline).is_some());
    let has_row_baseline_item = items.iter().any(|item| item.baseline_mode(AbstractAxis::Block).is_some());

    // CSS Grid 1 §11.1: size the container's CSS inline axis first, then its CSS block axis.
    // In vertical writing modes, physical Y (`rows`, `AbstractAxis::Block`) is the CSS inline axis
    // and physical X (`columns`, `AbstractAxis::Inline`) is the CSS block axis.
    let (initial_column_sum, initial_row_sum) = if !is_vertical {
        track_sizing_algorithm(
            tree,
            AbstractAxis::Inline,
            inner_min_size.get(AbstractAxis::Inline),
            inner_max_size.get(AbstractAxis::Inline),
            justify_content,
            align_content,
            available_grid_space,
            inner_node_size,
            &mut columns,
            &mut rows,
            &mut items,
            |track: &GridTrack, parent_size: Option<f32>, tree: &Tree| {
                track.max_track_sizing_function.definite_value(parent_size, |val, basis| tree.calc(val, basis))
            },
            has_col_baseline_item,
            is_vertical,
        );
        let initial_column_sum = columns.iter().map(|track| track.base_size).sum::<f32>();
        inner_node_size.width = inner_node_size.width.or_else(|| initial_column_sum.into());

        items.iter_mut().for_each(|item| item.grid_area_size_cache = None);

        track_sizing_algorithm(
            tree,
            AbstractAxis::Block,
            inner_min_size.get(AbstractAxis::Block),
            inner_max_size.get(AbstractAxis::Block),
            align_content,
            justify_content,
            available_grid_space,
            inner_node_size,
            &mut rows,
            &mut columns,
            &mut items,
            |track: &GridTrack, _, _| Some(track.base_size),
            has_row_baseline_item,
            is_vertical,
        );
        let initial_row_sum = rows.iter().map(|track| track.base_size).sum::<f32>();
        inner_node_size.height = inner_node_size.height.or_else(|| initial_row_sum.into());
        (initial_column_sum, initial_row_sum)
    } else {
        track_sizing_algorithm(
            tree,
            AbstractAxis::Block,
            inner_min_size.get(AbstractAxis::Block),
            inner_max_size.get(AbstractAxis::Block),
            align_content,
            justify_content,
            available_grid_space,
            inner_node_size,
            &mut rows,
            &mut columns,
            &mut items,
            |track: &GridTrack, parent_size: Option<f32>, tree: &Tree| {
                track.max_track_sizing_function.definite_value(parent_size, |val, basis| tree.calc(val, basis))
            },
            has_row_baseline_item,
            is_vertical,
        );
        let initial_row_sum = rows.iter().map(|track| track.base_size).sum::<f32>();
        inner_node_size.height = inner_node_size.height.or_else(|| initial_row_sum.into());

        items.iter_mut().for_each(|item| item.grid_area_size_cache = None);

        track_sizing_algorithm(
            tree,
            AbstractAxis::Inline,
            inner_min_size.get(AbstractAxis::Inline),
            inner_max_size.get(AbstractAxis::Inline),
            justify_content,
            align_content,
            available_grid_space,
            inner_node_size,
            &mut columns,
            &mut rows,
            &mut items,
            |track: &GridTrack, _, _| Some(track.base_size),
            has_col_baseline_item,
            is_vertical,
        );
        let initial_column_sum = columns.iter().map(|track| track.base_size).sum::<f32>();
        inner_node_size.width = inner_node_size.width.or_else(|| initial_column_sum.into());
        (initial_column_sum, initial_row_sum)
    };

    debug_log!("initial_column_sum", dbg:initial_column_sum);
    debug_log!(dbg: columns.iter().map(|track| track.base_size).collect::<Vec<_>>());
    debug_log!("initial_row_sum", dbg:initial_row_sum);
    debug_log!(dbg: rows.iter().map(|track| track.base_size).collect::<Vec<_>>());

    // 6. Compute container size
    let resolved_style_size = known_dimensions.or(preferred_size);
    let mut container_border_box = Size {
        width: resolved_style_size
            .get(AbstractAxis::Inline)
            .unwrap_or_else(|| initial_column_sum + content_box_inset.horizontal_axis_sum())
            .maybe_clamp(min_size.width, max_size.width)
            .max(padding_border_size.width),
        height: resolved_style_size
            .get(AbstractAxis::Block)
            .unwrap_or_else(|| initial_row_sum + content_box_inset.vertical_axis_sum())
            .maybe_clamp(min_size.height, max_size.height)
            .max(padding_border_size.height),
    };
    let mut container_content_box = Size {
        width: f32_max(0.0, container_border_box.width - content_box_inset.horizontal_axis_sum()),
        height: f32_max(0.0, container_border_box.height - content_box_inset.vertical_axis_sum()),
    };

    // If only the container's size has been requested
    if run_mode == RunMode::ComputeSize {
        return LayoutOutput::from_outer_size(container_border_box);
    }

    // 7. Resolve percentage track base sizes
    // In the case of an indefinitely sized container these resolve to zero during the "Initialise Tracks" step
    // and therefore need to be re-resolved here based on the content-sized content box of the container
    if !available_grid_space.width.is_definite() {
        for column in &mut columns {
            let min: Option<f32> = column
                .min_track_sizing_function
                .resolved_percentage_size(container_content_box.width, |val, basis| tree.calc(val, basis));
            let max: Option<f32> = column
                .max_track_sizing_function
                .resolved_percentage_size(container_content_box.width, |val, basis| tree.calc(val, basis));
            column.base_size = column.base_size.maybe_clamp(min, max);
        }
    }
    if !available_grid_space.height.is_definite() {
        for row in &mut rows {
            let min: Option<f32> = row
                .min_track_sizing_function
                .resolved_percentage_size(container_content_box.height, |val, basis| tree.calc(val, basis));
            let max: Option<f32> = row
                .max_track_sizing_function
                .resolved_percentage_size(container_content_box.height, |val, basis| tree.calc(val, basis));
            row.base_size = row.base_size.maybe_clamp(min, max);
        }
    }

    // Re-run track sizing (once) along the CSS inline axis (and cascade to the CSS block axis if needed)
    // when percentage tracks resolved against an initially indefinite size or intrinsic contributions changed.
    let mut intrinsic_column_contribution_changed = false;
    let mut intrinsic_row_contribution_changed = false;

    let has_percentage_column = columns.iter().any(|track| track.uses_percentage());
    let has_percentage_row = rows.iter().any(|track| track.uses_percentage());

    if !is_vertical {
        let parent_width_indefinite = !available_space.width.is_definite();
        let mut rerun_column_sizing = parent_width_indefinite && has_percentage_column;

        if !rerun_column_sizing {
            intrinsic_column_contribution_changed =
                items.iter_mut().filter(|item| item.crosses_intrinsic_column).any(|item| {
                    let grid_area_size = item.grid_area_size(
                        AbstractAxis::Inline,
                        &columns,
                        &rows,
                        inner_node_size,
                        |track: &GridTrack, _| Some(track.base_size),
                        &|val, basis| tree.calc(val, basis),
                    );
                    let available_space = grid_area_size.with(AbstractAxis::Inline, None);
                    let new_min_content_contribution = item.min_content_contribution(
                        AbstractAxis::Inline,
                        tree,
                        grid_area_size,
                        available_space,
                        is_vertical,
                    );

                    let has_changed = Some(new_min_content_contribution) != item.min_content_contribution_cache.width;

                    item.grid_area_size_cache = Some(grid_area_size);
                    item.min_content_contribution_cache.width = Some(new_min_content_contribution);
                    item.max_content_contribution_cache.width = None;
                    item.minimum_contribution_cache.width = None;

                    has_changed
                });
            rerun_column_sizing = intrinsic_column_contribution_changed;
        } else {
            // Clear intrinsic width caches
            items.iter_mut().for_each(|item| {
                item.grid_area_size_cache = None;
                item.min_content_contribution_cache.width = None;
                item.max_content_contribution_cache.width = None;
                item.minimum_contribution_cache.width = None;
            });
        }

        if rerun_column_sizing {
            // Re-run track sizing algorithm for Inline axis
            track_sizing_algorithm(
                tree,
                AbstractAxis::Inline,
                inner_min_size.get(AbstractAxis::Inline),
                inner_max_size.get(AbstractAxis::Inline),
                justify_content,
                align_content,
                available_grid_space,
                inner_node_size,
                &mut columns,
                &mut rows,
                &mut items,
                |track: &GridTrack, _, _| Some(track.base_size),
                has_col_baseline_item,
                is_vertical,
            );

            let parent_height_indefinite = !available_space.height.is_definite();
            let mut rerun_row_sizing = parent_height_indefinite && has_percentage_row;

            if !rerun_row_sizing {
                intrinsic_row_contribution_changed =
                    items.iter_mut().filter(|item| item.crosses_intrinsic_row || item.crosses_intrinsic_column).any(|item| {
                        let grid_area_size = item.grid_area_size(
                            AbstractAxis::Block,
                            &rows,
                            &columns,
                            inner_node_size,
                            |track: &GridTrack, _| Some(track.base_size),
                            &|val, basis| tree.calc(val, basis),
                        );
                        let available_space = grid_area_size.with(AbstractAxis::Block, None);
                        let new_min_content_contribution = item.min_content_contribution(
                            AbstractAxis::Block,
                            tree,
                            grid_area_size,
                            available_space,
                            is_vertical,
                        );

                        let has_changed =
                            Some(new_min_content_contribution) != item.min_content_contribution_cache.height;

                        item.grid_area_size_cache = Some(grid_area_size);
                        item.min_content_contribution_cache.height = Some(new_min_content_contribution);
                        item.max_content_contribution_cache.height = None;
                        item.minimum_contribution_cache.height = None;

                        has_changed
                    });
                rerun_row_sizing = intrinsic_row_contribution_changed;
            } else {
                items.iter_mut().for_each(|item| {
                    item.grid_area_size_cache = None;
                    item.min_content_contribution_cache.height = None;
                    item.max_content_contribution_cache.height = None;
                    item.minimum_contribution_cache.height = None;
                });
            }

            if rerun_row_sizing {
                track_sizing_algorithm(
                    tree,
                    AbstractAxis::Block,
                    inner_min_size.get(AbstractAxis::Block),
                    inner_max_size.get(AbstractAxis::Block),
                    align_content,
                    justify_content,
                    available_grid_space,
                    inner_node_size,
                    &mut rows,
                    &mut columns,
                    &mut items,
                    |track: &GridTrack, _, _| Some(track.base_size),
                    has_row_baseline_item,
                    is_vertical,
                );
            }
        }
    } else {
        // Vertical writing mode: CSS inline axis is physical Y (`rows`), CSS block axis is physical X (`columns`).
        let parent_height_indefinite = !available_space.height.is_definite();
        let mut rerun_row_sizing = parent_height_indefinite && has_percentage_row;

        if !rerun_row_sizing {
            intrinsic_row_contribution_changed =
                items.iter_mut().filter(|item| item.crosses_intrinsic_row).any(|item| {
                    let grid_area_size = item.grid_area_size(
                        AbstractAxis::Block,
                        &rows,
                        &columns,
                        inner_node_size,
                        |track: &GridTrack, _| Some(track.base_size),
                        &|val, basis| tree.calc(val, basis),
                    );
                    let available_space = grid_area_size.with(AbstractAxis::Block, None);
                    let new_min_content_contribution = item.min_content_contribution(
                        AbstractAxis::Block,
                        tree,
                        grid_area_size,
                        available_space,
                        is_vertical,
                    );

                    let has_changed = Some(new_min_content_contribution) != item.min_content_contribution_cache.height;

                    item.grid_area_size_cache = Some(grid_area_size);
                    item.min_content_contribution_cache.height = Some(new_min_content_contribution);
                    item.max_content_contribution_cache.height = None;
                    item.minimum_contribution_cache.height = None;

                    has_changed
                });
            rerun_row_sizing = intrinsic_row_contribution_changed;
        } else {
            items.iter_mut().for_each(|item| {
                item.grid_area_size_cache = None;
                item.min_content_contribution_cache.height = None;
                item.max_content_contribution_cache.height = None;
                item.minimum_contribution_cache.height = None;
            });
        }

        if rerun_row_sizing {
            track_sizing_algorithm(
                tree,
                AbstractAxis::Block,
                inner_min_size.get(AbstractAxis::Block),
                inner_max_size.get(AbstractAxis::Block),
                align_content,
                justify_content,
                available_grid_space,
                inner_node_size,
                &mut rows,
                &mut columns,
                &mut items,
                |track: &GridTrack, _, _| Some(track.base_size),
                has_row_baseline_item,
                is_vertical,
            );

            let parent_width_indefinite = !available_space.width.is_definite();
            let mut rerun_column_sizing = parent_width_indefinite && has_percentage_column;

            if !rerun_column_sizing {
                intrinsic_column_contribution_changed =
                    items.iter_mut().filter(|item| item.crosses_intrinsic_column || item.crosses_intrinsic_row).any(|item| {
                        let grid_area_size = item.grid_area_size(
                            AbstractAxis::Inline,
                            &columns,
                            &rows,
                            inner_node_size,
                            |track: &GridTrack, _| Some(track.base_size),
                            &|val, basis| tree.calc(val, basis),
                        );
                        let available_space = grid_area_size.with(AbstractAxis::Inline, None);
                        let new_min_content_contribution = item.min_content_contribution(
                            AbstractAxis::Inline,
                            tree,
                            grid_area_size,
                            available_space,
                            is_vertical,
                        );

                        let has_changed =
                            Some(new_min_content_contribution) != item.min_content_contribution_cache.width;

                        item.grid_area_size_cache = Some(grid_area_size);
                        item.min_content_contribution_cache.width = Some(new_min_content_contribution);
                        item.max_content_contribution_cache.width = None;
                        item.minimum_contribution_cache.width = None;

                        has_changed
                    });
                rerun_column_sizing = intrinsic_column_contribution_changed;
            } else {
                items.iter_mut().for_each(|item| {
                    item.grid_area_size_cache = None;
                    item.min_content_contribution_cache.width = None;
                    item.max_content_contribution_cache.width = None;
                    item.minimum_contribution_cache.width = None;
                });
            }

            if rerun_column_sizing {
                track_sizing_algorithm(
                    tree,
                    AbstractAxis::Inline,
                    inner_min_size.get(AbstractAxis::Inline),
                    inner_max_size.get(AbstractAxis::Inline),
                    justify_content,
                    align_content,
                    available_grid_space,
                    inner_node_size,
                    &mut columns,
                    &mut rows,
                    &mut items,
                    |track: &GridTrack, _, _| Some(track.base_size),
                    has_col_baseline_item,
                    is_vertical,
                );
            }
        }
    }

    if (intrinsic_column_contribution_changed && !has_percentage_column)
        || (intrinsic_row_contribution_changed && !has_percentage_row)
    {
        let final_column_sum = columns.iter().map(|track| track.base_size).sum::<f32>();
        let final_row_sum = rows.iter().map(|track| track.base_size).sum::<f32>();

        if intrinsic_column_contribution_changed && !has_percentage_column {
            container_border_box.width = resolved_style_size
                .get(AbstractAxis::Inline)
                .unwrap_or_else(|| final_column_sum + content_box_inset.horizontal_axis_sum())
                .maybe_clamp(min_size.width, max_size.width)
                .max(padding_border_size.width);
            container_content_box.width =
                f32_max(0.0, container_border_box.width - content_box_inset.horizontal_axis_sum());
        }

        if intrinsic_row_contribution_changed && !has_percentage_row {
            container_border_box.height = resolved_style_size
                .get(AbstractAxis::Block)
                .unwrap_or_else(|| final_row_sum + content_box_inset.vertical_axis_sum())
                .maybe_clamp(min_size.height, max_size.height)
                .max(padding_border_size.height);
            container_content_box.height =
                f32_max(0.0, container_border_box.height - content_box_inset.vertical_axis_sum());
        }
    }

    // If only the container's size has been requested
    if run_mode == RunMode::ComputeSize {
        return LayoutOutput::from_outer_size(container_border_box);
    }

    // 8. Track Alignment

    // Align columns
    let inline_size_without_scrollbar = f32_max(container_border_box.width - padding_border_size.width, 0.0);
    let inline_scrollbar_gutter_for_alignment = f32_min(scrollbar_gutter.x, inline_size_without_scrollbar);
    align_tracks(
        container_content_box.get(AbstractAxis::Inline),
        Line {
            start: padding.left + if x_dir.is_rtl() { inline_scrollbar_gutter_for_alignment } else { 0.0 },
            end: padding.right + if x_dir.is_rtl() { 0.0 } else { inline_scrollbar_gutter_for_alignment },
        },
        Line { start: border.left, end: border.right },
        &mut columns,
        justify_content,
        x_dir.is_rtl(),
    );
    // Align rows
    align_tracks(
        container_content_box.get(AbstractAxis::Block),
        Line { start: padding.top, end: padding.bottom },
        Line { start: border.top, end: border.bottom },
        &mut rows,
        align_content,
        y_dir.is_rtl(),
    );

    // 9. Size, Align, and Position Grid Items

    #[cfg_attr(not(feature = "content_size"), allow(unused_mut))]
    let mut item_content_size_contribution = Size::ZERO;
    #[cfg_attr(not(feature = "content_size"), allow(unused_mut, unused))]
    let mut absolute_content_size = Size::ZERO;

    // Sort items back into original order to allow them to be matched up with styles
    items.sort_by_key(|item| item.source_order);

    let container_alignment_styles = InBothAbsAxis { horizontal: justify_items, vertical: align_items };

    // Position in-flow children (stored in items vector)
    for (index, item) in items.iter_mut().enumerate() {
        let grid_area = Rect {
            top: rows[item.row_indexes.start as usize + 1].offset,
            bottom: rows[item.row_indexes.end as usize].offset,
            left: columns[item.column_indexes.start as usize + 1].offset,
            right: columns[item.column_indexes.end as usize].offset,
        };
        let positioned = align_and_position_item(
            tree,
            item.node,
            index as u32,
            grid_area,
            container_alignment_styles,
            Point { x: item.col_baseline_shim, y: item.baseline_shim },
            axis_dirs,
            is_vertical,
            container_border_box,
            border,
        );
        item.y_position = positioned.y_position;
        item.height = positioned.height;
        item.baseline = resolve_measured_baseline(
            item,
            AbstractAxis::Block,
            BaselineMode::First,
            Size { width: positioned.width, height: positioned.height },
            positioned.first_baselines,
            positioned.last_baselines,
            positioned.margin.bottom,
        );
        item.last_baseline = resolve_measured_baseline(
            item,
            AbstractAxis::Block,
            BaselineMode::Last,
            Size { width: positioned.width, height: positioned.height },
            positioned.first_baselines,
            positioned.last_baselines,
            positioned.margin.bottom,
        );
        if let Some(col_mode) = item.baseline_mode(AbstractAxis::Inline) {
            item.col_baseline = resolve_measured_baseline(
                item,
                AbstractAxis::Inline,
                col_mode,
                Size { width: positioned.width, height: positioned.height },
                positioned.first_baselines,
                positioned.last_baselines,
                positioned.margin.right,
            );
        }

        #[cfg(feature = "content_size")]
        {
            item_content_size_contribution =
                item_content_size_contribution.f32_max(positioned.content_size_contribution);
        }
    }

    // Refine final baseline alignment offsets against final grid areas (handles definite tracks
    // where percentage heights or aspect ratios resolve only once final grid_area is known).
    if has_row_baseline_item || has_col_baseline_item {
        let mut needs_reposition = vec![false; items.len()];
        for (axis, enabled) in
            [(AbstractAxis::Block, has_row_baseline_item), (AbstractAxis::Inline, has_col_baseline_item)]
        {
            if !enabled {
                continue;
            }
            for mode in [BaselineMode::First, BaselineMode::Last] {
                let mut participants: Vec<(i16, usize)> = items
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, item)| {
                        if item.baseline_mode(axis) == Some(mode) {
                            let placement = item.placement(axis);
                            let key = match mode {
                                BaselineMode::First => placement.start.0,
                                BaselineMode::Last => placement.end.0,
                            };
                            Some((key, idx))
                        } else {
                            None
                        }
                    })
                    .collect();
                if participants.len() <= 1 {
                    continue;
                }
                participants.sort_by_key(|&(key, _)| key);
                let mut start = 0;
                while start < participants.len() {
                    let group_key = participants[start].0;
                    let mut end = start + 1;
                    while end < participants.len() && participants[end].0 == group_key {
                        end += 1;
                    }
                    let group = &participants[start..end];
                    start = end;
                    if group.len() <= 1 {
                        continue;
                    }
                    let mut group_metrics: Vec<(usize, f32, f32)> = Vec::with_capacity(group.len());
                    for &(_, idx) in group {
                        let item = &items[idx];
                        let grid_area = Rect {
                            top: rows[item.row_indexes.start as usize + 1].offset,
                            bottom: rows[item.row_indexes.end as usize].offset,
                            left: columns[item.column_indexes.start as usize + 1].offset,
                            right: columns[item.column_indexes.end as usize].offset,
                        };
                        let grid_area_w = grid_area.right - grid_area.left;
                        let inline_basis = if is_vertical { grid_area.bottom - grid_area.top } else { grid_area_w };
                        let margin_top =
                            item.margin.top.resolve_or_zero(Some(inline_basis), |val, basis| tree.calc(val, basis));
                        let margin_bottom =
                            item.margin.bottom.resolve_or_zero(Some(inline_basis), |val, basis| tree.calc(val, basis));
                        let margin_left =
                            item.margin.left.resolve_or_zero(Some(inline_basis), |val, basis| tree.calc(val, basis));
                        let margin_right =
                            item.margin.right.resolve_or_zero(Some(inline_basis), |val, basis| tree.calc(val, basis));
                        let (m_start, m_end, item_size, opt_base) = match axis {
                            AbstractAxis::Block => {
                                let b = match mode {
                                    BaselineMode::First => item.baseline,
                                    BaselineMode::Last => item.last_baseline.or(item.baseline),
                                };
                                (margin_top, margin_bottom, item.height, b)
                            }
                            AbstractAxis::Inline => {
                                let b = item.col_baseline;
                                // Measure width from the child's current layout when needed for last-baseline descent.
                                let w = if matches!(mode, BaselineMode::Last) && b.is_some() {
                                    tree.measure_child_size_both(
                                        item.node,
                                        Size::NONE,
                                        Size {
                                            width: Some(grid_area_w),
                                            height: Some(grid_area.bottom - grid_area.top),
                                        },
                                        Size {
                                            width: AvailableSpace::Definite(f32_max(
                                                0.0,
                                                grid_area_w - margin_left - margin_right,
                                            )),
                                            height: AvailableSpace::Definite(f32_max(
                                                0.0,
                                                (grid_area.bottom - grid_area.top) - margin_top - margin_bottom,
                                            )),
                                        },
                                        SizingMode::InherentSize,
                                        Line::FALSE,
                                    )
                                    .width
                                } else {
                                    0.0
                                };
                                (margin_left, margin_right, w, b)
                            }
                        };
                        if let Some(base) = opt_base {
                            let ascent = m_start + base;
                            let descent = (item_size - base) + m_end;
                            group_metrics.push((idx, ascent, descent));
                        }
                    }
                    if group_metrics.len() <= 1 {
                        continue;
                    }
                    match mode {
                        BaselineMode::First => {
                            let max_ascent =
                                group_metrics.iter().map(|&(_, a, _)| a).fold(f32::NEG_INFINITY, f32_max);
                            for &(idx, ascent, _) in &group_metrics {
                                let new_shim = f32_max(0.0, max_ascent - ascent);
                                let cur = match axis {
                                    AbstractAxis::Block => &mut items[idx].baseline_shim,
                                    AbstractAxis::Inline => &mut items[idx].col_baseline_shim,
                                };
                                if (*cur - new_shim).abs() > 0.01 {
                                    *cur = new_shim;
                                    needs_reposition[idx] = true;
                                }
                            }
                        }
                        BaselineMode::Last => {
                            let max_descent =
                                group_metrics.iter().map(|&(_, _, d)| d).fold(f32::NEG_INFINITY, f32_max);
                            for &(idx, _, descent) in &group_metrics {
                                let new_shim = f32_max(0.0, max_descent - descent);
                                let cur = match axis {
                                    AbstractAxis::Block => &mut items[idx].baseline_shim,
                                    AbstractAxis::Inline => &mut items[idx].col_baseline_shim,
                                };
                                if (*cur - new_shim).abs() > 0.01 {
                                    *cur = new_shim;
                                    needs_reposition[idx] = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        for (index, item) in items.iter_mut().enumerate() {
            if !needs_reposition[index] {
                continue;
            }
            let grid_area = Rect {
                top: rows[item.row_indexes.start as usize + 1].offset,
                bottom: rows[item.row_indexes.end as usize].offset,
                left: columns[item.column_indexes.start as usize + 1].offset,
                right: columns[item.column_indexes.end as usize].offset,
            };
            let positioned = align_and_position_item(
                tree,
                item.node,
                index as u32,
                grid_area,
                container_alignment_styles,
                Point { x: item.col_baseline_shim, y: item.baseline_shim },
                axis_dirs,
                is_vertical,
                container_border_box,
                border,
            );
            item.y_position = positioned.y_position;
            item.height = positioned.height;
            #[cfg(feature = "content_size")]
            {
                item_content_size_contribution =
                    item_content_size_contribution.f32_max(positioned.content_size_contribution);
            }
        }
    }

    // Position hidden and absolutely positioned children
    let mut order = items.len() as u32;
    (0..tree.child_count(node)).for_each(|index| {
        let child = tree.get_child_id(node, index);
        let child_style = tree.get_grid_child_style(child);

        // Position hidden child
        if child_style.box_generation_mode() == BoxGenerationMode::None {
            drop(child_style);
            tree.set_unrounded_layout(child, &Layout::with_order(order));
            tree.perform_child_layout(
                child,
                Size::NONE,
                Size::NONE,
                Size::MAX_CONTENT,
                SizingMode::InherentSize,
                Line::FALSE,
            );
            order += 1;
            return;
        }

        // Position absolutely positioned child
        if child_style.position() == Position::Absolute {
            // Convert grid-col-{start/end} into Option's of indexes into the columns vector
            // The Option is None if the style property is Auto and an unresolvable Span
            let maybe_col_indexes = name_resolver
                .resolve_column_names(&child_style.grid_column())
                .into_origin_zero(final_col_counts.explicit)
                .resolve_absolutely_positioned_grid_tracks()
                .map(|maybe_grid_line| {
                    maybe_grid_line
                        .map(|line: OriginZeroLine| {
                            if x_dir.is_rtl() {
                                OriginZeroLine(final_col_counts.explicit as i16 - line.0)
                            } else {
                                line
                            }
                        })
                        .and_then(|line| line.try_into_track_vec_index(final_col_counts))
                });
            let maybe_col_indexes = if x_dir.is_rtl() {
                Line { start: maybe_col_indexes.end, end: maybe_col_indexes.start }
            } else {
                maybe_col_indexes
            };
            // Convert grid-row-{start/end} into Option's of indexes into the row vector
            // The Option is None if the style property is Auto and an unresolvable Span
            let maybe_row_indexes = name_resolver
                .resolve_row_names(&child_style.grid_row())
                .into_origin_zero(final_row_counts.explicit)
                .resolve_absolutely_positioned_grid_tracks()
                .map(|maybe_grid_line| {
                    maybe_grid_line
                        .map(|line: OriginZeroLine| {
                            if y_dir.is_rtl() {
                                OriginZeroLine(final_row_counts.explicit as i16 - line.0)
                            } else {
                                line
                            }
                        })
                        .and_then(|line| line.try_into_track_vec_index(final_row_counts))
                });
            let maybe_row_indexes = if y_dir.is_rtl() {
                Line { start: maybe_row_indexes.end, end: maybe_row_indexes.start }
            } else {
                maybe_row_indexes
            };

            // Content alignment (align-content/justify-content) may distribute free space before, between,
            // or after tracks. Grid lines used by absolutely positioned items resolve to the edges of the
            // tracks adjacent to the line rather than to the raw gutter offset:
            //   - As a start edge, a line resolves to the start of the track that follows it
            //   - As an end edge, a line resolves to the end of the track that precedes it
            /// Resolve a grid line (by track vector index) used as a start edge to a position
            fn line_as_start_edge(tracks: &[GridTrack], index: usize) -> f32 {
                tracks.get(index + 1).unwrap_or(&tracks[index]).offset
            }
            /// Resolve a grid line (by track vector index) used as an end edge to a position
            fn line_as_end_edge(tracks: &[GridTrack], index: usize) -> f32 {
                if index == 0 {
                    tracks.get(1).unwrap_or(&tracks[0]).offset
                } else {
                    tracks[index].offset
                }
            }

            let grid_area = Rect {
                top: maybe_row_indexes.start.map(|index| line_as_start_edge(&rows, index)).unwrap_or(border.top),
                bottom: maybe_row_indexes
                    .end
                    .map(|index| line_as_end_edge(&rows, index))
                    .unwrap_or(container_border_box.height - border.bottom - scrollbar_gutter.y),
                left: maybe_col_indexes.start.map(|index| line_as_start_edge(&columns, index)).unwrap_or_else(|| {
                    if x_dir.is_rtl() {
                        border.left + scrollbar_gutter.x
                    } else {
                        border.left
                    }
                }),
                right: maybe_col_indexes.end.map(|index| line_as_end_edge(&columns, index)).unwrap_or_else(|| {
                    if x_dir.is_rtl() {
                        container_border_box.width - border.right
                    } else {
                        container_border_box.width - border.right - scrollbar_gutter.x
                    }
                }),
            };
            drop(child_style);
            tree.set_abspos_grid_area_origin(child, Point { x: grid_area.left, y: grid_area.top });

            let positioned = align_and_position_item(
                tree,
                child,
                order,
                grid_area,
                container_alignment_styles,
                Point::ZERO,
                axis_dirs,
                is_vertical,
                container_border_box,
                border,
            );
            #[cfg(feature = "content_size")]
            {
                absolute_content_size = absolute_content_size.f32_max(positioned.content_size_contribution);
            }

            order += 1;
        }
    });

    // Record resolved explicit track sizes in CSS logical order (excluding gutters and implicit
    // tracks) for CSSOM resolved values (CSS Grid 1 §7.2.3.2 / csswg-drafts#4475).
    {
        let phys_x_sizes: Vec<f32> = if final_col_counts.explicit == 0 {
            Vec::new()
        } else {
            let all_cols: Vec<f32> = columns
                .iter()
                .filter(|track| track.kind == GridTrackKind::Track)
                .map(|track| track.base_size)
                .collect();
            let start = final_col_counts.negative_implicit as usize;
            let end = (start + final_col_counts.explicit as usize).min(all_cols.len());
            let mut explicit_cols = if start < end { all_cols[start..end].to_vec() } else { Vec::new() };
            if x_dir.is_rtl() && explicit_cols.len() > 1 {
                explicit_cols.reverse();
            }
            explicit_cols
        };
        let phys_y_sizes: Vec<f32> = if final_row_counts.explicit == 0 {
            Vec::new()
        } else {
            let all_rows: Vec<f32> = rows
                .iter()
                .filter(|track| track.kind == GridTrackKind::Track)
                .map(|track| track.base_size)
                .collect();
            let start = final_row_counts.negative_implicit as usize;
            let end = (start + final_row_counts.explicit as usize).min(all_rows.len());
            let mut explicit_rows = if start < end { all_rows[start..end].to_vec() } else { Vec::new() };
            if y_dir.is_rtl() && explicit_rows.len() > 1 {
                explicit_rows.reverse();
            }
            explicit_rows
        };
        if is_vertical {
            tree.set_grid_track_sizes(node, phys_y_sizes, phys_x_sizes);
        } else {
            tree.set_grid_track_sizes(node, phys_x_sizes, phys_y_sizes);
        }
    }

    // Set detailed grid information
    #[cfg(feature = "detailed_layout_info")]
    tree.set_detailed_grid_info(
        node,
        DetailedGridInfo {
            rows: DetailedGridTracksInfo::from_grid_tracks_and_track_count(final_row_counts, rows),
            columns: DetailedGridTracksInfo::from_grid_tracks_and_track_count(final_col_counts, columns),
            items: items.iter().map(DetailedGridItemsInfo::from_grid_item).collect(),
        },
    );

    // If there are not items then return just the container size (no baseline)
    if items.is_empty() {
        return LayoutOutput::from_outer_size(container_border_box);
    }

    // Determine the grid container first and last baselines (CSS Grid 1 §10.8)
    let grid_first_baseline: Option<f32> = {
        items.sort_by_key(|item| (item.row_indexes.start, item.column_indexes.start, item.source_order));
        let first_row = items[0].row_indexes.start;
        let first_row_items = items
            .split(|item| item.row_indexes.start != first_row)
            .next()
            .unwrap_or(&items[..1]);
        let item = first_row_items
            .iter()
            .find(|item| item.baseline_mode(AbstractAxis::Block) == Some(BaselineMode::First))
            .unwrap_or(&first_row_items[0]);
        Some(item.y_position + item.baseline.unwrap_or(item.height))
    };
    let grid_last_baseline: Option<f32> = {
        items.sort_by_key(|item| (item.row_indexes.end, item.column_indexes.end, item.source_order));
        let last_row = items[items.len() - 1].row_indexes.end;
        let last_row_items: Vec<&GridItem> =
            items.iter().filter(|item| item.row_indexes.end == last_row).collect();
        let item = last_row_items
            .iter()
            .rev()
            .find(|item| item.baseline_mode(AbstractAxis::Block) == Some(BaselineMode::Last))
            .or_else(|| last_row_items.last())
            .copied();
        item.map(|item| item.y_position + item.last_baseline.or(item.baseline).unwrap_or(item.height))
    };

    // The container's own padding at the end of the content is part of its scrollable
    // overflow region, so it is included in the in-flow content size.
    #[cfg(feature = "content_size")]
    let content_size = {
        let mut content_size = item_content_size_contribution;
        content_size.width += if x_dir.is_rtl() { padding.left } else { padding.right };
        content_size.height += if y_dir.is_rtl() { padding.top } else { padding.bottom };
        content_size.f32_max(absolute_content_size)
    };
    #[cfg(not(feature = "content_size"))]
    let content_size = item_content_size_contribution;

    LayoutOutput::from_sizes_and_all_baselines(
        container_border_box,
        content_size,
        Point { x: None, y: grid_first_baseline },
        Point { x: None, y: grid_last_baseline },
    )
}

/// Reverses only non-gutter column tracks in-place while preserving line/gutter slots.
fn reverse_non_gutter_tracks(tracks: &mut [GridTrack], track_counts: TrackCounts) {
    // When the explicit grid has 0/1 tracks, visual RTL mirroring is entirely determined by implicit tracks.
    // Reverse all non-gutter tracks in that case.
    if track_counts.explicit <= 1 {
        const MIN_TRACK_VEC_LEN_TO_REVERSE_COLUMNS: usize = 5;
        if tracks.len() < MIN_TRACK_VEC_LEN_TO_REVERSE_COLUMNS {
            return;
        }
        let mut left = 1;
        let mut right = tracks.len() - 2;
        while left < right {
            tracks.swap(left, right);
            left += 2;
            right = right.saturating_sub(2);
        }
        return;
    }

    let explicit_track_count = track_counts.explicit as usize;
    if explicit_track_count < 2 {
        return;
    }

    let mut left = track_counts.negative_implicit as usize;
    let mut right = left + explicit_track_count - 1;
    while left < right {
        tracks.swap((2 * left) + 1, (2 * right) + 1);
        left += 1;
        right = right.saturating_sub(1);
    }
}

/// Maps initialized track indexes to occupancy-matrix indexes for auto-fit collapsing along a reversed axis.
fn reversed_track_occupancy_index_for_initialization(track_index: usize, track_counts: TrackCounts) -> usize {
    if track_counts.explicit <= 1 {
        return track_counts.len() - track_index - 1;
    }

    let explicit_start = track_counts.negative_implicit as usize;
    let explicit_end = explicit_start + track_counts.explicit as usize;
    if (explicit_start..explicit_end).contains(&track_index) {
        explicit_start + (explicit_end - track_index - 1)
    } else {
        track_index
    }
}

/// Information from the computation of grid
#[derive(Debug, Clone, PartialEq)]
#[cfg(feature = "detailed_layout_info")]
pub struct DetailedGridInfo {
    /// <https://drafts.csswg.org/css-grid-1/#grid-row>
    pub rows: DetailedGridTracksInfo,
    /// <https://drafts.csswg.org/css-grid-1/#grid-column>
    pub columns: DetailedGridTracksInfo,
    /// <https://drafts.csswg.org/css-grid-1/#grid-items>
    pub items: Vec<DetailedGridItemsInfo>,
}

/// Information from the computation of grids tracks
#[derive(Debug, Clone, PartialEq)]
#[cfg(feature = "detailed_layout_info")]
pub struct DetailedGridTracksInfo {
    /// Number of leading implicit grid tracks
    pub negative_implicit_tracks: u16,
    /// Number of explicit grid tracks
    pub explicit_tracks: u16,
    /// Number of trailing implicit grid tracks
    pub positive_implicit_tracks: u16,

    /// Gutters between tracks
    pub gutters: Vec<f32>,
    /// The used size of the tracks
    pub sizes: Vec<f32>,
}

#[cfg(feature = "detailed_layout_info")]
impl DetailedGridTracksInfo {
    /// Get the base_size of [`GridTrack`] with a kind [`types::GridTrackKind`]
    #[inline(always)]
    fn grid_track_base_size_of_kind(grid_tracks: &[GridTrack], kind: GridTrackKind) -> Vec<f32> {
        grid_tracks
            .iter()
            .filter_map(|track| match track.kind == kind {
                true => Some(track.base_size),
                false => None,
            })
            .collect()
    }

    /// Get the sizes of the gutters
    fn gutters_from_grid_track_layout(grid_tracks: &[GridTrack]) -> Vec<f32> {
        DetailedGridTracksInfo::grid_track_base_size_of_kind(grid_tracks, GridTrackKind::Gutter)
    }

    /// Get the sizes of the tracks
    fn sizes_from_grid_track_layout(grid_tracks: &[GridTrack]) -> Vec<f32> {
        DetailedGridTracksInfo::grid_track_base_size_of_kind(grid_tracks, GridTrackKind::Track)
    }

    /// Construct DetailedGridTracksInfo from TrackCounts and GridTracks
    fn from_grid_tracks_and_track_count(track_count: TrackCounts, grid_tracks: Vec<GridTrack>) -> Self {
        DetailedGridTracksInfo {
            negative_implicit_tracks: track_count.negative_implicit,
            explicit_tracks: track_count.explicit,
            positive_implicit_tracks: track_count.positive_implicit,
            gutters: DetailedGridTracksInfo::gutters_from_grid_track_layout(&grid_tracks),
            sizes: DetailedGridTracksInfo::sizes_from_grid_track_layout(&grid_tracks),
        }
    }
}

/// Grid area information from the placement algorithm
///
/// The values is 1-indexed grid line numbers bounding the area.
/// This matches the Chrome and Firefox's format as of 2nd Jan 2024.
#[derive(Debug, Clone, PartialEq)]
#[cfg(feature = "detailed_layout_info")]
pub struct DetailedGridItemsInfo {
    /// row-start with 1-indexed grid line numbers
    pub row_start: u16,
    /// row-end with 1-indexed grid line numbers
    pub row_end: u16,
    /// column-start with 1-indexed grid line numbers
    pub column_start: u16,
    /// column-end with 1-indexed grid line numbers
    pub column_end: u16,
}

/// Grid area information from the placement algorithm
#[cfg(feature = "detailed_layout_info")]
impl DetailedGridItemsInfo {
    /// Construct from GridItems
    #[inline(always)]
    fn from_grid_item(grid_item: &GridItem) -> Self {
        /// Conversion from the indexes of Vec<GridTrack> into 1-indexed grid line numbers. See [`GridItem::row_indexes`] or [`GridItem::column_indexes`]
        #[inline(always)]
        fn to_one_indexed_grid_line(grid_track_index: u16) -> u16 {
            grid_track_index / 2 + 1
        }

        DetailedGridItemsInfo {
            row_start: to_one_indexed_grid_line(grid_item.row_indexes.start),
            row_end: to_one_indexed_grid_line(grid_item.row_indexes.end),
            column_start: to_one_indexed_grid_line(grid_item.column_indexes.start),
            column_end: to_one_indexed_grid_line(grid_item.column_indexes.end),
        }
    }
}
