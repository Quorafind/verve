//! Filling lines: the chunks of an inline formatting context put on lines one after the other.
//!
//! This is the greedy algorithm every browser uses: a chunk goes on the line when it fits, on the
//! next one when it does not, and a chunk that is too wide for a line of its own is broken inside
//! when `overflow-wrap` allows. A finished line is handed to [`super::finish`], which trims it,
//! aligns it and gives its boxes their heights.

use super::InlineLayout;
use super::breaks::{OverflowWrap, is_combining};
use super::chunks::{Chunk, ChunkRef, Piece};
use super::finish;
use super::floats;
use super::ifc::{Ifc, TextItem};
use super::space::WhiteSpace;
use super::style::{TextStyle, TextWrapStyle};
use super::vertical;
use crate::measure::{ShapedRun, TextMeasurer};
use std::sync::Arc;
use taffy::FloatBand;

/// How much a chunk may overhang a line and still fit (floating point's, not the page's).
const EPSILON: f32 = 0.01;

/// A piece put on a line.
#[derive(Clone, Debug)]
pub(super) struct Placed {
    pub piece: Piece,
    /// From the start edge of the line, indent included.
    pub x: f32,
    pub width: f32,
    /// The innermost inline element the piece is in.
    pub span: Option<u32>,
}

/// A line being filled.
#[derive(Clone, Debug, Default)]
pub(super) struct Acc {
    pub placed: Vec<Placed>,
    /// The spaces `white-space: pre-wrap` lets hang past the end of the line: they stay in the
    /// line (a caret can stand in them) but take no room.
    pub hung: Vec<Placed>,
    /// Where the next piece goes.
    pub x: f32,
    /// A piece that takes room (text or an atomic inline) has been put.
    pub content: bool,
    /// The inline elements that were open when the line began.
    pub carried: Vec<u32>,
    /// A forced break ends the line.
    pub forced: bool,
    /// The first line of the block: it takes the indent.
    pub first: bool,
    /// Line begins immediately after a forced break (`<br>` or `\n`): takes `text-indent: each-line`.
    pub after_forced: bool,
    /// The ellipsis that ends the line, and where it goes.
    pub ellipsis: Option<(f32, Arc<ShapedRun>)>,
    /// Whether the most recently placed chunk on this line ended at a soft-hyphen opportunity.
    pub soft_hyphen: bool,
    /// Whether this line trimmed a trailing fullwidth closing punctuation to avoid wrapping
    /// (CSS Text 4 `text-spacing-trim: normal | space-first | trim-start`).
    pub trim_end_punct: bool,
    /// Visible `'-'` appended when this line broke at a soft-hyphen opportunity.
    pub trailing_hyphen: Option<(f32, Arc<ShapedRun>)>,
    /// Line box top coordinate when positioned around floats (`0.` otherwise).
    pub y: f32,
    /// Horizontal start of the available slot for this line (`0.` when no left float intrudes).
    pub slot_left: f32,
    /// Horizontal end of the available slot for this line (`width` when no right float intrudes).
    pub slot_right: f32,
}

/// The lines so far.
struct Filler<'a> {
    ifc: &'a Ifc,
    measurer: &'a dyn TextMeasurer,
    width: f32,
    bands: &'a [FloatBand],
    cur_y: f32,
    est_h: f32,
    cur_next_y: Option<f32>,
    cur_intruded: bool,
    lines: Vec<Acc>,
    current: Acc,
    /// The inline elements open now, outermost first.
    stack: Vec<u32>,
}

/// The lines of `ifc` at a content width of `width`; without `geometry`, only their boxes (see
/// [`finish::all`]).
pub(super) fn build(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    width: f32,
    geometry: bool,
) -> InlineLayout {
    build_with_floats(ifc, measurer, width, &[], geometry)
}

