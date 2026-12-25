//! How far the content of a box can be scrolled to, and in which direction.

use crate::tree::BoxTree;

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

/// How far a box's content goes from the edges it scrolls away from, in its padding box. Taffy
/// says it of what is in the boxes below; the lines of an inline formatting context are the
/// box's own, and in a scroll container the end padding comes after them (CSS Overflow 3 §2.2).
pub(super) fn scroll_extent(tree: &BoxTree, index: usize, layout: &taffy::Layout) -> [f32; 2] {
    let node = &tree.boxes[index];
    let (b, p) = (layout.border, layout.padding);
    let back = scrolls_back(tree, index);
    let ends =
        |axis: usize, [near, far]: [f32; 2]| if back[axis] { [far, near] } else { [near, far] };
    let pads = [ends(0, [p.left, p.right]), ends(1, [p.top, p.bottom])];
    let reach = [
        layout.size.width - b.left - b.right,
        layout.size.height - b.top - b.bottom,
    ];
    // The one line of a field is scrolled by the field itself, which does not reveal its padding.
    let padded = node.props.is_scroll_container() && node.props.centre.is_none();
    let held = [layout.content_size.width, layout.content_size.height];
    let lines = tree.inline[index].as_ref().map(|lines| {
        crate::inline::axes::along_and_across(node.props.writing_mode, [lines.width, lines.height])
    });
    let is_taffy_leaf =
        tree.taffy.get_node_context(node.taffy).is_some() || tree.children(index).is_empty();
    let mut extent = [0.; 2];
    for axis in 0..2 {
        let [start, end] = pads[axis];
        let after = if padded { end } else { 0. };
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
