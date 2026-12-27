//! 单侧 inset 改变时，只移动盒子，保留已经断好的行和所有尺寸。

use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use taffy::{Direction, Display, Layout, LengthPercentageAuto, Overflow, Point, Size};
use verve_dom::fxhash::FxHashSet;
use verve_dom::{Changes, Snapshot};

use super::{State, Step};
use crate::incremental::{inside_an_atom, prepare_restyles, same_but_style};
use crate::layout::write_box_laid;
use crate::measure::TextMeasurer;
use crate::place::Scrollers;
use crate::props::{BoxProps, Position};
use crate::tree::{BoxTree, TreeFeatures};

/// 返回页面的可滚动范围是否变化，供延迟绘制时同步约束当前偏移。
pub(super) fn refresh(
    state: &mut State,
    snapshot: &Snapshot,
    roots: &[usize],
    repositioned: bool,
    touched_svg: bool,
) -> bool {
    state.located = OnceLock::new();
    let same_page = !repositioned || state.scrollers.same_page(&state.tree, &state.laid);
    if !same_page {
        state.scrollers = Scrollers::of(&state.tree, &state.laid);
    }
    if !same_page
        || touched_svg
        || state.snapshot_offsets != snapshot.scroll_offsets
        || !crate::engine_paint::translation::try_place(state, roots)
    {
        state.placed_fresh = false;
        state.painted_stale = true;
    }
    !same_page
}

/// 所有判断都在写入前完成。包含块、基线或滚动区域不能独立求出时留给常规布局。
pub(super) struct Moves {
    patches: Vec<(usize, Rc<BoxProps>)>,
    locations: Vec<(usize, Point<f32>)>,
    ancestors: Vec<(usize, Size<f32>)>,
    descendants: Vec<usize>,
}

impl Moves {
    pub(super) fn prepare(
        state: &State,
        snapshot: &Snapshot,
        changes: &Changes,
        step: &Step,
        measurer: &dyn TextMeasurer,
    ) -> Option<Self> {
        let mut combined;
        let indices = match step {
            Step::Holders(indices) => indices,
            Step::Patch {
                looks,
                holders,
                restyles,
            } if looks.is_empty() => {
                if holders.is_empty() {
                    restyles
                } else {
                    combined = holders.clone();
                    combined.extend_from_slice(restyles);
                    combined.sort_unstable();
                    combined.dedup();
                    &combined
                }
            }
            _ => return None,
        };
        let old = &state.snapshot;
        let tree = &state.tree;
        let parent = tree.boxes[*indices.first()?].parent();
        if changes.restyled_all
            || changes.restyled.len() < indices.len()
            || !changes.removed.is_empty()
            || tree
                .features
                .has(TreeFeatures::ANCHOR | TreeFeatures::OVERFLOW_CLIP_EDGE)
            || !(Arc::ptr_eq(&old.pseudo, &snapshot.pseudo)
                || old.pseudo.is_empty() && snapshot.pseudo.is_empty())
            || !indices.iter().all(|&i| {
                let node = &tree.boxes[i];
                node.parent() == parent && movable(tree, i)
            })
            || !changes
                .nodes
                .iter()
                .all(|&n| same_but_style(old, snapshot, n))
            || !only_positions(old, snapshot, tree, changes, indices)
        {
            return None;
        }
        let patches = prepare_restyles(snapshot, tree, measurer, indices, None)?;
        let mut locations = Vec::with_capacity(patches.len());
        let mut descendants = Vec::with_capacity(patches.len());
        for (index, props) in &patches {
            let index = *index;
            let node = &tree.boxes[index];
            let current = tree.taffy.style(node.taffy).ok()?;
            let mut expected = current.clone();
            expected.inset = props.style().inset;
            if expected != *props.style() || props.has_calcs() || current.inset == expected.inset {
                return None;
            }
            let layout = tree.taffy.layout(node.taffy).ok()?;
            let location = new_location(tree, index, current, &expected, layout)?;
            let margins =
                node.props.position == Position::Relative && location.y != layout.location.y;
            append_subtree(tree, index, margins, &mut descendants)?;
            locations.push((index, location));
        }
        Some(Self {
            ancestors: content_changes(tree, &locations)?,
            patches,
            locations,
            descendants,
        })
    }

