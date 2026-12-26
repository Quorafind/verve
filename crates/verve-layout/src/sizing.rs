//! CSS Sizing 3/4 intrinsic keyword resolution (`min-content`, `max-content`, `fit-content`,
//! `fit-content(<len-pct>)`, `stretch`, `min-width`/`max-width` keywords, `height: stretch`)
//! and CSS 2.1 §17.4 `table-caption` width clamping against its companion table box.

use taffy::style_helpers::{length, zero};

use crate::layout::Laid;
use crate::measure::TextMeasurer;
use crate::props::{Display, IntrinsicLimits, IntrinsicSize};
use crate::tree::BoxTree;

const TRIM_BLOCK_START: u8 = 0b0001;
const TRIM_BLOCK_END: u8 = 0b0010;
const TRIM_INLINE_START: u8 = 0b0100;
const TRIM_INLINE_END: u8 = 0b1000;

/// CSS Box 4 `margin-trim`: zeroes child margins adjoining the specified edges of containers
/// declaring `margin-trim: block | block-start | block-end | inline | inline-start | inline-end`.
pub(crate) fn apply_margin_trim(tree: &mut BoxTree) -> bool {
    let mut changed = false;
    for index in 0..tree.boxes.len() {
        let bits = tree.boxes[index].props.margin_trim;
        if bits == 0 {
            continue;
        }
        let container_display = tree.boxes[index].props.display;
        let container_style = tree.style_of(index).cloned();
        let rtl = container_style
            .as_ref()
            .is_some_and(|s| s.direction == taffy::Direction::Rtl);
        let in_flow: Vec<usize> = tree
            .children(index)
            .iter()
            .map(|&c| c as usize)
            .filter(|&c| {
                !tree.boxes[c].props.position.is_out_of_flow() && !tree.boxes[c].props.float
            })
            .collect();
        if in_flow.is_empty() {
            continue;
        }
        let trim_left = if rtl {
            bits & TRIM_INLINE_END != 0
        } else {
            bits & TRIM_INLINE_START != 0
        };
        let trim_right = if rtl {
            bits & TRIM_INLINE_START != 0
        } else {
            bits & TRIM_INLINE_END != 0
        };
        let is_flex = matches!(container_display, Display::Flex | Display::InlineFlex);
        if is_flex {
            let dir = container_style
                .as_ref()
                .map_or(taffy::FlexDirection::Row, |s| s.flex_direction);
            let is_col = matches!(
                dir,
                taffy::FlexDirection::Column | taffy::FlexDirection::ColumnReverse
            );
            let rev = matches!(
                dir,
                taffy::FlexDirection::RowReverse | taffy::FlexDirection::ColumnReverse
            );
            let first = if rev {
                *in_flow.last().expect("non-empty")
            } else {
                in_flow[0]
            };
            let last = if rev {
                in_flow[0]
            } else {
                *in_flow.last().expect("non-empty")
            };
            for &child in &in_flow {
                let mut sides = [false; 4]; // top, right, bottom, left
                if is_col {
                    if bits & TRIM_BLOCK_START != 0 && child == first {
                        sides[0] = true;
                    }
                    if bits & TRIM_BLOCK_END != 0 && child == last {
                        sides[2] = true;
                    }
                    sides[3] = trim_left;
                    sides[1] = trim_right;
                } else {
                    sides[0] = bits & TRIM_BLOCK_START != 0;
                    sides[2] = bits & TRIM_BLOCK_END != 0;
                    if trim_left && child == first {
                        sides[3] = true;
                    }
                    if trim_right && child == last {
                        sides[1] = true;
                    }
                }
                changed |= zero_child_margins(tree, child, sides);
            }
            continue;
        }
        // Block / FlowRoot / Grid container:
        if bits & TRIM_BLOCK_START != 0 {
            changed |= trim_block_edge_recursive(tree, in_flow[0], true);
        }
        if bits & TRIM_BLOCK_END != 0 {
            changed |= trim_block_edge_recursive(tree, *in_flow.last().expect("non-empty"), false);
        }
        if trim_left || trim_right {
            for &child in &in_flow {
                changed |= zero_child_margins(tree, child, [false, trim_right, false, trim_left]);
            }
        }
    }
    changed
}

fn zero_child_margins(tree: &mut BoxTree, child: usize, sides: [bool; 4]) -> bool {
    if !sides.iter().any(|&s| s) {
        return false;
    }
    let taffy_node = tree.boxes[child].taffy;
    let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
        return false;
    };
    let mut style = current.clone();
    if sides[0] {
        style.margin.top = zero();
    }
    if sides[1] {
        style.margin.right = zero();
    }
    if sides[2] {
        style.margin.bottom = zero();
    }
    if sides[3] {
        style.margin.left = zero();
    }
    if style != current {
        tree.taffy.set_style(taffy_node, style).is_ok()
    } else {
        false
    }
}

fn trim_block_edge_recursive(tree: &mut BoxTree, box_idx: usize, is_start: bool) -> bool {
    let side = if is_start { 0 } else { 2 };
    let mut sides = [false; 4];
    sides[side] = true;
    let mut changed = zero_child_margins(tree, box_idx, sides);
    // Propagate into adjoining non-BFC block children when no border/padding separates the edge.
    let props = &tree.boxes[box_idx].props;
    if props.display != Display::Block || props.contains_bfc || props.clips() {
        return changed;
    }
    let Ok(st) = tree.taffy.style(tree.boxes[box_idx].taffy) else {
        return changed;
    };
    let separated = if is_start {
        st.border.top.into_raw().value() > 0. || st.padding.top.into_raw().value() > 0.
    } else {
        st.border.bottom.into_raw().value() > 0. || st.padding.bottom.into_raw().value() > 0.
    };
    if separated {
        return changed;
    }
    let children: Vec<usize> = tree
        .children(box_idx)
        .iter()
        .map(|&c| c as usize)
        .filter(|&c| !tree.boxes[c].props.position.is_out_of_flow() && !tree.boxes[c].props.float)
        .collect();
    let edge_child = if is_start {
        children.first().copied()
    } else {
        children.last().copied()
    };
    if let Some(child) = edge_child {
        changed |= trim_block_edge_recursive(tree, child, is_start);
    }
    changed
}

