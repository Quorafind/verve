//! Cutting the content into chunks: the pieces between the places a line may break.
//!
//! The content is read as one string (text as it is, an atomic inline as U+FFFC, a `<br>` as a
//! newline, a `<wbr>` as a zero width space), UAX #14 says where a line may break in it, and
//! `word-break` and `white-space` add to those places and take from them. A chunk is what lies
//! between two places: the line builder puts it on a line whole, or starts a new line for it.

use super::breaks::{
    Hyphens, LineBreak, WordBreak, hyphenation_points, is_combining, is_opening_punctuation,
    opportunities, splits_letters,
};
use super::ifc::{Item, Span, TextItem};
use super::space::WhiteSpace;
use super::style::TextStyle;

/// A piece of a chunk (16 bytes).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum Piece {
    /// Processed UTF-8 bytes `a..b` of [`super::ifc::Ifc::texts`]`[item]`.
    Text {
        item: u32,
        a: u32,
        b: u32,
    },
    Open(u32),
    Close(u32),
    Atomic(u32),
    Break,
}

/// Bit flags packed into [`ChunkMeta::flags`].
const FLAG_FORCED: u8 = 1 << 0;
const FLAG_SOFT_HYPHEN: u8 = 1 << 1;

/// Metadata for one chunk inside a flattened [`ChunkPool`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct ChunkMeta {
    start: u32,
    end: u32,
    flags: u8,
}

/// Borrowed view of one chunk inside a [`ChunkPool`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ChunkRef<'a> {
    pub pieces: &'a [Piece],
    /// A forced break ends the chunk.
    pub forced: bool,
    /// This chunk ended at a soft hyphenation opportunity (`hyphens: auto` or U+00AD);
    /// if a line breaks immediately after it, a visible `'-'` is appended.
    pub soft_hyphen: bool,
}

/// Owned chunk used only when an overflowing chunk must be split inside a word.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Chunk {
    pub pieces: Vec<Piece>,
    pub forced: bool,
    pub soft_hyphen: bool,
}

impl Chunk {
    pub(crate) fn as_ref(&self) -> ChunkRef<'_> {
        ChunkRef {
            pieces: &self.pieces,
            forced: self.forced,
            soft_hyphen: self.soft_hyphen,
        }
    }
}

/// Flattened storage for all chunks of an [`super::ifc::Ifc`]: two contiguous allocations instead
/// of one heap `Vec<Piece>` per chunk. Dropped once layout settles and rebuilt on demand if the
/// IFC is ever re-measured or re-laid out.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ChunkPool {
    pieces: Box<[Piece]>,
    spans: Box<[ChunkMeta]>,
}

impl ChunkPool {
    pub(crate) fn len(&self) -> usize {
        self.spans.len()
    }

    pub(crate) fn get(&self, index: usize) -> Option<ChunkRef<'_>> {
        let meta = *self.spans.get(index)?;
        Some(ChunkRef {
            pieces: &self.pieces[meta.start as usize..meta.end as usize],
            forced: meta.flags & FLAG_FORCED != 0,
            soft_hyphen: meta.flags & FLAG_SOFT_HYPHEN != 0,
        })
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = ChunkRef<'_>> {
        self.spans.iter().map(|meta| ChunkRef {
            pieces: &self.pieces[meta.start as usize..meta.end as usize],
            forced: meta.flags & FLAG_FORCED != 0,
            soft_hyphen: meta.flags & FLAG_SOFT_HYPHEN != 0,
        })
    }
}

/// The character before a place, and what decides whether a line may break after it.
#[derive(Copy, Clone)]
struct Before {
    ch: char,
    wraps: bool,
    word_break: WordBreak,
    line_break: LineBreak,
    keeps_spaces: bool,
}

