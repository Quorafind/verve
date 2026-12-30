//! How far the content of a box can be scrolled to, and in which direction.

use taffy::{Overflow, Point, Size, style_helpers::length};
use verve_dom::Rect;

use super::{Laid, counted_boxes, extent_of, read_into};
use crate::measure::TextMeasurer;
use crate::props::{ClassicScrollbar, Clip, Gutter, Position};
use crate::tree::{BoxTree, TreeFeatures};

pub(super) fn settle_scrollbars(tree: &mut BoxTree, measurer: &dyn TextMeasurer, laid: &mut Laid) {
    let mut candidates: Vec<_> = tree
        .boxes
        .iter()
        .enumerate()
        .filter_map(|(index, node)| {
            let scrollbar = node.props.extras.as_ref()?.classic_scrollbar?;
            let axis = usize::from(!node.props.writing_mode.is_vertical());
            let overflow = tree.scroll_overflow(index);
            let reserved = std::array::from_fn(|side| {
                overflow[side] == Clip::Scroll
                    || (scrollbar.gutter != Gutter::Auto
                        && side == axis
                        && overflow[side].is_scroll_container())
            });
            Some((index, scrollbar, overflow, reserved))
        })
        .collect();
    resize_viewport(tree, taffy::Rect::ZERO);
    for &(index, scrollbar, overflow, reserved) in &candidates {
        reserve(tree, index, scrollbar, overflow, reserved);
    }
    tree.compute(measurer);
    read_into(tree, laid);
    for _ in 0..2 {
        let mut changed = false;
        for (index, scrollbar, overflow, reserved) in &mut candidates {
            let (extent, client) = if Some(*index) == tree.html {
                (
                    extent_of(tree, laid, &counted_boxes(tree)),
                    [tree.viewport.0, tree.viewport.1],
                )
            } else {
                (laid.extent[*index], laid.client(*index))
            };
            let next = std::array::from_fn(|axis| {
                reserved[axis]
                    || (overflow[axis] == Clip::Auto && extent[axis] >= client[axis] + 0.5)
            });
            if next != *reserved {
                *reserved = next;
                reserve(tree, *index, *scrollbar, *overflow, next);
                changed = true;
            }
        }
        if !changed {
            break;
        }
        tree.invalidate_room_fits();
        tree.compute(measurer);
        read_into(tree, laid);
    }
}

pub(super) fn resize_viewport(tree: &mut BoxTree, gutter: taffy::Rect<f32>) {
    let (width, height) = tree.outer_viewport;
    tree.viewport_gutters = [gutter.top, gutter.right, gutter.bottom, gutter.left];
    let viewport = (
        (width - gutter.left - gutter.right).max(0.),
        (height - gutter.top - gutter.bottom).max(0.),
    );
    if tree.viewport == viewport {
        return;
    }
    tree.viewport = viewport;
    let mut style = tree.taffy.style(tree.root).expect("viewport style").clone();
    style.size = Size {
        width: length(viewport.0),
        height: length(viewport.1),
    };
    let _ = tree.taffy.set_style(tree.root, style);
}

fn reserve(
    tree: &mut BoxTree,
    index: usize,
    scrollbar: ClassicScrollbar,
    overflow: [Clip; 2],
    reserved: [bool; 2],
) {
    let thickness = scrollbar.thickness;
    let inline_axis = usize::from(!tree.boxes[index].props.writing_mode.is_vertical());
    let mut sides = scrollbar_sides(scrollbar_tracks_on_start(tree, index), reserved, thickness);
    if scrollbar.gutter == Gutter::BothEdges && reserved[inline_axis] {
        if inline_axis == 0 {
            sides.top = thickness;
            sides.bottom = thickness;
        } else {
            sides.left = thickness;
            sides.right = thickness;
        }
    }
    if Some(index) == tree.html {
        resize_viewport(tree, sides);
        return;
    }
    let key = tree.boxes[index].taffy;
    let Ok(style) = tree.taffy.style(key) else {
        return;
    };
    let gutter = Some(sides);
    let [x, y] = std::array::from_fn(|axis| {
        if reserved[axis] {
            Overflow::Scroll
        } else if overflow[axis] == Clip::Auto {
            Overflow::Hidden
        } else {
            crate::props::taffy_overflow(overflow[axis])
        }
    });
    let next = Point { x, y };
    if style.overflow != next
        || style.scrollbar_width != thickness
        || style.scrollbar_gutter != gutter
    {
        let mut style = style.clone();
        style.overflow = next;
        style.scrollbar_width = thickness;
        style.scrollbar_gutter = gutter;
        let _ = tree.taffy.set_style(key, style);
    }
}

