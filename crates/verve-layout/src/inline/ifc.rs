//! The content of an inline formatting context, ready to be laid out at any width, and the
//! measure function taffy asks it for.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use taffy::{AvailableSpace, Size, WritingMode};
use verve_dom::NodeId;

use super::InlineLayout;
use super::axes;
use super::breaks::{Hyphens, OverflowWrap, WordBreak};
use super::chunks::{self, ChunkPool};
use super::space::{Processed, WhiteSpace};
use super::style::{
    Edges, SpanPaint, TextAlign, TextAlignLast, TextPaint, TextStyle, TextWrapStyle,
};
use super::vertical;
use super::{Fragment, FragmentExtras, LineBox, TextFragment};
use crate::marker::Bullet;
use crate::measure::{Glyphs, PlacedGlyph, ShapedRun, TextMeasurer};
use crate::props::BoxProps;
use crate::value::Dim;
use verve_dom::Rect;

/// One thing in the content, in document order (8 bytes).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Item {
    /// Index into [`Ifc::texts`].
    Text(u32),
    /// The start of the inline element with this index in [`Ifc::spans`].
    Open(u32),
    Close(u32),
    /// The atomic inline with this index in [`Ifc::atoms`].
    Atomic(u32),
    /// A forced line break: `<br>`, or a newline where white space is kept.
    Break,
    /// `<wbr>`: a line may break here.
    WordBreak,
}

/// Cold per-[`TextItem`] data, allocated only when a text item is a list bullet, has non-zero
/// `letter-spacing` / `word-spacing`, or has reordered (e.g. RTL) glyphs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextItemExtras {
    /// The bullet of an `inside` list marker, which is no glyphs: the painter draws it.
    pub bullet: Option<Bullet>,
    /// The indices of `run.glyphs`, ordered by the byte they start, when the run does not have
    /// them in that order already.
    pub order: Box<[u32]>,
    /// Precomputed `(processed_byte, x)` for each character boundary plus the end; populated only
    /// when spacing is non-zero or `order` is non-empty.
    pub custom_x: Box<[(u32, f32)]>,
    /// What letter and word spacing added before each boundary (aligned with `custom_x`); empty
    /// when there is no letter or word spacing.
    pub shifts: Box<[f32]>,
}

/// Text of one element, processed and shaped.
#[derive(Clone, Debug)]
pub(crate) struct TextItem {
    /// The text node; for generated text, the element it belongs to.
    pub node: NodeId,
    /// The innermost inline element the text is in.
    pub span: Option<u32>,
    pub style: Arc<TextStyle>,
    pub paint: Arc<TextPaint>,
    pub processed: Processed,
    /// The shaped text, as the measurer made it: positions without letter and word spacing.
    pub run: Arc<ShapedRun>,
    /// Where the text ends in the text node: the byte after the last character's, which is a
    /// preserved newline's when one follows, and the end of the node's text otherwise.
    pub source_len: u32,
    pub generated: bool,
    /// True when `processed.text` is ASCII, no spacing/reordering applies, and glyph `i` has
    /// `byte == i` for every byte — enabling O(1) caret lookup directly in `run.glyphs`.
    pub ascii_direct: bool,
    /// 强拆长词时可从头查找首个超宽点。字节有序并不保证字形坐标有序。
    pub monotone_ascii_wrap: bool,
    /// Cold metadata (`bullet`, `order`, `custom_x`, `shifts`); `None` for ordinary text.
    pub extra: Option<Box<TextItemExtras>>,
}

impl TextItem {
    /// Constructs a [`TextItem`], allocating cold extras only when spacing, glyph reordering, or a
    /// list bullet is present.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        node: NodeId,
        generated: bool,
        bullet: Option<Bullet>,
        span: Option<u32>,
        style: Arc<TextStyle>,
        paint: Arc<TextPaint>,
        processed: Processed,
        run: Arc<ShapedRun>,
        source_len: u32,
    ) -> Self {
        let order = glyph_order(&run);
        let has_spacing = style.letter_spacing != 0. || style.word_spacing != 0.;
        let (custom_x, shifts) = if has_spacing || !order.is_empty() {
            stops_of(
                &run,
                &processed.text,
                style.letter_spacing,
                style.word_spacing,
            )
        } else {
            (Box::default(), Box::default())
        };
        let ascii_direct = custom_x.is_empty()
            && processed.text.is_ascii()
            && run.glyphs.len() == processed.text.len()
            && (0..run.glyphs.len()).all(|i| run.glyphs.byte_at(i) as usize == i);
        // 只检查允许强拆的普通文本。断点范围不含串尾，故无需比较 run.width。
        let monotone_ascii_wrap =
            ascii_direct && style.white_space.wraps() && style.overflow_wrap.breaks_words() && {
                let mut prev = f32::NEG_INFINITY;
                (0..run.glyphs.len()).all(|i| {
                    let x = run.glyphs.x_at(i);
                    let valid = x.is_finite() && x >= prev;
                    prev = x;
                    valid
                })
            };
        let extra = (bullet.is_some() || !order.is_empty() || !custom_x.is_empty()).then(|| {
            Box::new(TextItemExtras {
                bullet,
                order,
                custom_x,
                shifts,
            })
        });
        Self {
            node,
            span,
            style,
            paint,
            processed,
            run,
            source_len,
            generated,
            ascii_direct,
            monotone_ascii_wrap,
            extra,
        }
    }

    pub(crate) fn bullet(&self) -> Option<Bullet> {
        self.extra.as_deref().and_then(|e| e.bullet)
    }

    pub(crate) fn has_shifts(&self) -> bool {
        self.extra.as_deref().is_some_and(|e| !e.shifts.is_empty())
    }

    pub(crate) fn has_order(&self) -> bool {
        self.extra.as_deref().is_some_and(|e| !e.order.is_empty())
    }

    /// The x of the character boundary at processed UTF-8 byte `byte` (including `text.len()`).
    pub(crate) fn x_at_byte(&self, byte: usize) -> f32 {
        if self.ascii_direct {
            let glyphs = &self.run.glyphs;
            return if byte < glyphs.len() {
                glyphs.x_at(byte)
            } else {
                self.run.width
            };
        }
        if let Some(extra) = self.extra.as_deref()
            && !extra.custom_x.is_empty()
        {
            let b = byte as u32;
            let idx = extra.custom_x.partition_point(|&(p, _)| p < b);
            return extra
                .custom_x
                .get(idx)
                .or_else(|| extra.custom_x.last())
                .map_or(self.run.width, |&(_, x)| x);
        }
        x_at_ordered_glyphs(&self.processed.text, &self.run, byte)
    }

    /// The width of processed UTF-8 bytes `a..b`.
    pub(crate) fn width(&self, a: usize, b: usize) -> f32 {
        self.x_at_byte(b) - self.x_at_byte(a)
    }

    /// Character starting at processed UTF-8 byte `byte`.
    pub(crate) fn ch_at(&self, byte: usize) -> char {
        self.processed.text[byte..].chars().next().unwrap_or(' ')
    }

    /// Next UTF-8 character boundary after `byte`.
    pub(crate) fn next_char(&self, byte: usize) -> usize {
        byte + self.processed.text[byte..]
            .chars()
            .next()
            .map_or(0, char::len_utf8)
    }

    /// Previous UTF-8 character boundary before `byte`.
    pub(crate) fn prev_char(&self, byte: usize) -> usize {
        self.processed.text[..byte]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    /// What letter and word spacing moved the character boundary at or before processed byte `byte`.
    pub(crate) fn shift_at_byte(&self, byte: u32) -> f32 {
        let Some(extra) = self.extra.as_deref() else {
            return 0.;
        };
        if extra.shifts.is_empty() {
            return 0.;
        }
        let idx = extra
            .custom_x
            .partition_point(|&(p, _)| p <= byte)
            .saturating_sub(1);
        extra.shifts.get(idx).copied().unwrap_or(0.)
    }

    /// The byte of the text node that processed UTF-8 byte `byte` stands for; `text.len()` maps
    /// to `source_len`.
    pub(crate) fn source(&self, byte: usize) -> u32 {
        if byte >= self.processed.text.len() {
            self.source_len
        } else {
            self.processed.map.source_of(byte as u32)
        }
    }

    /// The processed byte bounds `(low, high)` for slicing glyphs in `a..b`.
    fn glyph_byte_bounds(&self, a: usize, b: usize) -> (u32, u32) {
        let low = a as u32;
        let high = if b >= self.processed.text.len() {
            u32::MAX
        } else {
            b as u32
        };
        (low, high)
    }

    /// Where the glyphs of processed bytes `a..b` are in the run, when the run has its glyphs in
    /// the order of their bytes (`order` is empty): all of them, one after the other.
    pub(crate) fn glyph_range(&self, a: usize, b: usize) -> Option<Range<usize>> {
        if self.has_order() {
            return None;
        }
        let (low, high) = self.glyph_byte_bounds(a, b);
        let glyphs = &self.run.glyphs;
        let from = glyphs.partition_point_byte(low);
        let to = glyphs.partition_point_byte(high);
        Some(from..to)
    }

    /// The glyphs of processed bytes `a..b`, in the order the run has them.
    pub(crate) fn glyphs_of(&self, a: usize, b: usize) -> Vec<PlacedGlyph> {
        let glyphs = &self.run.glyphs;
        if let Some(range) = self.glyph_range(a, b) {
            return range
                .map(|i| glyphs.get(i).expect("range in bounds"))
                .collect();
        }
        let order = self
            .extra
            .as_deref()
            .map_or(&[][..], |extra| &extra.order[..]);
        let (low, high) = self.glyph_byte_bounds(a, b);
        let from = order.partition_point(|i| glyphs.byte_at(*i as usize) < low);
        let to = order.partition_point(|i| glyphs.byte_at(*i as usize) < high);
        let mut picked: Vec<u32> = order[from..to].to_vec();
        picked.sort_unstable();
        picked
            .into_iter()
            .map(|i| glyphs.get(i as usize).expect("index in bounds"))
            .collect()
    }
}

