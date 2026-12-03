//! Collecting the content of an inline formatting context: the text of a block and what is in it
//! (inline elements, `<br>`, atomic inlines, generated text), white space processed and the text
//! shaped, in the order a line reads it.

use std::collections::HashMap;
use std::sync::Arc;

use verve_dom::css::{PseudoElement, Style};
use verve_dom::{NodeId, Snapshot};

use super::ifc::{Atom, Item, Parts, Span, TextItem, glyph_order, stops_of};
use super::space::{CharMap, Flow, Processed, Segment, WhiteSpace, process};
use super::style::{self, Env, TextDecoration, TextStyle};
use crate::cache::LayoutCache;
use crate::marker::{Bullet, Symbol};
use crate::measure::ShapedRun;

/// One thing the tree builder found in the content of a block, in document order.
#[derive(Clone, Debug)]
pub(crate) enum Plan {
    /// A text node, whose text takes the style of its `parent` element.
    Text { node: NodeId, parent: NodeId },
    /// What an element's `::before` or `::after` generates, in the style of the box.
    Generated {
        owner: NodeId,
        text: String,
        style: Arc<Style>,
    },
    /// The bullet of an `inside` list marker, in the marker's style: a space of the width Chromium
    /// gives it, with the dot drawn in it.
    Bullet {
        owner: NodeId,
        symbol: Symbol,
        style: Arc<Style>,
    },
    /// A box with no width and no glyphs in the style of an `outside` list marker, which makes the
    /// line it is in as high as the marker's font and line height ask.
    Strut { owner: NodeId, style: Arc<Style> },
    /// The start of an inline element.
    Open(NodeId),
    /// The end of the inline element opened last.
    Close,
    /// An inline element goes on after a block box that split it (the part after the block): it
    /// has no start edge, as a box that is sliced has its start only on the first part.
    Resume(NodeId),
    /// An inline element is split by a block box: this part has no end edge.
    Pause,
    /// `<br>`.
    Break,
    /// `<wbr>`.
    WordBreak,
    /// An atomic inline, whose box is `box_index` in the tree.
    Atomic { node: NodeId, box_index: usize },
}

/// Whether text takes room in a block: it has something besides collapsible white space.
fn text_is_content(text: &str, white_space: WhiteSpace) -> bool {
    if text.chars().any(|ch| !ch.is_whitespace()) {
        return true;
    }
    match white_space {
        WhiteSpace::Normal | WhiteSpace::Nowrap => false,
        WhiteSpace::PreLine => text.contains('\n'),
        WhiteSpace::Pre | WhiteSpace::PreWrap | WhiteSpace::BreakSpaces => !text.is_empty(),
    }
}

/// Whether a run of content makes lines: something is on them (text that is not collapsed away,
/// a `<br>`, an atomic inline, an inline element with margin, border or padding). A block holding a run that does not has no inline content.
pub(crate) fn has_content(snapshot: &Snapshot, plans: &[Plan]) -> bool {
    plans.iter().any(|plan| match plan {
        Plan::Atomic { .. } | Plan::Break | Plan::Bullet { .. } => true,
        Plan::Generated { text, .. } => !text.is_empty(),
        Plan::Text { node, parent } => {
            let text = snapshot
                .dom
                .get(*node)
                .and_then(|found| found.data())
                .unwrap_or("");
            let mode = snapshot
                .style(*parent, "white-space")
                .map_or(WhiteSpace::Normal, WhiteSpace::parse);
            text_is_content(text, mode)
        }
        // An inline element with a margin, a border or padding takes room even when it is empty
        // (CSS 2.1 §9.4.2).
        Plan::Open(node) | Plan::Resume(node) => style::has_edges(snapshot, *node),
        Plan::Close | Plan::Pause | Plan::WordBreak | Plan::Strut { .. } => false,
    })
}

/// Collects the plans of one block into [`Parts`].
pub(crate) struct Collector<'a> {
    env: &'a Env<'a>,
    owner: NodeId,
    root: Arc<TextStyle>,
    /// What the ancestors of the block draw through its text.
    inherited: Vec<TextDecoration>,
    styles: HashMap<NodeId, Arc<TextStyle>>,
    flow: Flow,
    items: Vec<Item>,
    spans: Vec<Span>,
    atoms: Vec<Atom>,
    stack: Vec<usize>,
    /// Unconsumed `::first-letter` text style for this block container, if any.
    first_letter: Option<Arc<TextStyle>>,
}