    pub(super) fn install(self, state: &mut State) -> Vec<(usize, Rc<BoxProps>)> {
        let tree = &mut state.tree;
        for ((index, props), (_, location)) in self.patches.iter().zip(self.locations) {
            let node = tree.boxes[*index].taffy;
            tree.taffy
                .install_position(node, Rc::clone(props.style_rc()));
            tree.taffy.set_layout_location(node, location);
        }
        for (index, size) in self.ancestors {
            tree.taffy.set_content_size(tree.boxes[index].taffy, size);
            write_box_laid(tree, &mut state.laid, index);
        }
        for index in self.descendants {
            write_box_laid(tree, &mut state.laid, index);
        }
        state.lines.take();
        self.patches
    }
}

fn movable(tree: &BoxTree, index: usize) -> bool {
    let node = &tree.boxes[index];
    matches!(
        node.props.position,
        Position::Absolute | Position::Fixed | Position::Relative
    ) && !node.anonymous
        && !node.props.draws_itself
        && Some(index) != tree.html
        && Some(index) != tree.body
        && node.ghost().is_none()
        && !node.props.has_calcs()
        && !node.props.has_cis_auto()
        && !node.props.float
        && !node.props.top_layer
        && !inside_an_atom(tree, index)
}

/// 坐标可以由同一祖先的行内变量驱动。其余节点只允许更新 CSSOM 的变量表。
fn only_positions(
    old: &Snapshot,
    new: &Snapshot,
    tree: &BoxTree,
    changes: &Changes,
    indices: &[usize],
) -> bool {
    let mut found = 0;
    for &id in &changes.restyled {
        let Some((before, after)) = old.node_style(id).zip(new.node_style(id)) else {
            return false;
        };
        let moving = tree
            .box_of(id)
            .is_some_and(|i| indices.binary_search(&i).is_ok());
        if !before.for_each_plain_diff(after, |p| {
            moving && matches!(p, "top" | "right" | "bottom" | "left")
        }) {
            return false;
        }
        found += usize::from(moving);
    }
    found == indices.len()
}

/// 同批根盒互为兄弟，各自的后代不会相交。脱离该子树的固定后代不能跟着移动。
fn append_subtree(
    tree: &BoxTree,
    index: usize,
    check_margins: bool,
    descendants: &mut Vec<usize>,
) -> Option<()> {
    let mut at = descendants.len();
    descendants.push(index);
    while at < descendants.len() {
        let parent = descendants[at];
        for &child in tree.children(parent) {
            let child = child as usize;
            if tree.boxes[child].parent() != Some(parent) || tree.boxes[child].ghost().is_some() {
                return None;
            }
            if check_margins {
                // 折叠的后代垂直外边距也可能参与流内起点计算。
                let margin = tree.taffy.layout(tree.boxes[child].taffy).ok()?.margin;
                if margin.top != 0. || margin.bottom != 0. {
                    return None;
                }
            }
            descendants.push(child);
        }
        at += 1;
    }
    Some(())
}

fn pixels(value: LengthPercentageAuto) -> Option<f32> {
    let raw = value.into_raw();
    (raw.tag() == taffy::CompactLength::LENGTH_TAG)
        .then(|| raw.value())
        .filter(|v| v.is_finite())
}

fn offset(start: LengthPercentageAuto, end: LengthPercentageAuto) -> Option<f32> {
    match (start.is_auto(), end.is_auto()) {
        (true, true) => Some(0.),
        (false, true) => pixels(start),
        (true, false) => Some(-pixels(end)?),
        _ => None,
    }
}

fn ordinary_block(style: &taffy::Style, layout: &Layout) -> bool {
    matches!(style.display, Display::Block | Display::FlowRoot)
        && !style.writing_mode.is_vertical()
        && style.direction == Direction::Ltr
        && !style.overflow.x.is_scroll_container()
        && !style.overflow.y.is_scroll_container()
        && layout.scrollbar_size == Size::ZERO
}