/// Aligns a byte index downward to a valid UTF-8 character boundary inside `text`.
fn floor_char_boundary(text: &str, byte: usize) -> usize {
    let mut at = byte.min(text.len());
    while at > 0 && !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// On-demand caret x at processed UTF-8 byte `byte` for byte-ordered glyphs with zero spacing,
/// matching `stops_of` + `fill_gaps` exactly (including ligatures and multi-glyph clusters).
fn x_at_ordered_glyphs(text: &str, run: &ShapedRun, byte: usize) -> f32 {
    if byte >= text.len() {
        return run.width;
    }
    let glyphs = &run.glyphs;
    let idx = glyphs.partition_point_byte(byte as u32);
    if idx < glyphs.len() && glyphs.byte_at(idx) as usize == byte {
        return glyphs.x_at(idx);
    }
    if byte == 0 {
        return 0.;
    }
    let (prev_byte, prev_x) = if idx > 0 {
        let raw = glyphs.byte_at(idx - 1);
        let first = glyphs.partition_point_byte(raw);
        (floor_char_boundary(text, raw as usize), glyphs.x_at(first))
    } else {
        (0, 0.)
    };
    let (next_byte, next_x) = if idx < glyphs.len() {
        (
            floor_char_boundary(text, glyphs.byte_at(idx) as usize),
            glyphs.x_at(idx),
        )
    } else {
        (text.len(), run.width)
    };
    if next_byte <= prev_byte {
        return prev_x;
    }
    let span = text[prev_byte..next_byte].chars().count() as f32;
    let step = text[prev_byte..byte].chars().count() as f32;
    prev_x + (next_x - prev_x) * step / span
}

/// An inline element: what its boxes on a line need (40 bytes).
#[derive(Clone, Debug)]
pub(crate) struct Span {
    pub node: NodeId,
    pub parent: Option<u32>,
    pub style: Arc<TextStyle>,
    /// Non-zero margins, borders, or paddings; `None` when all edges are zero.
    pub edges: Option<Box<Edges>>,
    /// Its background and border, if it has any.
    pub paint: Option<Arc<SpanPaint>>,
}

impl Span {
    /// Clears one side's margin, border and padding (0 top, 1 right, 2 bottom, 3 left).
    pub(crate) fn cut_edge(&mut self, side: usize) {
        if let Some(edges) = self.edges.as_deref_mut() {
            edges.cut(side);
            if edges.is_zero() {
                self.edges = None;
            }
        }
    }

    /// Total margin + border + padding width on one side (`side`: 1 right, 3 left).
    pub(crate) fn side_width(&self, side: usize, width: f32) -> f32 {
        let Some(e) = self.edges.as_deref() else {
            return 0.;
        };
        e.margin[side].resolve(width) + e.border[side] + e.padding[side].resolve(width)
    }

    /// Margin width on one side (`side`: 1 right, 3 left).
    pub(crate) fn margin_at(&self, side: usize, basis: f32) -> f32 {
        self.edges
            .as_deref()
            .map_or(0., |e| e.margin[side].resolve(basis))
    }

    /// The border and padding over the box on its line and under it.
    pub(crate) fn vertical_insets(&self, basis: f32) -> (f32, f32) {
        let Some(e) = self.edges.as_deref() else {
            return (0., 0.);
        };
        (
            e.padding[0].resolve(basis) + e.border[0],
            e.padding[2].resolve(basis) + e.border[2],
        )
    }
}

/// An atomic inline: a box taffy lays out, which a line holds as one unbreakable thing. Its
/// lengths are those of its line (see [`super::axes`]): a width runs along it.
#[derive(Clone, Debug)]
pub(crate) struct Atom {
    pub node: NodeId,
    /// The box of the tree this is.
    pub box_index: usize,
    pub style: Arc<TextStyle>,
    /// Over the box, at its right, under it and at its left.
    pub margin: [Dim; 4],
    /// The border box at the width available to it now: along the line and across it.
    pub size: [f32; 2],
    /// From the top of the border box; `None` puts the bottom margin edge on the baseline
    /// (CSS 2.1 §10.8.1), or the middle of the margin box where boxes are centred on the line.
    pub baseline: Option<f32>,
    /// The border box's width when the line has room for it all, and when it has none.
    pub max_width: f32,
    pub min_width: f32,
    /// The width of the block's content it was sized for.
    pub avail: Option<f32>,
    /// The definite content height of the block it was sized for, if known.
    pub avail_h: Option<f32>,
}

impl Atom {
    /// How far the box reaches above its baseline and below it, margins in.
    pub(crate) fn extents(&self, basis: f32, mode: WritingMode) -> (f32, f32) {
        let (top, bottom) = (self.margin[0].resolve(basis), self.margin[2].resolve(basis));
        let whole = top + self.size[1] + bottom;
        let above = match self.baseline {
            Some(baseline) => top + baseline,
            None if mode.has_central_baseline() => whole / 2.,
            None => whole,
        };
        (above, whole - above)
    }

    /// The distance from the top of the border box to the baseline the box sits on.
    pub(crate) fn baseline_from_top(&self, basis: f32, mode: WritingMode) -> f32 {
        self.extents(basis, mode).0 - self.margin[0].resolve(basis)
    }

    /// The width a line gives the box, margins in, when it is `size`, `max_width` or `min_width`.
    pub(crate) fn outer_width(&self, width: f32, basis: f32) -> f32 {
        self.margin[1].resolve(basis) + self.margin[3].resolve(basis) + width
    }
}

/// How a leaf holding inline content resolves a definite available width from taffy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RoomFit {
    /// Width is fixed by the box or its containing-block chain: take `room` and wrap at `room`.
    Fill,
    /// In-flow block inside a shrink-to-fit ancestor: report fit-content width while probing, and
    /// wrap height at `room` (the resolved width passed during final layout).
    ShrinkWidthWrapRoom,
    /// Shrink-to-fit leaf itself (float, out-of-flow, atomic inline, non-stretched flex item):
    /// both width and height come from its fit-content width.
    ShrinkBoth,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LeafPass {
    Probe,
    Independent,
    Page,
}

/// Compact probe-width size cache (16 bytes): avoids heap allocation when an IFC is measured at
/// 0 or 1 width during layout, spilling to a boxed `HashMap` only on multi-width probes.
enum SizeCache {
    Empty,
    One(u32, [f32; 2]),
    // Boxed deliberately to keep `SizeCache` at 16 bytes (and `Ifc <= 144` bytes) for the 95%+
    // `Empty`/`One` cases rather than inlining a 48-byte `HashMap`.
    #[allow(clippy::box_collection)]
    Many(Box<HashMap<u32, [f32; 2]>>),
}

impl SizeCache {
    #[inline]
    fn get(&self, key: u32) -> Option<[f32; 2]> {
        match self {
            Self::Empty => None,
            Self::One(k, size) => (*k == key).then_some(*size),
            Self::Many(map) => map.get(&key).copied(),
        }
    }

    #[inline]
    fn insert(&mut self, key: u32, size: [f32; 2]) {
        match self {
            Self::Empty => *self = Self::One(key, size),
            Self::One(k, prev) if *k == key => *prev = size,
            Self::One(prev_k, prev_s) => {
                let mut map = HashMap::new();
                map.insert(*prev_k, *prev_s);
                map.insert(key, size);
                *self = Self::Many(Box::new(map));
            }
            Self::Many(map) => {
                if map.len() >= 64 {
                    map.clear();
                }
                map.insert(key, size);
            }
        }
    }

    #[inline]
    fn clear(&mut self) {
        *self = Self::Empty;
    }
}

/// Cold IFC metadata (form control intrinsic sizes and `::first-line` style) boxed out of
/// [`Ifc`] so ordinary blocks keep compact storage (`<= 144` bytes).
struct IfcRare {
    intrinsic: [f32; 2],
    /// The control is as big as its text (`field-sizing: content`): `intrinsic` is the least it
    /// is, and its lines leave room for the caret.
    fits_text: bool,
    /// The control has its one line in the middle rather than its first at the start.
    centres: bool,
    first_line: Option<Arc<TextStyle>>,
}

/// An inline formatting context (<= 144 bytes).
pub(crate) struct Ifc {
    pub node: NodeId,
    /// Index of the box in `BoxTree::boxes` that owns this formatting context.
    pub(crate) box_index: u32,
    pub root: Arc<TextStyle>,
    pub items: Box<[Item]>,
    pub texts: Box<[TextItem]>,
    pub spans: Box<[Span]>,
    pub atoms: Box<[Atom]>,
    /// The block clips its overflow, so `text-overflow` and `-webkit-line-clamp` apply.
    pub clips: bool,
    /// The block is `display: -webkit-box`.
    pub webkit_box: bool,
    /// How the lines run on the page.
    pub mode: WritingMode,
    /// True when at least one non-ASCII text item contains a fullwidth punctuation candidate
    /// for CSS Text 4 `text-spacing-trim`. ASCII paragraphs keep this `false` for zero overhead.
    pub(crate) has_cjk_punct: bool,
    /// Flattened line-breaking chunks, built on demand and dropped after layout settles.
    chunks: Option<Box<ChunkPool>>,
    /// Cold metadata (`intrinsic` control dimensions and `::first-line` pseudo-element style).
    rare: Option<Box<IfcRare>>,
    /// Probe-width size cache (inline for 0-1 widths, boxed map for >1 widths).
    sizes: SizeCache,
    /// The lines last laid out in full, with their glyphs, and the bits of the width they were
    /// laid out at: the block's own, which the box tree keeps.
    laid: Option<(u32, Arc<InlineLayout>)>,
    /// Cached min-content / max-content widths (`f32::NAN` when uncomputed).
    min: f32,
    max: f32,
}

/// What an [`Ifc`] is made from.
pub(crate) struct Parts {
    pub node: NodeId,
    pub root: Arc<TextStyle>,
    pub items: Vec<Item>,
    pub texts: Vec<TextItem>,
    pub spans: Vec<Span>,
    pub atoms: Vec<Atom>,
    pub clips: bool,
    pub webkit_box: bool,
    pub first_line: Option<Arc<TextStyle>>,
}

fn same_arc<T: PartialEq>(a: &Arc<T>, b: &Arc<T>) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}