/// Fills lines greedily for `ifc` at target wrap width `wrap_width` (with optional `bands`).
fn fill_lines(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    wrap_width: f32,
    block_width: f32,
    bands: &[FloatBand],
) -> Vec<Acc> {
    let indent = if ifc.root.indent_hanging {
        0.
    } else {
        ifc.root.indent.resolve(block_width)
    };
    let has_floats = !bands.is_empty() && wrap_width.is_finite();
    let (above, below) = vertical::extents(&ifc.root, ifc.mode);
    let est_h = (above + below).max(1.);
    let first_slot = if has_floats {
        floats::slot_at(bands, wrap_width, 0., est_h)
    } else {
        floats::FloatSlot {
            left: 0.,
            right: wrap_width,
            next_y: None,
            intruded: false,
        }
    };
    let mut filler = Filler {
        ifc,
        measurer,
        width: wrap_width,
        bands: if has_floats { bands } else { &[] },
        cur_y: 0.,
        est_h,
        cur_next_y: first_slot.next_y,
        cur_intruded: first_slot.intruded,
        lines: Vec::new(),
        current: Acc {
            x: indent,
            first: true,
            y: 0.,
            slot_left: first_slot.left,
            slot_right: first_slot.right,
            ..Acc::default()
        },
        stack: Vec::new(),
    };
    let chunks = ifc.chunks();
    for idx in 0..chunks.len() {
        let Some(chunk) = chunks.get(idx) else {
            continue;
        };
        let next_fit = chunks
            .get(idx + 1)
            .filter(|_| chunk.soft_hyphen)
            .map(|next| {
                let (full, trailing) =
                    chunk_widths_for(ifc, measurer, next, wrap_width, filler.first_line_style());
                full - trailing
            });
        filler.place(chunk, next_fit);
    }
    filler.close()
}

/// Like [`build`], narrowing and shifting individual lines around active [`FloatBand`]s, and
/// applying `text-wrap: balance | pretty` line balancing when requested.
pub(super) fn build_with_floats(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    width: f32,
    bands: &[FloatBand],
    geometry: bool,
) -> InlineLayout {
    let has_floats = !bands.is_empty() && width.is_finite();
    let mut lines = fill_lines(ifc, measurer, width, width, bands);
    if !has_floats
        && width.is_finite()
        && ifc.root.line_clamp.is_none()
        && matches!(
            ifc.root.text_wrap_style,
            TextWrapStyle::Balance | TextWrapStyle::Pretty
        )
        && (2..=6).contains(&lines.len())
        && lines.iter().all(|line| !line.forced)
    {
        let target_count = lines.len();
        let should_balance = match ifc.root.text_wrap_style {
            TextWrapStyle::Balance => true,
            TextWrapStyle::Pretty => lines.last().is_some_and(|last| last.x < width * 0.35),
            TextWrapStyle::Auto => false,
        };
        if should_balance {
            let mut lo = min_content(ifc, measurer).min(width);
            let mut hi = width;
            let mut best = None;
            for _ in 0..10 {
                if hi - lo <= 1.0 {
                    break;
                }
                let mid = (lo + hi) * 0.5;
                let probe = fill_lines(ifc, measurer, mid, width, &[]);
                if probe.len() <= target_count {
                    hi = mid;
                    best = Some(probe);
                } else {
                    lo = mid;
                }
            }
            if let Some(balanced) = best {
                lines = balanced;
            }
        }
    }
    finish::all(ifc, measurer, lines, width, has_floats, geometry)
}

