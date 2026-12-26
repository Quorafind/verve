//! Which boxes share a baseline, and where the baseline of each is, in either axis of the page
//! ([CSS Box Alignment 3 §9](https://www.w3.org/TR/css-align-3/#baseline-values)).
//!
//! Everything here is physical: a baseline is a distance from the left or the top edge of a box,
//! and a group of boxes that share one stands at the left/top or at the right/bottom edge of the
//! line or the track they are in.
use crate::geometry::AbsoluteAxis;
use crate::style::{AlignItemsKeyword, Direction, WritingMode};
use crate::util::sys::f32_max;

/// The boxes of a line or a track that stand on one baseline.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct BaselineGroup {
    /// Whether they are pushed to the right or the bottom edge rather than the left or the top.
    pub at_end: bool,
    /// Whether it is its last baseline each of them brings rather than its first.
    pub last: bool,
}

impl BaselineGroup {
    /// How far the baseline of a box of `size` is from the edge the group stands at.
    pub(crate) fn ascent(self, baseline: f32, size: f32) -> f32 {
        if self.at_end {
            size - baseline
        } else {
            baseline
        }
    }
}

/// The container that aligns boxes along `axis`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct BaselineContext {
    /// The axis the boxes are moved along.
    pub axis: AbsoluteAxis,
    /// The container's writing mode.
    pub writing_mode: WritingMode,
    /// Which way the container's lines run, when they run across the page.
    pub direction: Direction,
    /// Whether the axis runs backwards for the container only (`flex-wrap: wrap-reverse`).
    pub reversed: bool,
}

impl BaselineContext {
    /// The writing mode the baseline of a box in `child` is one of: its own, if its lines are
    /// at right angles to the axis, and one whose lines are when they are not.
    fn mode_of(&self, child: WritingMode) -> WritingMode {
        let vertical = self.axis == AbsoluteAxis::Horizontal;
        if child.is_vertical() == vertical {
            child
        } else if self.writing_mode.is_vertical() == vertical {
            self.writing_mode
        } else if !vertical {
            WritingMode::HorizontalTb
        } else if self.direction.is_rtl() {
            WritingMode::VerticalRl
        } else {
            WritingMode::VerticalLr
        }
    }

    /// The group a box in `child` is of when `align` asks for a baseline. First baselines are
    /// shared at the edge the lines of the box start from, last ones at the other.
    pub(crate) fn group(&self, align: AlignItemsKeyword, child: WritingMode) -> Option<BaselineGroup> {
        let last = match align {
            AlignItemsKeyword::Baseline => false,
            AlignItemsKeyword::LastBaseline => true,
            _ => return None,
        };
        Some(BaselineGroup { at_end: self.mode_of(child).is_block_rtl() ^ last ^ self.reversed, last })
    }

    /// 合成基线所在的物理边；居中基线不依附任何一边。
    pub(crate) fn synthesized_at_end(&self, child: WritingMode) -> Option<bool> {
        let vertical_axis = self.axis == AbsoluteAxis::Horizontal;
        if self.writing_mode.has_central_baseline()
            || (child.is_vertical() == vertical_axis && child.has_central_baseline())
        {
            return None;
        }
        Some(matches!(self.mode_of(child), WritingMode::HorizontalTb | WritingMode::SidewaysLr))
    }

    /// Where the baseline of a box of `size` in `child` is: its `own`, held to its border box if
    /// it `scrolls` ([csswg-drafts#7660](https://github.com/w3c/csswg-drafts/issues/7660)), or
    /// one made up from its edges when it has none.
    pub(crate) fn baseline(&self, child: WritingMode, own: Option<f32>, size: f32, scrolls: bool) -> f32 {
        match own {
            Some(own) if scrolls => f32_max(0.0, own.min(size)),
            Some(own) => own,
            None => match self.synthesized_at_end(child) {
                Some(true) => size,
                Some(false) => 0.0,
                None => size / 2.0,
            },
        }
    }
}