pub(crate) fn scrollbar_tracks_on_start(tree: &BoxTree, index: usize) -> [bool; 2] {
    let Some(style) = tree.style_of(index) else {
        return [false; 2];
    };
    let mode = style.writing_mode;
    if mode.is_vertical() {
        [
            mode.physical_y_direction(style.direction) == taffy::Direction::Rtl,
            mode.is_block_rtl(),
        ]
    } else {
        [false, style.direction == taffy::Direction::Rtl]
    }
}

fn scrollbar_sides(
    [top, left]: [bool; 2],
    [horizontal, vertical]: [bool; 2],
    thickness: f32,
) -> taffy::Rect<f32> {
    taffy::Rect {
        top: if horizontal && top { thickness } else { 0. },
        right: if vertical && !left { thickness } else { 0. },
        bottom: if horizontal && !top { thickness } else { 0. },
        left: if vertical && left { thickness } else { 0. },
    }
}

pub(super) fn gutter_sides(tree: &BoxTree, index: usize, layout: &taffy::Layout) -> [f32; 4] {
    let size = layout.scrollbar_size;
    if size == Size::ZERO {
        return [0.; 4];
    }
    if let Some(gutter) = tree
        .taffy
        .style(tree.boxes[index].taffy)
        .ok()
        .and_then(|style| style.scrollbar_gutter)
    {
        return [gutter.top, gutter.right, gutter.bottom, gutter.left];
    }
    let [top, left] = scrollbar_tracks_on_start(tree, index);
    [
        if top { size.height } else { 0. },
        if left { 0. } else { size.width },
        if top { 0. } else { size.height },
        if left { size.width } else { 0. },
    ]
}

#[derive(Clone, Copy, Default)]
struct ChildOverflow {
    content: Option<Rect>,
    extended: Option<Rect>,
}

fn union_with(bounds: &mut Option<Rect>, rect: Rect) {
    if rect.width > 0. && rect.height > 0. {
        *bounds = Some(bounds.map_or(rect, |old| old.union(&rect)));
    }
}

/// 裁剪边缘只限制已有的后代溢出，不凭空扩大祖先的滚动范围。
pub(super) fn count_clip_overflow(tree: &BoxTree, laid: &mut Laid) {
    let mut children = vec![ChildOverflow::default(); tree.boxes.len()];
    for (index, node) in tree.boxes.iter().enumerate().rev() {
        let [x, y] = laid.origin[index];
        let [width, height] = laid.size[index];
        let border_box = Rect::new(x, y, width, height);
        let mut child = children[index];
        if let Some(lines) = &tree.inline[index] {
            let [top, _, _, left] = laid.around_lines(index);
            let [width, height] = crate::inline::axes::along_and_across(
                node.props.writing_mode,
                [lines.width, lines.height],
            );
            union_with(
                &mut child.content,
                Rect::new(x + left, y + top, width, height),
            );
        }
        if let Some(extended) = child.extended
            && node.props.is_scroll_container()
        {
            extend_scroll_range(tree, laid, index, extended);
        }
        let Some(parent) = node
            .parent()
            .filter(|_| node.props.position != Position::Fixed)
        else {
            continue;
        };
        let mut content = Some(border_box);
        let mut extended = None;
        if let Some(edge) = node.props.overflow_clip_edge() {
            let (clip, _) = edge.bounds(border_box, laid.border[index], laid.padding[index]);
            if let Some(shown) = child.content.and_then(|bounds| bounds.intersection(&clip)) {
                union_with(&mut content, shown);
                if let Some(bounds) = content.filter(|bounds| *bounds != border_box) {
                    laid.clip_overflow.insert(index as u32, bounds);
                    extended = Some(shown);
                }
            }
        } else if !node.props.clips() {
            if let Some(bounds) = child.content {
                union_with(&mut content, bounds);
            }
            extended = child.extended;
        }
        if let Some(bounds) = content {
            union_with(&mut children[parent].content, bounds);
        }
        if let Some(bounds) = extended {
            union_with(&mut children[parent].extended, bounds);
        }
    }
}

fn extend_scroll_range(tree: &BoxTree, laid: &mut Laid, index: usize, bounds: Rect) {
    let [x, y] = laid.origin[index];
    let [width, height] = laid.size[index];
    let [top, right, bottom, left] = laid.border[index];
    let [gutter_top, gutter_right, gutter_bottom, gutter_left] = laid.gutters(index);
    let back = scrolls_back(tree, index);
    let start = [
        if back[0] {
            x + width - right - gutter_right
        } else {
            x + left + gutter_left
        },
        if back[1] {
            y + height - bottom - gutter_bottom
        } else {
            y + top + gutter_top
        },
    ];
    let near = [bounds.x, bounds.y];
    let far = [bounds.x + bounds.width, bounds.y + bounds.height];
    let reach: [f32; 2] = std::array::from_fn(|axis| {
        if back[axis] {
            start[axis] - near[axis]
        } else {
            far[axis] - start[axis]
        }
    });
    if reach.into_iter().all(|side| side > 0.) {
        let client = laid.client(index);
        for axis in 0..2 {
            if reach[axis] >= client[axis] + 0.5 {
                laid.extent[index][axis] = laid.extent[index][axis].max(reach[axis]);
            }
        }
    }
}

