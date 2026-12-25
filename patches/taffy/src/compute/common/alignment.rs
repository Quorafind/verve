//! Generic CSS alignment code that is shared between both the Flexbox and CSS Grid algorithms.
use crate::geometry::Line;
use crate::style::{AlignContent, AlignContentKeyword, AlignItems, AlignItemsKeyword, AlignmentSafety};
use crate::util::sys::{f32_max, f32_min};

/// Resolve the `safe`/`unsafe` overflow-position fallback for a self-level alignment value
/// (used by `align-self` / `justify-self`-style sites and by absolutely-positioned items in
/// flex/grid). If the alignment subject overflows its alignment container and the requested
/// alignment is `safe`, fall back to logical `Start` per CSS Box Alignment
/// <https://www.w3.org/TR/css-align-3/#overflow-values>. Otherwise drop the safety modifier
/// and return the bare keyword.
#[inline]
pub(crate) fn resolve_self_alignment_safety(alignment: AlignItems, overflows: bool) -> AlignItemsKeyword {
    if matches!(alignment.safety, AlignmentSafety::Safe) && overflows {
        AlignItemsKeyword::Start
    } else {
        alignment.keyword
    }
}

/// Resolve any spec-defined fallbacks for the given [`AlignContent`] value, returning the
/// bare position keyword the alignment math should use.
///
/// In addition to the spec at <https://www.w3.org/TR/css-align-3/> this implementation follows
/// the resolution of <https://github.com/w3c/csswg-drafts/issues/10154>.
pub(crate) fn apply_alignment_fallback(
    free_space: f32,
    num_items: usize,
    alignment_mode: AlignContent,
) -> AlignContentKeyword {
    let mut keyword = alignment_mode.keyword;
    let mut is_safe = matches!(alignment_mode.safety, AlignmentSafety::Safe);

    // 1. If there is only a single item being aligned or the items overflow the container, the
    //    distributed alignment keywords (`stretch`, `space-*`) fall back to a positional keyword
    //    and gain implicit `safe` semantics so step 2 can flip them to `Start` on overflow.
    //    https://www.w3.org/TR/css-align-3/#distribution-values
    if num_items <= 1 || free_space <= 0.0 {
        (keyword, is_safe) = match keyword {
            // Not `safe`: lines that overflow a `wrap-reverse` container do so past its top.
            AlignContentKeyword::Stretch => (AlignContentKeyword::FlexStart, false),
            AlignContentKeyword::SpaceBetween => (AlignContentKeyword::FlexStart, true),
            AlignContentKeyword::SpaceAround | AlignContentKeyword::SpaceEvenly => (AlignContentKeyword::Center, true),
            other => (other, is_safe),
        };
    }

    // 2. Safe alignment falls back to `Start` whenever the alignment subject would overflow the
    //    alignment container.
    if free_space <= 0.0 && is_safe {
        keyword = AlignContentKeyword::Start;
    }

    keyword
}

/// How far down a block container starts what is in it, which leaves `free_space` over: all of it
/// is aligned as one thing (CSS Align 3 §5.1.1).
#[cfg(feature = "block_layout")]
pub fn block_content_offset(free_space: f32, align_content: AlignContent) -> f32 {
    let keyword = apply_alignment_fallback(free_space, 1, align_content);
    compute_alignment_offset(free_space, 1, 0.0, keyword, false, true)
}

/// Generic alignment function that is used:
///   - For both align-content and justify-content alignment
///   - For both the Flexbox and CSS Grid algorithms
///
/// CSS Grid does not apply gaps as part of alignment, so the gap parameter should
/// always be set to zero for CSS Grid.
pub(crate) fn compute_alignment_offset(
    free_space: f32,
    num_items: usize,
    gap: f32,
    alignment_mode: AlignContentKeyword,
    layout_is_flex_reversed: bool,
    is_first: bool,
) -> f32 {
    if is_first {
        match alignment_mode {
            AlignContentKeyword::Start => 0.0,
            AlignContentKeyword::FlexStart => {
                if layout_is_flex_reversed {
                    free_space
                } else {
                    0.0
                }
            }
            AlignContentKeyword::End => free_space,
            AlignContentKeyword::FlexEnd => {
                if layout_is_flex_reversed {
                    0.0
                } else {
                    free_space
                }
            }
            AlignContentKeyword::Center => free_space / 2.0,
            AlignContentKeyword::Stretch => 0.0,
            AlignContentKeyword::SpaceBetween => 0.0,
            AlignContentKeyword::SpaceAround => {
                if free_space >= 0.0 {
                    (free_space / num_items as f32) / 2.0
                } else {
                    free_space / 2.0
                }
            }
            AlignContentKeyword::SpaceEvenly => {
                if free_space >= 0.0 {
                    free_space / (num_items + 1) as f32
                } else {
                    free_space / 2.0
                }
            }
        }
    } else {
        let free_space = free_space.max(0.0);
        gap + match alignment_mode {
            AlignContentKeyword::Start
            | AlignContentKeyword::FlexStart
            | AlignContentKeyword::End
            | AlignContentKeyword::FlexEnd
            | AlignContentKeyword::Center
            | AlignContentKeyword::Stretch => 0.0,
            AlignContentKeyword::SpaceBetween => free_space / (num_items - 1) as f32,
            AlignContentKeyword::SpaceAround => free_space / num_items as f32,
            AlignContentKeyword::SpaceEvenly => free_space / (num_items + 1) as f32,
        }
    }
}