impl<'a> Filler<'a> {
    #[inline]
    fn first_line_style(&self) -> Option<&'a TextStyle> {
        if !self.current.first {
            return None;
        }
        let fl = self.ifc.first_line()?.as_ref();
        (fl.font != self.ifc.root.font
            || (fl.size - self.ifc.root.size).abs() > 0.01
            || fl.transform != self.ifc.root.transform)
            .then_some(fl)
    }

    #[inline]
    fn slot_width(&self) -> f32 {
        (self.current.slot_right - self.current.slot_left).max(0.)
    }

    /// Drops an empty narrowed line past the earliest intruding float edge until `needed` fits
    /// or no floats remain active at `self.cur_y`.
    fn drop_below_float_if_needed(&mut self, needed: f32) {
        if self.bands.is_empty() || self.current.content || !self.cur_intruded {
            return;
        }
        let max_steps = self.bands.len() + 2;
        for _ in 0..max_steps {
            if !self.cur_intruded || needed <= self.slot_width() - self.current.x + EPSILON {
                break;
            }
            let Some(next_y) = self.cur_next_y else {
                break;
            };
            if next_y <= self.cur_y + 0.001 {
                break;
            }
            self.cur_y = next_y;
            let slot = floats::slot_at(self.bands, self.width, self.cur_y, self.est_h);
            self.current.y = self.cur_y;
            self.current.slot_left = slot.left;
            self.current.slot_right = slot.right;
            self.cur_next_y = slot.next_y;
            self.cur_intruded = slot.intruded;
        }
    }

    /// Puts a chunk on the current line, or on the lines after it.
    fn place(&mut self, initial: ChunkRef<'_>, next_fit: Option<f32>) {
        let mut owned: Option<Chunk> = None;
        // 同一块换行重试时，只有首行字体变化才需要重新量宽。
        let mut retry = None;
        loop {
            let chunk = owned.as_ref().map_or(initial, Chunk::as_ref);
            let first_line = self.first_line_style();
            let (full, trailing) = retry.take().unwrap_or_else(|| {
                chunk_widths_for(self.ifc, self.measurer, chunk, self.width, first_line)
            });
            let fit = full - trailing;
            let (trim_delta, end_save) = if self.ifc.has_cjk_punct && first_line.is_none() {
                super::spacing_trim::chunk_trim_adjustment(
                    self.ifc,
                    self.measurer,
                    &self.current,
                    chunk,
                    self.width,
                )
            } else {
                (0., 0.)
            };
            let eff_fit = (fit + trim_delta).max(0.);
            if !self.current.content && self.cur_intruded {
                self.drop_below_float_if_needed(eff_fit);
            }
            let room = self.slot_width() - self.current.x;
            let hyphen_reserve =
                if chunk.soft_hyphen && next_fit.is_some_and(|nf| eff_fit + nf > room + EPSILON) {
                    let root = &self.ifc.root;
                    self.measurer.shape("-", root.font, root.size).width
                } else {
                    0.
                };
            if eff_fit + hyphen_reserve <= room + EPSILON {
                self.put(chunk, Some(full), trim_delta, false);
                return;
            }
            if end_save > 0. && eff_fit - end_save + hyphen_reserve <= room + EPSILON {
                self.put(chunk, Some(full), trim_delta - end_save, true);
                return;
            }
            if self.current.content {
                if first_line.is_none() {
                    retry = Some((full, trailing));
                }
                self.break_line(false);
                continue;
            }
            match split(self.ifc, chunk, room.max(0.), self.width) {
                Some((head, tail)) => {
                    self.put(head.as_ref(), None, 0., false);
                    self.break_line(false);
                    owned = Some(tail);
                }
                None => {
                    self.put(chunk, Some(full), trim_delta, false);
                    return;
                }
            }
        }
    }

    /// Adds the pieces of a chunk to the current line, and ends the line if the chunk forces it.
    fn put(
        &mut self,
        chunk: ChunkRef<'_>,
        full: Option<f32>,
        trim_delta: f32,
        trim_end_punct: bool,
    ) {
        let fl = self.first_line_style();
        let single = full.filter(|_| chunk.pieces.len() == 1);
        for piece in chunk.pieces {
            let width = single
                .unwrap_or_else(|| piece_width_for(self.ifc, self.measurer, piece, self.width, fl));
            if !self.join(piece, width) {
                self.current.placed.push(Placed {
                    piece: *piece,
                    x: self.current.x,
                    width,
                    span: self.stack.last().copied(),
                });
            }
            self.current.x += width;
            self.track(piece);
        }
        if trim_delta != 0. {
            self.current.x = (self.current.x + trim_delta).max(0.);
        }
        if trim_end_punct {
            self.current.trim_end_punct = true;
        }
        self.current.soft_hyphen = chunk.soft_hyphen;
        if chunk.forced {
            self.break_line(true);
        }
    }

    /// Makes a text piece part of the one before it when it carries on from it: a line holds one
    /// piece of a text node, not one for each word. Answers whether it did.
    fn join(&mut self, piece: &Piece, width: f32) -> bool {
        let Piece::Text { item, a, b } = *piece else {
            return false;
        };
        let Some(last) = self.current.placed.last_mut() else {
            return false;
        };
        match last.piece {
            Piece::Text {
                item: before,
                a: from,
                b: until,
            } if before == item && until == a => {
                last.piece = Piece::Text { item, a: from, b };
                last.width += width;
                true
            }
            _ => false,
        }
    }

    /// Keeps the stack of open elements and the line's content up to date.
    fn track(&mut self, piece: &Piece) {
        match piece {
            Piece::Open(span) => self.stack.push(*span),
            Piece::Close(span) => {
                if let Some(at) = self.stack.iter().rposition(|open| open == span) {
                    self.stack.truncate(at);
                }
            }
            Piece::Text { .. } | Piece::Atomic(_) => self.current.content = true,
            Piece::Break => {}
        }
    }

    /// Ends the current line and starts the next one in the elements that are open.
    fn break_line(&mut self, forced: bool) {
        let mut done = std::mem::replace(
            &mut self.current,
            Acc {
                carried: self.stack.clone(),
                after_forced: forced,
                slot_left: 0.,
                slot_right: self.width,
                ..Acc::default()
            },
        );
        let root = &self.ifc.root;
        let next_indented = (root.indent_each_line && forced) ^ root.indent_hanging;
        if next_indented && self.width.is_finite() {
            self.current.x = root.indent.resolve(self.width);
        }
        if !forced && done.soft_hyphen {
            let root = &self.ifc.root;
            let run = self.measurer.shape("-", root.font, root.size);
            done.trailing_hyphen = Some((done.x, run.clone()));
            done.x += run.width;
        }
        done.forced = forced;
        if !self.bands.is_empty() {
            let line_h = vertical::solve(self.ifc, &done, basis(self.width)).height;
            done.y = self.cur_y;
            self.cur_y += line_h;
            let slot = floats::slot_at(self.bands, self.width, self.cur_y, self.est_h);
            self.current.y = self.cur_y;
            self.current.slot_left = slot.left;
            self.current.slot_right = slot.right;
            self.cur_next_y = slot.next_y;
            self.cur_intruded = slot.intruded;
        }
        self.lines.push(done);
    }

    /// The last line is a line when it holds anything.
    fn close(mut self) -> Vec<Acc> {
        if self.current.content || !self.current.placed.is_empty() {
            if !self.bands.is_empty() {
                self.current.y = self.cur_y;
            }
            self.lines.push(self.current);
        }
        self.lines
    }
}

