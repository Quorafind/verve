//! A line's height and where each box sits on it: `line-height`, `vertical-align` and the
//! baselines of text and atomic inlines.
//!
//! Each inline box has a line-height box: its font's ascent and descent grown or shrunk by half
//! the difference between its `line-height` and their sum above and below (CSS 2 §10.8.1). The
//! line is as tall as the boxes of all of them together once each is aligned to its parent's
//! baseline, and a box aligned `top` or `bottom` is put at the line's edge afterwards, making the
//! line taller if it does not fit.

use verve_dom::fxhash::FxHashMap;

use taffy::WritingMode;

use super::chunks::Piece;
use super::ifc::Ifc;
use super::lines::Acc;
use super::style::{LineHeight, TextStyle, VerticalAlign};
use crate::measure::FontMetrics;

/// `line-height` in pixels for text in `style`.
pub(super) fn line_height(style: &TextStyle) -> f32 {
    let metrics = &style.metrics;
    match style.line_height {
        LineHeight::Normal => metrics.ascent + metrics.descent + metrics.line_gap,
        LineHeight::Number(factor) => factor * style.size,
        LineHeight::Length(px) => px,
    }
}

/// How far the letters of a font reach over the baseline of a line of `mode` and under it. Letters
/// that stand upright on a vertical line are centred on it (CSS Writing Modes 4 §4.2), a whole
/// pixel apart when their height is odd, as in Chromium.
pub(crate) fn letters(metrics: &FontMetrics, mode: WritingMode) -> (f32, f32) {
    if !mode.has_central_baseline() {
        return (metrics.ascent, metrics.descent);
    }
    let height = metrics.ascent + metrics.descent;
    let below = (height / 2. + 1e-3).floor();
    (height - below, below)
}

/// How far a line-height box reaches above its baseline and below it.
///
/// As Chromium has it: the half of the leading above the box is rounded down to a whole pixel, and
/// what is below is what is left of the line height. A 24px font with a `line-height` of 20px has
/// 18 above its baseline and 2 below, not 18.5 and 1.5: the two boxes of a line then add up to
/// whole pixels when their fonts' metrics are whole.
pub(crate) fn extents(style: &TextStyle, mode: WritingMode) -> (f32, f32) {
    let (ascent, descent) = letters(&style.metrics, mode);
    let line = line_height(style);
    // The small allowance keeps a sum of metrics that is a hair under a whole number from rounding
    // down a whole pixel.
    let half = ((line - (ascent + descent)) / 2. + 1e-3).floor();
    (ascent + half, line - (ascent + half))
}

/// Where each box on a line is.
#[derive(Debug, Default)]
pub(super) struct Solved {
    pub height: f32,
    /// The baseline's distance from the top of the line.
    pub baseline: f32,
    /// How far below the line's baseline the baseline of each inline element, by index, is.
    pub spans: FxHashMap<u32, f32>,
    /// The same for each atomic inline's baseline, by index.
    pub atoms: FxHashMap<u32, f32>,
}

impl Solved {
    /// How far below the line's baseline the baseline of text in `span` is.
    pub(super) fn of_span(&self, span: Option<u32>) -> f32 {
        span.and_then(|span| self.spans.get(&span).copied())
            .unwrap_or(0.)
    }
}

/// What `vertical-align` asks of a box.
enum Shift {
    /// Its baseline this far below the parent's.
    By(f32),
    Top,
    Bottom,
}