/// What reading the content has come to.
struct Builder<'a> {
    /// The text items and elements of the content, and the style of the block that holds it.
    texts: &'a [TextItem],
    spans: &'a [Span],
    root: &'a TextStyle,
    /// The elements open now, innermost last.
    open: Vec<u32>,
    /// Flattened pieces of all completed chunks plus the current chunk at `[cur_start..]`.
    pieces: Vec<Piece>,
    /// Completed chunk metadata.
    chunk_spans: Vec<ChunkMeta>,
    /// Start index in `pieces` of the chunk currently being built.
    cur_start: usize,
    cur_flags: u8,
    /// Starts of elements that wait for the next character to say which chunk they open.
    pending: Vec<Piece>,
    /// Where the string read so far ends, and which opportunity is next.
    at: usize,
    next: usize,
    before: Option<Before>,
    /// A `<wbr>` was just read.
    word_break: bool,
    opportunities: Vec<usize>,
}

/// Fast path for a single `Item::Text(0)` whose line-break opportunities are trivial (`Nowrap`,
/// or `Normal` with pure ASCII alphanumerics and spaces).
fn try_build_simple_single(items: &[Item], texts: &[TextItem]) -> Option<ChunkPool> {
    let [Item::Text(0)] = items else {
        return None;
    };
    let text = texts.first()?;
    let bytes = text.processed.text.as_bytes();
    if bytes.is_empty() {
        return Some(ChunkPool::default());
    }
    let style = &text.style;
    if !style.white_space.wraps() {
        return Some(ChunkPool {
            pieces: Box::from([Piece::Text {
                item: 0,
                a: 0,
                b: bytes.len() as u32,
            }]),
            spans: Box::from([ChunkMeta {
                start: 0,
                end: 1,
                flags: 0,
            }]),
        });
    }
    if style.white_space != WhiteSpace::Normal
        || style.word_break != WordBreak::Normal
        || style.line_break == LineBreak::Anywhere
        || style.hyphens == Hyphens::Auto
        || !bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b' ')
    {
        return None;
    }
    let mut pieces = Vec::new();
    let mut spans = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b' ' {
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            if i < bytes.len() {
                let p = pieces.len() as u32;
                pieces.push(Piece::Text {
                    item: 0,
                    a: start as u32,
                    b: i as u32,
                });
                spans.push(ChunkMeta {
                    start: p,
                    end: p + 1,
                    flags: 0,
                });
                start = i;
            }
        } else {
            i += 1;
        }
    }
    let p = pieces.len() as u32;
    pieces.push(Piece::Text {
        item: 0,
        a: start as u32,
        b: bytes.len() as u32,
    });
    spans.push(ChunkMeta {
        start: p,
        end: p + 1,
        flags: 0,
    });
    Some(ChunkPool {
        pieces: pieces.into_boxed_slice(),
        spans: spans.into_boxed_slice(),
    })
}

/// The flattened chunks of `items`.
pub(crate) fn build(
    items: &[Item],
    texts: &[TextItem],
    spans: &[Span],
    root: &TextStyle,
) -> ChunkPool {
    if let Some(fast) = try_build_simple_single(items, texts) {
        return fast;
    }
    build_general(items, texts, spans, root)
}

fn build_general(
    items: &[Item],
    texts: &[TextItem],
    spans: &[Span],
    root: &TextStyle,
) -> ChunkPool {
    let mut text = String::new();
    for item in items {
        match *item {
            Item::Text(idx) => {
                let item = &texts[idx as usize];
                let source = &item.processed.text;
                if item.style.punctuation.chinese_quotes() && !source.is_ascii() {
                    // 只在断行副本中按中文开闭符处理弯引号，保持 UTF-8 字节位置不变。
                    text.extend(source.chars().map(|ch| match ch {
                        '‘' | '“' => '「',
                        '’' | '”' => '」',
                        _ => ch,
                    }));
                } else {
                    text.push_str(source);
                }
            }
            Item::Atomic(_) => text.push('\u{FFFC}'),
            Item::Break => text.push('\n'),
            Item::WordBreak => text.push('\u{200B}'),
            Item::Open(_) | Item::Close(_) => {}
        }
    }
    let mut builder = Builder {
        texts,
        spans,
        root,
        open: Vec::new(),
        pieces: Vec::new(),
        chunk_spans: Vec::new(),
        cur_start: 0,
        cur_flags: 0,
        pending: Vec::new(),
        at: 0,
        next: 0,
        before: None,
        word_break: false,
        opportunities: opportunities(&text),
    };
    for &item in items {
        builder.read(item);
    }
    builder.finish()
}