/// The width percentages of a line's boxes are shares of: its block's, none when it is unbounded.
pub(super) fn basis(width: f32) -> f32 {
    if width.is_finite() { width } else { 0. }
}

/// The width of a piece. A text piece is the width of its characters; the edges of an inline
/// element are its margins, borders and paddings; an atomic inline is its margin box.
pub(super) fn piece_width(ifc: &Ifc, piece: &Piece, width: f32) -> f32 {
    match piece {
        Piece::Text { item, a, b } => {
            item_text(ifc, *item).map_or(0., |text| text.width(*a as usize, *b as usize))
        }
        Piece::Open(span) => ifc.spans[*span as usize].side_width(3, width),
        Piece::Close(span) => ifc.spans[*span as usize].side_width(1, width),
        Piece::Atomic(slot) => {
            let atom = &ifc.atoms[*slot as usize];
            let own = if width.is_finite() {
                atom.size[0]
            } else {
                atom.max_width
            };
            atom.outer_width(own, width)
        }
        Piece::Break => 0.,
    }
}

pub(super) fn item_text(ifc: &Ifc, item: u32) -> Option<&TextItem> {
    ifc.texts.get(item as usize)
}

/// Measures `piece` using `first_line` font metrics when active on line 1 for plain root text.
pub(super) fn piece_width_for(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    piece: &Piece,
    width: f32,
    first_line: Option<&TextStyle>,
) -> f32 {
    if let (Some(fl), Piece::Text { item, a, b }) = (first_line, piece)
        && let Some(text) = item_text(ifc, *item)
        && !text.generated
        && Arc::ptr_eq(&text.style, &ifc.root)
    {
        let slice = &text.processed.text[*a as usize..*b as usize];
        return measurer.shape(slice, fl.font, fl.size).width;
    }
    piece_width(ifc, piece, width)
}