/// Where a box of `size` over and under its baseline goes on a line of `mode`, by its style and
/// that of the element it is in.
fn shift(style: &TextStyle, parent: &TextStyle, size: (f32, f32), mode: WritingMode) -> Shift {
    let (above, below) = size;
    let (ascent, descent) = letters(&parent.metrics, mode);
    match style.vertical_align {
        VerticalAlign::Baseline => Shift::By(0.),
        VerticalAlign::Sub => Shift::By(parent.size / 5. + 1.),
        VerticalAlign::Super => Shift::By(-(parent.size / 3. + 1.)),
        VerticalAlign::TextTop => Shift::By(above - ascent),
        VerticalAlign::TextBottom => Shift::By(descent - below),
        VerticalAlign::Middle => Shift::By(-parent.metrics.x_height / 2. - (below - above) / 2.),
        VerticalAlign::BaselineMiddle => Shift::By(-(below - above) / 2.),
        VerticalAlign::Length(px) => Shift::By(-px),
        VerticalAlign::Percent(share) => Shift::By(-share * line_height(style)),
        VerticalAlign::Top => Shift::Top,
        VerticalAlign::Bottom => Shift::Bottom,
    }
}

/// Where a baseline is before the boxes aligned to the line's edges are known: this far from the
/// baseline of the nearest such box (`anchor`), or of the line.
#[derive(Copy, Clone, Debug, Default)]
struct Pos {
    from: f32,
    anchor: Option<usize>,
}

/// A box aligned to the line's top or bottom edge.
struct Edge {
    id: usize,
    top: bool,
    above: f32,
    below: f32,
}

/// What stands on a line: the inline elements with content, the text and the atomic inlines, the
/// last two with the element they are in.
struct Boxes {
    spans: Vec<u32>,
    texts: Vec<(Option<u32>, u32)>,
    atoms: Vec<(Option<u32>, u32)>,
}

fn boxes(acc: &Acc) -> Boxes {
    let mut spans: Vec<u32> = Vec::new();
    let mut texts = Vec::new();
    let mut atoms = Vec::new();
    let mut live = acc.carried.clone();
    for placed in &acc.placed {
        match placed.piece {
            // An element with nothing in it and no edges takes no part in the line's height.
            Piece::Open(span) => {
                live.push(span);
                if placed.width > 0. {
                    mark(&mut spans, &[span]);
                }
            }
            Piece::Close(span) => {
                if placed.width > 0. {
                    mark(&mut spans, &[span]);
                }
                live.retain(|open| *open != span);
            }
            Piece::Text { item, .. } => {
                mark(&mut spans, &live);
                texts.push((placed.span, item));
            }
            Piece::Atomic(slot) => {
                mark(&mut spans, &live);
                atoms.push((placed.span, slot));
            }
            Piece::Break => {}
        }
    }
    // The elements open at the start come before the ones opened on the line.
    let mut ordered = acc.carried.clone();
    ordered.extend(spans.iter().filter(|span| !acc.carried.contains(span)));
    Boxes {
        spans: ordered,
        texts,
        atoms,
    }
}

fn mark(list: &mut Vec<u32>, spans: &[u32]) {
    for span in spans {
        if !list.contains(span) {
            list.push(*span);
        }
    }
}

/// The line being worked out: how far it reaches above and below the baseline so far.
struct Solver<'a> {
    ifc: &'a Ifc,
    basis: f32,
    top: f32,
    bottom: f32,
    spans: FxHashMap<u32, Pos>,
    atoms: FxHashMap<u32, Pos>,
    edges: Vec<Edge>,
}

/// Where each box of the line goes, and how high the line is.
pub(super) fn solve(ifc: &Ifc, acc: &Acc, basis: f32) -> Solved {
    let (above, below) = extents(&ifc.root, ifc.mode);
    let mut solver = Solver {
        ifc,
        basis,
        top: -above,
        bottom: below,
        spans: FxHashMap::default(),
        atoms: FxHashMap::default(),
        edges: Vec::new(),
    };
    // 只有根样式文本时，每个片段只会重复合并同一组上下界。
    if ifc.spans.is_empty()
        && ifc.atoms.is_empty()
        && let [text] = ifc.texts.as_ref()
        && std::sync::Arc::ptr_eq(&text.style, &ifc.root)
    {
        return solver.resolve();
    }
    let found = boxes(acc);
    for span in &found.spans {
        solver.span(*span);
    }
    for (span, item) in &found.texts {
        solver.text(*span, *item);
    }
    for (span, slot) in &found.atoms {
        solver.atom(*span, *slot);
    }
    solver.resolve()
}

