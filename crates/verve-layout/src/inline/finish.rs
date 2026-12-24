//! Finishing a line: taking the spaces off its end, justifying and aligning it, giving its boxes
//! their heights, and turning what it holds into the fragments and span boxes a caller reads.

use std::ops::Range;
use std::sync::Arc;

use verve_dom::Rect;
use verve_dom::fxhash::FxHashMap;

use super::breaks::is_cjk;
use super::chunks::Piece;
use super::ifc::{Ifc, TextItem};
use super::lines::{Acc, Placed, item_text, piece_width, trims};
use super::space::WhiteSpace;
use super::style::TextAlign;
use super::vertical::{self, Solved};
use super::{Fragment, FragmentExtras, InlineLayout, LineBox, SpanBox, Stop, TextFragment};
use crate::measure::{Glyphs, PlacedGlyph, ShapedRun, TextMeasurer};

const EPSILON: f32 = 0.01;

/// Where a line may be stretched by `text-align: justify`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Gap {
    None,
    /// After each space.
    Space,
    /// Between two characters of Chinese, Japanese or Korean text.
    Cjk,
}

/// A line's alignment, in the direction of the text.
#[derive(Copy, Clone, Debug)]
struct Align {
    /// How far the content starts from the start edge.
    offset: f32,
    /// What each gap grows by.
    extra: f32,
    gap: Gap,
}

/// The lines of an inline formatting context, laid out. Without `geometry` the lines have their
/// boxes and baselines but no fragments or span boxes: enough to tell how big they are.
pub(super) fn all(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    mut lines: Vec<Acc>,
    width: f32,
    geometry: bool,
) -> InlineLayout {
    let clamped = clamp(ifc, &mut lines);
    let count = lines.len();
    let mut out: Vec<LineBox> = Vec::with_capacity(count);
    let mut y = 0.;
    let mut reach = 0f32;
    for (at, acc) in lines.into_iter().enumerate() {
        let last = at + 1 == count;
        let ellipsis = clamped && last;
        let (line, end) = one(ifc, measurer, acc, width, y, (last, ellipsis), geometry);
        y += line.rect.height;
        reach = reach.max(end);
        out.push(line);
    }
    InlineLayout {
        height: y,
        first_baseline: out.first().map_or(0., |line| line.baseline),
        last_baseline: out.last().map_or(0., |line| line.baseline),
        width: reach,
        lines: out.into_boxed_slice(),
    }
}

/// `-webkit-line-clamp`: the lines after the n-th are dropped. Answers whether any were.
fn clamp(ifc: &Ifc, lines: &mut Vec<Acc>) -> bool {
    let Some(max) = ifc.root.line_clamp else {
        return false;
    };
    if !(ifc.webkit_box && ifc.clips) || lines.len() <= max as usize {
        return false;
    }
    lines.truncate(max as usize);
    true
}

/// One line as a box, and how far its content reaches.
fn one(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    mut acc: Acc,
    width: f32,
    y: f32,
    (last, clamped): (bool, bool),
    geometry: bool,
) -> (LineBox, f32) {
    let start = start_of(ifc, &acc, width);
    trim(ifc, &mut acc, start, width);
    let overflow = acc.x > width + EPSILON && width.is_finite();
    if clamped || (overflow && ifc.clips && ifc.root.ellipsis) {
        ellipsize(ifc, measurer, &mut acc, width, start, clamped);
    }
    let end = acc.x;
    let align = align_of(ifc, &acc, width, last);
    let widths = widths_of(ifc, &acc.placed, &align, width);
    // A justified line is as long as its block; the boxes of its elements end there.
    let end = widths.last().map_or(end, |(x, w)| x + w);
    let basis = super::lines::basis(width);
    let solved = vertical::solve(ifc, &acc, basis);
    let place = Geometry {
        ifc,
        width,
        offset: align.offset,
        baseline: y + solved.baseline,
    };
    let line_width = if width.is_finite() { width } else { end };
    let (fragments, spans) = if geometry {
        let mut fragments = Vec::new();
        let mut spans = Vec::new();
        place.fragments(
            &acc,
            &widths,
            &align,
            &solved,
            y + solved.baseline,
            &mut fragments,
        );
        place.spans(&acc, &widths, &solved, end, &mut spans);
        (fragments.into_boxed_slice(), spans.into_boxed_slice())
    } else {
        (Box::default(), Box::default())
    };
    let line = LineBox {
        rect: Rect::new(0., y, line_width, solved.height),
        baseline: y + solved.baseline,
        fragments,
        spans,
    };
    (line, end)
}

