//! Where a line's own directions point on the page (CSS Writing Modes 4 §6).
//!
//! Every line is laid out as if it ran across the page: `x` is how far along the line something
//! is and `y` how far from the first line, towards the last. In a vertical writing mode both are
//! turned to the sides of the page they stand for, here.

use taffy::WritingMode;
use verve_dom::Rect;

/// How the lines of a block lie in its content box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LineAxes {
    pub mode: WritingMode,
    /// The content box on the page: how wide it is and how high.
    pub room: [f32; 2],
}

impl LineAxes {
    /// A rectangle in the block's lines as one from the top left of its content box.
    pub(crate) fn on_page(&self, rect: Rect) -> Rect {
        if !self.mode.is_vertical() {
            return rect;
        }
        let x = if self.mode.is_block_rtl() {
            self.room[0] - rect.y - rect.height
        } else {
            rect.y
        };
        let y = if self.mode == WritingMode::SidewaysLr {
            self.room[1] - rect.x - rect.width
        } else {
            rect.x
        };
        Rect::new(x, y, rect.height, rect.width)
    }
}

/// A width and a height as a length along the line and one across it, or the other way round.
pub(crate) fn along_and_across<T: Copy>(mode: WritingMode, size: [T; 2]) -> [T; 2] {
    if mode.is_vertical() {
        [size[1], size[0]]
    } else {
        size
    }
}

/// What is given for the `[top, right, bottom, left]` of a box as what its line has over it, at
/// its right, under it and at its left.
pub(crate) fn line_sides<T: Copy>(mode: WritingMode, sides: [T; 4]) -> [T; 4] {
    let turn = match mode {
        WritingMode::HorizontalTb => 0,
        // The foot of the letters is on the right and the line runs up the page.
        WritingMode::SidewaysLr => 3,
        _ => 1,
    };
    std::array::from_fn(|side| sides[(side + turn) % 4])
}

/// Whether the side a line has over it is towards the next line, not the one before: letters on
/// their side still have their foot on the left where the lines go from left to right.
pub(crate) fn is_flipped(mode: WritingMode) -> bool {
    matches!(mode, WritingMode::VerticalLr | WritingMode::TurnedLr)
}