impl Solver<'_> {
    fn style_of(&self, span: Option<u32>) -> &TextStyle {
        match span {
            Some(span) => &self.ifc.spans[span as usize].style,
            None => &self.ifc.root,
        }
    }

    fn pos_of(&self, span: Option<u32>) -> Pos {
        span.and_then(|span| self.spans.get(&span).copied())
            .unwrap_or_default()
    }

    /// Takes the box into the line's height, unless it waits for the line's edge.
    fn reach(&mut self, pos: Pos, (above, below): (f32, f32)) {
        if pos.anchor.is_none() {
            self.top = self.top.min(pos.from - above);
            self.bottom = self.bottom.max(pos.from + below);
        }
    }

    /// Aligns a box of `style` in `parent`, or sets it aside for the line's edge as `id`.
    fn align(
        &mut self,
        parent: Option<u32>,
        id: usize,
        style: &TextStyle,
        size: (f32, f32),
    ) -> Pos {
        let at = self.pos_of(parent);
        match shift(style, self.style_of(parent), size, self.ifc.mode) {
            Shift::By(by) => Pos {
                from: at.from + by,
                anchor: at.anchor,
            },
            Shift::Top | Shift::Bottom if at.anchor.is_some() => at,
            edge => {
                let top = matches!(edge, Shift::Top);
                self.edges.push(Edge {
                    id,
                    top,
                    above: size.0,
                    below: size.1,
                });
                Pos {
                    from: 0.,
                    anchor: Some(id),
                }
            }
        }
    }

    fn span(&mut self, span: u32) {
        let ifc = self.ifc;
        let info = &ifc.spans[span as usize];
        let style = info.style.clone();
        let size = extents(&style, ifc.mode);
        let pos = self.align(info.parent, span as usize, &style, size);
        self.spans.insert(span, pos);
        self.reach(pos, size);
    }

    fn text(&mut self, span: Option<u32>, item: u32) {
        let ifc = self.ifc;
        let Some(text) = ifc.texts.get(item as usize) else {
            return;
        };
        let pos = self.pos_of(span);
        self.reach(pos, extents(&text.style, ifc.mode));
    }

    fn atom(&mut self, span: Option<u32>, slot: u32) {
        let ifc = self.ifc;
        let atom = &ifc.atoms[slot as usize];
        let style = atom.style.clone();
        let size = atom.extents(self.basis, ifc.mode);
        // The ids of atomic inlines count down from the top, away from the elements'.
        let pos = self.align(span, usize::MAX - slot as usize, &style, size);
        self.atoms.insert(slot, pos);
        self.reach(pos, size);
    }

    /// Grows the line for the boxes aligned to its edges, then reads every box's baseline.
    fn resolve(mut self) -> Solved {
        let tallest = |top: bool| {
            self.edges
                .iter()
                .filter(|edge| edge.top == top)
                .map(|edge| edge.above + edge.below)
                .fold(0., f32::max)
        };
        let (need_top, need_bottom) = (tallest(true), tallest(false));
        if need_top > self.bottom - self.top {
            self.bottom = self.top + need_top;
        }
        if need_bottom > self.bottom - self.top {
            self.top = self.bottom - need_bottom;
        }
        let anchored: FxHashMap<usize, f32> = self
            .edges
            .iter()
            .map(|edge| {
                let at = if edge.top {
                    self.top + edge.above
                } else {
                    self.bottom - edge.below
                };
                (edge.id, at)
            })
            .collect();
        let absolute =
            |pos: &Pos| pos.from + pos.anchor.and_then(|id| anchored.get(&id)).unwrap_or(&0.);
        Solved {
            height: self.bottom - self.top,
            baseline: -self.top,
            spans: self
                .spans
                .iter()
                .map(|(id, pos)| (*id, absolute(pos)))
                .collect(),
            atoms: self
                .atoms
                .iter()
                .map(|(id, pos)| (*id, absolute(pos)))
                .collect(),
        }
    }
}