/// An axis of the containing block of an out-of-flow box.
#[cfg(any(feature = "block_layout", feature = "flexbox", feature = "grid"))]
#[derive(Clone, Copy, Debug)]
pub(crate) struct ContainingAxis {
    /// The axis starts at its far end
    pub is_reversed: bool,
    /// Boxes stack along the axis
    pub is_block_axis: bool,
    /// The containing block can be scrolled to what is past its end
    pub scrolls: bool,
}

/// Where an out-of-flow box of `size` that has both insets on an axis stands in its containing
/// block, which is `area` long there, and what its margins come to. `auto` margins take the room
/// that is left; without them it stands where its self-alignment says, and is kept inside the
/// containing block unless that is `safe` or `unsafe`, or inside what can be scrolled to.
/// <https://drafts.csswg.org/css-position-3/#abspos-layout>
#[cfg(any(feature = "block_layout", feature = "flexbox", feature = "grid"))]
pub(crate) fn place_out_of_flow(
    area: f32,
    inset: Line<f32>,
    margin: Line<Option<f32>>,
    size: f32,
    alignment: Option<AlignItems>,
    ContainingAxis { is_reversed, is_block_axis, scrolls }: ContainingAxis,
) -> (f32, Line<f32>) {
    let room = area - inset.start - inset.end;
    let free = room - size - margin.start.unwrap_or(0.0) - margin.end.unwrap_or(0.0);
    let filled = match (margin.start, margin.end) {
        (Some(start), Some(end)) => Line { start, end },
        (None, Some(end)) => Line { start: free, end },
        (Some(start), None) => Line { start, end: free },
        // Too long a box does not have equal margins along the lines: it overflows at their end.
        (None, None) if is_block_axis || free >= 0.0 => Line { start: free / 2.0, end: free / 2.0 },
        (None, None) if is_reversed => Line { start: free, end: 0.0 },
        (None, None) => Line { start: 0.0, end: free },
    };
    let outer = filled.start + size + filled.end;
    let free = room - outer;
    let to_start = if is_reversed { free } else { 0.0 };
    let Some(alignment) = alignment.filter(|_| margin.start.is_some() && margin.end.is_some()) else {
        return (inset.start + to_start + filled.start, filled);
    };

    let mut offset = inset.start
        + match resolve_self_alignment_safety(alignment, free < 0.0) {
            AlignItemsKeyword::Center => free / 2.0,
            AlignItemsKeyword::End
            | AlignItemsKeyword::FlexEnd
            | AlignItemsKeyword::SelfEnd
            | AlignItemsKeyword::LastBaseline => free - to_start,
            _ => to_start,
        };
    if matches!(alignment.safety, AlignmentSafety::Unsafe) {
        // The room between the insets is what it is kept in, or all of the containing block with
        // that when it is longer than the room.
        let [mut low, mut high] = [inset.start, area - inset.end];
        if free < 0.0 {
            (low, high) = (f32_min(low, 0.0), f32_max(high, area));
        }
        match (scrolls, is_reversed) {
            (true, false) => high = f32::INFINITY,
            (true, true) => low = f32::NEG_INFINITY,
            (false, _) => {}
        }
        offset = if is_reversed {
            f32_min(f32_max(offset, low), high - outer)
        } else {
            f32_max(f32_min(offset, high - outer), low)
        };
    }
    (offset + filled.start, filled)
}