// 与 Taffy ContentExtent::add 的横排、正向、无滚动条分支相同。子项的内容
// 只有在该轴允许溢出时才传到父盒；缩回时同样需要比较兄弟的最远边。
fn reach(border: taffy::Rect<f32>, layout: &Layout, overflow: Point<Overflow>) -> Size<f32> {
    let far = |size: f32, content: f32, mode| {
        if mode == Overflow::Visible {
            size.max(content)
        } else {
            size
        }
    };
    let width = far(layout.size.width, layout.content_size.width, overflow.x);
    let height = far(layout.size.height, layout.content_size.height, overflow.y);
    if width <= 0. || height <= 0. {
        return Size::ZERO;
    }
    Size {
        width: (layout.location.x - border.left + width).max(0.),
        height: (layout.location.y - border.top + height).max(0.),
    }
}

/// 新位置没有超出原范围，且没有收回决定原范围的边时，不必访问任何兄弟。
fn may_change_extent(previous: Size<f32>, next: Size<f32>, size: Size<f32>) -> bool {
    let changed = |old: f32, new: f32, end: f32| new > end || old >= end && new < old;
    changed(previous.width, next.width, size.width)
        || changed(previous.height, next.height, size.height)
}

fn union(a: Size<f32>, b: Size<f32>) -> Size<f32> {
    Size {
        width: a.width.max(b.width),
        height: a.height.max(b.height),
    }
}

/// 用同一帧内所有兄弟的新坐标求联合边界，避免两个盒子同时收回最远边时
/// 错误地用另一个盒子的旧位置撑住范围。只有边界可能变化才遍历其余兄弟。
fn content_extent(
    tree: &BoxTree,
    parent: usize,
    layout: &Layout,
    child: usize,
    moved: &Layout,
    peers: &[(usize, Point<f32>)],
) -> Option<Size<f32>> {
    let target = tree.boxes[child].taffy;
    let old = tree.taffy.layout(target).ok()?;
    let overflow = tree.taffy.style(target).ok()?.overflow;
    let mut previous = reach(layout.border, old, overflow);
    let mut next = reach(layout.border, moved, overflow);
    for &(index, location) in peers {
        let id = tree.boxes[index].taffy;
        let mut other = *tree.taffy.layout(id).ok()?;
        let overflow = tree.taffy.style(id).ok()?.overflow;
        previous = union(previous, reach(layout.border, &other, overflow));
        other.location = location;
        next = union(next, reach(layout.border, &other, overflow));
    }
    if !may_change_extent(previous, next, layout.content_size) {
        return Some(layout.content_size);
    }
    let excluded: FxHashSet<_> = peers.iter().map(|&(i, _)| tree.boxes[i].taffy).collect();
    let mut others = Size::ZERO;
    for sibling in tree.taffy.iter_children(tree.boxes[parent].taffy).ok()? {
        if sibling != target && !excluded.contains(&sibling) {
            let edge = reach(
                layout.border,
                tree.taffy.layout(sibling).ok()?,
                tree.taffy.style(sibling).ok()?.overflow,
            );
            others = union(others, edge);
        }
    }
    (union(others, previous) == layout.content_size).then(|| union(others, next))
}

fn content_changes(
    tree: &BoxTree,
    locations: &[(usize, Point<f32>)],
) -> Option<Vec<(usize, Size<f32>)>> {
    let (&(mut child, location), mut peers) = locations.split_first()?;
    let mut moved = *tree.taffy.layout(tree.boxes[child].taffy).ok()?;
    moved.location = location;
    let mut changes = Vec::new();
    let relative = locations
        .iter()
        .any(|&(i, _)| tree.boxes[i].props.position == Position::Relative);
    while let Some(parent) = tree.boxes[child].parent() {
        let node = &tree.boxes[parent];
        let style = tree.taffy.style(node.taffy).ok()?;
        let mut layout = *tree.taffy.layout(node.taffy).ok()?;
        if !ordinary_block(style, &layout)
            || node.atomic
            || node.props.rendered_legend
            || node.props.multicol().is_some()
            || !tree.hoisted_parents.is_empty()
        {
            return None;
        }
        let size = content_extent(tree, parent, &layout, child, &moved, peers)?;
        if size != layout.content_size {
            layout.content_size = size;
            changes.push((parent, size));
        } else if !relative {
            break;
        }
        // 相对定位会影响祖先基线，需要一路检查到根元素。
        peers = &[];
        child = parent;
        moved = layout;
    }
    Some(changes)
}

