//! Inline layout: the text of a block, and the inline boxes in it, broken into lines.
//!
//! A block whose content is inline (text, `<span>`, `<br>`, `inline-block`, `<img>`) is an
//! *inline formatting context*. [`collect`] gathers its content into [`Ifc`] items (white space
//! collapsed, text shaped), `chunks` cuts it at the places a line may break, and `lines` fills
//! lines with the chunks, aligns them and puts each box at its height. The block's taffy node is a
//! leaf whose measure function is [`Ifc::measure`]; the lines at the width taffy settled on are
//! read afterwards for where everything is.

mod chunks;
mod collect;
mod finish;
mod floats;
mod ifc;
mod lines;
mod spacing_trim;
pub(crate) mod vertical;

pub(crate) mod axes;
pub(crate) mod breaks;
pub(crate) mod line_step;
pub(crate) mod query;
pub(crate) mod space;
pub(crate) mod style;

use std::ops::Range;
use std::sync::Arc;

use verve_dom::{NodeId, Rect};

pub(crate) use axes::{LineAxes, along_and_across};
pub(crate) use collect::{Collector, Plan, has_content};
pub(crate) use ifc::{Atom, Ifc, Parts, RoomFit};
pub use style::{DecorationStyle, SpanPaint, TextDecoration, TextPaint, TextShadow};

use crate::marker::Bullet;
use crate::measure::{FontKey, Glyphs};

/// The lines of one inline formatting context. Every position is in CSS pixels from the top left
/// of the block's content box (32 bytes).
#[derive(Clone, Debug, PartialEq)]
pub struct InlineLayout {
    pub lines: Box<[LineBox]>,
    /// The height of the lines together: the content height of the block.
    pub height: f32,
    /// The distance from the top to the baseline of the first line, and of the last.
    pub first_baseline: f32,
    pub last_baseline: f32,
    /// How far the widest line reaches from the left edge, overhanging text included.
    pub width: f32,
}

/// One line (56 bytes).
#[derive(Clone, Debug, PartialEq)]
pub struct LineBox {
    /// The line box: as wide as the block's content and as high as the line.
    pub rect: Rect,
    /// The baseline's distance from the top of the block's content.
    pub baseline: f32,
    pub fragments: Box<[Fragment]>,
    /// One border box for each inline element that has content on this line, outermost first.
    pub spans: Box<[SpanBox]>,
}

/// What a line holds.
#[derive(Clone, Debug, PartialEq)]
pub enum Fragment {
    Text(TextFragment),
    /// An `inline-block`, `<img>` or other atomic inline: its border box.
    Atomic {
        node: NodeId,
        rect: Rect,
    },
}

/// Cold per-fragment metadata allocated only when a fragment needs non-trivial mapping,
/// explicit caret stops (e.g. `text-align: justify`, ligatures, reordered glyphs), or a list
/// marker bullet.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FragmentExtras {
    /// The bullet of an `inside` list marker, to be drawn where the fragment is: it has no glyphs.
    pub bullet: Option<Bullet>,
    /// Relative-byte to signed-delta runs for fragments whose source byte offset shifts internally
    /// (collapsed spaces, expanded tabs, length-changing `text-transform`).
    pub byte_map: Option<Box<[(u32, i32)]>>,
    /// Explicit caret stops when they cannot be derived directly from `glyphs` + `range`.
    pub stops: Option<Box<[Stop]>>,
}

/// Text on one line, in one font and style.
#[derive(Clone, Debug, PartialEq)]
pub struct TextFragment {
    /// The text node; for generated text the element it belongs to (the ellipsis, a control's
    /// value) or, for what a `::before` or `::after` makes, the id of that box (see
    /// `verve_dom::dom::pseudo_node`), whose style is the text's own and whose source is the
    /// element the pointer is over.
    pub node: NodeId,
    /// The bytes of the text node (or generated value string) this covers; `0..0` for markers
    /// such as ellipses, trailing hyphens, and list bullets.
    pub range: Range<u32>,
    /// The font and size the text was shaped in.
    pub font: FontKey,
    pub size: f32,
    /// The shaped text. Glyph positions are from the fragment's left edge, letter spacing, word
    /// spacing and justification included; bytes from the fragment's first.
    pub glyphs: Glyphs,
    /// The left edge, from the left of the block's content.
    pub x: f32,
    pub width: f32,
    /// The baseline's distance from the top of the block's content.
    pub baseline: f32,
    pub paint: Arc<TextPaint>,
    pub(crate) sideways: bool,
    pub generated: bool,
    /// The text cannot be selected.
    pub select_none: bool,
    /// Synthesized layout marker (ellipsis, soft-hyphen dash, list bullet/strut) that does not
    /// map back to source characters.
    pub(crate) is_marker: bool,
    /// Cold metadata (`bullet`, non-linear `byte_map`, fallback `stops`); `None` for 99%+ of
    /// fragments.
    pub(crate) extra: Option<Box<FragmentExtras>>,
}