/// Where content starts on the line: the indent on the first.
fn start_of(ifc: &Ifc, acc: &Acc, width: f32) -> f32 {
    if acc.first {
        ifc.root.indent.resolve(width)
    } else {
        0.
    }
}

/// Takes the spaces off the end of the line (they take no room) and sets every piece's place
/// again. With `pre-wrap` the spaces are kept as the line's hanging spaces; a line a newline
/// ends keeps them in its text instead, unless they overflow it (CSS Text 3 §4.1.3).
fn trim(ifc: &Ifc, acc: &mut Acc, start: f32, width: f32) {
    let overflow = acc.x > width + EPSILON && width.is_finite();
    let forced = acc.forced;
    let mut hung: Vec<Placed> = Vec::new();
    for placed in acc.placed.iter_mut().rev() {
        match placed.piece {
            Piece::Text { item, a, b } => {
                let Some(text) = item_text(ifc, item) else {
                    break;
                };
                let mode = text.style.white_space;
                if !trims(mode) || (mode == WhiteSpace::PreWrap && forced && !overflow) {
                    break;
                }
                let (a_usize, b_usize) = (a as usize, b as usize);
                let bytes = text.processed.text.as_bytes();
                let mut kept = b_usize;
                while kept > a_usize && bytes[kept - 1] == b' ' {
                    kept -= 1;
                }
                if mode == WhiteSpace::PreWrap && kept < b_usize {
                    hung.push(Placed {
                        piece: Piece::Text {
                            item,
                            a: kept as u32,
                            b,
                        },
                        x: 0.,
                        width: text.width(kept, b_usize),
                        span: placed.span,
                    });
                }
                placed.piece = Piece::Text {
                    item,
                    a,
                    b: kept as u32,
                };
                placed.width = text.width(a_usize, kept);
                if kept > a_usize || kept == b_usize {
                    break;
                }
            }
            Piece::Close(_) | Piece::Open(_) | Piece::Break if placed.width == 0. => {}
            _ => break,
        }
    }
    acc.placed
        .retain(|placed| !matches!(placed.piece, Piece::Text { a, b, .. } if a == b));
    hung.reverse();
    acc.hung = hung;
    reflow(&mut acc.placed, start);
    acc.x = acc.placed.last().map_or(start, |last| last.x + last.width);
}

fn reflow(placed: &mut [Placed], start: f32) {
    let mut x = start;
    for piece in placed {
        piece.x = x;
        x += piece.width;
    }
}

/// Ends the line with an `…` when its content overflows (or `force`, for the last line of a
/// clamped block), cutting what does not leave room for it.
fn ellipsize(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    acc: &mut Acc,
    limit: f32,
    start: f32,
    force: bool,
) {
    let root = &ifc.root;
    let run = measurer.shape("\u{2026}", root.font, root.size);
    if acc.x + run.width <= limit + EPSILON {
        if force {
            acc.ellipsis = Some((acc.x, run));
        }
        return;
    }
    let target = limit - run.width;
    let mut kept: Vec<Placed> = Vec::new();
    let mut x = start;
    for placed in std::mem::take(&mut acc.placed) {
        if x + placed.width <= target + EPSILON {
            x += placed.width;
            kept.push(placed);
            continue;
        }
        if let Piece::Text { item, a, b } = placed.piece
            && let Some(text) = item_text(ifc, item)
        {
            let (a_usize, b_usize) = (a as usize, b as usize);
            let mut cut = a_usize;
            for (rel, ch) in text.processed.text[a_usize..b_usize].char_indices() {
                let next = a_usize + rel + ch.len_utf8();
                if x + text.width(a_usize, next) <= target + EPSILON {
                    cut = next;
                } else {
                    break;
                }
            }
            if cut > a_usize {
                x += text.width(a_usize, cut);
                kept.push(Placed {
                    piece: Piece::Text {
                        item,
                        a,
                        b: cut as u32,
                    },
                    width: text.width(a_usize, cut),
                    ..placed
                });
            }
        }
        break;
    }
    acc.placed = kept;
    acc.x = x;
    acc.ellipsis = Some((x, run));
}