// 与 Taffy block 的绝对定位表达式保持相同的浮点顺序，往返不累积误差。
fn absolute_axis(
    before: [LengthPercentageAuto; 2],
    after: [LengthPercentageAuto; 2],
    current: f32,
    room: f32,
    size: f32,
    [near, far]: [f32; 2],
    border: f32,
) -> Option<f32> {
    if before == after {
        return Some(current);
    }
    if !room.is_finite() || room < 0. {
        return None;
    }
    // Taffy 使用包含块的 padding box，百分数已经以比例存储。
    let length = |v: LengthPercentageAuto| {
        let raw = v.into_raw();
        match raw.tag() {
            taffy::CompactLength::PERCENT_TAG => Some(room * raw.value()),
            _ => pixels(v),
        }
    };
    let place = |[start, end]: [LengthPercentageAuto; 2]| {
        let from = if end.is_auto() {
            length(start)?
        } else if start.is_auto() {
            room - (near + size + far) - length(end)?
        } else {
            return None;
        };
        Some(from + near + border)
    };
    if place(before)? != current {
        return None;
    }
    place(after).filter(|v| v.is_finite())
}

/// 不能简单用 location - old 还原静态坐标。较大的旧偏移可能已舍掉低位。
fn relative_axis(
    current: f32,
    old: f32,
    new: f32,
    origin: impl FnOnce() -> Option<f32>,
) -> Option<f32> {
    if old == new {
        return Some(current);
    }
    let base = if old == 0. { current } else { origin()? };
    let result = base + new;
    (base + old == current && result.is_finite()).then_some(result)
}

fn relative_location(
    tree: &BoxTree,
    index: usize,
    parent: &Layout,
    layout: &Layout,
    a: taffy::Rect<LengthPercentageAuto>,
    b: taffy::Rect<LengthPercentageAuto>,
) -> Option<Point<f32>> {
    let x = relative_axis(
        layout.location.x,
        offset(a.left, a.right)?,
        offset(b.left, b.right)?,
        || Some(parent.border.left + parent.padding.left),
    )?;
    let y = relative_axis(
        layout.location.y,
        offset(a.top, a.bottom)?,
        offset(b.top, b.bottom)?,
        || {
            // 后续流内块的 y 还要考虑前面兄弟的高度与折叠外边距。
            let first = *tree.children(tree.boxes[index].parent()?).first()?;
            (first as usize == index && layout.margin.top == 0.)
                .then_some(parent.border.top + parent.padding.top)
        },
    )?;
    Some(Point { x, y })
}