fn chunk_widths_for(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    chunk: ChunkRef<'_>,
    width: f32,
    first_line: Option<&TextStyle>,
) -> (f32, f32) {
    let Some(fl) = first_line else {
        return widths(ifc, chunk, width);
    };
    let full: f32 = chunk
        .pieces
        .iter()
        .map(|piece| piece_width_for(ifc, measurer, piece, width, Some(fl)))
        .sum();
    let mut trail = 0.;
    for piece in chunk.pieces.iter().rev() {
        match piece {
            Piece::Text { item, a, b } => {
                let Some(text) = item_text(ifc, *item) else {
                    break;
                };
                if !trims(text.style.white_space) {
                    break;
                }
                let (a, b) = (*a as usize, *b as usize);
                let bytes = text.processed.text.as_bytes();
                let mut start = b;
                while start > a && bytes[start - 1] == b' ' {
                    start -= 1;
                }
                if start < b {
                    let sp = &text.processed.text[start..b];
                    trail += if !text.generated && Arc::ptr_eq(&text.style, &ifc.root) {
                        measurer.shape(sp, fl.font, fl.size).width
                    } else {
                        text.width(start, b)
                    };
                }
                if start > a {
                    break;
                }
            }
            Piece::Break => {}
            other if piece_width_for(ifc, measurer, other, width, Some(fl)) == 0. => {}
            _ => break,
        }
    }
    (full, trail)
}

/// The width of a chunk, and of the space at its end that does not count when it ends a line.
fn widths(ifc: &Ifc, chunk: ChunkRef<'_>, width: f32) -> (f32, f32) {
    let full: f32 = chunk
        .pieces
        .iter()
        .map(|piece| piece_width(ifc, piece, width))
        .sum();
    (full, trailing_space(ifc, chunk, width))
}

/// Whether spaces at the end of a line are taken off it.
pub(super) fn trims(white_space: WhiteSpace) -> bool {
    !matches!(white_space, WhiteSpace::Pre | WhiteSpace::BreakSpaces)
}

/// The width of the spaces at the end of the chunk, skipping what takes no room.
fn trailing_space(ifc: &Ifc, chunk: ChunkRef<'_>, width: f32) -> f32 {
    let mut total = 0.;
    for piece in chunk.pieces.iter().rev() {
        match piece {
            Piece::Text { item, a, b } => {
                let Some(text) = item_text(ifc, *item) else {
                    return total;
                };
                if !trims(text.style.white_space) {
                    return total;
                }
                let (a, b) = (*a as usize, *b as usize);
                let bytes = text.processed.text.as_bytes();
                let mut start = b;
                while start > a && bytes[start - 1] == b' ' {
                    start -= 1;
                }
                total += text.width(start, b);
                if start > a {
                    return total;
                }
            }
            Piece::Break => {}
            other if piece_width(ifc, other, width) == 0. => {}
            _ => return total,
        }
    }
    total
}