impl<'a> Collector<'a> {
    /// A collector for the block `owner`. `inherited` is the decorations its ancestors pass down.
    pub(crate) fn new(
        env: &'a Env<'a>,
        owner: NodeId,
        inherited: Vec<TextDecoration>,
        cache: &mut LayoutCache,
    ) -> Self {
        let root = style::read_cached(env, owner, cache);
        let mut styles = HashMap::new();
        styles.insert(owner, root.clone());
        let first_letter = env
            .snapshot
            .pseudo
            .get(&(owner, PseudoElement::FirstLetter))
            .map(|pseudo| {
                let mut merged = env.snapshot.node_style(owner).cloned().unwrap_or_default();
                for (k, v) in pseudo.style.iter() {
                    merged.insert(k.clone(), v.clone());
                }
                Arc::new(style::read_generated(env, owner, &merged))
            });
        Self {
            env,
            owner,
            root,
            inherited,
            styles,
            flow: Flow::new(),
            items: Vec::new(),
            spans: Vec::new(),
            atoms: Vec::new(),
            stack: Vec::new(),
            first_letter,
        }
    }

    pub(crate) fn plan(&mut self, plan: &Plan, cache: &mut LayoutCache) {
        match plan {
            Plan::Text { node, parent } => self.text(*node, *parent, cache),
            Plan::Generated { owner, text, style } => self.generated(*owner, text, style),
            Plan::Bullet {
                owner,
                symbol,
                style,
            } => self.bullet(*owner, Some(*symbol), style),
            Plan::Strut { owner, style } => self.bullet(*owner, None, style),
            Plan::Open(node) => self.open(*node, false, cache),
            Plan::Resume(node) => self.open(*node, true, cache),
            Plan::Close => self.close(false),
            Plan::Pause => self.close(true),
            Plan::Break => {
                self.flow.newline();
                self.items.push(Item::Break);
            }
            Plan::WordBreak => self.items.push(Item::WordBreak),
            Plan::Atomic { node, box_index } => self.atomic(*node, *box_index, cache),
        }
    }

    /// The content, with the facts about the block that decide `text-overflow` and the clamp.
    pub(crate) fn finish(mut self, clips: bool, webkit_box: bool) -> Parts {
        self.items.shrink_to_fit();
        self.spans.shrink_to_fit();
        self.atoms.shrink_to_fit();
        Parts {
            node: self.owner,
            root: self.root,
            items: self.items,
            spans: self.spans,
            atoms: self.atoms,
            clips,
            webkit_box,
        }
    }

    fn style_of(&mut self, node: NodeId, cache: &mut LayoutCache) -> Arc<TextStyle> {
        let env = self.env;
        self.styles
            .entry(node)
            .or_insert_with(|| style::read_cached(env, node, cache))
            .clone()
    }

    /// The decorations drawn through text inside the open elements, not counting the innermost
    /// one (its own are the text's style's).
    fn passed_down(&self) -> Vec<TextDecoration> {
        let mut passed = self.inherited.clone();
        if self.stack.is_empty() {
            return passed;
        }
        passed.extend(self.root.decorations.iter().cloned());
        for span in &self.stack[..self.stack.len() - 1] {
            passed.extend(self.spans[*span].style.decorations.iter().cloned());
        }
        passed
    }

    /// Starts an inline element; when it `resumes` after a block, it has no start edge.
    fn open(&mut self, node: NodeId, resumes: bool, cache: &mut LayoutCache) {
        let style = self.style_of(node, cache);
        let mut edges = style::edges_of(self.env, node);
        if resumes {
            edges.cut(3);
        }
        self.spans.push(Span {
            node,
            parent: self.stack.last().copied(),
            style,
            edges,
            paint: style::span_paint(self.env, node),
        });
        let index = self.spans.len() - 1;
        self.stack.push(index);
        self.items.push(Item::Open(index));
    }

