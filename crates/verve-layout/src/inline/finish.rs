//! Finishing a line: taking the spaces off its end, justifying and aligning it, giving its boxes
//! their heights, and turning what it holds into the fragments and span boxes a caller reads.

use std::ops::Range;
use std::sync::Arc;

use verve_dom::Rect;
use verve_dom::fxhash::FxHashMap;

use super::axes;
use super::breaks::is_cjk;
use super::chunks::Piece;
use super::ifc::{Ifc, TextItem};
use super::lines::{Acc, Placed, item_text, trims};
use super::space::WhiteSpace;
use super::spacing_trim::{CharTrim, LineTrims, compute_line_trims};
use super::style::{TextAlign, TextAlignLast, TextStyle};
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
    has_floats: bool,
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
        let line_y = if has_floats { acc.y } else { y };
        let slot_left = if has_floats { acc.slot_left } else { 0. };
        let (line, end) = one(
            ifc,
            measurer,
            acc,
            width,
            line_y,
            has_floats,
            (last, ellipsis),
            geometry,
        );
        y = line_y + line.rect.height;
        reach = reach.max(slot_left + end);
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

fn prepare_line_widths(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    acc: &mut Acc,
    fl_style: Option<&TextStyle>,
    start: f32,
    (block_width, slot_width): (f32, f32),
    clamped: bool,
) -> LineTrims {
    let fl_metrics_differ = fl_style.is_some_and(|fl| {
        fl.font != ifc.root.font
            || (fl.size - ifc.root.size).abs() > 0.01
            || fl.transform != ifc.root.transform
    });
    trim(ifc, acc, start, slot_width);
    if fl_metrics_differ && let Some(fl) = fl_style {
        let mut x = start;
        for placed in &mut acc.placed {
            placed.width =
                super::lines::piece_width_for(ifc, measurer, &placed.piece, block_width, Some(fl));
            placed.x = x;
            x += placed.width;
        }
        acc.x = x;
    }
    let mut line_trims = if !fl_metrics_differ && ifc.has_cjk_punct {
        compute_line_trims(ifc, measurer, acc, start)
    } else {
        LineTrims::default()
    };
    let overflow = acc.x > slot_width + EPSILON && slot_width.is_finite();
    if clamped || (overflow && ifc.clips && ifc.root.ellipsis) {
        ellipsize(ifc, measurer, acc, slot_width, start, clamped);
        if line_trims.has_any() {
            line_trims.per_placed.truncate(acc.placed.len());
            if let (Some(last_placed), Some(last_trims)) =
                (acc.placed.last(), line_trims.per_placed.last_mut())
                && let Piece::Text { b, .. } = last_placed.piece
            {
                last_trims.retain(|t| t.byte < b);
            }
        }
    }
    line_trims
}