impl Builder<'_> {
    fn cur_is_empty(&self) -> bool {
        self.pieces.len() == self.cur_start
    }

    fn read(&mut self, item: Item) {
        match item {
            Item::Open(span) => {
                self.open.push(span);
                self.pending.push(Piece::Open(span));
            }
            Item::Close(span) => {
                self.open.pop();
                self.flush_pending();
                self.pieces.push(Piece::Close(span));
            }
            Item::Break => {
                self.flush_pending();
                self.pieces.push(Piece::Break);
                self.cur_flags |= FLAG_FORCED;
                self.end_chunk();
                self.at += 1;
                self.before = None;
            }
            Item::WordBreak => {
                self.word_break = true;
                self.at += '\u{200B}'.len_utf8();
            }
            Item::Atomic(atom) => {
                let breaks = self.boundary('\u{FFFC}');
                self.start(breaks, Piece::Atomic(atom));
                self.at += '\u{FFFC}'.len_utf8();
                let holder = self
                    .open
                    .last()
                    .map_or(self.root, |&span| &*self.spans[span as usize].style);
                self.before = Some(Before {
                    ch: '\u{FFFC}',
                    wraps: holder.white_space.wraps(),
                    word_break: holder.word_break,
                    line_break: holder.line_break,
                    keeps_spaces: false,
                });
            }
            Item::Text(text_idx) => self.text(text_idx),
        }
    }

    fn flush_pending(&mut self) {
        if !self.pending.is_empty() {
            self.pieces.append(&mut self.pending);
        }
    }

    fn text(&mut self, text_idx: u32) {
        let text = &self.texts[text_idx as usize];
        let style = &text.style;
        let auto_breaks = if style.hyphens == Hyphens::Auto
            && style.white_space.wraps()
            && style.word_break == WordBreak::Normal
        {
            auto_hyphen_byte_indices(&text.processed.text)
        } else {
            Vec::new()
        };
        let mut auto_idx = 0usize;
        for (byte, ch) in text.processed.text.char_indices() {
            let mut breaks = self.boundary(ch);
            let mut is_soft_hyphen = false;
            if auto_breaks.get(auto_idx) == Some(&byte) {
                auto_idx += 1;
                if !breaks {
                    breaks = true;
                    is_soft_hyphen = true;
                }
            }
            if !breaks
                && style.hyphens != Hyphens::None
                && style.white_space.wraps()
                && self.before.is_some_and(|b| b.ch == '\u{00AD}')
            {
                breaks = true;
                is_soft_hyphen = true;
            }
            let end = byte + ch.len_utf8();
            let piece = Piece::Text {
                item: text_idx,
                a: byte as u32,
                b: end as u32,
            };
            if !breaks && self.extend_text(text_idx, byte as u32, end as u32) {
                self.at += ch.len_utf8();
                self.note(ch, style.white_space, style.word_break, style.line_break);
                continue;
            }
            if is_soft_hyphen && !self.cur_is_empty() {
                self.cur_flags |= FLAG_SOFT_HYPHEN;
            }
            self.start(breaks, piece);
            self.at += ch.len_utf8();
            self.note(ch, style.white_space, style.word_break, style.line_break);
        }
    }

    /// Remembers the character just read as the one before the next place.
    fn note(
        &mut self,
        ch: char,
        white_space: WhiteSpace,
        word_break: WordBreak,
        line_break: LineBreak,
    ) {
        self.before = Some(Before {
            ch,
            wraps: white_space.wraps(),
            word_break,
            line_break,
            keeps_spaces: white_space == WhiteSpace::BreakSpaces,
        });
    }

    /// Whether a line may break before `ch`, the next character of the content.
    fn boundary(&mut self, ch: char) -> bool {
        while self
            .opportunities
            .get(self.next)
            .is_some_and(|place| *place < self.at)
        {
            self.next += 1;
        }
        let mut allowed = self.opportunities.get(self.next) == Some(&self.at);
        let wbr = std::mem::take(&mut self.word_break);
        let Some(before) = self.before else {
            return false;
        };
        if wbr && !ch.is_whitespace() {
            allowed = true;
        }
        if before.line_break == LineBreak::Anywhere && !is_combining(ch) {
            allowed = true;
        }
        if before.word_break != WordBreak::KeepAll
            && before.line_break.loosens(before.ch, ch)
            && !is_opening_punctuation(before.ch)
            && !before.ch.is_whitespace()
            && !matches!(before.ch, '\u{00A0}' | '\u{2060}' | '\u{FEFF}')
        {
            allowed = true;
        }
        if before.word_break == WordBreak::BreakAll && splits_letters(before.ch, ch) {
            allowed = true;
        }
        if before.word_break == WordBreak::KeepAll
            && before.ch.is_alphanumeric()
            && ch.is_alphanumeric()
        {
            allowed = false;
        }
        if before.keeps_spaces && before.ch == ' ' {
            allowed = true;
        }
        if !wbr
            && before.word_break != WordBreak::BreakAll
            && before.line_break.forbids_break_before_prefix(before.ch, ch)
        {
            allowed = false;
        }
        allowed && before.wraps
    }

    /// Adds the character to the text piece before it when that piece is of the same item and
    /// ends where this character starts. Answers whether it did.
    fn extend_text(&mut self, text_idx: u32, byte: u32, end: u32) -> bool {
        self.flush_pending();
        if self.cur_is_empty() {
            return false;
        }
        match self.pieces.last_mut() {
            Some(Piece::Text { item, b, .. }) if *item == text_idx && *b == byte => {
                *b = end;
                true
            }
            _ => false,
        }
    }

    /// Puts `piece` at the start of a new chunk when `breaks`, and in the current one otherwise.
    fn start(&mut self, breaks: bool, piece: Piece) {
        if breaks && !self.cur_is_empty() {
            self.end_chunk();
        }
        self.flush_pending();
        self.pieces.push(piece);
    }

    /// Closes the current chunk into `chunk_spans`.
    fn end_chunk(&mut self) {
        let start = self.cur_start as u32;
        let end = self.pieces.len() as u32;
        self.chunk_spans.push(ChunkMeta {
            start,
            end,
            flags: self.cur_flags,
        });
        self.cur_start = self.pieces.len();
        self.cur_flags = 0;
    }

    fn finish(mut self) -> ChunkPool {
        self.flush_pending();
        if !self.cur_is_empty() {
            self.end_chunk();
        }
        ChunkPool {
            pieces: self.pieces.into_boxed_slice(),
            spans: self.chunk_spans.into_boxed_slice(),
        }
    }
}