    /// Ends the inline element opened last; when a block `splits` it, this part has no end edge.
    fn close(&mut self, splits: bool) {
        if let Some(span) = self.stack.pop() {
            if splits {
                self.spans[span].edges.cut(1);
            }
            self.items.push(Item::Close(span));
        }
    }

    fn atomic(&mut self, node: NodeId, box_index: usize, cache: &mut LayoutCache) {
        let style = self.style_of(node, cache);
        self.atoms.push(Atom {
            node,
            box_index,
            style,
            margin: style::margins_of(self.env, node),
            size: [0.; 2],
            baseline: None,
            max_width: 0.,
            min_width: 0.,
            avail: None,
            avail_h: None,
        });
        self.flow.atomic();
        self.items.push(Item::Atomic(self.atoms.len() - 1));
    }

    fn text(&mut self, node: NodeId, parent: NodeId, cache: &mut LayoutCache) {
        let Some(source) = self
            .env
            .snapshot
            .dom
            .get(node)
            .and_then(|found| found.data())
        else {
            return;
        };
        let style = self.style_of(parent, cache);
        let segments = process(
            source,
            style.white_space,
            style.transform,
            style.tab_size,
            &mut self.flow,
        );
        let mut segments = segments.into_iter().peekable();
        while let Some(segment) = segments.next() {
            match segment {
                Segment::Newline(_) => self.items.push(Item::Break),
                Segment::Text(processed) => {
                    // A text ends where the newline after it is, or at the end of the node.
                    let end = match segments.peek() {
                        Some(Segment::Newline(byte)) => *byte,
                        _ => source.len() as u32,
                    };
                    self.push_text(node, &style, processed, end, false);
                }
            }
        }
    }

    fn generated(&mut self, owner: NodeId, text: &str, style: &Arc<Style>) {
        let style = Arc::new(style::read_generated(self.env, owner, style));
        let segments = process(
            text,
            style.white_space,
            style.transform,
            style.tab_size,
            &mut self.flow,
        );
        // Where a piece of the text ends in `text`: at the newline after it, or at the end.
        let mut segments = segments.into_iter().peekable();
        while let Some(segment) = segments.next() {
            match segment {
                Segment::Newline(_) => self.items.push(Item::Break),
                Segment::Text(processed) => {
                    let end = match segments.peek() {
                        Some(Segment::Newline(byte)) => *byte,
                        _ => text.len() as u32,
                    };
                    self.push_text(owner, &style, processed, end, true);
                }
            }
        }
    }

    /// The bullet of an `inside` marker: one unbreakable character with no glyphs and the width of
    /// the bullet, which the painter draws the dot in.
    /// Without a symbol it is the strut of an `outside` marker: no width, nothing drawn.
    fn bullet(&mut self, owner: NodeId, symbol: Option<Symbol>, style: &Arc<Style>) {
        let style = Arc::new(style::read_generated(self.env, owner, style));
        let width = symbol.map_or(0., |_| Bullet::advance(style.metrics.ascent, style.size));
        let run = Arc::new(ShapedRun {
            font: style.font,
            size: style.size,
            glyphs: Arc::from(Vec::new()),
            width,
        });
        let paint = Arc::new(style.paint(&self.passed_down()));
        if symbol.is_some() {
            self.flow.atomic();
        }
        self.items.push(Item::Text(TextItem {
            node: owner,
            generated: true,
            span: self.stack.last().copied(),
            bullet: symbol.map(|symbol| Bullet {
                symbol,
                ascent: style.metrics.ascent,
                rtl: style.rtl,
            }),
            style,
            paint,
            processed: Processed {
                text: "\u{2060}".to_owned(),
                map: vec![CharMap { byte: 0, source: 0 }],
            },
            chars: vec!['\u{2060}'],
            run,
            order: Vec::new(),
            stops: vec![0., width],
            shifts: vec![0., 0.],
            source_len: 0,
        }));
    }