/// How far the line starts from the edge, and what each gap grows by.
fn align_of(ifc: &Ifc, acc: &Acc, width: f32, last: bool) -> Align {
    let none = Align {
        offset: 0.,
        extra: 0.,
        gap: Gap::None,
    };
    if !width.is_finite() {
        return none;
    }
    let free = (width - acc.x).max(0.);
    let rtl = ifc.root.rtl;
    let (start, end) = (0., free);
    let offset = match ifc.root.align {
        TextAlign::Center => free / 2.,
        TextAlign::End => end,
        TextAlign::Left if rtl => end,
        TextAlign::Right if !rtl => end,
        _ => start,
    };
    let justify = ifc.root.align == TextAlign::Justify
        && !last
        && !acc.forced
        && ifc.root.white_space.wraps()
        && acc.ellipsis.is_none();
    if !justify {
        return Align { offset, ..none };
    }
    let (gap, count) = count_gaps(ifc, &acc.placed);
    if count == 0 || width - acc.x <= EPSILON {
        return Align { offset, ..none };
    }
    Align {
        offset: 0.,
        extra: (width - acc.x) / count as f32,
        gap,
    }
}

/// Counts the gaps inside `slice` that `text-align: justify` stretches.
fn count_text_gaps(gap: Gap, slice: &str) -> usize {
    match gap {
        Gap::None => 0,
        Gap::Space => slice
            .chars()
            .filter(|&ch| matches!(ch, ' ' | '\u{A0}'))
            .count(),
        Gap::Cjk => {
            let mut count = 0;
            let mut prev: Option<char> = None;
            for ch in slice.chars() {
                if prev.is_some_and(is_cjk) && is_cjk(ch) {
                    count += 1;
                }
                prev = Some(ch);
            }
            count
        }
    }
}

fn count_gaps(ifc: &Ifc, placed: &[Placed]) -> (Gap, usize) {
    for gap in [Gap::Space, Gap::Cjk] {
        let count: usize = placed
            .iter()
            .filter_map(|placed| match placed.piece {
                Piece::Text { item, a, b } => {
                    let text = item_text(ifc, item)?;
                    Some(count_text_gaps(
                        gap,
                        &text.processed.text[a as usize..b as usize],
                    ))
                }
                _ => None,
            })
            .sum();
        if count > 0 {
            return (gap, count);
        }
    }
    (Gap::None, 0)
}

/// Returns `(processed_byte, gaps_before)` for each character boundary in `slice` plus the end.
fn gap_prefix_bytes(gap: Gap, slice: &str, base_byte: usize) -> Vec<(u32, u32)> {
    let mut prefix = Vec::with_capacity(slice.len() + 1);
    let mut seen = 0u32;
    let mut iter = slice.char_indices().peekable();
    while let Some((rel, ch)) = iter.next() {
        prefix.push(((base_byte + rel) as u32, seen));
        let is_gap = match gap {
            Gap::None => false,
            Gap::Space => matches!(ch, ' ' | '\u{A0}'),
            Gap::Cjk => is_cjk(ch) && iter.peek().is_some_and(|&(_, next)| is_cjk(next)),
        };
        seen += u32::from(is_gap);
    }
    prefix.push(((base_byte + slice.len()) as u32, seen));
    prefix
}

