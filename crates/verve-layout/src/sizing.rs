//! CSS Sizing 3/4 intrinsic keyword resolution (`min-content`, `max-content`, `fit-content`,
//! `fit-content(<len-pct>)`, `stretch`, `min-width`/`max-width` keywords, `height: stretch`)
//! and CSS 2.1 §17.4 `table-caption` width clamping against its companion table box.

use taffy::style_helpers::{length, zero};

use crate::layout::Laid;
use crate::measure::TextMeasurer;
use crate::props::{Display, IntrinsicSize};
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
                || tree.boxes[i].props.intrinsic_limits().is_some()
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
            if let Some(min_k) = lim.min_width
                && let Some(px) = measure_intrinsic_kind(tree, laid, index, min_k, None, measurer)
            {
                style.min_size.width = length(px);
            }
            if let Some(max_k) = lim.max_width
                && let Some(px) = measure_intrinsic_kind(tree, laid, index, max_k, None, measurer)
            {
                style.max_size.width = length(px);
            }
            if lim.stretch_height
                && let Some(h) = resolve_stretch_height(tree, laid, index, &current)
            {
                style.size.height = length(h);
            }
        }
        if let Some(kind) = tree.boxes[index].props.intrinsic_width {
            let fit_arg = limits.and_then(|l| l.fit_arg);
            if let Some(target) =
                measure_intrinsic_width(tree, laid, index, kind, fit_arg, measurer)
            {
                style.size.width = length(target);
            }
        }
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

/// CSS 2.1 §17.4: clamps auto-width `display: table-caption` boxes to the used border-box width
/// of their sibling inner table grid box so long caption text wraps cleanly instead of widening
/// shrink-to-fit tables (such as Wikipedia `<figure>` image thumbnails).
pub(crate) fn fit_table_captions(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut changed = false;
    for index in 0..tree.boxes.len() {
        if tree.boxes[index].props.display != Display::TableCaption {
            continue;
        }
        let Some(wrapper) = tree.boxes[index].parent() else {
            continue;
        };
        // Find sibling inner table grid box inside the wrapper.
        let mut table_width: Option<f32> = None;
        for &sibling in tree.children(wrapper) {
            let sibling = sibling as usize;
            if sibling != index && tree.boxes[sibling].props.display == Display::Table {
                table_width = Some(laid.size[sibling][0]);
                break;
            }
        }
        let Some(tw) = table_width.filter(|&w| w > 0.) else {
            continue;
        };
        let taffy_node = tree.boxes[index].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let mut style = current.clone();
        let target = if style.box_sizing == taffy::BoxSizing::BorderBox {
            tw
        } else {
            let [_, br, _, bl] = laid.border[index];
            let [_, pr, _, pl] = laid.padding[index];
            (tw - bl - br - pl - pr).max(0.)
        };
        style.size.width = length(target);
        style.max_size.width = length(target);
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

fn resolve_stretch_height(
    tree: &BoxTree,
    laid: &Laid,
    index: usize,
    current: &taffy::Style,
) -> Option<f32> {
    let out_of_flow = tree.boxes[index].props.position.is_out_of_flow();
    let cb_h = match tree.boxes[index].parent() {
        None => tree.viewport.1,
        Some(parent) => {
            let p_style = tree.style_of(parent)?;
            let parent_definite = !p_style.size.height.is_auto()
                || Some(parent) == tree.html
                || tree.boxes[parent].props.position.is_out_of_flow();
            if !parent_definite {
                return None;
            }
            let [bt, _, bb, _] = laid.border[parent];
            let inner = laid.size[parent][1] - bt - bb;
            if out_of_flow {
                inner.max(0.)
            } else {
                let [pt, _, pb, _] = laid.padding[parent];
                (inner - pt - pb).max(0.)
            }
        }
    };
    let cb_w = tree.boxes[index].parent().map_or(tree.viewport.0, |p| {
        let [_, br, _, bl] = laid.border[p];
        let [_, pr, _, pl] = laid.padding[p];
        (laid.size[p][0] - bl - br - pl - pr).max(0.)
    });
    let margin_v = resolve_lpa(&tree.taffy, current.margin.top, cb_w)
        + resolve_lpa(&tree.taffy, current.margin.bottom, cb_w);
    let insets_v = if out_of_flow {
        resolve_lpa(&tree.taffy, current.inset.top, cb_h)
            + resolve_lpa(&tree.taffy, current.inset.bottom, cb_h)
    } else {
        0.
    };
    let [bt, _, bb, _] = laid.border[index];
    let [pt, _, pb, _] = laid.padding[index];
    let around_v = bt + bb + pt + pb;
    let mut border_h = (cb_h - insets_v - margin_v).max(around_v);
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
    let margin_h = resolve_lpa(&tree.taffy, current.margin.left, cb_w)
        + resolve_lpa(&tree.taffy, current.margin.right, cb_w);
    let insets_h = if out_of_flow {
        resolve_lpa(&tree.taffy, current.inset.left, cb_w)
            + resolve_lpa(&tree.taffy, current.inset.right, cb_w)
    } else {
        0.
    };
    let avail = (cb_w - insets_h - margin_h).max(0.);
    let [_, br, _, bl] = laid.border[index];
    let [_, pr, _, pl] = laid.padding[index];
    let around_h = bl + br + pl + pr;
    let measure_at = |tree: &mut BoxTree, space: taffy::AvailableSpace| -> f32 {
        tree.layout_alone(index, space, measurer);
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