fn same_optional<T: PartialEq>(a: Option<&Arc<T>>, b: Option<&Arc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_arc(a, b),
        (None, None) => true,
        _ => false,
    }
}

fn same_text(
    a: &TextItem,
    b: &TextItem,
    old_root: &Arc<TextStyle>,
    new_root: &Arc<TextStyle>,
) -> bool {
    if a.node != b.node
        || a.span != b.span
        || a.source_len != b.source_len
        || a.generated != b.generated
        || a.ascii_direct != b.ascii_direct
    {
        return false;
    }
    // 首行样式和行尾空白处理依赖文字是否直接使用根样式，值相等不能替代这个关系。
    let uses_root = Arc::ptr_eq(&a.style, old_root);
    uses_root == Arc::ptr_eq(&b.style, new_root)
        && (uses_root || same_arc(&a.style, &b.style))
        && same_arc(&a.paint, &b.paint)
        && a.processed == b.processed
        && same_arc(&a.run, &b.run)
        && a.extra == b.extra
}

impl Ifc {
    /// 只比较当前行内格式化上下文。原子盒依赖其他子树的尺寸，留给调用方重建。
    /// 文字及样式相同也保证 has_cjk_punct 的输入不变，无需再次扫描字符。
    pub(crate) fn reuse_parts(&mut self, parts: &Parts, index: usize, props: &BoxProps) -> bool {
        if self.node != parts.node
            || self.mode != props.writing_mode
            || self.clips != parts.clips
            || self.webkit_box != parts.webkit_box
            || !self.atoms.is_empty()
            || !parts.atoms.is_empty()
            || self.texts.len() != parts.texts.len()
            || self.spans.len() != parts.spans.len()
            || self.items.as_ref() != parts.items.as_slice()
            || !same_arc(&self.root, &parts.root)
            || !same_optional(self.first_line(), parts.first_line.as_ref())
            || !self.same_intrinsic(props)
        {
            return false;
        }
        let same_spans = self.spans.iter().zip(&parts.spans).all(|(a, b)| {
            a.node == b.node
                && a.parent == b.parent
                && a.edges == b.edges
                && same_arc(&a.style, &b.style)
                && same_optional(a.paint.as_ref(), b.paint.as_ref())
        });
        if !same_spans
            || !self
                .texts
                .iter()
                .zip(&parts.texts)
                .all(|(a, b)| same_text(a, b, &self.root, &parts.root))
        {
            return false;
        }
        self.box_index = index as u32;
        true
    }

    fn same_intrinsic(&self, props: &BoxProps) -> bool {
        let Some(rare) = self.rare.as_deref() else {
            return props.intrinsic == [None; 2];
        };
        let has_size = props.intrinsic != [None; 2];
        rare.intrinsic
            .map(|value| (!value.is_nan()).then_some(value))
            == props.intrinsic
            && rare.centres == (has_size && props.centre.is_some())
            && rare.fits_text == (has_size && props.fits_text)
    }

    /// The lines of the box `index`, which `props` describe.
    pub(crate) fn of_box(parts: Parts, index: usize, props: &BoxProps) -> Self {
        let mut ifc = Self::new(parts);
        ifc.box_index = index as u32;
        ifc.mode = props.writing_mode;
        ifc.set_intrinsic(props.intrinsic, props.centre.is_some(), props.fits_text);
        ifc
    }