/// The width of each placed piece once the gaps have grown, and where it starts.
fn widths_of(ifc: &Ifc, placed: &[Placed], align: &Align, width: f32) -> Vec<(f32, f32)> {
    let mut x = placed.first().map_or(0., |first| first.x);
    placed
        .iter()
        .map(|placed| {
            let natural = piece_width(ifc, &placed.piece, width);
            let grown = if align.extra == 0. {
                0.
            } else {
                match placed.piece {
                    Piece::Text { item, a, b } => item_text(ifc, item).map_or(0., |text| {
                        align.extra
                            * count_text_gaps(
                                align.gap,
                                &text.processed.text[a as usize..b as usize],
                            ) as f32
                    }),
                    _ => 0.,
                }
            };
            let at = x;
            x += natural + grown;
            (at, natural + grown)
        })
        .collect()
}

/// Where a line's boxes are, in the block's content box.
struct Geometry<'a> {
    ifc: &'a Ifc,
    width: f32,
    offset: f32,
    /// The line's baseline, from the top of the block's content.
    baseline: f32,
}

impl Geometry<'_> {
    /// The left edge of something that starts `x` from the start edge and is `w` wide.
    fn left(&self, x: f32, w: f32) -> f32 {
        if self.ifc.root.rtl && self.width.is_finite() {
            self.width - (x + self.offset) - w
        } else {
            x + self.offset
        }
    }

    fn fragments(
        &self,
        acc: &Acc,
        places: &[(f32, f32)],
        align: &Align,
        solved: &Solved,
        line_baseline: f32,
        out: &mut Vec<Fragment>,
    ) {
        let ifc = self.ifc;
        let last = acc.placed.len().saturating_sub(1);
        for (index, (placed, (x, w))) in acc.placed.iter().zip(places).enumerate() {
            match placed.piece {
                Piece::Text { item, a, b } => {
                    let Some(text) = item_text(ifc, item) else {
                        continue;
                    };
                    // The spaces that hang after the text are in its fragment.
                    let b = match joined_hang(acc) {
                        Some(end) if index == last => end,
                        _ => b,
                    };
                    let baseline = self.baseline + solved.of_span(text.span);
                    let at = self.left(*x, *w);
                    out.push(Fragment::Text(text_fragment(
                        text,
                        a as usize..b as usize,
                        align,
                        at,
                        baseline,
                    )));
                }
                Piece::Atomic(slot) => {
                    let atom = &ifc.atoms[slot as usize];
                    let basis = super::lines::basis(self.width);
                    let left = atom.margin[3].resolve(basis);
                    let top = atom.baseline_from_top(basis);
                    let above =
                        self.baseline + solved.atoms.get(&slot).copied().unwrap_or(0.) - top;
                    out.push(Fragment::Atomic {
                        node: atom.node,
                        rect: Rect::new(
                            self.left(*x, *w) + left,
                            above,
                            atom.size[0],
                            atom.size[1],
                        ),
                    });
                }
                _ => {}
            }
        }
        self.hung(acc, places, solved, out);
        if let Some((x, run)) = &acc.trailing_hyphen {
            out.push(Fragment::Text(self.ellipsis(*x, run, line_baseline)));
        }
        if let Some((x, run)) = &acc.ellipsis {
            out.push(Fragment::Text(self.ellipsis(*x, run, line_baseline)));
        }
    }

    /// The spaces that hang past the end of the line, after the text.
    fn hung(&self, acc: &Acc, places: &[(f32, f32)], solved: &Solved, out: &mut Vec<Fragment>) {
        let none = Align {
            offset: 0.,
            extra: 0.,
            gap: Gap::None,
        };
        let mut at = places.last().map_or(acc.x, |(x, w)| x + w);
        let joined = usize::from(joined_hang(acc).is_some());
        if joined == 1 {
            at += acc.hung[0].width;
        }
        for hung in acc.hung.iter().skip(joined) {
            let Piece::Text { item, a, b } = hung.piece else {
                continue;
            };
            let Some(text) = item_text(self.ifc, item) else {
                continue;
            };
            let baseline = self.baseline + solved.of_span(text.span);
            let left = self.left(at, hung.width);
            out.push(Fragment::Text(text_fragment(
                text,
                a as usize..b as usize,
                &none,
                left,
                baseline,
            )));
            at += hung.width;
        }
    }

    fn ellipsis(&self, x: f32, run: &Arc<ShapedRun>, baseline: f32) -> TextFragment {
        let root = &self.ifc.root;
        let extra = run.glyphs.is_empty().then(|| {
            Box::new(FragmentExtras {
                bullet: None,
                byte_map: None,
                stops: Some(
                    vec![
                        Stop { byte: 0, x: 0. },
                        Stop {
                            byte: 0,
                            x: run.width,
                        },
                    ]
                    .into_boxed_slice(),
                ),
            })
        });
        TextFragment {
            node: self.ifc.node,
            range: 0..0,
            font: run.font,
            size: run.size,
            glyphs: Arc::clone(&run.glyphs).into(),
            x: self.left(x, run.width),
            width: run.width,
            baseline,
            paint: Arc::clone(&root.default_paint),
            generated: true,
            select_none: true,
            is_marker: true,
            extra,
        }
    }

    /// The border box of each inline element with content on the line.
    fn spans(
        &self,
        acc: &Acc,
        places: &[(f32, f32)],
        solved: &Solved,
        end: f32,
        out: &mut Vec<SpanBox>,
    ) {
        let mut extents: FxHashMap<u32, (f32, f32, bool, bool)> = FxHashMap::default();
        for span in &acc.carried {
            extents.insert(*span, (0., end, false, false));
        }
        let basis = super::lines::basis(self.width);
        for (placed, (x, w)) in acc.placed.iter().zip(places) {
            match placed.piece {
                Piece::Open(span) => {
                    let margin = self.ifc.spans[span as usize].margin_at(3, basis);
                    extents.insert(span, (x + margin, end, true, false));
                }
                Piece::Close(span) => {
                    let margin = self.ifc.spans[span as usize].margin_at(1, basis);
                    if let Some(entry) = extents.get_mut(&span) {
                        entry.1 = x + w - margin;
                        entry.3 = true;
                    }
                }
                _ => {}
            }
        }
        let mut spans: Vec<u32> = solved.spans.keys().copied().collect();
        spans.sort_unstable();
        for span in spans {
            let Some((x0, x1, starts, ends)) = extents.get(&span).copied() else {
                continue;
            };
            let rect = self.span_rect(span, (x0, x1), solved);
            out.push(SpanBox {
                node: self.ifc.spans[span as usize].node,
                rect,
                starts,
                ends,
                paint: self.ifc.spans[span as usize].paint.clone(),
            });
        }
    }

    fn span_rect(&self, span: u32, (x0, x1): (f32, f32), solved: &Solved) -> Rect {
        let info = &self.ifc.spans[span as usize];
        let basis = super::lines::basis(self.width);
        let metrics = &info.style.metrics;
        let (inset_top, inset_bottom) = info.vertical_insets(basis);
        let base = self.baseline + solved.of_span(Some(span));
        let y0 = base - metrics.ascent - inset_top;
        let y1 = base + metrics.descent + inset_bottom;
        let left = self.left(x0, x1 - x0);
        Rect::new(left, y0, x1 - x0, y1 - y0)
    }
}