/// Breaks a chunk too wide for a line of its own at a character, if the text allows it: the part
/// that fits in `room` (never less than one character) and the rest.
fn split(ifc: &Ifc, chunk: ChunkRef<'_>, room: f32, width: f32) -> Option<(Chunk, Chunk)> {
    let mut used = 0.;
    for (at, piece) in chunk.pieces.iter().enumerate() {
        let Piece::Text { item, a, b } = *piece else {
            used += piece_width(ifc, piece, width);
            continue;
        };
        let (a, b) = (a as usize, b as usize);
        let text = item_text(ifc, item)?;
        let whole = text.width(a, b);
        // overflow-wrap 不能为 nowrap 或 pre 建立新的换行机会。
        if !text.style.white_space.wraps()
            || !text.style.overflow_wrap.breaks_words()
            || used + whole <= room + EPSILON
        {
            used += whole;
            continue;
        }
        let before = chunk.pieces[..at]
            .iter()
            .any(|piece| matches!(piece, Piece::Text { .. } | Piece::Atomic(_)));
        if let Some(cut) = cut_point(text, (a, b), room - used, before) {
            return Some(cut_at(chunk, at, cut as u32));
        }
        used += whole;
    }
    None
}

/// The UTF-8 byte boundary of `text[a..b]` to cut before: the last one whose start is within
/// `room`, but at least after the first character when nothing is on the line yet, and never in
/// front of a combining mark. `None` when there is no place inside the piece.
fn cut_point(text: &TextItem, (a, b): (usize, usize), room: f32, before: bool) -> Option<usize> {
    let mut cut = if text.monotone_ascii_wrap {
        // 每行只读能容纳的字符和第一个超宽字符，避免在极窄列反复逆扫剩余长词。
        let start = text.x_at_byte(a);
        (a + 1..b)
            .take_while(|&at| text.x_at_byte(at) - start <= room + EPSILON)
            .last()
            .unwrap_or(a)
    } else {
        text.processed.text[a..b]
            .char_indices()
            .rev()
            .find(|&(rel, _)| text.width(a, a + rel) <= room + EPSILON)
            .map_or(a, |(rel, _)| a + rel)
    };
    if cut == a && !before {
        cut = text.next_char(a);
    }
    while cut < b && cut > a && is_combining(text.ch_at(cut)) {
        cut = text.prev_char(cut);
    }
    if cut == a && !before {
        cut = text.next_char(a);
        while cut < b && is_combining(text.ch_at(cut)) {
            cut = text.next_char(cut);
        }
    }
    (cut < b).then_some(cut)
}

/// The chunk cut inside its text piece `at`, so that the first part holds characters up to
/// `cut`.
fn cut_at(chunk: ChunkRef<'_>, at: usize, cut: u32) -> (Chunk, Chunk) {
    let mut head = Chunk::default();
    let mut tail = Chunk {
        forced: chunk.forced,
        ..Chunk::default()
    };
    for (index, piece) in chunk.pieces.iter().enumerate() {
        match (*piece, index.cmp(&at)) {
            (_, std::cmp::Ordering::Less) => head.pieces.push(*piece),
            (Piece::Text { item, a, b }, std::cmp::Ordering::Equal) => {
                if cut > a {
                    head.pieces.push(Piece::Text { item, a, b: cut });
                }
                tail.pieces.push(Piece::Text { item, a: cut, b });
            }
            _ => tail.pieces.push(*piece),
        }
    }
    (head, tail)
}

