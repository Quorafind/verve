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
mod ifc;
mod lines;
pub(crate) mod vertical;

pub(crate) mod breaks;
pub(crate) mod query;
pub(crate) mod space;
pub(crate) mod style;

use std::ops::Range;
use std::sync::Arc;

use verve_dom::{NodeId, Rect};

pub(crate) use collect::{Collector, Plan, has_content};
pub(crate) use ifc::{Atom, Ifc, Parts, RoomFit};
pub use style::{DecorationStyle, SpanPaint, TextDecoration, TextPaint, TextShadow};

use crate::marker::Bullet;
use crate::measure::{FontKey, Glyphs};

/// The lines of one inline formatting context. Every position is in CSS pixels from the top left
/// of the block's content box.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineLayout {
    pub lines: Vec<LineBox>,
    /// The height of the lines together: the content height of the block.
    pub height: f32,
    /// The distance from the top to the baseline of the first line, and of the last.
    pub first_baseline: f32,
    pub last_baseline: f32,
    /// How far the widest line reaches from the left edge, overhanging text included.
    pub width: f32,
}

/// One line.
#[derive(Clone, Debug, PartialEq)]
pub struct LineBox {
    /// The line box: as wide as the block's content and as high as the line.
    pub rect: Rect,
    /// The baseline's distance from the top of the block's content.
    pub baseline: f32,
    pub fragments: Vec<Fragment>,
    /// One border box for each inline element that has content on this line, outermost first.
    pub spans: Vec<SpanBox>,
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

/// Text on one line, in one font and style.
#[derive(Clone, Debug, PartialEq)]
pub struct TextFragment {
    /// The text node; for generated text the element it belongs to (the ellipsis, a control's
    /// value) or, for what a `::before` or `::after` makes, the id of that box (see
    /// `verve_dom::dom::pseudo_node`), whose style is the text's own and whose source is the
    /// element the pointer is over.
    pub node: NodeId,
    /// The bytes of the text node's text this covers (empty for generated text).
    pub range: Range<usize>,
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
    /// Where a caret can stand: the byte of the text node and the x from the fragment's left edge,
    /// each character in turn, then the end.
    pub stops: Stops,
    pub generated: bool,
    /// The text cannot be selected.
    pub select_none: bool,
    /// The bullet of an `inside` list marker, to be drawn where the fragment is: it has no glyphs.
    pub bullet: Option<Bullet>,
}

/// A caret position in a text fragment.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Stop {
    pub byte: u32,
    pub x: f32,
}

/// Where a caret can stand along a run of text: at each character boundary, its x along the run
/// (letter and word spacing added) and the byte of the text node it stands before. One more than
/// there are characters.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Carets {
    pub x: Vec<f32>,
    pub bytes: Vec<u32>,
}

/// The caret positions of a fragment: the part of its text's [`Carets`] that the fragment holds,
/// read from the fragment's left edge. Shared with the text instead of copied for each line.
#[derive(Clone, Debug)]
pub struct Stops {
    carets: Arc<Carets>,
    from: u32,
    to: u32,
    /// Added to each x.
    dx: f32,
}

impl Stops {
    /// The boundaries `range` of `carets`, moved by `dx`.
    pub(crate) fn part(carets: &Arc<Carets>, range: Range<usize>, dx: f32) -> Self {
        Self {
            carets: Arc::clone(carets),
            from: range.start as u32,
            to: range.end as u32,
            dx,
        }
    }

    pub fn len(&self) -> usize {
        (self.to - self.from) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.to == self.from
    }

    pub fn get(&self, at: usize) -> Option<Stop> {
        let index = self.from as usize + at;
        (index < self.to as usize).then(|| Stop {
            byte: self.carets.bytes[index],
            x: self.carets.x[index] + self.dx,
        })
    }

    pub fn first(&self) -> Option<Stop> {
        self.get(0)
    }

    pub fn last(&self) -> Option<Stop> {
        self.len().checked_sub(1).and_then(|at| self.get(at))
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = Stop> + ExactSizeIterator + '_ {
        (0..self.len()).map(|at| {
            let index = self.from as usize + at;
            Stop {
                byte: self.carets.bytes[index],
                x: self.carets.x[index] + self.dx,
            }
        })
    }
}

impl FromIterator<Stop> for Stops {
    fn from_iter<I: IntoIterator<Item = Stop>>(stops: I) -> Self {
        let (x, bytes) = stops.into_iter().map(|stop| (stop.x, stop.byte)).unzip();
        let carets = Arc::new(Carets { x, bytes });
        let to = carets.x.len() as u32;
        Self {
            carets,
            from: 0,
            to,
            dx: 0.,
        }
    }
}

/// The same stops: by pointer first, as the lines are compared with the ones before them.
impl PartialEq for Stops {
    fn eq(&self, other: &Self) -> bool {
        let same = Arc::ptr_eq(&self.carets, &other.carets)
            && (self.from, self.to) == (other.from, other.to)
            && self.dx.to_bits() == other.dx.to_bits();
        same || (self.len() == other.len() && self.iter().eq(other.iter()))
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