fn new_location(
    tree: &BoxTree,
    index: usize,
    old: &taffy::Style,
    new: &taffy::Style,
    layout: &Layout,
) -> Option<Point<f32>> {
    let node = &tree.boxes[index];
    let parent = node.parent().map_or(tree.root, |p| tree.boxes[p].taffy);
    let parent_layout = tree.taffy.layout(parent).ok()?;
    let parent_style = tree.taffy.style(parent).ok()?;
    if !ordinary_block(parent_style, parent_layout) || new.writing_mode.is_vertical() {
        return None;
    }
    let (a, b) = (old.inset, new.inset);
    match node.props.position {
        Position::Absolute | Position::Fixed => {
            let definite = |size: taffy::Dimension, parent: taffy::Dimension| {
                let raw = size.into_raw();
                raw.value().is_finite()
                    && raw.value() >= 0.
                    && (raw.tag() == taffy::CompactLength::LENGTH_TAG
                        || (raw.tag() == taffy::CompactLength::PERCENT_TAG
                            && parent.into_raw().tag() == taffy::CompactLength::LENGTH_TAG))
            };
            if !definite(new.size.width, parent_style.size.width)
                || !definite(new.size.height, parent_style.size.height)
            {
                return None;
            }
            let (border, margin) = (parent_layout.border, layout.margin);
            let area = parent_layout.size - border.sum_axes();
            Some(Point {
                x: absolute_axis(
                    [a.left, a.right],
                    [b.left, b.right],
                    layout.location.x,
                    area.width,
                    layout.size.width,
                    [margin.left, margin.right],
                    border.left,
                )?,
                y: absolute_axis(
                    [a.top, a.bottom],
                    [b.top, b.bottom],
                    layout.location.y,
                    area.height,
                    layout.size.height,
                    [margin.top, margin.bottom],
                    border.top,
                )?,
            })
        }
        Position::Relative => {
            // 行内基线可能影响 flex/grid 对齐。只有普通块流里的单侧位移可独立处理。
            if tree.floats
                || old.justify_self.is_some()
                || parent_style.align_content.is_some()
                || parent_style.justify_items.is_some()
                || parent_style.text_align != taffy::TextAlign::Auto
                || layout.margin.left != 0.
            {
                return None;
            }
            relative_location(tree, index, parent_layout, layout, a, b)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use taffy::style_helpers::{auto, length, percent};

    #[test]
    fn position_relative_preserves_subpixels_after_a_large_offset() {
        let old = 65536_f32;
        let base = 0.001_f32;
        let current = old + base;
        assert_eq!(current - old, 0.);
        assert_eq!(relative_axis(current, old, 0., || Some(base)), Some(base));
        assert_eq!(relative_axis(current, old, 0., || None), None);
        assert_eq!(relative_axis(base, 0., 1.25, || None), Some(base + 1.25));
    }

    #[test]
    fn position_offsets_are_signed_and_reject_unresolved_axes() {
        assert_eq!(offset(length(14.25), auto()), Some(14.25));
        assert_eq!(offset(auto(), length(1.5)), Some(-1.5));
        assert_eq!(offset(auto(), auto()), Some(0.));
        assert_eq!(offset(length(0.), length(0.)), None);
        assert_eq!(offset(percent(0.5), auto()), None);
    }

    #[test]
    fn position_content_reach_accounts_for_clip_border_and_empty_boxes() {
        let mut layout = Layout::new();
        layout.location = Point { x: 13., y: 25. };
        layout.size = Size {
            width: 20.,
            height: 40.,
        };
        layout.content_size = Size {
            width: 90.,
            height: 100.,
        };
        let border = taffy::Rect {
            left: 3.,
            top: 5.,
            ..taffy::Rect::ZERO
        };
        let overflow = Point {
            x: Overflow::Visible,
            y: Overflow::Clip,
        };
        assert_eq!(
            reach(border, &layout, overflow),
            Size {
                width: 100.,
                height: 60.
            }
        );
        layout.size.height = 0.;
        assert_eq!(reach(border, &layout, overflow), Size::ZERO);
    }

    #[test]
    fn position_rechecks_only_new_or_retreating_extremes() {
        let size = |width| Size { width, height: 12. };
        let extent = size(60.);
        assert!(!may_change_extent(size(10.), size(40.), extent));
        assert!(!may_change_extent(size(10.), extent, extent));
        assert!(may_change_extent(size(10.), size(70.), extent));
        assert!(may_change_extent(extent, size(40.), extent));
    }

    #[test]
    fn position_far_edge_round_trip_uses_the_original_containing_block() {
        let near = [length(16.25), auto()];
        let far = [auto(), length(20.5)];
        let place = |a, b, x| absolute_axis(a, b, x, 240., 80., [3., 5.], 2.);
        assert_eq!(place(near, far, 21.25), Some(136.5));
        assert_eq!(place(far, near, 136.5), Some(21.25));
        assert_eq!(place(far, near, 137.), None);
    }
}