    pub(crate) fn new(parts: Parts) -> Self {
        let has_cjk_punct = super::spacing_trim::may_have_cjk_punct(&parts.texts);
        let rare = parts.first_line.map(|first_line| {
            Box::new(IfcRare {
                intrinsic: [f32::NAN; 2],
                fits_text: false,
                centres: false,
                first_line: Some(first_line),
            })
        });
        Self {
            node: parts.node,
            box_index: 0,
            root: parts.root,
            items: parts.items.into_boxed_slice(),
            texts: parts.texts.into_boxed_slice(),
            spans: parts.spans.into_boxed_slice(),
            atoms: parts.atoms.into_boxed_slice(),
            clips: parts.clips,
            webkit_box: parts.webkit_box,
            mode: WritingMode::HorizontalTb,
            has_cjk_punct,
            chunks: None,
            rare,
            sizes: SizeCache::Empty,
            laid: None,
            min: f32::NAN,
            max: f32::NAN,
        }
    }

    #[inline]
    pub(crate) fn first_line(&self) -> Option<&Arc<TextStyle>> {
        self.rare.as_deref().and_then(|r| r.first_line.as_ref())
    }

    #[inline]
    pub(crate) fn set_intrinsic(
        &mut self,
        intrinsic: [Option<f32>; 2],
        centres: bool,
        fits_text: bool,
    ) {
        if intrinsic[0].is_none() && intrinsic[1].is_none() {
            if let Some(rare) = self.rare.as_deref_mut() {
                rare.intrinsic = [f32::NAN; 2];
                if rare.first_line.is_none() {
                    self.rare = None;
                }
            }
            return;
        }
        let rare = self.rare.get_or_insert_with(|| {
            Box::new(IfcRare {
                intrinsic: [f32::NAN; 2],
                fits_text: false,
                centres: false,
                first_line: None,
            })
        });
        rare.centres = centres;
        rare.fits_text = fits_text;
        rare.intrinsic = [
            intrinsic[0].unwrap_or(f32::NAN),
            intrinsic[1].unwrap_or(f32::NAN),
        ];
    }

    #[inline]
    fn intrinsic_at(&self, axis: usize) -> Option<f32> {
        let rare = self.rare.as_deref()?;
        let value = rare.intrinsic[axis];
        (!value.is_nan() && !rare.fits_text).then_some(value)
    }

    /// The least a control that is as big as its text is along `axis`.
    #[inline]
    fn least(&self, axis: usize) -> Option<f32> {
        let rare = self.rare.as_deref()?;
        let value = rare.intrinsic[axis];
        (!value.is_nan() && rare.fits_text).then_some(value)
    }

    /// The room the lines of such a control leave for the caret, which Chromium draws 1px wide.
    #[inline]
    fn caret_room(&self) -> f32 {
        let fits = self.rare.as_deref().is_some_and(|rare| rare.fits_text);
        if fits { 1. } else { 0. }
    }

    /// Builds [`Self::chunks`] on demand if it has not been built yet or was dropped after layout.
    fn ensure_chunks(&mut self) {
        if self.chunks.is_none() {
            self.chunks = Some(Box::new(chunks::build(
                &self.items,
                &self.texts,
                &self.spans,
                &self.root,
            )));
        }
    }

    /// Returns the built [`ChunkPool`]. Callers must ensure [`Self::ensure_chunks`] was invoked.
    pub(super) fn chunks(&self) -> &ChunkPool {
        self.chunks
            .as_deref()
            .expect("ensure_chunks called before reading chunks")
    }

    /// Releases transient line-breaking chunks and probe-width cache once layout has settled.
    /// If the IFC is later re-measured or re-laid out, chunks are rebuilt on demand.
    pub(crate) fn compact_after_layout(&mut self) {
        self.chunks = None;
        self.sizes.clear();
    }

    /// Where the baseline of a control with no text is: the one its first line would have, were it
    /// centred in a control that does so. `None` for a box that is not a control.
    pub(crate) fn empty_baseline(&self) -> Option<f32> {
        let axis = usize::from(!self.mode.is_vertical());
        let height = self.intrinsic_at(axis).or_else(|| self.least(axis))?;
        let centres = self.rare.as_deref().is_some_and(|rare| rare.centres);
        let (above, below) = if centres {
            let (above, below) = vertical::letters(&self.root.metrics, self.mode);
            let half = (height - above - below) / 2.;
            (above + half, below + half)
        } else {
            vertical::extents(&self.root, self.mode)
        };
        Some(if axes::is_flipped(self.mode) {
            below
        } else {
            above
        })
    }

    /// Whether `self.laid` already holds the exact `Arc<InlineLayout>` for `width`.
    #[inline]
    pub(crate) fn matches_cached_layout(&self, width: f32, current: &Arc<InlineLayout>) -> bool {
        self.laid
            .as_ref()
            .is_some_and(|(at, found)| *at == width.to_bits() && Arc::ptr_eq(found, current))
    }

    /// Returns the sole [`TextItem`] when this IFC is a single plain LTR ASCII text run with no
    /// inline spans, atomic boxes, indentation, line clamp, spacing, trailing spaces, tabs, or
    /// embedded newlines. Such IFCs bypass `ChunkPool` and `Filler` entirely when they fit on one
    /// line.
    #[inline]
    fn simple_single_text(&self) -> Option<&TextItem> {
        if self.items.len() != 1
            || !matches!(self.items[0], Item::Text(0))
            || !self.spans.is_empty()
            || !self.atoms.is_empty()
            || self.root.rtl
            || self.root.line_clamp.is_some()
            || self.root.align_last != TextAlignLast::Auto
            || self.root.text_wrap_style != TextWrapStyle::Auto
            || self.first_line().is_some()
            || !matches!(self.root.indent, Dim::Px(v) if v == 0.)
        {
            return None;
        }
        let text = self.texts.first()?;
        let s = &text.processed.text;
        if s.is_empty()
            || text.span.is_some()
            || text.extra.is_some()
            || !text.ascii_direct
            || !Arc::ptr_eq(&text.style, &self.root)
            || s.ends_with(' ')
            || s.as_bytes().iter().any(|&b| b == b'\n' || b == b'\t')
            || (!text.run.glyphs.is_empty() && text.run.glyphs.x_at(0) != 0.)
        {
            return None;
        }
        Some(text)
    }

    /// Builds a single-line [`InlineLayout`] directly for a non-wrapping [`simple_single_text`]
    /// run that fits within `width`, matching `lines::build` + `finish::all` bit-for-bit without
    /// constructing `ChunkPool`, `Filler`, `Acc`, or `vertical::Solver`.
    fn layout_simple_single(&self, text: &TextItem, width: f32) -> InlineLayout {
        let w = text.run.width;
        let (above, below) = vertical::extents(&self.root, self.mode);
        let height = above + below;
        let baseline = if axes::is_flipped(self.mode) {
            below
        } else {
            above
        };
        let offset = if !width.is_finite() {
            0.
        } else {
            let free = (width - w).max(0.);
            match self.root.align {
                TextAlign::Center => free / 2.,
                TextAlign::End | TextAlign::Right => free,
                _ => 0.,
            }
        };
        let line_width = if width.is_finite() { width } else { w };
        let len = text.processed.text.len();
        let is_marker = text.generated && text.source_len == 0 && text.run.glyphs.is_empty();
        let byte_map = text.processed.map.slice_runs(0, len as u32);
        let extra = byte_map.map(|bm| {
            Box::new(FragmentExtras {
                bullet: None,
                byte_map: Some(bm),
                stops: None,
            })
        });
        let glyphs = Glyphs::part(&text.run.glyphs, 0..text.run.glyphs.len(), 0., 0);
        let frag = TextFragment {
            node: text.node,
            range: if is_marker {
                0..0
            } else {
                text.source(0)..text.source(len)
            },
            font: text.run.font,
            size: text.run.size,
            glyphs,
            x: offset,
            width: w,
            baseline,
            paint: text.paint.clone(),
            sideways: text.style.orientation.sideways(&text.processed.text),
            generated: text.generated,
            select_none: text.style.select_none,
            is_marker,
            extra,
        };
        InlineLayout {
            height,
            first_baseline: baseline,
            last_baseline: baseline,
            width: w,
            lines: Box::new([LineBox {
                rect: Rect::new(0., 0., line_width, height),
                baseline,
                fragments: Box::new([Fragment::Text(frag)]),
                spans: Box::default(),
            }]),
        }
    }