/// Where the hanging spaces of a line end in the text item of its last piece when they follow it
/// directly: they are then part of that piece's fragment.
fn joined_hang(acc: &Acc) -> Option<u32> {
    let (Some(last), Some(hung)) = (acc.placed.last(), acc.hung.first()) else {
        return None;
    };
    match (last.piece, hung.piece) {
        (
            Piece::Text { item, b, .. },
            Piece::Text {
                item: other,
                a,
                b: end,
            },
        ) if item == other && a == b => Some(end),
        _ => None,
    }
}

/// Returns true when every character in `slice` has at least one matching glyph at its exact
/// relative byte offset and `glyphs` is ordered by relative byte with no extra out-of-boundary
/// entries. Under this condition `TextFragment::stops` can be derived on demand from `glyphs`.
fn every_char_has_glyph(slice: &str, glyphs: &Glyphs) -> bool {
    let mut gi = 0;
    let len = glyphs.len();
    for (rel, _) in slice.char_indices() {
        let target = rel as u32;
        if gi >= len || glyphs.byte_at(gi) != target {
            return false;
        }
        gi += 1;
        while gi < len && glyphs.byte_at(gi) == target {
            gi += 1;
        }
    }
    gi == len
}

/// Builds explicit caret stops for fragments whose stops cannot be derived directly from `glyphs`
/// (justified lines, ligatures, reordered glyphs, or zero-glyph characters).
fn fallback_stops(
    text: &TextItem,
    a: usize,
    b: usize,
    base: f32,
    width: f32,
    extra: f32,
    prefix: Option<&[(u32, u32)]>,
) -> Box<[Stop]> {
    let slice = &text.processed.text[a..b];
    let mut stops = Vec::with_capacity(slice.len() + 1);
    for (idx, (rel, _)) in slice.char_indices().enumerate() {
        let byte = a + rel;
        let grown = prefix.map_or(0., |p| extra * p[idx].1 as f32);
        stops.push(Stop {
            byte: text.source(byte),
            x: text.x_at_byte(byte) - base + grown,
        });
    }
    stops.push(Stop {
        byte: text.source(b),
        x: width,
    });
    stops.into_boxed_slice()
}

