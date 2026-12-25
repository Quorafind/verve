//! Insets given as `anchor()`: where the edges of another box are (CSS Anchor Positioning 1 §3).

use taffy::AbsoluteAxis;
use taffy::style_helpers::length;
use verve_dom::Rect;

use super::Laid;
use crate::props::{AnchorSide, AnchorSpec};
use crate::tree::BoxTree;

/// The sides an inset is for, in the order of [`AnchorSpec::insets`].
const TOP: usize = 0;
const RIGHT: usize = 1;
const BOTTOM: usize = 2;

/// What the insets of a box are measured from, and how lines run there.
struct Target {
    index: usize,
    containing: Rect,
}

/// Puts the boxes with `anchor()` insets where the boxes they name were laid out. Answers whether
/// any of them moved.
pub(super) fn resolve_anchor_positions(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut anchors: Vec<(String, usize)> = Vec::new();
    let mut targets: Vec<usize> = Vec::new();
    for (index, node) in tree.boxes.iter().enumerate() {
        let Some(spec) = node.props.anchor() else {
            continue;
        };
        if let Some(name) = &spec.anchor_name {
            anchors.push((name.clone(), index));
        }
        if node.props.position.is_out_of_flow() && spec.insets.iter().any(Option::is_some) {
            targets.push(index);
        }
    }
    let mut changed = false;
    for index in targets {
        let Some(spec) = tree.boxes[index].props.anchor().cloned() else {
            continue;
        };
        let target = Target {
            index,
            containing: containing_rect(tree, laid, index),
        };
        let taffy_node = tree.boxes[index].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let mut style = current.clone();
        let resolved = apply_insets(tree, laid, (&spec, &anchors), &target, &mut style);
        for (axis, resolved) in resolved.into_iter().enumerate() {
            if resolved {
                tree.boxes[index].follows_ghost[axis] = false;
            }
        }
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

/// The padding box of the box that `index` is placed in, or the viewport.
fn containing_rect(tree: &BoxTree, laid: &Laid, index: usize) -> Rect {
    let Some(parent) = tree.boxes[index].parent() else {
        return Rect::new(0., 0., tree.viewport.0, tree.viewport.1);
    };
    let ([top, _, _, left], [width, height]) = (laid.border[parent], laid.client(parent));
    let [x, y] = laid.origin[parent];
    Rect::new(x + left, y + top, width, height)
}

/// Sets the insets whose anchor is found, and the ones with something to fall back on. Answers on
/// which axes there were any.
fn apply_insets(
    tree: &BoxTree,
    laid: &Laid,
    (spec, anchors): (&AnchorSpec, &[(String, usize)]),
    target: &Target,
    style: &mut taffy::Style,
) -> [bool; 2] {
    let mut resolved = [false; 2];
    let containing = target.containing;
    for (inset_side, inset) in spec.insets.iter().enumerate() {
        let Some(inset) = inset else { continue };
        let name = inset.anchor_name.as_ref().or(spec.position_anchor.as_ref());
        // The last acceptable one in tree order is the one that is meant (§2.3).
        let anchor = name.and_then(|name| {
            anchors
                .iter()
                .rev()
                .find(|(found, at)| found == name && is_acceptable(tree, *at, target.index))
        });
        let edge = anchor.and_then(|&(_, at)| {
            let ([x, y], [width, height]) = (laid.origin[at], laid.size[at]);
            let rect = Rect::new(x, y, width, height);
            edge_of(tree, target.index, rect, inset.side, inset_side)
        });
        let distance = edge.map(|edge| match inset_side {
            TOP => edge - containing.y,
            RIGHT => containing.x + containing.width - edge,
            BOTTOM => containing.y + containing.height - edge,
            _ => edge - containing.x,
        });
        let Some(distance) = distance.or(inset.fallback) else {
            continue;
        };
        let (inset, axis) = match inset_side {
            TOP => (&mut style.inset.top, 1),
            RIGHT => (&mut style.inset.right, 0),
            BOTTOM => (&mut style.inset.bottom, 1),
            _ => (&mut style.inset.left, 0),
        };
        *inset = length(distance);
        resolved[axis] = true;
    }
    resolved
}

/// Whether box `anchor` can be an anchor of box `target`: it is in the box `target` is placed in,
/// and was laid out before it (§2.4).
fn is_acceptable(tree: &BoxTree, anchor: usize, target: usize) -> bool {
    if anchor == target {
        return false;
    }
    let containing = tree.boxes[target].parent();
    let mut at = anchor;
    loop {
        let parent = tree.boxes[at].parent();
        if parent == containing {
            // Boxes out of the flow of one box are laid out one after another.
            return !tree.boxes[at].props.position.is_out_of_flow() || at < target;
        }
        match parent {
            Some(parent) => at = parent,
            None => return containing.is_none(),
        }
    }
}

/// Where the `side` of an anchor is on the page, for the inset on `inset_side` of box `target`.
/// Nothing if the side is not on the axis of the inset.
fn edge_of(
    tree: &BoxTree,
    target: usize,
    anchor: Rect,
    side: AnchorSide,
    inset_side: usize,
) -> Option<f32> {
    let is_vertical = matches!(inset_side, TOP | BOTTOM);
    let (from, size, axis) = if is_vertical {
        (anchor.y, anchor.height, AbsoluteAxis::Vertical)
    } else {
        (anchor.x, anchor.width, AbsoluteAxis::Horizontal)
    };
    // Whether the lines of a box, or its blocks, go to the left or up along the axis.
    let runs_back = |index: Option<usize>| {
        index
            .and_then(|index| tree.style_of(index))
            .is_some_and(|style| {
                style.writing_mode.direction_along(axis, style.direction) == taffy::Direction::Rtl
            })
    };
    let containing = tree.boxes[target].parent();
    let from_start = |share: f32, index: Option<usize>| {
        if runs_back(index) { 1. - share } else { share }
    };
    let is_far_inset = matches!(inset_side, RIGHT | BOTTOM);
    let share = match side {
        AnchorSide::Top if is_vertical => 0.,
        AnchorSide::Bottom if is_vertical => 1.,
        AnchorSide::Left if !is_vertical => 0.,
        AnchorSide::Right if !is_vertical => 1.,
        AnchorSide::Top | AnchorSide::Bottom | AnchorSide::Left | AnchorSide::Right => {
            return None;
        }
        AnchorSide::Center => 0.5,
        AnchorSide::Start => from_start(0., containing),
        AnchorSide::End => from_start(1., containing),
        AnchorSide::SelfStart => from_start(0., Some(target)),
        AnchorSide::SelfEnd => from_start(1., Some(target)),
        AnchorSide::Inside => f32::from(u8::from(is_far_inset)),
        AnchorSide::Outside => f32::from(u8::from(!is_far_inset)),
        AnchorSide::Percent(share) => from_start(share, containing),
    };
    Some(from + size * share)
}
