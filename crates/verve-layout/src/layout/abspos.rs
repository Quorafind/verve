//! Out-of-flow (`position: absolute` / `fixed`) post-layout adjustments:
//! - CSS Positioned Layout 3 §3.4 negative inset-modified containing block (IMCB) clamping
//! - CSS 2.1 §10.6.4 vertical auto-margin resolution (respecting vertical writing modes)
//! - Ghost / inline static-position placement across horizontal & vertical writing modes

use taffy::style_helpers::length;

use super::{Laid, on_line, resolve_lpa};
use crate::tree::BoxTree;

/// Whether the physical vertical axis progresses bottom-to-top for `(writing_mode, direction)`.
pub(super) fn vertical_axis_reversed(mode: taffy::WritingMode, dir: taffy::Direction) -> bool {
    match mode {
        taffy::WritingMode::SidewaysLr => dir == taffy::Direction::Ltr,
        taffy::WritingMode::HorizontalTb => false,
        _ => dir == taffy::Direction::Rtl,
    }
}

/// CSS Positioned Layout 3 §3.4: when both opposite insets on an out-of-flow box sum to more than
/// the containing block's size (a negative inset-modified containing block), clamp the IMCB to
/// zero by relaxing the end-side inset to match the start-side edge.
pub(super) fn resolve_abs_negative_imcb(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut changed = false;
    for index in 0..tree.boxes.len() {
        let node = &tree.boxes[index];
        if !node.props.position.is_out_of_flow() {
            continue;
        }
        let parent = node.parent();
        if parent.is_some_and(|p| tree.boxes[p].props.display.is_flex_or_grid())
            && tree.taffy.abspos_grid_area_origin(node.taffy).is_some()
        {
            continue;
        }
        let Ok(current) = tree.taffy.style(node.taffy) else {
            continue;
        };
        let both_x = !current.inset.left.is_auto() && !current.inset.right.is_auto();
        let both_y = !current.inset.top.is_auto() && !current.inset.bottom.is_auto();
        if !both_x && !both_y {
            continue;
        }
        let (cb_w, cb_h, cb_wm, cb_dir) = parent.map_or(
            (
                tree.viewport.0,
                tree.viewport.1,
                taffy::WritingMode::HorizontalTb,
                taffy::Direction::Ltr,
            ),
            |p| {
                let [bt, br, bb, bl] = laid.border[p];
                let wm = tree.boxes[p].props.writing_mode;
                let dir = tree
                    .style_of(p)
                    .map_or(taffy::Direction::Ltr, |s| s.direction);
                (
                    (laid.size[p][0] - bl - br).max(0.),
                    (laid.size[p][1] - bt - bb).max(0.),
                    wm,
                    dir,
                )
            },
        );
        let mut style = current.clone();
        if both_x {
            let left_in = resolve_lpa(&tree.taffy, current.inset.left, cb_w);
            let right_in = resolve_lpa(&tree.taffy, current.inset.right, cb_w);
            if left_in + right_in > cb_w + 1e-4 {
                let x_reversed = cb_wm.physical_x_direction(cb_dir) == taffy::Direction::Rtl;
                if x_reversed {
                    style.inset.left = length(cb_w - right_in);
                } else {
                    style.inset.right = length(cb_w - left_in);
                }
            }
        }
        if both_y {
            let top_in = resolve_lpa(&tree.taffy, current.inset.top, cb_h);
            let bottom_in = resolve_lpa(&tree.taffy, current.inset.bottom, cb_h);
            if top_in + bottom_in > cb_h + 1e-4 {
                if vertical_axis_reversed(cb_wm, cb_dir) {
                    style.inset.top = length(cb_h - bottom_in);
                } else {
                    style.inset.bottom = length(cb_h - top_in);
                }
            }
        }
        if style != *current {
            let target = node.taffy;
            changed |= tree.taffy.set_style(target, style).is_ok();
        }
    }
    changed
}