/// The fragment for processed UTF-8 bytes `range` of a text item: its glyphs and caret positions
/// from the fragment's own left edge.
fn text_fragment(
    text: &TextItem,
    range: Range<usize>,
    align: &Align,
    x: f32,
    baseline: f32,
) -> TextFragment {
    let (a, b) = (range.start, range.end);
    let slice = &text.processed.text[a..b];
    let base = text.x_at_byte(a);
    let first_byte = a as u32;
    let justify = align.extra != 0.;
    let prefix = justify.then(|| gap_prefix_bytes(align.gap, slice, a));
    let total_gaps = prefix
        .as_deref()
        .and_then(|p| p.last())
        .map_or(0, |&(_, g)| g);
    // Text without spacing or justification is placed as it was shaped: the fragment reads its
    // part of the run's glyphs, moved to its own left edge.
    let shared = (!text.has_shifts() && !justify)
        .then(|| text.glyph_range(a, b))
        .flatten();
    let glyphs = match shared {
        Some(range) => Glyphs::part(&text.run.glyphs, range, -base, first_byte),
        None => text
            .glyphs_of(a, b)
            .into_iter()
            .map(|glyph| {
                let grown = prefix.as_deref().map_or(0., |p| {
                    let idx = p.partition_point(|&(byte, _)| byte <= glyph.byte);
                    align.extra * p[idx.saturating_sub(1)].1 as f32
                });
                PlacedGlyph {
                    x: glyph.x + text.shift_at_byte(glyph.byte) - base + grown,
                    byte: glyph.byte - first_byte,
                    ..glyph
                }
            })
            .collect(),
    };
    let width = text.width(a, b) + align.extra * total_gaps as f32;
    let bullet = text.bullet();
    let is_marker =
        bullet.is_some() || (text.generated && text.source_len == 0 && text.run.glyphs.is_empty());
    let can_derive_stops = !justify
        && !text.has_order()
        && ((text.ascii_direct && !text.has_shifts()) || every_char_has_glyph(slice, &glyphs));
    let stops = (!can_derive_stops)
        .then(|| fallback_stops(text, a, b, base, width, align.extra, prefix.as_deref()));
    let byte_map = can_derive_stops
        .then(|| text.processed.map.slice_runs(a as u32, b as u32))
        .flatten();
    let extra = (bullet.is_some() || byte_map.is_some() || stops.is_some()).then(|| {
        Box::new(FragmentExtras {
            bullet,
            byte_map,
            stops,
        })
    });
    TextFragment {
        node: text.node,
        range: if is_marker {
            0..0
        } else {
            text.source(a)..text.source(b)
        },
        font: text.run.font,
        size: text.run.size,
        glyphs,
        x,
        width,
        baseline,
        paint: text.paint.clone(),
        generated: text.generated,
        select_none: text.style.select_none,
        is_marker,
        extra,
    }
}