    /// The lines at a content width of `width`, narrowing around `bands` when non-empty.
    pub(crate) fn layout_with_floats(
        &mut self,
        width: f32,
        bands: &[taffy::FloatBand],
        measurer: &dyn TextMeasurer,
    ) -> Arc<InlineLayout> {
        if bands.is_empty() {
            return self.layout(width, measurer);
        }
        self.ensure_chunks();
        let made = Arc::new(super::lines::build_with_floats(
            self, measurer, width, bands, true,
        ));
        // Clear width-only cache so a subsequent float-free pass never aliases a float-narrowed layout.
        self.laid = None;
        made
    }

    /// The lines at a content width of `width`; `f32::INFINITY` lays out without wrapping.
    pub(crate) fn layout(&mut self, width: f32, measurer: &dyn TextMeasurer) -> Arc<InlineLayout> {
        let key = width.to_bits();
        if let Some((at, found)) = &self.laid
            && *at == key
        {
            return found.clone();
        }
        if let Some(text) = self.simple_single_text()
            && text.run.width <= width + 0.01
        {
            let made = Arc::new(self.layout_simple_single(text, width));
            self.sizes.insert(key, [made.width, made.height]);
            self.laid = Some((key, made.clone()));
            return made;
        }
        self.ensure_chunks();
        let made = Arc::new(super::lines::build(self, measurer, width, true));
        self.sizes.insert(key, [made.width, made.height]);
        self.laid = Some((key, made.clone()));
        made
    }

    /// Size of lines at `width`, accounting for active float intrusions when `bands` is non-empty.
    fn size_with_floats(
        &mut self,
        width: f32,
        bands: &[taffy::FloatBand],
        measurer: &dyn TextMeasurer,
    ) -> [f32; 2] {
        if bands.is_empty() {
            return self.size(width, measurer);
        }
        self.ensure_chunks();
        let made = super::lines::build_with_floats(self, measurer, width, bands, false);
        [made.width, made.height]
    }

    /// How wide and high the lines are at a content width of `width`. Only the lines laid out
    /// last keep their glyphs: on a long page the ones of every width a table tried took
    /// several times what the page shows.
    fn size(&mut self, width: f32, measurer: &dyn TextMeasurer) -> [f32; 2] {
        let key = width.to_bits();
        if let Some(found) = self.sizes.get(key) {
            return found;
        }
        // compact_after_layout 清理了试算宽度，最终行盒仍可回答同宽请求。
        if let Some((at, found)) = &self.laid
            && *at == key
        {
            return [found.width, found.height];
        }
        if let Some(text) = self.simple_single_text()
            && text.run.width <= width + 0.01
        {
            let (above, below) = vertical::extents(&self.root, self.mode);
            let size = [text.run.width, above + below];
            self.sizes.insert(key, size);
            return size;
        }
        self.ensure_chunks();
        let made = super::lines::build(self, measurer, width, false);
        let size = [made.width, made.height];
        self.sizes.insert(key, size);
        size
    }

    /// The width of the longest line when nothing wraps but forced breaks.
    pub(crate) fn max_content(&mut self, measurer: &dyn TextMeasurer) -> f32 {
        if !self.max.is_nan() {
            return self.max;
        }
        let width = if let Some(text) = self.simple_single_text() {
            text.run.width
        } else {
            self.size(f32::INFINITY, measurer)[0]
        };
        self.max = width + self.caret_room();
        self.max
    }