/// One line as a box, and how far its content reaches from its slot start.
#[allow(clippy::too_many_arguments)]
fn one(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    mut acc: Acc,
    block_width: f32,
    y: f32,
    has_floats: bool,
    (last, clamped): (bool, bool),
    geometry: bool,
) -> (LineBox, f32) {
    let slot_left = if has_floats { acc.slot_left } else { 0. };
    let slot_width = if has_floats && block_width.is_finite() {
        (acc.slot_right - acc.slot_left).max(0.)
    } else {
        block_width
    };
    let start = start_of(ifc, &acc, block_width);
    let fl_style = acc
        .first
        .then(|| ifc.first_line())
        .flatten()
        .map(Arc::as_ref);
    let line_trims = prepare_line_widths(
        ifc,
        measurer,
        &mut acc,
        fl_style,
        start,
        (block_width, slot_width),
        clamped,
    );
    let align = align_of(ifc, &acc, slot_width, last);
    let (widths, end) = widths_of(ifc, &acc, &align, geometry);
    let basis = super::lines::basis(block_width);
    let mut solved = vertical::solve(ifc, &acc, basis);
    if let Some(fl) = fl_style {
        let (fl_above, fl_below) = vertical::extents(fl, ifc.mode);
        let cur_below = (solved.height - solved.baseline).max(0.);
        let above = solved.baseline.max(fl_above);
        let below = cur_below.max(fl_below);
        solved.baseline = above;
        solved.height = above + below;
    }
    let place = Geometry {
        ifc,
        measurer,
        first_line: fl_style,
        width: block_width,
        slot_left,
        slot_width,
        offset: align.offset,
        baseline: y + solved.baseline,
    };
    let line_width = if slot_width.is_finite() {
        slot_width
    } else {
        end
    };
    let (fragments, spans) = if geometry {
        let mut fragments = Vec::new();
        let mut spans = Vec::new();
        place.fragments(
            &acc,
            &widths,
            &line_trims,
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
    let mut line = LineBox {
        rect: Rect::new(slot_left, y, line_width, solved.height),
        baseline: y + solved.baseline,
        fragments,
        spans,
    };
    if axes::is_flipped(ifc.mode) {
        turn_over(&mut line);
    }
    (line, end)
}

/// Turns a line about its middle, for a block whose lines have their foot towards the line before.
fn turn_over(line: &mut LineBox) {
    let edges = 2. * line.rect.y + line.rect.height;
    let turn = |rect: &mut Rect| rect.y = edges - rect.y - rect.height;
    line.baseline = edges - line.baseline;
    for fragment in &mut line.fragments {
        match fragment {
            Fragment::Text(text) => text.baseline = edges - text.baseline,
            Fragment::Atomic { rect, .. } => turn(rect),
        }
    }
    for span in &mut line.spans {
        turn(&mut span.rect);
    }
}

/// Where content starts on the line: honors `text-indent` including `hanging` and `each-line`.
fn start_of(ifc: &Ifc, acc: &Acc, width: f32) -> f32 {
    let is_first = acc.first || (ifc.root.indent_each_line && acc.after_forced);
    if is_first ^ ifc.root.indent_hanging {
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
    let is_last_line = last || acc.forced;
    let effective = if is_last_line && ifc.root.align_last != TextAlignLast::Auto {
        match ifc.root.align_last {
            TextAlignLast::Left => TextAlign::Left,
            TextAlignLast::Right => TextAlign::Right,
            TextAlignLast::Center => TextAlign::Center,
            TextAlignLast::Justify => TextAlign::Justify,
            TextAlignLast::Start => TextAlign::Start,
            TextAlignLast::End => TextAlign::End,
            TextAlignLast::Auto => ifc.root.align,
        }
    } else {
        ifc.root.align
    };
    let free = (width - acc.x).max(0.);
    let rtl = ifc.root.rtl;
    let (start, end) = (0., free);
    let offset = match effective {
        TextAlign::Center => free / 2.,
        TextAlign::End => end,
        TextAlign::Left if rtl => end,
        TextAlign::Right if !rtl => end,
        _ => start,
    };
    let justify = effective == TextAlign::Justify
        && (!is_last_line || ifc.root.align_last == TextAlignLast::Justify)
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

/// 试算只读行尾，不为每个片段分配坐标表。两条路径按相同的顺序累加两端对齐的间距。
fn widths_of(ifc: &Ifc, acc: &Acc, align: &Align, geometry: bool) -> (Vec<(f32, f32)>, f32) {
    let mut x = acc.placed.first().map_or(acc.x, |first| first.x);
    let mut widths = if geometry {
        Vec::with_capacity(acc.placed.len())
    } else {
        Vec::new()
    };
    for placed in &acc.placed {
        let natural = placed.width;
        let grown = if align.extra == 0. {
            0.
        } else {
            match placed.piece {
                Piece::Text { item, a, b } => item_text(ifc, item).map_or(0., |text| {
                    align.extra
                        * count_text_gaps(align.gap, &text.processed.text[a as usize..b as usize])
                            as f32
                }),
                _ => 0.,
            }
        };
        let width = natural + grown;
        if geometry {
            widths.push((x, width));
        }
        x += width;
    }
    (widths, x)
}

/// Where a line's boxes are, in the block's content box.
struct Geometry<'a> {
    ifc: &'a Ifc,
    measurer: &'a dyn TextMeasurer,
    first_line: Option<&'a TextStyle>,
    width: f32,
    slot_left: f32,
    slot_width: f32,
    offset: f32,
    /// The line's baseline, from the top of the block's content.
    baseline: f32,
}

impl Geometry<'_> {
    /// The left edge of something that starts `x` from the start edge and is `w` wide.
    fn left(&self, x: f32, w: f32) -> f32 {
        if self.ifc.root.rtl && self.slot_width.is_finite() {
            self.slot_left + self.slot_width - (x + self.offset) - w
        } else {
            self.slot_left + x + self.offset
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fragments(
        &self,
        acc: &Acc,
        places: &[(f32, f32)],
        line_trims: &LineTrims,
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
                    let frag = if let Some(fl) = self.first_line
                        && !text.generated
                        && Arc::ptr_eq(&text.style, &ifc.root)
                    {
                        first_line_fragment(
                            text,
                            a as usize..b as usize,
                            fl,
                            self.measurer,
                            align,
                            at,
                            baseline,
                        )
                    } else {
                        text_fragment(
                            text,
                            a as usize..b as usize,
                            line_trims.for_placed(index),
                            align,
                            at,
                            baseline,
                        )
                    };
                    out.push(Fragment::Text(frag));
                }
                Piece::Atomic(slot) => {
                    let atom = &ifc.atoms[slot as usize];
                    let basis = super::lines::basis(self.width);
                    let left = atom.margin[3].resolve(basis);
                    let top = atom.baseline_from_top(basis, ifc.mode);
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
                &[],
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
            sideways: root.orientation.sideways("…"),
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
        let (above, below) = vertical::letters(&info.style.metrics, self.ifc.mode);
        let (inset_top, inset_bottom) = info.vertical_insets(basis);
        let base = self.baseline + solved.of_span(Some(span));
        let y0 = base - above - inset_top;
        let y1 = base + below + inset_bottom;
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
/// (justified lines, ligatures, reordered glyphs, punctuation trims, or zero-glyph characters).
#[allow(clippy::too_many_arguments)]
fn fallback_stops(
    text: &TextItem,
    a: usize,
    b: usize,
    base: f32,
    width: f32,
    extra: f32,
    prefix: Option<&[(u32, u32)]>,
    char_trims: &[CharTrim],
) -> Box<[Stop]> {
    let slice = &text.processed.text[a..b];
    let mut stops = Vec::with_capacity(slice.len() + 1);
    let mut trim_idx = 0usize;
    let mut cum_trim = 0.0_f32;
    for (idx, (rel, _)) in slice.char_indices().enumerate() {
        let byte = a + rel;
        while trim_idx < char_trims.len() && (char_trims[trim_idx].byte as usize) < byte {
            cum_trim += char_trims[trim_idx].halt.advance_delta;
            trim_idx += 1;
        }
        let grown = prefix.map_or(0., |p| extra * p[idx].1 as f32);
        stops.push(Stop {
            byte: text.source(byte),
            x: text.x_at_byte(byte) - base + grown + cum_trim,
        });
    }
    stops.push(Stop {
        byte: text.source(b),
        x: width,
    });
    stops.into_boxed_slice()
}

/// Builds a `::first-line`-styled text fragment by reshaping `text[range]` with `fl`.
fn first_line_fragment(
    text: &TextItem,
    range: Range<usize>,
    fl: &TextStyle,
    measurer: &dyn TextMeasurer,
    align: &Align,
    x: f32,
    baseline: f32,
) -> TextFragment {
    let (a, b) = (range.start, range.end);
    let raw = &text.processed.text[a..b];
    let shaped_text = match fl.transform {
        super::space::Transform::Uppercase if fl.transform != text.style.transform => {
            std::borrow::Cow::Owned(raw.to_uppercase())
        }
        super::space::Transform::Lowercase if fl.transform != text.style.transform => {
            std::borrow::Cow::Owned(raw.to_lowercase())
        }
        _ => std::borrow::Cow::Borrowed(raw),
    };
    let run = measurer.shape(&shaped_text, fl.font, fl.size);
    let justify = align.extra != 0.;
    let prefix = justify.then(|| gap_prefix_bytes(align.gap, &shaped_text, 0));
    let total_gaps = prefix
        .as_deref()
        .and_then(|p| p.last())
        .map_or(0, |&(_, g)| g);
    let glyphs: Glyphs = if !justify {
        Arc::clone(&run.glyphs).into()
    } else {
        run.glyphs
            .iter()
            .map(|glyph| {
                let grown = prefix.as_deref().map_or(0., |p| {
                    let idx = p.partition_point(|&(byte, _)| byte <= glyph.byte);
                    align.extra * p[idx.saturating_sub(1)].1 as f32
                });
                PlacedGlyph {
                    x: glyph.x + grown,
                    ..glyph
                }
            })
            .collect()
    };
    let width = run.width + align.extra * total_gaps as f32;
    TextFragment {
        node: text.node,
        range: text.source(a)..text.source(b),
        font: run.font,
        size: run.size,
        glyphs,
        x,
        width,
        baseline,
        paint: Arc::clone(&fl.default_paint),
        sideways: fl.orientation.sideways(&shaped_text),
        generated: text.generated,
        select_none: fl.select_none,
        is_marker: false,
        extra: None,
    }
}

fn fragment_glyphs(
    text: &TextItem,
    range: Range<usize>,
    base: f32,
    align: &Align,
    prefix: Option<&[(u32, u32)]>,
    char_trims: &[CharTrim],
) -> Glyphs {
    let (a, b) = (range.start, range.end);
    let first_byte = a as u32;
    let justify = align.extra != 0.;
    let has_trims = !char_trims.is_empty();
    // Text without spacing, justification, or punctuation trims is placed as it was shaped: the
    // fragment reads its part of the run's glyphs, moved to its own left edge.
    let shared = (!text.has_shifts() && !justify && !has_trims)
        .then(|| text.glyph_range(a, b))
        .flatten();
    match shared {
        Some(range) => Glyphs::part(&text.run.glyphs, range, -base, first_byte),
        None => text
            .glyphs_of(a, b)
            .into_iter()
            .map(|glyph| {
                let grown = prefix.map_or(0., |p| {
                    let idx = p.partition_point(|&(byte, _)| byte <= glyph.byte);
                    align.extra * p[idx.saturating_sub(1)].1 as f32
                });
                let (trim_cum, trim_offset, glyph_id) = if has_trims {
                    let mut cum = 0.0_f32;
                    let mut off = 0.0_f32;
                    let mut id = glyph.id;
                    for t in char_trims {
                        if t.byte < glyph.byte {
                            cum += t.halt.advance_delta;
                        } else if t.byte == glyph.byte {
                            id = t.halt.glyph_id;
                            off = t.halt.offset_delta;
                            break;
                        } else {
                            break;
                        }
                    }
                    (cum, off, id)
                } else {
                    (0., 0., glyph.id)
                };
                PlacedGlyph {
                    id: glyph_id,
                    x: glyph.x + text.shift_at_byte(glyph.byte) - base
                        + grown
                        + trim_cum
                        + trim_offset,
                    byte: glyph.byte - first_byte,
                    ..glyph
                }
            })
            .collect(),
    }
}

/// The fragment for processed UTF-8 bytes `range` of a text item: its glyphs and caret positions
/// from the fragment's own left edge.
fn text_fragment(
    text: &TextItem,
    range: Range<usize>,
    char_trims: &[CharTrim],
    align: &Align,
    x: f32,
    baseline: f32,
) -> TextFragment {
    let (a, b) = (range.start, range.end);
    let slice = &text.processed.text[a..b];
    let base = text.x_at_byte(a);
    let justify = align.extra != 0.;
    let has_trims = !char_trims.is_empty();
    let prefix = justify.then(|| gap_prefix_bytes(align.gap, slice, a));
    let total_gaps = prefix
        .as_deref()
        .and_then(|p| p.last())
        .map_or(0, |&(_, g)| g);
    let trim_total: f32 = char_trims.iter().map(|t| t.halt.advance_delta).sum();
    let glyphs = fragment_glyphs(text, range, base, align, prefix.as_deref(), char_trims);
    let width = (text.width(a, b) + trim_total + align.extra * total_gaps as f32).max(0.);
    let bullet = text.bullet();
    let is_marker =
        bullet.is_some() || (text.generated && text.source_len == 0 && text.run.glyphs.is_empty());
    let can_derive_stops = !justify
        && !has_trims
        && !text.has_order()
        && ((text.ascii_direct && !text.has_shifts()) || every_char_has_glyph(slice, &glyphs));
    let stops = (!can_derive_stops).then(|| {
        fallback_stops(
            text,
            a,
            b,
            base,
            width,
            align.extra,
            prefix.as_deref(),
            char_trims,
        )
    });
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
        sideways: text.style.orientation.sideways(slice),
        generated: text.generated,
        select_none: text.style.select_none,
        is_marker,
        extra,
    }
}