/// The width of the longest thing in the content that a line cannot break: the largest chunk,
/// without the space at its end (and accounting for `text-spacing-trim` when present).
pub(super) fn min_content(ifc: &Ifc, measurer: &dyn TextMeasurer) -> f32 {
    let mut widest = 0.0_f32;
    let mut prev_forced = false;
    for (idx, chunk) in ifc.chunks().iter().enumerate() {
        let mut w = min_of_chunk(ifc, chunk);
        if ifc.has_cjk_punct {
            let empty = Acc {
                first: idx == 0,
                after_forced: prev_forced,
                ..Acc::default()
            };
            let (trim_delta, end_save) =
                super::spacing_trim::chunk_trim_adjustment(ifc, measurer, &empty, chunk, 0.);
            w = (w + trim_delta - end_save).max(0.);
        }
        widest = widest.max(w);
        prev_forced = chunk.forced;
    }
    widest
}

fn min_of_chunk(ifc: &Ifc, chunk: ChunkRef<'_>) -> f32 {
    let mut total = 0.;
    for piece in chunk.pieces {
        total += match piece {
            Piece::Atomic(slot) => {
                let atom = &ifc.atoms[*slot as usize];
                atom.outer_width(atom.min_width, 0.)
            }
            Piece::Text { item, a, b } => item_text(ifc, *item).map_or(0., |text| {
                let (a, b) = (*a as usize, *b as usize);
                if text.style.white_space.wraps()
                    && text.style.overflow_wrap == OverflowWrap::Anywhere
                {
                    text.processed.text[a..b]
                        .char_indices()
                        .map(|(rel, ch)| text.width(a + rel, a + rel + ch.len_utf8()))
                        .fold(0., f32::max)
                } else {
                    text.width(a, b)
                }
            }),
            other => piece_width(ifc, other, 0.),
        };
    }
    total - trailing_space(ifc, chunk, 0.)
}

#[cfg(test)]
mod cut_tests {
    use super::*;
    use crate::inline::ifc::tests::text_parts;
    use crate::inline::style::TextAlign;
    use crate::measure::GlyphBuf;

    fn word(s: &str, spacing: f32, positions: &[f32]) -> TextItem {
        let mut item = text_parts(s, TextAlign::Start, WhiteSpace::Normal)
            .texts
            .remove(0);
        let style = Arc::make_mut(&mut item.style);
        style.overflow_wrap = OverflowWrap::Anywhere;
        style.letter_spacing = spacing;
        if !positions.is_empty() {
            let mut glyphs: Vec<_> = item.run.glyphs.iter().collect();
            assert_eq!(glyphs.len(), positions.len());
            for (glyph, &x) in glyphs.iter_mut().zip(positions) {
                glyph.x = x;
            }
            Arc::make_mut(&mut item.run).glyphs = GlyphBuf::from_placed(&glyphs);
        }
        TextItem::new(
            item.node,
            false,
            None,
            None,
            item.style,
            item.paint,
            item.processed,
            item.run,
            item.source_len,
        )
    }

    #[test]
    fn monotone_word_cuts_match_reverse_scan() {
        let text = word("abcdef", 0., &[0., 3.25, 3.25, 7., 8., 17.]);
        assert!(text.monotone_ascii_wrap);
        let mut reference = text.clone();
        reference.monotone_ascii_wrap = false;
        for a in 0..6 {
            for b in a + 1..=6 {
                for before in [false, true] {
                    for room in [-1., 0., 3.23, 3.24, 3.25, 7., 20.] {
                        assert_eq!(
                            cut_point(&text, (a, b), room, before),
                            cut_point(&reference, (a, b), room, before)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn word_cuts_keep_nonmonotone_and_combining_fallback() {
        let text = word("abcd", 0., &[0., 10., 4., 15.]);
        assert!(!text.monotone_ascii_wrap);
        assert_eq!(cut_point(&text, (0, 4), 5., false), Some(2));
        assert!(!word("abcd", -9., &[]).monotone_ascii_wrap);
        let combining = word("a\u{301}b", 0., &[]);
        assert!(!combining.monotone_ascii_wrap);
        assert_eq!(cut_point(&combining, (0, 4), 0., false), Some(3));
    }
}