    /// The width of the longest thing that cannot be broken.
    pub(crate) fn min_content(&mut self, measurer: &dyn TextMeasurer) -> f32 {
        if !self.min.is_nan() {
            return self.min;
        }
        if let Some(text) = self.simple_single_text() {
            let ws = self.root.white_space;
            if matches!(ws, WhiteSpace::Nowrap | WhiteSpace::Pre) {
                self.min = text.run.width + self.caret_room();
                return self.min;
            }
            if ws == WhiteSpace::Normal
                && self.root.word_break == WordBreak::Normal
                && self.root.overflow_wrap != OverflowWrap::Anywhere
                && self.root.hyphens != Hyphens::Auto
                && text
                    .processed
                    .text
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b' ')
            {
                let bytes = text.processed.text.as_bytes();
                let mut widest = 0.0_f32;
                let mut i = 0;
                while i < bytes.len() {
                    while i < bytes.len() && bytes[i] == b' ' {
                        i += 1;
                    }
                    let start = i;
                    while i < bytes.len() && bytes[i] != b' ' {
                        i += 1;
                    }
                    if i > start {
                        widest = widest.max(text.x_at_byte(i) - text.x_at_byte(start));
                    }
                }
                self.min = widest + self.caret_room();
                return self.min;
            }
        }
        self.ensure_chunks();
        self.min = super::lines::min_content(self, measurer) + self.caret_room();
        self.min
    }

    /// Takes the size an atomic inline now has. Answers whether it is not the one it had, which
    /// makes every line laid out so far stale.
    pub(crate) fn set_atom(&mut self, slot: usize, update: Atom) -> bool {
        let before = &self.atoms[slot];
        let same = before.size == update.size
            && before.baseline == update.baseline
            && before.max_width == update.max_width
            && before.min_width == update.min_width;
        self.atoms[slot] = update;
        if same {
            return false;
        }
        self.sizes.clear();
        self.laid = None;
        self.min = f32::NAN;
        self.max = f32::NAN;
        true
    }

    /// Measures the content size and (when `need_baselines` is true) first/last baselines of this
    /// inline formatting context relative to its content-box origin.
    pub(crate) fn measure_leaf_with_floats(
        &mut self,
        known: Size<Option<f32>>,
        available: Size<AvailableSpace>,
        fit: RoomFit,
        bands: &[taffy::FloatBand],
        need_baselines: bool,
        measurer: &dyn TextMeasurer,
    ) -> taffy::LeafOutput {
        let pass = if need_baselines {
            LeafPass::Independent
        } else {
            LeafPass::Probe
        };
        self.measure_leaf(known, available, fit, bands, pass, measurer)
    }

    /// 只有整页求解的正式布局可以替换上个宽度的行盒，独立测量可能使用不同宽度。
    pub(crate) fn measure_page_leaf_with_floats(
        &mut self,
        known: Size<Option<f32>>,
        available: Size<AvailableSpace>,
        fit: RoomFit,
        bands: &[taffy::FloatBand],
        need_baselines: bool,
        measurer: &dyn TextMeasurer,
    ) -> taffy::LeafOutput {
        let pass = if need_baselines {
            LeafPass::Page
        } else {
            LeafPass::Probe
        };
        self.measure_leaf(known, available, fit, bands, pass, measurer)
    }

    // 竖排时行内轴对应物理高度，块轴对应物理宽度。
    fn measure_vertical_leaf(
        &mut self,
        known: Size<Option<f32>>,
        available_height: AvailableSpace,
        bands: &[taffy::FloatBand],
        pass: LeafPass,
        measurer: &dyn TextMeasurer,
    ) -> taffy::LeafOutput {
        let inline_size = known
            .height
            .or_else(|| self.intrinsic_at(1))
            .unwrap_or_else(|| match available_height {
                AvailableSpace::MinContent => self.min_content(measurer),
                AvailableSpace::MaxContent => self.max_content(measurer),
                AvailableSpace::Definite(room) => self
                    .max_content(measurer)
                    .min(room)
                    .max(self.min_content(measurer)),
            });
        if pass == LeafPass::Probe {
            let block_size = known
                .width
                .or_else(|| self.intrinsic_at(0))
                .unwrap_or_else(|| {
                    let lines = self.size_with_floats(inline_size, bands, measurer)[1];
                    lines.max(self.least(0).unwrap_or(0.))
                });
            return taffy::LeafOutput::from_size(Size {
                width: block_size,
                height: inline_size,
            });
        }
        let (content_block, first_x, last_x) = self.vertical_metrics(inline_size, bands, measurer);
        let block_size = known
            .width
            .or_else(|| self.intrinsic_at(0))
            .unwrap_or_else(|| content_block.max(self.least(0).unwrap_or(0.)));
        let map_x = |b: f32| {
            if self.mode.is_block_rtl() {
                block_size - b
            } else {
                b
            }
        };
        taffy::LeafOutput {
            size: Size {
                width: block_size,
                height: inline_size,
            },
            first_baselines: taffy::Point {
                x: first_x.map(map_x),
                y: None,
            },
            last_baselines: taffy::Point {
                x: last_x.map(map_x),
                y: None,
            },
        }
    }

    fn measure_leaf(
        &mut self,
        known: Size<Option<f32>>,
        available: Size<AvailableSpace>,
        fit: RoomFit,
        bands: &[taffy::FloatBand],
        pass: LeafPass,
        measurer: &dyn TextMeasurer,
    ) -> taffy::LeafOutput {
        if self.mode.is_vertical() {
            return self.measure_vertical_leaf(known, available.height, bands, pass, measurer);
        }
        let (width, layout_width) = match known.width.or_else(|| self.intrinsic_at(0)) {
            Some(width) => (width, width),
            None => match available.width {
                AvailableSpace::MinContent => {
                    let width = self.min_content(measurer);
                    (width, width)
                }
                AvailableSpace::MaxContent => {
                    let width = self.max_content(measurer);
                    (width, width)
                }
                // A box that fills the room takes all of it, even when a word is wider (it breaks
                // there with `overflow-wrap`); one that shrinks to fit never gets narrower than
                // its longest unbreakable run.
                AvailableSpace::Definite(room) => match fit {
                    RoomFit::Fill => (room, room),
                    RoomFit::ShrinkWidthWrapRoom => {
                        let width = self
                            .max_content(measurer)
                            .min(room)
                            .max(self.min_content(measurer));
                        (width, room)
                    }
                    RoomFit::ShrinkBoth => {
                        let width = self
                            .max_content(measurer)
                            .min(room)
                            .max(self.min_content(measurer));
                        (width, width)
                    }
                },
            },
        };
        if pass == LeafPass::Probe {
            let height = known
                .height
                .or_else(|| self.intrinsic_at(1))
                .unwrap_or_else(|| {
                    let lines = self.size_with_floats(layout_width, bands, measurer)[1];
                    lines.max(self.least(1).unwrap_or(0.))
                });
            return taffy::LeafOutput::from_size(Size { width, height });
        }
        let (content_h, first_b, last_b) =
            self.horizontal_metrics(layout_width, bands, pass, measurer);
        let height = known
            .height
            .or_else(|| self.intrinsic_at(1))
            .unwrap_or_else(|| content_h.max(self.least(1).unwrap_or(0.)));
        taffy::LeafOutput {
            size: Size { width, height },
            first_baselines: taffy::Point {
                x: None,
                y: first_b,
            },
            last_baselines: taffy::Point { x: None, y: last_b },
        }
    }

    /// Computes `(content_height, first_baseline, last_baseline)` for horizontal lines at `width`.
    fn horizontal_metrics(
        &mut self,
        width: f32,
        bands: &[taffy::FloatBand],
        pass: LeafPass,
        measurer: &dyn TextMeasurer,
    ) -> (f32, Option<f32>, Option<f32>) {
        let metrics = |this: &Self, layout: &InlineLayout| {
            if layout.lines.is_empty() {
                let empty = this.empty_baseline();
                (layout.height, empty, empty)
            } else {
                (
                    layout.height,
                    Some(layout.first_baseline),
                    Some(layout.last_baseline),
                )
            }
        };
        if bands.is_empty() {
            let key = width.to_bits();
            if let Some((at, found)) = &self.laid
                && *at == key
            {
                return metrics(self, found);
            }
            if let Some(text) = self.simple_single_text()
                && text.run.width <= width + 0.01
            {
                let (above, below) = vertical::extents(&self.root, self.mode);
                let h = above + below;
                self.sizes.insert(key, [text.run.width, h]);
                let baseline = if axes::is_flipped(self.mode) {
                    below
                } else {
                    above
                };
                return (h, Some(baseline), Some(baseline));
            }
            // 页面正式布局先求基线，随后 settle_inline 通常以同宽读取完整行盒。
            // 只保留一份几何，避免缩放时先后两次折行。独立试算不置换已有宽度。
            if (pass == LeafPass::Page || self.laid.is_none()) && width.is_finite() && width >= 0. {
                let layout = self.layout(width, measurer);
                return metrics(self, &layout);
            }
            self.ensure_chunks();
            let made = super::lines::build(self, measurer, width, false);
            self.sizes.insert(key, [made.width, made.height]);
            return metrics(self, &made);
        }
        self.ensure_chunks();
        let made = super::lines::build_with_floats(self, measurer, width, bands, false);
        metrics(self, &made)
    }

    /// Computes `(block_size, first_baseline, last_baseline)` for vertical lines, from the edge the
    /// first line is at.
    fn vertical_metrics(
        &mut self,
        inline_len: f32,
        bands: &[taffy::FloatBand],
        measurer: &dyn TextMeasurer,
    ) -> (f32, Option<f32>, Option<f32>) {
        self.ensure_chunks();
        let made = if bands.is_empty() {
            super::lines::build(self, measurer, inline_len, false)
        } else {
            super::lines::build_with_floats(self, measurer, inline_len, bands, false)
        };
        if made.lines.is_empty() {
            let empty = self.empty_baseline();
            return (made.height, empty, empty);
        }
        (
            made.height,
            Some(made.first_baseline),
            Some(made.last_baseline),
        )
    }

    /// The content size taffy asks for: a width it knows, or the content's own, and the height
    /// that width makes, wrapping lines around `bands` when active floats intrude into the
    /// block's content box.
    #[allow(dead_code)]
    pub(crate) fn measure_with_floats(
        &mut self,
        known: Size<Option<f32>>,
        available: Size<AvailableSpace>,
        fit: RoomFit,
        bands: &[taffy::FloatBand],
        measurer: &dyn TextMeasurer,
    ) -> Size<f32> {
        self.measure_leaf_with_floats(known, available, fit, bands, false, measurer)
            .size
    }
}

/// The indices of a run's glyphs ordered by the byte they start; empty when the run has them in
/// that order (as it does for text that is not right to left or reordered).
pub(crate) fn glyph_order(run: &ShapedRun) -> Box<[u32]> {
    if run.glyphs.is_byte_ordered() {
        return Box::default();
    }
    let mut order: Vec<u32> = (0..run.glyphs.len() as u32).collect();
    order.sort_by_key(|i| run.glyphs.byte_at(*i as usize));
    order.into_boxed_slice()
}

/// Precomputed `(processed_byte, x)` caret positions and per-boundary spacing shifts.
pub(crate) type StopTable = (Box<[(u32, f32)]>, Box<[f32]>);