/// Taffy's block layout ignores `margin-top: auto` / `margin-bottom: auto` on an out-of-flow box
/// even when both `top` and `bottom` insets are definite (CSS 2.1 §10.6.4). Resolve those vertical
/// auto margins against the containing block's padding-box height so `top: 0; bottom: 0; margin: auto`
/// centres vertically. Answers whether any box changed.
pub(super) fn resolve_abs_vertical_auto_margins(tree: &mut BoxTree, laid: &Laid) -> bool {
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
        let (cb_w, cb_h, cb_wm, cb_dir) = node.parent().map_or(
            (
                tree.viewport.0,
                tree.viewport.1,
                taffy::WritingMode::HorizontalTb,
                taffy::Direction::Ltr,
            ),
            |parent| {
                let [bt, br, bb, bl] = laid.border[parent];
                let wm = tree.boxes[parent].props.writing_mode;
                let dir = tree
                    .style_of(parent)
                    .map_or(taffy::Direction::Ltr, |s| s.direction);
                (
                    (laid.size[parent][0] - bl - br).max(0.),
                    (laid.size[parent][1] - bt - bb).max(0.),
                    wm,
                    dir,
                )
            },
        );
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
            (true, true) if cb_wm.is_vertical() && free < 0. => {
                if vertical_axis_reversed(cb_wm, cb_dir) {
                    style.margin.top = length(free);
                    style.margin.bottom = length(0.);
                } else {
                    style.margin.top = length(0.);
                    style.margin.bottom = length(free);
                }
            }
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

/// Computes the inline hypothetical static position at the end of the preceding anonymous IFC
/// line box (or the flat parent's own inline formatting context) when an out-of-flow box
/// originally had an inline-level `display` (CSS 2.1 §10.3.7).
fn inline_static_origin(
    tree: &BoxTree,
    laid: &Laid,
    flat: usize,
    index: usize,
) -> Option<[f32; 2]> {
    let siblings = tree.children(flat);
    let holder = siblings
        .iter()
        .position(|&c| c as usize == index)
        .and_then(|pos| {
            siblings[..pos]
                .iter()
                .rev()
                .map(|&c| c as usize)
                .find(|&sib| !tree.boxes[sib].props.position.is_out_of_flow())
        })
        .filter(|&sib| tree.boxes[sib].anonymous && tree.inline[sib].is_some())
        .or_else(|| tree.inline[flat].is_some().then_some(flat))?;
    let lines = tree.inline[holder].as_ref()?;
    let last = lines.lines.last()?;
    let end_x = last
        .fragments
        .iter()
        .map(|frag| match frag {
            crate::inline::Fragment::Text(t) => t.x + t.width,
            crate::inline::Fragment::Atomic { rect, .. } => rect.x + rect.width,
        })
        .fold(0.0_f32, f32::max);
    let [top, _, _, left] = laid.around_lines(holder);
    let own = tree.taffy.layout(tree.boxes[index].taffy).ok()?.size;
    let [x, y] = on_line(tree, laid, holder, [end_x, last.rect.y], own);
    Some([
        laid.origin[holder][0] + left + x,
        laid.origin[holder][1] + top + y,
    ])
}

/// An absolute box laid out in its containing block, with no inset on an axis, is put where it
/// would have stood in its flat parent: its inset becomes the distance from the containing block's
/// padding box (or grid area for positioned grid descendants) to the ghost it left. Answers
/// whether any box moved.
pub(super) fn follow_ghosts(tree: &mut BoxTree, laid: &Laid) -> bool {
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
        let inline_at = if node.props.inline_static_pos {
            inline_static_origin(tree, laid, flat, index)
        } else {
            None
        };
        let (at, used_inline) = match inline_at {
            Some(pos) => (pos, true),
            None => (
                [
                    laid.origin[flat][0] + location.x,
                    laid.origin[flat][1] + location.y,
                ],
                false,
            ),
        };
        let (cb_origin, cb_size, cb_wm, cb_dir) = match (
            node.parent(),
            tree.taffy.abspos_grid_area_origin(node.taffy),
        ) {
            (Some(parent), Some([gx, gy])) => (
                [laid.origin[parent][0] + gx, laid.origin[parent][1] + gy],
                [
                    (laid.size[parent][0] - laid.border[parent][3] - laid.border[parent][1])
                        .max(0.),
                    (laid.size[parent][1] - laid.border[parent][0] - laid.border[parent][2])
                        .max(0.),
                ],
                tree.boxes[parent].props.writing_mode,
                tree.style_of(parent)
                    .map_or(taffy::Direction::Ltr, |s| s.direction),
            ),
            (Some(parent), None) => (
                [
                    laid.origin[parent][0] + laid.border[parent][3],
                    laid.origin[parent][1] + laid.border[parent][0],
                ],
                [
                    (laid.size[parent][0] - laid.border[parent][3] - laid.border[parent][1])
                        .max(0.),
                    (laid.size[parent][1] - laid.border[parent][0] - laid.border[parent][2])
                        .max(0.),
                ],
                tree.boxes[parent].props.writing_mode,
                tree.style_of(parent)
                    .map_or(taffy::Direction::Ltr, |s| s.direction),
            ),
            (None, _) => (
                [0., 0.],
                [tree.viewport.0, tree.viewport.1],
                taffy::WritingMode::HorizontalTb,
                taffy::Direction::Ltr,
            ),
        };
        let flat_wm = tree.boxes[flat].props.writing_mode;
        let flat_dir = tree
            .style_of(flat)
            .map_or(taffy::Direction::Ltr, |s| s.direction);
        let x_reversed = !used_inline
            && (flat_wm.physical_x_direction(flat_dir) == taffy::Direction::Rtl
                || cb_wm.physical_x_direction(cb_dir) == taffy::Direction::Rtl);
        let y_reversed = !used_inline
            && (vertical_axis_reversed(flat_wm, flat_dir) || vertical_axis_reversed(cb_wm, cb_dir));
        if node.follows_ghost[0] {
            if x_reversed {
                style.inset.right =
                    length(cb_origin[0] + cb_size[0] - at[0] - stand_in.size.width - margin.right);
            } else {
                style.inset.left = length(at[0] - cb_origin[0] - margin.left);
            }
        }
        if node.follows_ghost[1] {
            if y_reversed {
                style.inset.bottom = length(
                    cb_origin[1] + cb_size[1] - at[1] - stand_in.size.height - margin.bottom,
                );
            } else {
                style.inset.top = length(at[1] - cb_origin[1] - margin.top);
            }
        }
        if style != *current {
            let target = node.taffy;
            moved |= tree.taffy.set_style(target, style).is_ok();
        }
    }
    moved
}