/// On which axes box `index` scrolls towards the left or the top, its offsets going below zero:
/// those whose start edge is the right or the bottom one (CSSOM View §6).
pub(crate) fn scrolls_back(tree: &BoxTree, index: usize) -> [bool; 2] {
    let Some(style) = tree.style_of(index) else {
        return [false; 2];
    };
    match style.display {
        taffy::Display::Flex => {
            let is_wrap_reverse = style.flex_wrap == taffy::FlexWrap::WrapReverse;
            let reversed = taffy::flex_overflow_reversed_in(
                style.flex_direction,
                is_wrap_reverse,
                style.writing_mode,
                style.direction,
            );
            [reversed.x, reversed.y]
        }
        _ => [
            style.writing_mode.physical_x_direction(style.direction),
            style.writing_mode.physical_y_direction(style.direction),
        ]
        .map(|direction| direction == taffy::Direction::Rtl),
    }
}

/// 将最后一轮暂存在 extent 的内容尺寸原位转换为滚动范围，再合并后代的裁剪溢出。
pub(super) fn finish_extents(tree: &BoxTree, laid: &mut Laid) {
    let _span = crate::trace::span("layout", "scroll_extents");
    debug_assert!(!tree.features.has(TreeFeatures::CLASSIC_SCROLLBAR));
    for (index, held) in laid.extent.iter_mut().enumerate() {
        *held = scroll_extent(
            tree,
            index,
            laid.size[index],
            laid.border[index],
            laid.padding[index],
            *held,
            [0.; 2],
        );
    }
    if tree.features.has(TreeFeatures::OVERFLOW_CLIP_EDGE) {
        count_clip_overflow(tree, laid);
    }
}

/// How far a box's content goes from the edges it scrolls away from, in its padding box. Taffy
/// says it of what is in the boxes below; the lines of an inline formatting context are the
/// box's own, and in a scroll container the end padding comes after them (CSS Overflow 3 §2.2).
pub(super) fn scroll_extent(
    tree: &BoxTree,
    index: usize,
    [width, height]: [f32; 2],
    [bt, br, bb, bl]: [f32; 4],
    [pt, pr, pb, pl]: [f32; 4],
    held: [f32; 2],
    bars: [f32; 2],
) -> [f32; 2] {
    let node = &tree.boxes[index];
    let back = scrolls_back(tree, index);
    let ends =
        |axis: usize, [near, far]: [f32; 2]| if back[axis] { [far, near] } else { [near, far] };
    let pads = [ends(0, [pl, pr]), ends(1, [pt, pb])];
    let reach = [width - bl - br - bars[0], height - bt - bb - bars[1]];
    // 单行控件沿行内轴滚动到光标时，末端仍须留出内边距。居中方向保持原有裁剪。
    let padded = node.props.is_scroll_container();
    let inline_axis = usize::from(node.props.writing_mode.is_vertical());
    let lines = tree.inline[index].as_ref().map(|lines| {
        crate::inline::axes::along_and_across(node.props.writing_mode, [lines.width, lines.height])
    });
    let is_taffy_leaf =
        tree.taffy.get_node_context(node.taffy).is_some() || tree.children(index).is_empty();
    let mut extent = [0.; 2];
    for axis in 0..2 {
        let [start, end] = pads[axis];
        let after = if padded && (node.props.centre.is_none() || axis == inline_axis) {
            end
        } else {
            0.
        };
        // A control's own content size is how big it is made to look, not what is in it.
        let held = if node.props.draws_itself {
            0.
        } else if is_taffy_leaf {
            // A leaf's is all of its padding and what it was measured to be.
            held[axis] - end + after
        } else {
            held[axis]
        };
        let lines = lines.map_or(0., |lines| start + lines[axis] + after);
        let far = f32::max(held, lines);
        // Less than half a pixel past the padding box is no overflow: Chromium compares whole
        // pixels.
        extent[axis] = if far < reach[axis] + 0.5 {
            far.min(reach[axis])
        } else {
            far
        };
    }
    // An area with no width or no height is none: there is nothing to scroll to in it.
    if (0..2).any(|axis| extent[axis].max(reach[axis]) <= 0.) {
        return [0.; 2];
    }
    extent
}