/// Computes ascending UTF-8 byte indices inside `text` where `hyphens: auto` may hyphenate
/// contiguous ASCII alphabetic words.
fn auto_hyphen_byte_indices(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            for offset in hyphenation_points(&text[start..i]) {
                out.push(start + offset);
            }
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inline::ifc::TextItem;
    use crate::inline::space::{Flow, Segment, Transform, process};
    use crate::inline::style::{LineHeight, TextAlign, TextPaint, TextStyle, VerticalAlign};
    use crate::measure::{FontKey, HeadlessMeasurer, TextMeasurer};
    use std::sync::Arc;

    fn style(white_space: WhiteSpace, word_break: WordBreak) -> Arc<TextStyle> {
        Arc::new(TextStyle {
            size: 10.,
            font: FontKey(0),
            metrics: HeadlessMeasurer.metrics(FontKey(0), 10.),
            line_height: LineHeight::Normal,
            white_space,
            word_break,
            line_break: LineBreak::Auto,
            overflow_wrap: crate::inline::breaks::OverflowWrap::Normal,
            hyphens: Hyphens::Manual,
            align: TextAlign::Start,
            align_last: crate::inline::style::TextAlignLast::Auto,
            text_wrap_style: crate::inline::style::TextWrapStyle::Auto,
            text_spacing_trim: crate::inline::style::TextSpacingTrim::Normal,
            punctuation: Default::default(),
            orientation: crate::inline::style::TextOrientation::Mixed,
            indent: crate::value::Dim::Px(0.),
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
        })
    }

    fn push_text(
        text: &str,
        style: &Arc<TextStyle>,
        flow: &mut Flow,
        items: &mut Vec<Item>,
        texts: &mut Vec<TextItem>,
    ) {
        for segment in process(text, style.white_space, Transform::None, 8, flow) {
            match segment {
                Segment::Newline(_) => items.push(Item::Break),
                Segment::Text(processed) => {
                    let run = HeadlessMeasurer.shape(&processed.text, style.font, style.size);
                    let idx = texts.len() as u32;
                    texts.push(TextItem::new(
                        1,
                        false,
                        None,
                        None,
                        style.clone(),
                        Arc::clone(&style.default_paint),
                        processed,
                        run,
                        text.len() as u32,
                    ));
                    items.push(Item::Text(idx));
                }
            }
        }
    }

    fn render_chunks(texts: &[TextItem], chunks: &ChunkPool) -> Vec<String> {
        chunks
            .iter()
            .map(|chunk| {
                chunk
                    .pieces
                    .iter()
                    .map(|piece| match piece {
                        Piece::Text { item, a, b } => texts[*item as usize].processed.text
                            [*a as usize..*b as usize]
                            .to_owned(),
                        Piece::Break => "<br>".to_owned(),
                        Piece::Atomic(_) => "[]".to_owned(),
                        Piece::Open(_) => "<".to_owned(),
                        Piece::Close(_) => ">".to_owned(),
                    })
                    .collect::<String>()
            })
            .collect()
    }

    fn chunked(text: &str, white_space: WhiteSpace, word_break: WordBreak) -> Vec<String> {
        let style = style(white_space, word_break);
        let mut items = Vec::new();
        let mut texts = Vec::new();
        push_text(text, &style, &mut Flow::new(), &mut items, &mut texts);
        let chunks = build(&items, &texts, &[], &style);
        render_chunks(&texts, &chunks)
    }

    #[test]
    fn a_chunk_is_a_word_with_the_space_after_it() {
        assert_eq!(
            chunked("one two  three", WhiteSpace::Normal, WordBreak::Normal),
            vec!["one ", "two ", "three"]
        );
    }

    #[test]
    fn nowrap_is_one_chunk() {
        assert_eq!(
            chunked("one two three", WhiteSpace::Nowrap, WordBreak::Normal),
            vec!["one two three"]
        );
    }

    #[test]
    fn pre_breaks_only_at_newlines() {
        assert_eq!(
            chunked("a b\nc d", WhiteSpace::Pre, WordBreak::Normal),
            vec!["a b<br>", "c d"]
        );
    }

    #[test]
    fn break_all_cuts_between_letters() {
        assert_eq!(
            chunked("abc de", WhiteSpace::Normal, WordBreak::BreakAll),
            vec!["a", "b", "c ", "d", "e"]
        );
    }

    #[test]
    fn keep_all_joins_cjk_text() {
        assert_eq!(
            chunked("中文 字", WhiteSpace::Normal, WordBreak::KeepAll),
            vec!["中文 ", "字"]
        );
        assert_eq!(
            chunked("中文字", WhiteSpace::Normal, WordBreak::Normal),
            vec!["中", "文", "字"]
        );
    }

    #[test]
    fn break_spaces_lets_every_space_be_a_place() {
        assert_eq!(
            chunked("a  b", WhiteSpace::BreakSpaces, WordBreak::Normal),
            vec!["a ", " ", "b"]
        );
    }

    #[test]
    fn an_element_boundary_without_a_space_is_no_place() {
        let plain = style(WhiteSpace::Normal, WordBreak::Normal);
        let mut flow = Flow::new();
        let mut items = Vec::new();
        let mut texts = Vec::new();
        push_text("foo", &plain, &mut flow, &mut items, &mut texts);
        items.push(Item::Open(0));
        push_text("bar baz", &plain, &mut flow, &mut items, &mut texts);
        items.push(Item::Close(0));
        let chunks = build(&items, &texts, &[], &plain);
        assert_eq!(render_chunks(&texts, &chunks), vec!["foo<bar ", "baz>"]);
    }

    #[test]
    fn a_closing_boundary_stays_with_the_text_before_it() {
        let plain = style(WhiteSpace::Normal, WordBreak::Normal);
        let mut flow = Flow::new();
        let mut items = vec![Item::Open(0)];
        let mut texts = Vec::new();
        push_text("foo ", &plain, &mut flow, &mut items, &mut texts);
        items.push(Item::Close(0));
        push_text("bar", &plain, &mut flow, &mut items, &mut texts);
        let chunks = build(&items, &texts, &[], &plain);
        assert_eq!(render_chunks(&texts, &chunks), vec!["<foo >", "bar"]);
    }

    #[test]
    fn an_atomic_inline_is_a_chunk_of_its_own() {
        let plain = style(WhiteSpace::Normal, WordBreak::Normal);
        let mut flow = Flow::new();
        let mut items = Vec::new();
        let mut texts = Vec::new();
        push_text("a", &plain, &mut flow, &mut items, &mut texts);
        items.push(Item::Atomic(0));
        push_text("b", &plain, &mut flow, &mut items, &mut texts);
        let chunks = build(&items, &texts, &[], &plain);
        assert_eq!(render_chunks(&texts, &chunks), vec!["a", "[]", "b"]);
    }

    #[test]
    fn a_word_break_opportunity_cuts_a_word() {
        let plain = style(WhiteSpace::Normal, WordBreak::Normal);
        let mut flow = Flow::new();
        let mut items = Vec::new();
        let mut texts = Vec::new();
        push_text("ab", &plain, &mut flow, &mut items, &mut texts);
        items.push(Item::WordBreak);
        push_text("cd", &plain, &mut flow, &mut items, &mut texts);
        let chunks = build(&items, &texts, &[], &plain);
        assert_eq!(render_chunks(&texts, &chunks), vec!["ab", "cd"]);
    }

    #[test]
    fn atomic_inlines_break_only_where_the_block_wraps() {
        for (mode, want) in [
            (WhiteSpace::Normal, vec!["[]", "[]", "a"]),
            (WhiteSpace::Nowrap, vec!["[][]a"]),
            (WhiteSpace::Pre, vec!["[][]a"]),
        ] {
            let style = style(mode, WordBreak::Normal);
            let mut items = vec![Item::Atomic(0), Item::Atomic(1)];
            let mut texts = Vec::new();
            push_text("a", &style, &mut Flow::new(), &mut items, &mut texts);
            let chunks = build(&items, &texts, &[], &style);
            let got = render_chunks(&texts, &chunks);
            assert_eq!(got.len(), want.len(), "{mode:?}: {got:?}");
            assert_eq!(got.concat(), want.concat());
        }
    }

    #[test]
    fn simple_single_fast_path_matches_general_builder() {
        for mode in [WhiteSpace::Normal, WhiteSpace::Nowrap] {
            let st = style(mode, WordBreak::Normal);
            for sample in [
                "Item 123",
                "kind 5",
                "42 KB",
                "a",
                " foo",
                "foo ",
                "a  b  c",
                "   ",
                "Edited 99",
            ] {
                let mut items = Vec::new();
                let mut texts = Vec::new();
                push_text(sample, &st, &mut Flow::new(), &mut items, &mut texts);
                let fast = build(&items, &texts, &[], &st);
                let general = build_general(&items, &texts, &[], &st);
                assert_eq!(fast, general, "mode={mode:?} sample={sample:?}");
            }
        }
    }
}