    fn push_text(
        &mut self,
        node: NodeId,
        style: &Arc<TextStyle>,
        processed: Processed,
        source_len: u32,
        generated: bool,
    ) {
        if !generated
            && self.first_letter.is_some()
            && let Some((fl_start, fl_end)) = first_letter_range(&processed.text)
        {
            let fl_style = self.first_letter.take().expect("checked");
            if fl_start > 0 {
                let (head, head_src_end) = slice_processed(&processed, 0, fl_start, source_len);
                self.push_text_run(node, style, head, head_src_end, false);
            }
            let (mid, mid_src_end) = slice_processed(&processed, fl_start, fl_end, source_len);
            self.push_text_run(node, &fl_style, mid, mid_src_end, false);
            if fl_end < processed.text.len() {
                let (tail, tail_src_end) =
                    slice_processed(&processed, fl_end, processed.text.len(), source_len);
                self.push_text_run(node, style, tail, tail_src_end, false);
            }
            return;
        }
        self.push_text_run(node, style, processed, source_len, generated);
    }

    fn push_text_run(
        &mut self,
        node: NodeId,
        style: &Arc<TextStyle>,
        mut processed: Processed,
        source_len: u32,
        generated: bool,
    ) {
        let measurer = self.env.measurer;
        let run = measurer.shape(&processed.text, style.font, style.size);
        // Built a character at a time: what the growth left over is let go, as the item is kept.
        processed.text.shrink_to_fit();
        processed.map.shrink_to_fit();
        let mut chars: Vec<char> = processed.text.chars().collect();
        chars.shrink_to_fit();
        let (stops, shifts) = stops_of(
            &run,
            &processed,
            &chars,
            style.letter_spacing,
            style.word_spacing,
        );
        let paint = Arc::new(style.paint(&self.passed_down()));
        let mut order = glyph_order(&run);
        order.shrink_to_fit();
        self.items.push(Item::Text(TextItem {
            node,
            generated,
            bullet: None,
            span: self.stack.last().copied(),
            style: style.clone(),
            paint,
            processed,
            chars,
            run,
            order,
            stops,
            shifts,
            source_len,
        }));
    }
}

/// Finds the byte range `[start..end)` of the CSS `::first-letter` cluster in `text`:
/// skips leading whitespace, includes leading opening punctuation, the first non-whitespace
/// base character (plus combining marks), and any immediately trailing closing punctuation.
fn first_letter_range(text: &str) -> Option<(usize, usize)> {
    let mut iter = text.char_indices().peekable();
    while iter.peek().is_some_and(|&(_, ch)| ch.is_whitespace()) {
        iter.next();
    }
    let &(start, _) = iter.peek()?;
    let is_open_punct = |ch: char| {
        matches!(
            ch,
            '"' | '\'' | '(' | '[' | '{' | '«' | '“' | '‘' | '「' | '『' | '（' | '【' | '¡' | '¿'
        )
    };
    let is_close_punct = |ch: char| {
        matches!(
            ch,
            '"' | '\'' | ')' | ']' | '}' | '»' | '”' | '’' | '」' | '』' | '）' | '】'
        )
    };
    let mut end = start;
    while let Some(&(idx, ch)) = iter.peek() {
        if is_open_punct(ch) {
            end = idx + ch.len_utf8();
            iter.next();
        } else {
            break;
        }
    }
    if let Some((idx, ch)) = iter.next() {
        end = idx + ch.len_utf8();
        while let Some(&(cidx, cch)) = iter.peek() {
            if super::breaks::is_combining(cch) {
                end = cidx + cch.len_utf8();
                iter.next();
            } else {
                break;
            }
        }
        while let Some(&(pidx, pch)) = iter.peek() {
            if is_close_punct(pch) {
                end = pidx + pch.len_utf8();
                iter.next();
            } else {
                break;
            }
        }
    }
    (end > start).then_some((start, end))
}

fn slice_processed(
    processed: &Processed,
    lo: usize,
    hi: usize,
    source_len: u32,
) -> (Processed, u32) {
    let text = processed.text[lo..hi].to_owned();
    let map: Vec<CharMap> = processed
        .map
        .iter()
        .filter(|m| (m.byte as usize) >= lo && (m.byte as usize) < hi)
        .map(|m| CharMap {
            byte: m.byte - lo as u32,
            source: m.source,
        })
        .collect();
    let end_source = processed
        .map
        .iter()
        .find(|m| (m.byte as usize) >= hi)
        .map_or(source_len, |m| m.source);
    (Processed { text, map }, end_source)
}