/// The `(processed_byte, x)` of every character boundary of `run`'s text, and how far letter and
/// word spacing moved each one. A glyph is for the character its byte starts; the boundaries
/// inside a ligature are spread evenly over it.
pub(crate) fn stops_of(
    run: &ShapedRun,
    text: &str,
    letter_spacing: f32,
    word_spacing: f32,
) -> StopTable {
    let mut boundaries: Vec<u32> = text.char_indices().map(|(b, _)| b as u32).collect();
    let count = boundaries.len();
    boundaries.push(text.len() as u32);
    let mut raw: Vec<Option<f32>> = vec![None; count + 1];
    for glyph in run.glyphs.iter() {
        let at = boundaries[..count]
            .partition_point(|&byte| byte <= glyph.byte)
            .saturating_sub(1);
        if raw[at].is_none() {
            raw[at] = Some(glyph.x);
        }
    }
    raw[0].get_or_insert(0.);
    raw[count] = Some(run.width);
    let mut stops = fill_gaps(&raw);
    if letter_spacing == 0. && word_spacing == 0. {
        let pairs = boundaries
            .into_iter()
            .zip(stops)
            .collect::<Vec<_>>()
            .into_boxed_slice();
        return (pairs, Box::default());
    }
    let mut shifts = Vec::with_capacity(count + 1);
    let mut pushed = 0.;
    let mut chars = text.chars();
    for stop in &mut stops {
        shifts.push(pushed);
        *stop += pushed;
        if let Some(ch) = chars.next() {
            pushed += letter_spacing;
            if matches!(ch, ' ' | '\u{A0}') {
                pushed += word_spacing;
            }
        }
    }
    let pairs = boundaries
        .into_iter()
        .zip(stops)
        .collect::<Vec<_>>()
        .into_boxed_slice();
    (pairs, shifts.into_boxed_slice())
}

/// The stops that are known, with the ones between them (inside a cluster) spread evenly.
fn fill_gaps(raw: &[Option<f32>]) -> Vec<f32> {
    let mut out = vec![0.; raw.len()];
    let mut last: Option<(usize, f32)> = None;
    for (at, value) in raw.iter().enumerate() {
        let Some(value) = value else { continue };
        if let Some((from, start)) = last {
            let span = (at - from) as f32;
            for (between, slot) in out.iter_mut().enumerate().take(at).skip(from + 1) {
                *slot = start + (value - start) * (between - from) as f32 / span;
            }
        }
        out[at] = *value;
        last = Some((at, *value));
    }
    out
}

#[cfg(test)]
pub(in crate::inline) mod tests {
    use super::*;
    use crate::measure::{FontKey, HeadlessMeasurer};

    #[test]
    fn stops_follow_the_glyphs_and_add_spacing() {
        let text = "ab c";
        let run = HeadlessMeasurer.shape(text, FontKey(0), 10.);
        let (stops, shifts) = stops_of(&run, text, 1., 2.);
        let xs: Vec<f32> = stops.iter().map(|&(_, x)| x).collect();
        // Half an em is 5; letter spacing 1 after each character, 2 more after the space.
        assert_eq!(xs, vec![0., 6., 12., 20., 26.]);
        assert_eq!(&*shifts, &[0., 1., 2., 5., 6.]);
    }

    #[test]
    fn the_stops_inside_a_cluster_are_spread_evenly() {
        // One glyph for three characters, 30 wide.
        let text = "abc";
        let run = ShapedRun {
            font: FontKey(0),
            size: 10.,
            glyphs: crate::measure::GlyphBuf::from_placed(&[crate::measure::PlacedGlyph {
                id: 1,
                x: 0.,
                byte: 0,
                is_emoji: false,
                font: FontKey(0),
            }]),
            width: 30.,
        };
        let (stops, shifts) = stops_of(&run, text, 0., 0.);
        assert!(shifts.is_empty());
        let xs: Vec<f32> = stops.iter().map(|&(_, x)| x).collect();
        assert_eq!(xs, vec![0., 10., 20., 30.]);
        // On-demand ordered-glyph caret interpolation matches `stops_of` identically.
        let on_demand: Vec<f32> = (0..=3)
            .map(|b| x_at_ordered_glyphs(text, &run, b))
            .collect();
        assert_eq!(on_demand, xs);
    }

    #[test]
    fn on_demand_caret_handles_multi_glyph_cluster_and_utf8() {
        // First char '中' (bytes 0..3) has two glyphs at byte 0; second char '文' (bytes 3..6)
        // has no glyph; third char 'a' (byte 6) has a glyph at x=20.
        let text = "中文a";
        let run = ShapedRun {
            font: FontKey(0),
            size: 10.,
            glyphs: crate::measure::GlyphBuf::from_placed(&[
                PlacedGlyph {
                    id: 1,
                    x: 0.,
                    byte: 0,
                    is_emoji: false,
                    font: FontKey(0),
                },
                PlacedGlyph {
                    id: 2,
                    x: 4.,
                    byte: 0,
                    is_emoji: false,
                    font: FontKey(0),
                },
                PlacedGlyph {
                    id: 3,
                    x: 20.,
                    byte: 6,
                    is_emoji: false,
                    font: FontKey(0),
                },
            ]),
            width: 25.,
        };
        let (stops, _) = stops_of(&run, text, 0., 0.);
        let expected: Vec<f32> = stops.iter().map(|&(_, x)| x).collect();
        let got: Vec<f32> = [0, 3, 6, 7]
            .into_iter()
            .map(|b| x_at_ordered_glyphs(text, &run, b))
            .collect();
        assert_eq!(got, expected);
        assert_eq!(got, vec![0., 10., 20., 25.]);
    }

    #[test]
    fn ifc_core_types_stay_compact() {
        assert!(std::mem::size_of::<Item>() <= 8);
        assert!(std::mem::size_of::<super::chunks::Piece>() <= 16);
        assert!(std::mem::size_of::<Span>() <= 40);
        assert!(
            std::mem::size_of::<Ifc>() <= 144,
            "Ifc grew to {} bytes",
            std::mem::size_of::<Ifc>()
        );
        assert!(
            std::mem::size_of::<TextStyle>() <= 128,
            "TextStyle grew to {} bytes",
            std::mem::size_of::<TextStyle>()
        );
    }

    pub(in crate::inline) fn text_parts(content: &str, align: TextAlign, ws: WhiteSpace) -> Parts {
        use crate::inline::space::{ByteMap, Transform};
        use crate::inline::style::{LineHeight, VerticalAlign};
        use crate::measure::FontMetrics;

        let root = Arc::new(TextStyle {
            size: 14.,
            font: FontKey(0),
            metrics: FontMetrics {
                ascent: 11.,
                descent: 3.,
                line_gap: 0.,
                x_height: 7.,
                cap_height: 10.,
            },
            line_height: LineHeight::Normal,
            white_space: ws,
            word_break: WordBreak::Normal,
            line_break: crate::inline::breaks::LineBreak::Auto,
            overflow_wrap: OverflowWrap::Normal,
            hyphens: Hyphens::Manual,
            align,
            align_last: TextAlignLast::Auto,
            text_wrap_style: TextWrapStyle::Auto,
            text_spacing_trim: crate::inline::style::TextSpacingTrim::Normal,
            punctuation: Default::default(),
            orientation: crate::inline::style::TextOrientation::Mixed,
            indent: Dim::Px(0.),
            indent_hanging: false,
            indent_each_line: false,
            transform: Transform::None,
            letter_spacing: 0.,
            word_spacing: 0.,
            vertical_align: VerticalAlign::Baseline,
            color: [0., 0., 0., 1.],
            rtl: false,
            tab_size: 8,
            ellipsis: false,
            line_clamp: None,
            default_paint: Arc::new(TextPaint {
                color: [0., 0., 0., 1.],
                decorations: Vec::new(),
                shadows: Vec::new(),
            }),
            select_none: false,
        });
        let run = HeadlessMeasurer.shape(content, FontKey(0), 14.);
        let text_item = TextItem::new(
            10,
            false,
            None,
            None,
            Arc::clone(&root),
            Arc::clone(&root.default_paint),
            Processed {
                text: content.into(),
                map: ByteMap::Shift(0),
            },
            run,
            content.len() as u32,
        );
        Parts {
            node: 1,
            root,
            items: vec![Item::Text(0)],
            texts: vec![text_item],
            spans: Vec::new(),
            atoms: Vec::new(),
            clips: false,
            webkit_box: false,
            first_line: None,
        }
    }