impl TextFragment {
    /// The bullet of an `inside` list marker, if this fragment is one.
    pub fn bullet(&self) -> Option<Bullet> {
        self.extra.as_deref().and_then(|e| e.bullet)
    }

    /// Whether this fragment is a synthesized marker (ellipsis, trailing hyphen, list bullet).
    pub(crate) fn is_marker(&self) -> bool {
        self.is_marker
    }

    /// Maps a glyph's fragment-relative processed byte to its source byte offset.
    fn map_byte(&self, rel_byte: u32) -> u32 {
        if let Some(runs) = self.extra.as_deref().and_then(|e| e.byte_map.as_deref()) {
            let idx = runs
                .partition_point(|&(start, _)| start <= rel_byte)
                .saturating_sub(1);
            rel_byte.wrapping_add_signed(runs[idx].1)
        } else {
            self.range.start.wrapping_add(rel_byte)
        }
    }

    /// Caret stops along this fragment: each character boundary in order, followed by the end.
    /// Computed on demand from `glyphs` without heap allocation for ordinary text.
    pub fn stops(&self) -> StopsIter<'_> {
        if let Some(stops) = self.extra.as_deref().and_then(|e| e.stops.as_deref()) {
            StopsIter::Slice(stops.iter())
        } else {
            StopsIter::FromGlyphs {
                fragment: self,
                lo: 0,
                hi: self.glyphs.len(),
                end_emitted: false,
            }
        }
    }

    /// The first caret stop of this fragment, in O(1).
    pub fn first_stop(&self) -> Option<Stop> {
        self.stops().next()
    }

    /// The last caret stop of this fragment, in O(1).
    pub fn last_stop(&self) -> Option<Stop> {
        self.stops().next_back()
    }

    /// Number of caret stops in this fragment.
    pub fn stops_len(&self) -> usize {
        if let Some(stops) = self.extra.as_deref().and_then(|e| e.stops.as_deref()) {
            stops.len()
        } else {
            self.stops().count()
        }
    }
}

/// A caret position in a text fragment.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Stop {
    pub byte: u32,
    pub x: f32,
}

/// Zero-allocation double-ended iterator over a [`TextFragment`]'s caret [`Stop`]s.
pub enum StopsIter<'a> {
    Slice(std::slice::Iter<'a, Stop>),
    FromGlyphs {
        fragment: &'a TextFragment,
        lo: usize,
        hi: usize,
        end_emitted: bool,
    },
}

impl Iterator for StopsIter<'_> {
    type Item = Stop;

    fn next(&mut self) -> Option<Stop> {
        match self {
            Self::Slice(iter) => iter.next().copied(),
            Self::FromGlyphs {
                fragment,
                lo,
                hi,
                end_emitted,
            } => {
                if *lo < *hi {
                    let byte = fragment.glyphs.byte_at(*lo);
                    let x = fragment.glyphs.x_at(*lo);
                    *lo += 1;
                    while *lo < *hi && fragment.glyphs.byte_at(*lo) == byte {
                        *lo += 1;
                    }
                    Some(Stop {
                        byte: fragment.map_byte(byte),
                        x,
                    })
                } else if !*end_emitted {
                    *end_emitted = true;
                    Some(Stop {
                        byte: fragment.range.end,
                        x: fragment.width,
                    })
                } else {
                    None
                }
            }
        }
    }
}

impl DoubleEndedIterator for StopsIter<'_> {
    fn next_back(&mut self) -> Option<Stop> {
        match self {
            Self::Slice(iter) => iter.next_back().copied(),
            Self::FromGlyphs {
                fragment,
                lo,
                hi,
                end_emitted,
            } => {
                if !*end_emitted {
                    *end_emitted = true;
                    return Some(Stop {
                        byte: fragment.range.end,
                        x: fragment.width,
                    });
                }
                if *lo < *hi {
                    let byte = fragment.glyphs.byte_at(*hi - 1);
                    let mut start = *hi - 1;
                    while start > *lo && fragment.glyphs.byte_at(start - 1) == byte {
                        start -= 1;
                    }
                    let x = fragment.glyphs.x_at(start);
                    *hi = start;
                    Some(Stop {
                        byte: fragment.map_byte(byte),
                        x,
                    })
                } else {
                    None
                }
            }
        }
    }
}

/// The border box of an inline element on one line.
#[derive(Clone, Debug, PartialEq)]
pub struct SpanBox {
    pub node: NodeId,
    pub rect: Rect,
    /// The line has the element's start (its left border and padding are drawn here).
    pub starts: bool,
    /// The line has the element's end.
    pub ends: bool,
    /// The element's own background and border, if it has any.
    pub paint: Option<Arc<SpanPaint>>,
}

#[cfg(test)]
mod size_tests {
    use super::*;

    #[test]
    fn inline_layout_types_stay_compact() {
        assert!(std::mem::size_of::<InlineLayout>() <= 32);
        assert!(std::mem::size_of::<LineBox>() <= 56);
        assert!(std::mem::size_of::<TextFragment>() <= 80);
        assert!(std::mem::size_of::<Fragment>() <= 80);
    }
}