/// Resolves CSS Sizing Level 3/4 intrinsic keywords (`min-content`, `max-content`,
/// `fit-content`, `fit-content(<len-pct>)`, `stretch`, plus `min-width`/`max-width` keywords
/// and `height: stretch`) bottom-up so nested intrinsic boxes measure accurately.
pub(crate) fn size_intrinsic_widths(
    tree: &mut BoxTree,
    laid: &Laid,
    measurer: &dyn TextMeasurer,
) -> bool {
    let targets: Vec<usize> = (0..tree.boxes.len())
        .rev()
        .filter(|&i| {
            tree.boxes[i].props.intrinsic_width.is_some()
                || (tree.boxes[i].props.is_vertical_writing_mode()
                    && tree.boxes[i].props.intrinsic_height.is_some())
                || tree.boxes[i].props.intrinsic_limits().is_some()
                || tree.boxes[i].props.calc_size().is_some()
        })
        .collect();
    if targets.is_empty() {
        return false;
    }
    let mut changed = false;
    for index in targets {
        let taffy_node = tree.boxes[index].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let mut style = current.clone();
        let limits = tree.boxes[index].props.intrinsic_limits().copied();
        if let Some(lim) = limits {
            apply_intrinsic_limits(tree, laid, index, &lim, &mut style, measurer);
        }
        if let Some(kind) = tree.boxes[index].props.intrinsic_width {
            let fit_arg = limits.and_then(|l| l.fit_arg);
            if let Some(target) =
                measure_intrinsic_width(tree, laid, index, kind, fit_arg, measurer)
            {
                style.size.width = length(target);
            }
        }
        if tree.boxes[index].props.is_vertical_writing_mode()
            && let Some(kind) = tree.boxes[index].props.intrinsic_height
            && let Some(target_h) =
                measure_intrinsic_height_vertical(tree, laid, index, kind, measurer)
        {
            style.size.height = length(target_h);
        }
        if let Some(cs_box) = tree.boxes[index].props.calc_size().cloned() {
            apply_calc_size_box(tree, laid, index, &cs_box, &mut style, measurer);
        }
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

/// Puts what the keywords of a box's `min-*` and `max-*` properties, and `height: stretch`, come to
/// into its `style`.
fn apply_intrinsic_limits(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    limits: &IntrinsicLimits,
    style: &mut taffy::Style,
    measurer: &dyn TextMeasurer,
) {
    let mut width = |kind: Option<IntrinsicSize>, fit_arg| {
        without_own_size(tree, index, true, |tree| {
            measure_intrinsic_kind(tree, laid, index, kind?, fit_arg, measurer)
        })
    };
    if let Some(px) = width(limits.min_width, limits.min_fit_arg) {
        style.min_size.width = length(px);
    }
    if let Some(px) = width(limits.max_width, limits.max_fit_arg) {
        style.max_size.width = length(px);
    }
    let mut height = |style: &taffy::Style, kind, is_max| match kind {
        Some(IntrinsicSize::Stretch) => {
            resolve_stretch_height_limit(tree, laid, index, style, is_max)
        }
        Some(kind) => measure_intrinsic_height(tree, laid, index, kind, measurer),
        None => None,
    };
    if let Some(px) = height(style, limits.min_height, false) {
        style.min_size.height = length(px);
    }
    if let Some(px) = height(style, limits.max_height, true) {
        style.max_size.height = length(px);
    }
    if limits.stretch_height
        && let Some(px) = resolve_stretch_height(tree, laid, index, style)
    {
        style.size.height = length(px);
    }
}

/// What `measure` answers while the boxes in `styles` have the styles given there.
fn with_styles<R>(
    tree: &mut BoxTree,
    styles: Vec<(taffy::NodeId, taffy::Style)>,
    measure: impl FnOnce(&mut BoxTree) -> R,
) -> R {
    let mut own = Vec::with_capacity(styles.len());
    for (node, style) in styles {
        if let Ok(old) = tree.taffy.style(node).cloned()
            && old != style
        {
            let _ = tree.taffy.set_style(node, style);
            own.push((node, old));
        }
    }
    let answer = measure(tree);
    for (node, style) in own {
        let _ = tree.taffy.set_style(node, style);
    }
    answer
}

/// What `measure` answers with the box's own sizes on one axis taken away: how big the content is
/// has nothing to do with how big the box is made.
fn without_own_size<R>(
    tree: &mut BoxTree,
    index: usize,
    horizontal: bool,
    measure: impl FnOnce(&mut BoxTree) -> R,
) -> R {
    let node = tree.boxes[index].taffy;
    let mut free = tree.taffy.style(node).cloned().unwrap_or_default();
    for size in [&mut free.size, &mut free.min_size, &mut free.max_size] {
        let side = if horizontal {
            &mut size.width
        } else {
            &mut size.height
        };
        *side = taffy::style_helpers::auto();
    }
    with_styles(tree, vec![(node, free)], measure)
}

/// The height of the content of a box at the width it was given, as `height` would say it. The
/// height is the block axis, on which `min-content`, `max-content` and `fit-content` are all the
/// height of the content (CSS Sizing 3 §5.1), except in a vertical writing mode.
fn measure_intrinsic_height(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    kind: IntrinsicSize,
    measurer: &dyn TextMeasurer,
) -> Option<f32> {
    let vertical = tree.boxes[index].props.is_vertical_writing_mode();
    let children = if vertical {
        Vec::new()
    } else {
        percentages_of_own_height(tree, laid, index)
    };
    without_own_size(tree, index, false, |tree| {
        if vertical {
            return measure_intrinsic_height_vertical(tree, laid, index, kind, measurer);
        }
        let node = tree.boxes[index].taffy;
        // As it is now, without its height.
        let mut style = tree.taffy.style(node).ok()?.clone();
        let border_box = style.box_sizing == taffy::BoxSizing::BorderBox;
        // The width is the one it has, whatever margin or percentage that came of.
        let [[_, br, _, bl], [_, pr, _, pl]] = [laid.border[index], laid.padding[index]];
        let around = if border_box { 0. } else { bl + br + pl + pr };
        let outer = laid.size[index][0];
        style.size.width = length((outer - around).max(0.));
        style.min_size.width = taffy::style_helpers::auto();
        style.max_size.width = taffy::style_helpers::auto();
        let mut styles = children;
        styles.push((node, style));
        with_styles(tree, styles, |tree| {
            tree.layout_alone(index, taffy::AvailableSpace::Definite(outer), measurer);
        });
        let layout = tree.taffy.layout(node).ok()?;
        // The legend of a fieldset is in its height, not in its border.
        let border = tree.taffy.styled_border(node);
        let around = border.top + border.bottom + layout.padding.top + layout.padding.bottom;
        Some(if border_box {
            layout.size.height
        } else {
            (layout.size.height - around).max(0.)
        })
    })
}

/// The styles of the children of a box whose heights are percentages of the box's own `height`,
/// with those worked out: they are of that `height` still when a limit is measured without it.
/// Empty when the box has no definite `height`.
fn percentages_of_own_height(
    tree: &BoxTree,
    laid: &Laid,
    index: usize,
) -> Vec<(taffy::NodeId, taffy::Style)> {
    let Some(height) = definite_content_height(tree, laid, index) else {
        return Vec::new();
    };
    let is_share = |side: taffy::Dimension| {
        !side.is_auto() && side.into_raw().tag() != taffy::CompactLength::LENGTH_TAG
    };
    let mut out = Vec::new();
    for &child in tree.children(index) {
        let child = child as usize;
        if tree.boxes[child].props.position.is_out_of_flow() {
            continue;
        }
        let Some(style) = tree.style_of(child) else {
            continue;
        };
        if ![style.size, style.min_size, style.max_size]
            .iter()
            .any(|size| is_share(size.height))
        {
            continue;
        }
        let mut style = style.clone();
        for size in [&mut style.size, &mut style.min_size, &mut style.max_size] {
            if is_share(size.height)
                && let Some(px) = resolve_opt_dim(&tree.taffy, size.height, height)
            {
                size.height = length(px);
            }
        }
        out.push((tree.boxes[child].taffy, style));
    }
    out
}

/// The height the `height` of a box gives its content: `None` when that is `auto`, or a
/// percentage of a containing block whose own height is.
fn definite_content_height(tree: &BoxTree, laid: &Laid, index: usize) -> Option<f32> {
    let style = tree.style_of(index)?;
    let out_of_flow = tree.boxes[index].props.position.is_out_of_flow();
    let containing = match tree.boxes[index].parent() {
        None => Some(tree.viewport.1),
        Some(parent) => {
            let definite = out_of_flow
                || Some(parent) == tree.html
                || tree.boxes[parent].props.position.is_out_of_flow()
                || !tree.style_of(parent)?.size.height.is_auto();
            let [bt, _, bb, _] = laid.border[parent];
            let [pt, _, pb, _] = laid.padding[parent];
            let padding = if out_of_flow { 0. } else { pt + pb };
            definite.then(|| (laid.size[parent][1] - bt - bb - padding).max(0.))
        }
    };
    let raw = style.size.height.into_raw();
    let height = if raw.tag() == taffy::CompactLength::LENGTH_TAG {
        raw.value()
    } else {
        resolve_opt_dim(&tree.taffy, style.size.height, containing?)?
    };
    if style.box_sizing != taffy::BoxSizing::BorderBox {
        return Some(height);
    }
    let [[bt, _, bb, _], [pt, _, pb, _]] = [laid.border[index], laid.padding[index]];
    Some((height - bt - bb - pt - pb).max(0.))
}

/// CSS 2.1 §17.4: makes auto-width `display: table-caption` boxes as wide as the table they are on,
/// so that long caption text wraps cleanly instead of widening shrink-to-fit tables (such as
/// Wikipedia `<figure>` image thumbnails). A table is never narrower than the longest word of its
/// captions.
pub(crate) fn fit_table_captions(
    tree: &mut BoxTree,
    laid: &Laid,
    measurer: &dyn TextMeasurer,
) -> bool {
    let mut changed = false;
    for index in 0..tree.boxes.len() {
        if tree.boxes[index].props.display != Display::TableCaption {
            continue;
        }
        let Some(wrapper) = tree.boxes[index].parent() else {
            continue;
        };
        // What the tree builder gives a caption with no width of its own.
        let is_auto = tree.style_of(index).is_some_and(|style| {
            style.size.width == length(0.) && style.min_size.width == length(0.)
        });
        let has_table = (tree.children(wrapper).iter())
            .any(|&sibling| tree.boxes[sibling as usize].props.display == Display::Table);
        let room = laid.size[wrapper][0];
        if !is_auto || !has_table || room <= 0. {
            continue;
        }
        let taffy_node = tree.boxes[index].taffy;
        let least = without_own_size(tree, index, true, |tree| {
            tree.layout_alone(index, taffy::AvailableSpace::MinContent, measurer);
            tree.border_size(taffy_node)[0]
        });
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let mut style = current.clone();
        let margins = resolve_lpa(&tree.taffy, style.margin.left, room)
            + resolve_lpa(&tree.taffy, style.margin.right, room);
        let around = if style.box_sizing == taffy::BoxSizing::BorderBox {
            0.
        } else {
            let [_, br, _, bl] = laid.border[index];
            let [_, pr, _, pl] = laid.padding[index];
            bl + br + pl + pr
        };
        style.size.width = length((least.max(room - margins) - around).max(0.));
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

/// Computes the raw border-box height produced by `stretch` along the vertical axis (before
/// applying the element's own `min-height`/`max-height` clamping).
fn stretch_border_height(
    tree: &BoxTree,
    laid: &Laid,
    index: usize,
    current: &taffy::Style,
    exclude_self_flex: bool,
) -> Option<f32> {
    let props = &tree.boxes[index].props;
    let out_of_flow = props.position.is_out_of_flow();
    let cb_w = tree.boxes[index].parent().map_or(tree.viewport.0, |p| {
        let [_, br, _, bl] = laid.border[p];
        let [_, pr, _, pl] = laid.padding[p];
        (laid.size[p][0] - bl - br - pl - pr).max(0.)
    });
    let mut margin_top = resolve_lpa(&tree.taffy, current.margin.top, cb_w);
    let mut margin_bottom = resolve_lpa(&tree.taffy, current.margin.bottom, cb_w);

    let (cb_h, static_pad_top) = match tree.boxes[index].parent() {
        None => (tree.viewport.1, 0.),
        Some(parent) => {
            let p_props = &tree.boxes[parent].props;
            let p_style = tree.style_of(parent)?;
            let is_grid = matches!(p_props.display, Display::Grid | Display::InlineGrid);
            let is_flex = matches!(p_props.display, Display::Flex | Display::InlineFlex);
            let [bt, _, bb, _] = laid.border[parent];
            let [pt, _, pb, _] = laid.padding[parent];
            let padding_box_h = (laid.size[parent][1] - bt - bb).max(0.);
            let content_box_h = (padding_box_h - pt - pb).max(0.);

            if out_of_flow {
                let pad_top =
                    if !is_grid && current.inset.top.is_auto() && current.inset.bottom.is_auto() {
                        pt
                    } else {
                        0.
                    };
                (padding_box_h, pad_top)
            } else if is_grid {
                let track_h = grid_item_track_extent(tree, laid, parent, index, false)
                    .unwrap_or_else(|| {
                        content_box_h.max(laid.size[index][1] + margin_top + margin_bottom)
                    });
                (track_h, 0.)
            } else if is_flex
                && matches!(
                    p_style.flex_direction,
                    taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse
                )
            {
                let parent_definite = !p_style.size.height.is_auto()
                    || Some(parent) == tree.html
                    || p_props.position.is_out_of_flow();
                let is_single_line = p_style.flex_wrap == taffy::FlexWrap::NoWrap;
                let base_h = if is_single_line && parent_definite {
                    // CSS Flexbox 1 §9.4: a single-line flex container's cross size IS its line's
                    // cross size, regardless of overflowing children.
                    content_box_h
                } else {
                    let line_h =
                        flex_row_line_height(tree, laid, parent, index, cb_w, exclude_self_flex);
                    if parent_definite {
                        content_box_h.max(line_h)
                    } else if line_h > 0. {
                        line_h
                    } else {
                        return None;
                    }
                };
                (base_h, 0.)
            } else {
                let parent_definite = !p_style.size.height.is_auto()
                    || Some(parent) == tree.html
                    || p_props.position.is_out_of_flow();
                if !parent_definite {
                    return None;
                }
                // In horizontal-tb normal block flow, block-axis margins adjoining a non-BFC
                // parent without border/padding collapse with the parent and are not subtracted.
                if !props.float
                    && p_props.display == Display::Block
                    && !p_props.contains_bfc
                    && !p_props.clips()
                    && !p_props.is_vertical_writing_mode()
                {
                    let (first, last) = in_flow_edge_positions(tree, parent, index);
                    if first && bt == 0. && pt == 0. {
                        margin_top = 0.;
                    }
                    if last && bb == 0. && pb == 0. {
                        margin_bottom = 0.;
                    }
                }
                (content_box_h, 0.)
            }
        }
    };
    let margin_v = margin_top + margin_bottom;
    let insets_v = if out_of_flow {
        resolve_lpa(&tree.taffy, current.inset.top, cb_h)
            + resolve_lpa(&tree.taffy, current.inset.bottom, cb_h)
            + static_pad_top
    } else {
        0.
    };
    let [bt, _, bb, _] = laid.border[index];
    let [pt, _, pb, _] = laid.padding[index];
    let around_v = bt + bb + pt + pb;
    Some((cb_h - insets_v - margin_v).max(around_v))
}

fn resolve_stretch_height_limit(
    tree: &BoxTree,
    laid: &Laid,
    index: usize,
    current: &taffy::Style,
    exclude_self_flex: bool,
) -> Option<f32> {
    let border_h = stretch_border_height(tree, laid, index, current, exclude_self_flex)?;
    let [bt, _, bb, _] = laid.border[index];
    let [pt, _, pb, _] = laid.padding[index];
    let around_v = bt + bb + pt + pb;
    let border_box = current.box_sizing == taffy::BoxSizing::BorderBox;
    Some(if border_box {
        border_h
    } else {
        (border_h - around_v).max(0.)
    })
}

fn resolve_stretch_height(
    tree: &BoxTree,
    laid: &Laid,
    index: usize,
    current: &taffy::Style,
) -> Option<f32> {
    let mut border_h = stretch_border_height(tree, laid, index, current, false)?;
    let cb_h = tree.boxes[index]
        .parent()
        .map_or(tree.viewport.1, |parent| {
            let [bt, _, bb, _] = laid.border[parent];
            let inner = laid.size[parent][1] - bt - bb;
            if tree.boxes[index].props.position.is_out_of_flow() {
                inner.max(0.)
            } else {
                let [pt, _, pb, _] = laid.padding[parent];
                (inner - pt - pb).max(0.)
            }
        });
    let [bt, _, bb, _] = laid.border[index];
    let [pt, _, pb, _] = laid.padding[index];
    let around_v = bt + bb + pt + pb;
    let border_box = current.box_sizing == taffy::BoxSizing::BorderBox;
    let extra = if border_box { 0. } else { around_v };
    if let Some(max_lim) = resolve_opt_dim(&tree.taffy, current.max_size.height, cb_h) {
        border_h = border_h.min(max_lim + extra);
    }
    if let Some(min_lim) = resolve_opt_dim(&tree.taffy, current.min_size.height, cb_h) {
        border_h = border_h.max(min_lim + extra);
    }
    Some(if border_box {
        border_h
    } else {
        (border_h - around_v).max(0.)
    })
}

/// Returns `(is_first_in_flow, is_last_in_flow)` for `child` inside `parent`.
fn in_flow_edge_positions(tree: &BoxTree, parent: usize, child: usize) -> (bool, bool) {
    let mut first = None;
    let mut last = None;
    for &c in tree.children(parent) {
        let c = c as usize;
        if !tree.boxes[c].props.position.is_out_of_flow() && !tree.boxes[c].props.float {
            if first.is_none() {
                first = Some(c);
            }
            last = Some(c);
        }
    }
    (first == Some(child), last == Some(child))
}

/// Returns the spanned track size (px) of a grid item along the horizontal (`horizontal = true`)
/// or vertical (`horizontal = false`) axis.
fn grid_item_track_extent(
    tree: &BoxTree,
    laid: &Laid,
    parent: usize,
    child: usize,
    horizontal: bool,
) -> Option<f32> {
    let (cols, rows) = tree.taffy.grid_tracks(tree.boxes[parent].taffy)?;
    let parent_props = &tree.boxes[parent].props;
    let parent_vertical = parent_props.is_vertical_writing_mode();
    // `grid_tracks` stores `(css_cols, css_rows)` in CSS logical order; in vertical writing modes
    // physical X (`horizontal = true`) corresponds to CSS rows and physical Y to CSS columns.
    let tracks = if horizontal ^ parent_vertical {
        &cols.sizes
    } else {
        &rows.sizes
    };
    if tracks.is_empty() {
        return None;
    }
    if tracks.len() == 1 {
        return Some(tracks[0]);
    }
    let p_style = tree.style_of(parent)?;
    let [bt, br, bb, bl] = laid.border[parent];
    let [pt, pr, pb, pl] = laid.padding[parent];
    let inner = if horizontal {
        (laid.size[parent][0] - bl - br - pl - pr).max(0.)
    } else {
        (laid.size[parent][1] - bt - bb - pt - pb).max(0.)
    };
    let gap = if horizontal {
        resolve_lp(&tree.taffy, p_style.gap.width, inner)
    } else {
        resolve_lp(&tree.taffy, p_style.gap.height, inner)
    };
    let reversed = if horizontal {
        p_style.writing_mode.physical_x_direction(p_style.direction) == taffy::Direction::Rtl
    } else {
        p_style.writing_mode.physical_y_direction(p_style.direction) == taffy::Direction::Rtl
    };
    let origin = if horizontal {
        if reversed {
            (laid.origin[parent][0] + laid.size[parent][0] - br - pr)
                - (laid.origin[child][0] + laid.size[child][0])
        } else {
            laid.origin[child][0] - (laid.origin[parent][0] + bl + pl)
        }
    } else if reversed {
        (laid.origin[parent][1] + laid.size[parent][1] - bb - pb)
            - (laid.origin[child][1] + laid.size[child][1])
    } else {
        laid.origin[child][1] - (laid.origin[parent][1] + bt + pt)
    };
    let mut pos = 0.;
    for &sz in tracks {
        if origin <= pos + sz + 0.5 {
            return Some(sz);
        }
        pos += sz + gap;
    }
    tracks.last().copied()
}

/// Estimates the cross-axis (vertical) height of the flex line containing `child` in a row flex container.
fn flex_row_line_height(
    tree: &BoxTree,
    laid: &Laid,
    parent: usize,
    child: usize,
    cb_w: f32,
    exclude_self: bool,
) -> f32 {
    let child_top = laid.origin[child][1];
    let child_bottom = child_top + laid.size[child][1];
    let mut line_h = 0.0_f32;
    for &sib in tree.children(parent) {
        let sib = sib as usize;
        if tree.boxes[sib].props.position.is_out_of_flow() {
            continue;
        }
        if exclude_self && sib == child {
            continue;
        }
        if sib != child
            && tree.boxes[sib]
                .props
                .intrinsic_limits()
                .is_some_and(|l| l.max_height == Some(IntrinsicSize::Stretch))
        {
            continue;
        }
        let s_top = laid.origin[sib][1];
        let s_bottom = s_top + laid.size[sib][1];
        // Strict overlap prevents an item whose top touches the previous flex line's bottom edge
        // from inheriting the preceding line's height.
        let overlaps = s_top < child_bottom - 0.5 && s_bottom > child_top + 0.5;
        if overlaps || (s_top - child_top).abs() <= 0.5 {
            let m_v = tree.style_of(sib).map_or(0., |st| {
                resolve_lpa(&tree.taffy, st.margin.top, cb_w)
                    + resolve_lpa(&tree.taffy, st.margin.bottom, cb_w)
            });
            line_h = line_h.max(laid.size[sib][1] + m_v);
        }
    }
    line_h
}

fn resolve_lp<T>(
    taffy: &crate::layout_tree::LayoutTree<T>,
    value: taffy::LengthPercentage,
    basis: f32,
) -> f32 {
    let raw = value.into_raw();
    match raw.tag() {
        taffy::CompactLength::LENGTH_TAG => raw.value(),
        taffy::CompactLength::PERCENT_TAG => raw.value() * basis,
        taffy::CompactLength::CALC_TAG => taffy.resolve_calc(raw.calc_value(), basis),
        _ => 0.,
    }
}

fn measure_intrinsic_kind(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    kind: IntrinsicSize,
    fit_arg: Option<crate::value::Dim>,
    measurer: &dyn TextMeasurer,
) -> Option<f32> {
    let taffy_node = tree.boxes[index].taffy;
    let current = tree.style_of(index)?.clone();
    let props = &tree.boxes[index].props;
    let out_of_flow = props.position.is_out_of_flow();
    let is_float = props.float;
    let mut static_pad_left = 0.;
    let mut collapse_left = false;
    let mut collapse_right = false;
    let cb_w = tree.boxes[index]
        .parent()
        .map_or(tree.viewport.0, |parent| {
            let p_props = &tree.boxes[parent].props;
            let [_, br, _, bl] = laid.border[parent];
            let [_, pr, _, pl] = laid.padding[parent];
            let inner = (laid.size[parent][0] - bl - br).max(0.);
            let is_grid = matches!(p_props.display, Display::Grid | Display::InlineGrid);
            if out_of_flow {
                if !is_grid && current.inset.left.is_auto() && current.inset.right.is_auto() {
                    static_pad_left = pl;
                }
                inner
            } else if is_grid
                && let Some(col_w) = grid_item_track_extent(tree, laid, parent, index, true)
            {
                col_w
            } else {
                // In a vertical writing-mode block container, the horizontal axis is the block
                // axis: adjoining child margins without parent border/padding collapse and are
                // excluded from stretch-fit subtraction (CSS Sizing 4 §4.1).
                if kind == IntrinsicSize::Stretch
                    && !is_float
                    && p_props.display == Display::Block
                    && !p_props.contains_bfc
                    && !p_props.clips()
                    && p_props.is_vertical_writing_mode()
                {
                    if bl == 0. && pl == 0. {
                        collapse_left = true;
                    }
                    if br == 0. && pr == 0. {
                        collapse_right = true;
                    }
                }
                (inner - pl - pr).max(0.)
            }
        });
    let margin_left = if collapse_left {
        0.
    } else {
        resolve_lpa(&tree.taffy, current.margin.left, cb_w)
    };
    let margin_right = if collapse_right {
        0.
    } else {
        resolve_lpa(&tree.taffy, current.margin.right, cb_w)
    };
    let margin_h = margin_left + margin_right;
    let insets_h = if out_of_flow {
        resolve_lpa(&tree.taffy, current.inset.left, cb_w)
            + resolve_lpa(&tree.taffy, current.inset.right, cb_w)
            + static_pad_left
    } else {
        0.
    };
    let avail = (cb_w - insets_h - margin_h).max(0.);
    let [_, br, _, bl] = laid.border[index];
    let [_, pr, _, pl] = laid.padding[index];
    let around_h = bl + br + pl + pr;
    // 独立测量没有父盒；自动重复仍需用包含块的确定尺寸解析百分比上下限。
    let room = taffy::Size {
        width: Some(cb_w),
        height: tree.boxes[index]
            .parent()
            .and_then(|parent| definite_content_height(tree, laid, parent)),
    };
    let resolved = tree.intrinsic_grid_style(index, room, cb_w);
    let measure_at = |tree: &mut BoxTree, space: taffy::AvailableSpace| -> f32 {
        if let Some(style) = &resolved {
            with_styles(tree, vec![(taffy_node, style.clone())], |tree| {
                tree.layout_alone(index, space, measurer);
            });
        } else {
            tree.layout_alone(index, space, measurer);
        }
        tree.taffy.layout(taffy_node).map_or(around_h, |l| {
            let measured_around = l.border.left + l.border.right + l.padding.left + l.padding.right;
            (l.size.width - measured_around).max(0.) + around_h
        })
    };
    let fit = match kind {
        IntrinsicSize::Min => measure_at(tree, taffy::AvailableSpace::MinContent),
        IntrinsicSize::Max => measure_at(tree, taffy::AvailableSpace::MaxContent),
        IntrinsicSize::Fit => {
            let min_w = measure_at(tree, taffy::AvailableSpace::MinContent);
            let max_w = measure_at(tree, taffy::AvailableSpace::MaxContent);
            let limit = match fit_arg {
                Some(crate::value::Dim::Px(px)) => px,
                Some(crate::value::Dim::Percent(share)) => (share * cb_w).max(0.),
                None | Some(crate::value::Dim::Auto) => avail,
            };
            max_w.min(limit).max(min_w)
        }
        IntrinsicSize::Stretch => avail.max(around_h),
    };
    let border_box = current.box_sizing == taffy::BoxSizing::BorderBox;
    Some(if border_box {
        fit
    } else {
        (fit - around_h).max(0.)
    })
}

fn measure_intrinsic_width(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    kind: IntrinsicSize,
    fit_arg: Option<crate::value::Dim>,
    measurer: &dyn TextMeasurer,
) -> Option<f32> {
    let raw = measure_intrinsic_kind(tree, laid, index, kind, fit_arg, measurer)?;
    let current = tree.style_of(index)?.clone();
    let out_of_flow = tree.boxes[index].props.position.is_out_of_flow();
    let cb_w = tree.boxes[index]
        .parent()
        .map_or(tree.viewport.0, |parent| {
            let [_, br, _, bl] = laid.border[parent];
            let inner = laid.size[parent][0] - bl - br;
            if out_of_flow {
                inner.max(0.)
            } else {
                let [_, pr, _, pl] = laid.padding[parent];
                (inner - pl - pr).max(0.)
            }
        });
    let [_, br, _, bl] = laid.border[index];
    let [_, pr, _, pl] = laid.padding[index];
    let around_h = bl + br + pl + pr;
    let border_box = current.box_sizing == taffy::BoxSizing::BorderBox;
    let mut fit = if border_box { raw } else { raw + around_h };
    let extra = if border_box { 0. } else { around_h };
    if let Some(max_lim) = resolve_opt_dim(&tree.taffy, current.max_size.width, cb_w) {
        fit = fit.min(max_lim + extra);
    }
    if let Some(min_lim) = resolve_opt_dim(&tree.taffy, current.min_size.width, cb_w) {
        fit = fit.max(min_lim + extra);
    }
    Some(if border_box {
        fit
    } else {
        (fit - around_h).max(0.)
    })
}

/// Measures CSS Sizing 3 intrinsic inline-size keywords (`min-content` / `max-content` /
/// `fit-content`) on the physical height axis of a vertical writing-mode box.
fn measure_intrinsic_height_vertical(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    kind: IntrinsicSize,
    measurer: &dyn TextMeasurer,
) -> Option<f32> {
    if kind == IntrinsicSize::Stretch {
        return None;
    }
    let current = tree.style_of(index)?.clone();
    let taffy_node = tree.boxes[index].taffy;
    let out_of_flow = tree.boxes[index].props.position.is_out_of_flow();
    let cb_h = tree.boxes[index]
        .parent()
        .map_or(tree.viewport.1, |parent| {
            let [bt, _, bb, _] = laid.border[parent];
            let inner = laid.size[parent][1] - bt - bb;
            if out_of_flow {
                inner.max(0.)
            } else {
                let [pt, _, pb, _] = laid.padding[parent];
                (inner - pt - pb).max(0.)
            }
        });
    let [bt, _, bb, _] = laid.border[index];
    let [pt, _, pb, _] = laid.padding[index];
    let around_v = bt + bb + pt + pb;
    let measure_at = |tree: &mut BoxTree, avail_h: taffy::AvailableSpace| -> f32 {
        tree.layout_alone_size(
            index,
            taffy::Size {
                width: taffy::AvailableSpace::MaxContent,
                height: avail_h,
            },
            measurer,
        );
        tree.taffy.layout(taffy_node).map_or(around_v, |l| {
            let measured_around = l.border.top + l.border.bottom + l.padding.top + l.padding.bottom;
            (l.size.height - measured_around).max(0.) + around_v
        })
    };
    let mut fit = match kind {
        IntrinsicSize::Min => measure_at(tree, taffy::AvailableSpace::MinContent),
        IntrinsicSize::Max => measure_at(tree, taffy::AvailableSpace::MaxContent),
        IntrinsicSize::Fit => {
            let min_h = measure_at(tree, taffy::AvailableSpace::MinContent);
            let max_h = measure_at(tree, taffy::AvailableSpace::MaxContent);
            max_h.min(cb_h).max(min_h)
        }
        IntrinsicSize::Stretch => return None,
    };
    let border_box = current.box_sizing == taffy::BoxSizing::BorderBox;
    let extra = if border_box { 0. } else { around_v };
    if let Some(max_lim) = resolve_opt_dim(&tree.taffy, current.max_size.height, cb_h) {
        fit = fit.min(max_lim + extra);
    }
    if let Some(min_lim) = resolve_opt_dim(&tree.taffy, current.min_size.height, cb_h) {
        fit = fit.max(min_lim + extra);
    }
    Some(if border_box {
        fit
    } else {
        (fit - around_v).max(0.)
    })
}

fn resolve_lpa<T>(
    taffy: &crate::layout_tree::LayoutTree<T>,
    value: taffy::LengthPercentageAuto,
    basis: f32,
) -> f32 {
    let raw = value.into_raw();
    match raw.tag() {
        taffy::CompactLength::LENGTH_TAG => raw.value(),
        taffy::CompactLength::PERCENT_TAG => raw.value() * basis,
        taffy::CompactLength::CALC_TAG => taffy.resolve_calc(raw.calc_value(), basis),
        _ => 0.,
    }
}

fn resolve_opt_dim<T>(
    taffy: &crate::layout_tree::LayoutTree<T>,
    value: taffy::Dimension,
    basis: f32,
) -> Option<f32> {
    let raw = value.into_raw();
    match raw.tag() {
        taffy::CompactLength::LENGTH_TAG => Some(raw.value()),
        taffy::CompactLength::PERCENT_TAG => Some(raw.value() * basis),
        taffy::CompactLength::CALC_TAG => Some(taffy.resolve_calc(raw.calc_value(), basis)),
        _ => None,
    }
}

/// Resolves CSS Values 5 `calc-size()` declarations on `width`, `height`, `min-*`, `max-*`, and
/// `flex-basis` against the box's measured intrinsic / containing-block dimensions.
fn apply_calc_size_box(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    cs_box: &crate::props::CalcSizeBox,
    style: &mut taffy::Style,
    measurer: &dyn TextMeasurer,
) {
    if let Some(cs) = &cs_box.min_width
        && let Some(px) = eval_calc_size_width(tree, laid, index, cs, style, true, measurer)
    {
        style.min_size.width = length(px);
    }
    if let Some(cs) = &cs_box.max_width
        && let Some(px) = eval_calc_size_width(tree, laid, index, cs, style, true, measurer)
    {
        style.max_size.width = length(px);
    }
    if let Some(cs) = &cs_box.width
        && let Some(px) = eval_calc_size_width(tree, laid, index, cs, style, false, measurer)
    {
        style.size.width = length(px);
    }
    if let Some(cs) = &cs_box.min_height
        && let Some(px) = eval_calc_size_height(tree, laid, index, cs, style, true, measurer)
    {
        style.min_size.height = length(px);
    }
    if let Some(cs) = &cs_box.max_height
        && let Some(px) = eval_calc_size_height(tree, laid, index, cs, style, true, measurer)
    {
        style.max_size.height = length(px);
    }
    if let Some(cs) = &cs_box.height
        && let Some(px) = eval_calc_size_height(tree, laid, index, cs, style, false, measurer)
    {
        style.size.height = length(px);
        // CSS Values 5 §10.5.3: a `calc-size()` height whose basis is content-dependent
        // (`auto`/`min-content`/`max-content`/`fit-content`) behaves as indefinite for
        // percentage heights of in-flow children.
        if basis_is_indefinite_content(&cs.basis) {
            freeze_indefinite_child_percent_heights(tree, index);
        }
    }
    if let Some(cs) = &cs_box.flex_basis
        && let Some(px) = eval_calc_size_flex_basis(tree, laid, index, cs, style, measurer)
    {
        style.flex_basis = length(px);
    }
}

/// Evaluates `flex-basis: calc-size(<basis>, <expr>)` along the flex container's physical main
/// axis: `auto` resolves to the item's definite main-axis size (`width`/`height`) when present
/// and falls back to unconstrained `content` size otherwise, while `content`/`min-content`/
/// `max-content`/`fit-content` always measure unconstrained intrinsic content size.
fn eval_calc_size_flex_basis(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    cs: &verve_dom::css::CalcSize,
    current: &taffy::Style,
    measurer: &dyn TextMeasurer,
) -> Option<f32> {
    use verve_dom::css::BasisKeyword;

    let is_col = tree.boxes[index].parent().is_some_and(|p| {
        tree.style_of(p).is_some_and(|ps| {
            matches!(
                ps.flex_direction,
                taffy::FlexDirection::Column | taffy::FlexDirection::ColumnReverse
            )
        })
    });
    let main_dim = if is_col {
        current.size.height
    } else {
        current.size.width
    };
    let cb_main: Option<f64> = match tree.boxes[index].parent() {
        None => Some(f64::from(if is_col {
            tree.viewport.1
        } else {
            tree.viewport.0
        })),
        Some(parent) => {
            let p_props = &tree.boxes[parent].props;
            let p_style = tree.style_of(parent)?;
            let definite = !is_col
                || !p_style.size.height.is_auto()
                || Some(parent) == tree.html
                || p_props.position.is_out_of_flow();
            if !definite {
                None
            } else if is_col {
                let [bt, _, bb, _] = laid.border[parent];
                let [pt, _, pb, _] = laid.padding[parent];
                Some(f64::from(
                    (laid.size[parent][1] - bt - bb - pt - pb).max(0.),
                ))
            } else {
                let [_, br, _, bl] = laid.border[parent];
                let [_, pr, _, pl] = laid.padding[parent];
                Some(f64::from(
                    (laid.size[parent][0] - bl - br - pl - pr).max(0.),
                ))
            }
        }
    };
    let definite_main_px: Option<f64> = {
        let raw = main_dim.into_raw();
        if raw.is_auto() {
            None
        } else if raw.tag() == taffy::CompactLength::LENGTH_TAG {
            Some(f64::from(raw.value()))
        } else if raw.tag() == taffy::CompactLength::PERCENT_TAG {
            cb_main.map(|cb| f64::from(raw.value()) * cb)
        } else if raw.is_calc() {
            cb_main.map(|cb| f64::from(tree.taffy.resolve_calc(raw.calc_value(), cb as f32)))
        } else {
            None
        }
    };
    let [bt, br, bb, bl] = laid.border[index];
    let [pt, pr, pb, pl] = laid.padding[index];
    let around = if is_col {
        bt + bb + pt + pb
    } else {
        bl + br + pl + pr
    };
    let border_box = current.box_sizing == taffy::BoxSizing::BorderBox;
    let natural_main = tree.boxes[index]
        .props
        .picture()
        .map(|p| if is_col { p.natural[1] } else { p.natural[0] })
        .filter(|&v| v > 0.);
    let mut measure = |kw: BasisKeyword| -> Option<f64> {
        if matches!(kw, BasisKeyword::Auto)
            && let Some(px) = definite_main_px
        {
            return Some(px);
        }
        if let Some(nat) = natural_main
            && !matches!(kw, BasisKeyword::Stretch)
        {
            return Some(f64::from(if border_box { nat + around } else { nat }));
        }
        if is_col {
            let natural_box = |border_h: f32| -> f64 {
                if border_box {
                    f64::from(border_h)
                } else {
                    f64::from((border_h - around).max(0.))
                }
            };
            match kw {
                BasisKeyword::Stretch => {
                    let bh = stretch_border_height(tree, laid, index, current, false)
                        .unwrap_or(laid.size[index][1]);
                    Some(natural_box(bh))
                }
                _ => {
                    let measured_h = without_own_size(tree, index, false, |tree| {
                        let width = taffy::AvailableSpace::Definite(laid.size[index][0]);
                        tree.layout_alone(index, width, measurer);
                        tree.taffy
                            .layout(tree.boxes[index].taffy)
                            .map_or(laid.size[index][1], |l| l.size.height)
                    });
                    Some(natural_box(measured_h))
                }
            }
        } else {
            let kind = match kw {
                BasisKeyword::MinContent => IntrinsicSize::Min,
                BasisKeyword::MaxContent | BasisKeyword::Content | BasisKeyword::Auto => {
                    IntrinsicSize::Max
                }
                BasisKeyword::FitContent => IntrinsicSize::Fit,
                BasisKeyword::Stretch => IntrinsicSize::Stretch,
            };
            let px = if kind == IntrinsicSize::Stretch {
                measure_intrinsic_kind(tree, laid, index, kind, None, measurer)
            } else {
                without_own_size(tree, index, true, |tree| {
                    measure_intrinsic_kind(tree, laid, index, kind, None, measurer)
                })
            };
            Some(f64::from(px?))
        }
    };
    let val = cs.eval(&mut measure, cb_main)? as f32;
    Some(if border_box {
        val.max(around)
    } else {
        val.max(0.)
    })
}

fn basis_is_indefinite_content(basis: &verve_dom::css::CalcSizeBasis) -> bool {
    use verve_dom::css::{BasisKeyword, CalcSizeBasis};
    match basis {
        CalcSizeBasis::Keyword(
            BasisKeyword::Auto
            | BasisKeyword::MinContent
            | BasisKeyword::MaxContent
            | BasisKeyword::FitContent
            | BasisKeyword::Content,
        ) => true,
        CalcSizeBasis::Nested(inner) => basis_is_indefinite_content(&inner.basis),
        _ => false,
    }
}

fn freeze_indefinite_child_percent_heights(tree: &mut BoxTree, parent: usize) {
    let children: Vec<usize> = tree.children(parent).iter().map(|&c| c as usize).collect();
    for child in children {
        if tree.boxes[child].props.position.is_out_of_flow() {
            continue;
        }
        let taffy_node = tree.boxes[child].taffy;
        let Ok(cur) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let raw = cur.size.height.into_raw();
        if raw.tag() == taffy::CompactLength::PERCENT_TAG || raw.is_calc() {
            let mut updated = cur;
            updated.size.height = taffy::style_helpers::auto();
            let _ = tree.taffy.set_style(taffy_node, updated);
        }
    }
}

fn eval_calc_size_width(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    cs: &verve_dom::css::CalcSize,
    current: &taffy::Style,
    unconstrained_intrinsic: bool,
    measurer: &dyn TextMeasurer,
) -> Option<f32> {
    use verve_dom::css::BasisKeyword;

    let props = &tree.boxes[index].props;
    let out_of_flow = props.position.is_out_of_flow();
    let natural_w = props.picture().map(|p| p.natural[0]).filter(|&w| w > 0.);
    let out_of_flow_shrink =
        out_of_flow && (current.inset.left.is_auto() || current.inset.right.is_auto());
    let is_shrink_auto = out_of_flow_shrink
        || props.float
        || natural_w.is_some()
        || matches!(
            props.display,
            Display::InlineBlock | Display::InlineFlex | Display::InlineGrid | Display::Table
        )
        || tree.boxes[index].parent().is_some_and(|p| {
            matches!(
                tree.boxes[p].props.display,
                Display::Flex | Display::InlineFlex
            )
        });
    let cb_w = tree.boxes[index]
        .parent()
        .map_or(tree.viewport.0, |parent| {
            let p_props = &tree.boxes[parent].props;
            let [_, br, _, bl] = laid.border[parent];
            let [_, pr, _, pl] = laid.padding[parent];
            let inner = (laid.size[parent][0] - bl - br).max(0.);
            if out_of_flow {
                inner
            } else if matches!(p_props.display, Display::Grid | Display::InlineGrid)
                && let Some(col_w) = grid_item_track_extent(tree, laid, parent, index, true)
            {
                col_w
            } else {
                (inner - pl - pr).max(0.)
            }
        });
    let [_, br, _, bl] = laid.border[index];
    let [_, pr, _, pl] = laid.padding[index];
    let around_h = bl + br + pl + pr;
    let border_box = current.box_sizing == taffy::BoxSizing::BorderBox;

    let mut measure = |kw: BasisKeyword| -> Option<f64> {
        if let Some(nw) = natural_w
            && !matches!(kw, BasisKeyword::Stretch)
        {
            let mut basis_px = nw;
            if matches!(kw, BasisKeyword::FitContent) {
                let margin_h = resolve_lpa(&tree.taffy, current.margin.left, cb_w)
                    + resolve_lpa(&tree.taffy, current.margin.right, cb_w);
                let avail_content = (cb_w - margin_h - around_h).max(0.);
                basis_px = basis_px.min(avail_content).max(nw);
            }
            return Some(f64::from(if border_box {
                basis_px + around_h
            } else {
                basis_px
            }));
        }
        let kind = match kw {
            BasisKeyword::MinContent => IntrinsicSize::Min,
            BasisKeyword::MaxContent | BasisKeyword::Content => IntrinsicSize::Max,
            BasisKeyword::FitContent => IntrinsicSize::Fit,
            BasisKeyword::Stretch => IntrinsicSize::Stretch,
            BasisKeyword::Auto => {
                if is_shrink_auto {
                    IntrinsicSize::Fit
                } else {
                    IntrinsicSize::Stretch
                }
            }
        };
        let px = if unconstrained_intrinsic && kind != IntrinsicSize::Stretch {
            without_own_size(tree, index, true, |tree| {
                measure_intrinsic_kind(tree, laid, index, kind, None, measurer)
            })
        } else {
            measure_intrinsic_kind(tree, laid, index, kind, None, measurer)
        };
        Some(f64::from(px?))
    };
    let val = cs.eval(&mut measure, Some(f64::from(cb_w)))? as f32;
    Some(if border_box {
        val.max(around_h)
    } else {
        val.max(0.)
    })
}

fn eval_calc_size_height(
    tree: &mut BoxTree,
    laid: &Laid,
    index: usize,
    cs: &verve_dom::css::CalcSize,
    current: &taffy::Style,
    unconstrained_intrinsic: bool,
    measurer: &dyn TextMeasurer,
) -> Option<f32> {
    use verve_dom::css::BasisKeyword;

    let props = &tree.boxes[index].props;
    let out_of_flow = props.position.is_out_of_flow();
    let natural_h = props.picture().map(|p| p.natural[1]).filter(|&h| h > 0.);
    let cb_h_opt: Option<f64> = match tree.boxes[index].parent() {
        None => Some(f64::from(tree.viewport.1)),
        Some(parent) => {
            let p_props = &tree.boxes[parent].props;
            let p_style = tree.style_of(parent)?;
            let parent_definite = !p_style.size.height.is_auto()
                || Some(parent) == tree.html
                || p_props.position.is_out_of_flow();
            if !parent_definite {
                None
            } else {
                let [bt, _, bb, _] = laid.border[parent];
                let inner = (laid.size[parent][1] - bt - bb).max(0.);
                if out_of_flow {
                    Some(f64::from(inner))
                } else {
                    let [pt, _, pb, _] = laid.padding[parent];
                    Some(f64::from((inner - pt - pb).max(0.)))
                }
            }
        }
    };
    let [bt, _, bb, _] = laid.border[index];
    let [pt, _, pb, _] = laid.padding[index];
    let around_v = bt + bb + pt + pb;
    let border_box = current.box_sizing == taffy::BoxSizing::BorderBox;
    let natural_box = |border_h: f32| -> f64 {
        if border_box {
            f64::from(border_h)
        } else {
            f64::from((border_h - around_v).max(0.))
        }
    };

    let mut measure = |kw: BasisKeyword| -> Option<f64> {
        if let Some(nh) = natural_h
            && !matches!(kw, BasisKeyword::Stretch)
        {
            return Some(f64::from(if border_box { nh + around_v } else { nh }));
        }
        match kw {
            BasisKeyword::Stretch => {
                let bh = stretch_border_height(tree, laid, index, current, false)
                    .unwrap_or(laid.size[index][1]);
                Some(natural_box(bh))
            }
            BasisKeyword::Auto
            | BasisKeyword::MinContent
            | BasisKeyword::MaxContent
            | BasisKeyword::FitContent
            | BasisKeyword::Content => {
                if unconstrained_intrinsic
                    && (!current.size.height.is_auto()
                        || !current.min_size.height.is_auto()
                        || !current.max_size.height.is_auto())
                {
                    let measured_h = without_own_size(tree, index, false, |tree| {
                        let width = taffy::AvailableSpace::Definite(laid.size[index][0]);
                        tree.layout_alone(index, width, measurer);
                        tree.taffy
                            .layout(tree.boxes[index].taffy)
                            .map_or(laid.size[index][1], |l| l.size.height)
                    });
                    Some(natural_box(measured_h))
                } else {
                    Some(natural_box(laid.size[index][1]))
                }
            }
        }
    };
    let val = cs.eval(&mut measure, cb_h_opt)? as f32;
    Some(if border_box {
        val.max(around_v)
    } else {
        val.max(0.)
    })
}