    #[test]
    fn page_reuses_wrapped_lines_without_caching_intermediate_widths() {
        let make = || {
            Ifc::new(text_parts(
                "one two three four five six seven eight nine ten",
                TextAlign::Justify,
                WhiteSpace::Normal,
            ))
        };
        let mut ifc = make();
        let mut width = 88.;
        let mut current = ifc.layout(width, &HeadlessMeasurer);
        for next in [119.25, 65., 88.] {
            let space = Size {
                width: AvailableSpace::Definite(next),
                height: AvailableSpace::MaxContent,
            };
            let probe = ifc.measure_page_leaf_with_floats(
                Size::NONE,
                space,
                RoomFit::Fill,
                &[],
                false,
                &HeadlessMeasurer,
            );
            assert!(ifc.matches_cached_layout(width, &current));
            let isolated = ifc.measure_leaf_with_floats(
                Size::NONE,
                space,
                RoomFit::Fill,
                &[],
                true,
                &HeadlessMeasurer,
            );
            assert!(ifc.matches_cached_layout(width, &current));
            let page = ifc.measure_page_leaf_with_floats(
                Size::NONE,
                space,
                RoomFit::Fill,
                &[],
                true,
                &HeadlessMeasurer,
            );
            let expected = make().layout(next, &HeadlessMeasurer);
            assert!(expected.lines.len() > 1);
            assert_eq!(page.size, probe.size);
            assert_eq!(page.size, isolated.size);
            assert_eq!(page.first_baselines.y, Some(expected.first_baseline));
            assert_eq!(page.last_baselines.y, Some(expected.last_baseline));
            let (key, cached) = ifc.laid.clone().expect("页面应保留完整行盒");
            assert_eq!(key, next.to_bits());
            assert_eq!(*cached, *expected);
            current = ifc.layout(next, &HeadlessMeasurer);
            assert!(Arc::ptr_eq(&cached, &current));
            ifc.compact_after_layout();
            width = next;
        }
    }

    #[test]
    fn reuse_parts_keeps_lines_and_rejects_changed_text_inputs() {
        let make = || text_parts("Hello!", TextAlign::Start, WhiteSpace::Normal);
        let props = BoxProps::anonymous();
        let mut ifc = Ifc::of_box(make(), 2, &props);
        let lines = ifc.layout(80., &HeadlessMeasurer);
        let mut parts = make();
        assert!(!Arc::ptr_eq(&ifc.root, &parts.root));
        assert!(ifc.reuse_parts(&parts, 5, &props));
        assert_eq!(ifc.box_index, 5);
        assert!(ifc.matches_cached_layout(80., &lines));
        parts.texts[0].generated = true;
        assert!(!ifc.reuse_parts(&parts, 6, &props));
        parts.texts[0].generated = false;
        parts.texts[0].processed.map = crate::inline::space::ByteMap::Shift(1);
        assert!(!ifc.reuse_parts(&parts, 6, &props));
        let mut parts = make();
        parts.texts[0].style = Arc::new((*parts.root).clone());
        assert!(!ifc.reuse_parts(&parts, 6, &props));
        parts.texts[0].style = Arc::clone(&parts.root);
        Arc::make_mut(&mut parts.texts[0].paint).color[3] = 0.25;
        assert!(!ifc.reuse_parts(&parts, 6, &props));
        assert_eq!(ifc.box_index, 5);
        assert!(ifc.matches_cached_layout(80., &lines));
    }

    #[test]
    fn reuse_parts_checks_spans_first_line_and_control_metrics() {
        let make = || {
            let mut parts = text_parts("Title", TextAlign::Start, WhiteSpace::Normal);
            parts.first_line = Some(Arc::clone(&parts.root));
            parts.spans.push(Span {
                node: 3,
                parent: None,
                style: Arc::clone(&parts.root),
                edges: None,
                paint: None,
            });
            parts.items = vec![Item::Open(0), Item::Text(0), Item::Close(0)];
            parts.texts[0].span = Some(0);
            parts
        };
        let mut props = BoxProps::anonymous();
        props.intrinsic = [Some(80.), None];
        let mut ifc = Ifc::of_box(make(), 1, &props);
        let mut parts = make();
        assert!(ifc.reuse_parts(&parts, 2, &props));
        parts.spans[0].node = 4;
        assert!(!ifc.reuse_parts(&parts, 3, &props));
        parts.spans[0].node = 3;
        parts.first_line = None;
        assert!(!ifc.reuse_parts(&parts, 3, &props));
        let parts = make();
        props.fits_text = !props.fits_text;
        assert!(!ifc.reuse_parts(&parts, 3, &props));
        props.fits_text = !props.fits_text;
        props.writing_mode = WritingMode::VerticalRl;
        assert!(!ifc.reuse_parts(&parts, 3, &props));
        assert_eq!(ifc.box_index, 2);
    }

    #[test]
    fn simple_single_text_fast_path_matches_general_layout() {
        use crate::inline::lines;

        let measurer = HeadlessMeasurer;
        let modes = [
            WritingMode::HorizontalTb,
            WritingMode::VerticalRl,
            WritingMode::VerticalLr,
            WritingMode::SidewaysRl,
            WritingMode::TurnedLr,
            WritingMode::SidewaysLr,
        ];
        let cases = [
            ("Item 42", TextAlign::Start, WhiteSpace::Normal),
            ("kind 3", TextAlign::Center, WhiteSpace::Normal),
            ("546 KB", TextAlign::Right, WhiteSpace::Normal),
            ("SingleWord", TextAlign::End, WhiteSpace::Nowrap),
        ];
        for (mode, (content, align, ws)) in modes
            .into_iter()
            .flat_map(|mode| cases.map(|case| (mode, case)))
        {
            let mut fast = Ifc::new(text_parts(content, align, ws));
            let mut general = Ifc::new(text_parts(content, align, ws));
            fast.mode = mode;
            general.mode = mode;
            general.ensure_chunks();
            if mode == WritingMode::HorizontalTb && content == "Item 42" {
                check_wrapped_metrics(&mut general, &measurer);
                general.ensure_chunks();
            }
            assert_eq!(
                fast.max_content(&measurer),
                lines::build(&general, &measurer, f32::INFINITY, false).width
            );
            assert_eq!(
                fast.min_content(&measurer),
                lines::min_content(&general, &measurer)
            );
            for width in [320., f32::INFINITY] {
                let expected = lines::build(&general, &measurer, width, true);
                let got_size = fast.size(width, &measurer);
                assert_eq!(got_size, [expected.width, expected.height]);
                let got_layout = fast.layout(width, &measurer);
                assert_eq!(*got_layout, expected);
                assert!(
                    fast.chunks.is_none(),
                    "fast path must never build ChunkPool"
                );
            }
        }
    }

    fn check_wrapped_metrics(ifc: &mut Ifc, measurer: &HeadlessMeasurer) {
        let expected = crate::inline::lines::build(ifc, measurer, 30., true);
        assert!(expected.lines.len() > 1);
        let metrics = ifc.horizontal_metrics(30., &[], LeafPass::Independent, measurer);
        assert_eq!(
            metrics,
            (
                expected.height,
                Some(expected.first_baseline),
                Some(expected.last_baseline)
            )
        );
        let (_, lines) = ifc.laid.clone().expect("saved line geometry");
        assert_eq!(*lines, expected);
        ifc.compact_after_layout();
        assert_eq!(ifc.size(30., measurer), [expected.width, expected.height]);
        assert!(ifc.chunks.is_none());
        assert!(Arc::ptr_eq(&lines, &ifc.layout(30., measurer)));
        assert!(!Arc::ptr_eq(&lines, &ifc.layout(35., measurer)));
    }
}
