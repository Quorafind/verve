//! CSS Text Module Level 4 §8.2 `text-spacing-trim`: fullwidth CJK punctuation collapsing at
//! line edges and adjacent punctuation pairs.
//!
//! Fast path: ASCII-only paragraphs and paragraphs with no fullwidth punctuation candidates set
//! `Ifc::has_cjk_punct = false` and skip every hook in `lines.rs` and `finish.rs` at zero cost.

use super::chunks::{ChunkRef, Piece};
use super::ifc::{Ifc, TextItem};
use super::lines::{Acc, Placed, item_text, piece_width, trims};
use super::style::TextSpacingTrim;
use crate::measure::{GlyphHalt, TextMeasurer};

/// Minimum ratio of glyph advance to `font-size` required to classify a candidate glyph as
/// fullwidth (excludes proportional Latin curly quotes and already half-width fallback glyphs).
const FULLWIDTH_RATIO: f32 = 0.85;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Punctuation {
    #[default]
    Default,
    Simplified,
    Traditional,
    VerticalSimplified,
    VerticalTraditional,
    VerticalJapanese,
}

impl Punctuation {
    pub(super) fn new(language: [u8; 4], vertical: bool) -> Self {
        match (&language, vertical) {
            (b"ZHS ", false) => Self::Simplified,
            (b"ZHS ", true) => Self::VerticalSimplified,
            (b"ZHT " | b"ZHH ", false) => Self::Traditional,
            (b"ZHT " | b"ZHH ", true) => Self::VerticalTraditional,
            (b"JAN ", true) => Self::VerticalJapanese,
            _ => Self::Default,
        }
    }

    pub(super) fn chinese_quotes(self) -> bool {
        !matches!(self, Self::Default | Self::VerticalJapanese)
    }

    fn class(self, ch: char) -> Option<PunctClass> {
        match (self, ch) {
            (Self::Traditional | Self::VerticalTraditional, '。' | '、' | '，' | '．') => {
                Some(PunctClass::MiddleDot)
            }
            (Self::Simplified, '：' | '；') => Some(PunctClass::Close),
            // 直立的两点跨越上下两个半字框，不对相邻字形合成半宽挤压。
            (Self::VerticalSimplified | Self::VerticalTraditional, '：' | '；')
            | (Self::VerticalJapanese, '；') => None,
            _ => classify(ch),
        }
    }
}

/// Punctuation class per CSS Text 4 §8.2 & Appendix A.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum PunctClass {
    /// Fullwidth opening brackets and (when fullwidth) opening curly quotes.
    Open,
    /// Fullwidth closing brackets, closing curly quotes, and fullwidth dot punctuation (`。．、，`).
    Close,
    /// Fullwidth colon / semicolon (`：；`).
    Colon,
    /// Fullwidth middle dot (`・` U+30FB, `·` U+00B7, `･` U+FF65).
    MiddleDot,
    /// An opening bracket or quote that is not fullwidth: never trimmed itself.
    OpenNarrow,
    /// A closing bracket or quote that is not fullwidth: never trimmed itself.
    CloseNarrow,
}

impl PunctClass {
    fn trims_everywhere(self, character: char) -> bool {
        character != '\u{3000}'
            && matches!(
                self,
                Self::Open | Self::Close | Self::Colon | Self::MiddleDot
            )
    }

    /// Whether a fullwidth opening bracket is set half-width after this one (CSS Text 4 §8.2.1).
    fn trims_open_after(self) -> bool {
        self != Self::CloseNarrow
    }

    /// Whether a fullwidth closing bracket is set half-width before this one.
    fn trims_close_before(self) -> bool {
        !matches!(self, Self::Open | Self::OpenNarrow)
    }
}

/// One trimmed character inside a [`TextItem`], keyed by its processed UTF-8 byte offset.
#[derive(Copy, Clone, Debug)]
pub(super) struct CharTrim {
    pub byte: u32,
    pub halt: GlyphHalt,
}

/// Trims computed for one line, indexed in parallel with [`Acc::placed`].
#[derive(Default)]
pub(super) struct LineTrims {
    pub per_placed: Vec<Vec<CharTrim>>,
}

impl LineTrims {
    #[inline]
    pub(super) fn for_placed(&self, idx: usize) -> &[CharTrim] {
        self.per_placed.get(idx).map_or(&[], Vec::as_slice)
    }

    #[inline]
    pub(super) fn has_any(&self) -> bool {
        self.per_placed.iter().any(|v| !v.is_empty())
    }
}

/// Classifies `ch` into one of the four CSS Text 4 §8.2 punctuation classes, or `None`.
#[inline]
pub(super) fn classify(ch: char) -> Option<PunctClass> {
    match ch {
        // Fullwidth opening brackets + vertical presentation forms + left curly quotes
        '\u{FF08}' | '\u{3014}' | '\u{FF3B}' | '\u{FF5B}' | '\u{3008}' | '\u{300A}'
        | '\u{300C}' | '\u{300E}' | '\u{3010}' | '\u{3016}' | '\u{3018}' | '\u{301A}'
        | '\u{FF5F}' | '\u{301D}' | '\u{FE35}' | '\u{FE37}' | '\u{FE39}' | '\u{FE3B}'
        | '\u{FE3D}' | '\u{FE3F}' | '\u{FE41}' | '\u{FE43}' | '\u{FE59}' | '\u{FE5B}'
        | '\u{FE5D}' | '\u{2018}' | '\u{201C}' => Some(PunctClass::Open),

        // Fullwidth closing brackets + vertical forms + right curly quotes + fullwidth dot punct
        '\u{FF09}' | '\u{3015}' | '\u{FF3D}' | '\u{FF5D}' | '\u{3009}' | '\u{300B}'
        | '\u{300D}' | '\u{300F}' | '\u{3011}' | '\u{3017}' | '\u{3019}' | '\u{301B}'
        | '\u{FF60}' | '\u{301E}' | '\u{301F}' | '\u{FE36}' | '\u{FE38}' | '\u{FE3A}'
        | '\u{FE3C}' | '\u{FE3E}' | '\u{FE40}' | '\u{FE42}' | '\u{FE44}' | '\u{FE5A}'
        | '\u{FE5C}' | '\u{FE5E}' | '\u{2019}' | '\u{201D}' | '\u{3002}' | '\u{3001}'
        | '\u{FF0C}' | '\u{FF0E}' | '\u{FE10}' | '\u{FE11}' | '\u{FE12}' => Some(PunctClass::Close),

        // Fullwidth colon / semicolon
        '\u{FF1A}' | '\u{FF1B}' | '\u{FE13}' | '\u{FE14}' => Some(PunctClass::Colon),

        // Fullwidth middle dots & ideographic space (CSS Text 4 §8.2)
        '\u{30FB}' | '\u{00B7}' | '\u{FF65}' | '\u{3000}' => Some(PunctClass::MiddleDot),

        _ => None,
    }
}

/// Fast O(bytes) scan run once when building an [`Ifc`]: returns `false` for all pure-ASCII runs
/// and any paragraph without candidate punctuation characters.
pub(super) fn may_have_cjk_punct(texts: &[TextItem]) -> bool {
    texts.iter().any(|t| {
        let s = &t.processed.text;
        !s.is_ascii()
            && (t.style.text_spacing_trim == TextSpacingTrim::Halt
                || s.chars().any(|ch| classify(ch).is_some()))
    })
}

/// Looks up the single glyph and raw shaped advance (excluding letter/word spacing) for the
/// character at processed byte offset `byte` in `text`.
fn single_glyph_advance(
    text: &TextItem,
    byte: usize,
    ch: char,
) -> Option<(u32, crate::measure::FontKey, f32)> {
    let end = byte + ch.len_utf8();
    let range = text.glyph_range(byte, end)?;
    if range.len() != 1 {
        return None;
    }
    let idx = range.start;
    let glyph = text.run.glyphs.get(idx)?;
    let next_x = if idx + 1 < text.run.glyphs.len() {
        text.run.glyphs.x_at(idx + 1)
    } else {
        text.run.width
    };
    let adv = next_x - glyph.x;
    Some((glyph.id, glyph.font, adv))
}

/// Returns true if the character at `byte` in `text` is shaped as a fullwidth glyph (`>= 0.85em`).
#[inline]
fn is_fullwidth_char(text: &TextItem, byte: usize, ch: char) -> bool {
    let size = text.style.size;
    // A font that was asked for its half-width forms has no fullwidth punctuation.
    if size <= 0. || text.style.text_spacing_trim == TextSpacingTrim::Halt {
        return false;
    }
    single_glyph_advance(text, byte, ch).is_some_and(|(_, _, adv)| adv >= size * FULLWIDTH_RATIO)
}

/// What the character at `byte` is to the fullwidth punctuation beside it, as the font has it.
fn class_in_font(text: &TextItem, byte: usize, ch: char) -> Option<PunctClass> {
    let class = if text.style.text_spacing_trim == TextSpacingTrim::TrimAll {
        classify(ch)
    } else {
        text.style.punctuation.class(ch)
    };
    if class.is_some()
        && (text.style.text_spacing_trim == TextSpacingTrim::Halt
            || is_fullwidth_char(text, byte, ch))
    {
        return class;
    }
    match (class, ch) {
        (Some(PunctClass::Open), _) | (None, '(' | '[' | '{') => Some(PunctClass::OpenNarrow),
        (Some(PunctClass::Close), '\u{2019}' | '\u{201D}') | (None, ')' | ']' | '}') => {
            Some(PunctClass::CloseNarrow)
        }
        _ => None,
    }
}

/// The half-width form the font has for the character at `byte`, if `font-feature-settings` asks
/// for them. No other is made up: a character without one is as wide as it is.
fn feature_halt(
    text: &TextItem,
    byte: usize,
    ch: char,
    measurer: &dyn TextMeasurer,
    vertical: bool,
) -> Option<GlyphHalt> {
    if text.style.text_spacing_trim != TextSpacingTrim::Halt || ch.is_ascii() {
        return None;
    }
    let (gid, font, _) = single_glyph_advance(text, byte, ch)?;
    measurer.glyph_halt(text.style.font, font, gid, text.style.size, vertical)
}

/// Resolves the half-width [`GlyphHalt`] adjustment for a fullwidth `Open` or `Close` punctuation
/// character, preferring the font's OpenType `halt`/`vhal` table and falling back to synthetic
/// CSS Text 4 half-width metrics.
fn resolve_trim(
    text: &TextItem,
    byte: usize,
    ch: char,
    class: PunctClass,
    measurer: &dyn TextMeasurer,
    vertical: bool,
) -> Option<GlyphHalt> {
    let size = text.style.size;
    if size <= 0. {
        return None;
    }
    let (gid, glyph_font, orig_adv) = single_glyph_advance(text, byte, ch)?;
    if orig_adv < size * FULLWIDTH_RATIO {
        return None;
    }
    if let Some(halt) = measurer.glyph_halt(text.style.font, glyph_font, gid, size, vertical)
        && halt.advance_delta < -0.01
    {
        return Some(halt);
    }
    // Synthetic half-width fallback when no OpenType `halt`/`vhal` table is available.
    let target = 0.5 * size;
    let delta = target - orig_adv;
    if delta >= -0.01 {
        return None;
    }
    match class {
        PunctClass::Open => Some(GlyphHalt {
            glyph_id: gid,
            advance_delta: delta,
            offset_delta: delta,
        }),
        PunctClass::Close => Some(GlyphHalt {
            glyph_id: gid,
            advance_delta: delta,
            offset_delta: 0.,
        }),
        PunctClass::Colon | PunctClass::MiddleDot if ch != '\u{3000}' => Some(GlyphHalt {
            glyph_id: gid,
            advance_delta: delta,
            offset_delta: delta / 2.,
        }),
        _ => None,
    }
}

#[derive(Copy, Clone)]
struct LineToken {
    placed_idx: usize,
    item_idx: u32,
    byte: u32,
    ch: char,
    class: Option<PunctClass>,
    mode: TextSpacingTrim,
    fullwidth: bool,
    /// True if a non-zero inline margin/border/padding edge or atomic box separates this token
    /// from the preceding token (or from the start of the line when at index 0).
    barrier_before: bool,
}

/// Returns whether a line-start fullwidth `Open` punctuation should be trimmed for `mode` given
/// whether the line is at the start of the paragraph or after a forced break.
#[inline]
fn trims_line_start(mode: TextSpacingTrim, first: bool, after_forced: bool) -> bool {
    match mode {
        TextSpacingTrim::TrimStart | TextSpacingTrim::TrimBoth | TextSpacingTrim::TrimAll => true,
        TextSpacingTrim::SpaceFirst => !first && !after_forced,
        TextSpacingTrim::Normal | TextSpacingTrim::SpaceAll | TextSpacingTrim::Halt => false,
    }
}

/// Inspects the last visible character of `acc.placed` (and whether any non-zero edge follows it)
/// to determine the preceding neighbor seen by the next chunk during greedy line filling.
fn trailing_neighbor(ifc: &Ifc, placed: &[Placed]) -> (Option<PunctClass>, bool) {
    let mut barrier = false;
    for p in placed.iter().rev() {
        match p.piece {
            Piece::Text { item, a, b } => {
                let Some(text) = item_text(ifc, item) else {
                    continue;
                };
                let slice = &text.processed.text[a as usize..b as usize];
                if let Some((rel, ch)) = slice.char_indices().next_back() {
                    let byte = a as usize + rel;
                    return (class_in_font(text, byte, ch), barrier);
                }
            }
            Piece::Atomic(_) | Piece::Break => return (None, true),
            Piece::Open(_) | Piece::Close(_) if p.width > 0. => {
                barrier = true;
            }
            Piece::Open(_) | Piece::Close(_) => {}
        }
    }
    (None, barrier)
}

fn feature_adjustment(ifc: &Ifc, measurer: &dyn TextMeasurer, tokens: &[LineToken]) -> f32 {
    let mut always_delta = 0.0_f32;
    for tok in tokens {
        if let Some(text) = item_text(ifc, tok.item_idx)
            && let Some(halt) = feature_halt(
                text,
                tok.byte as usize,
                tok.ch,
                measurer,
                ifc.mode.has_central_baseline(),
            )
        {
            always_delta += halt.advance_delta;
        }
    }

    always_delta
}

fn chunk_pair_adjustment(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    current: &Acc,
    tokens: &[LineToken],
    trimmed: &mut [bool],
    prev_cls: Option<PunctClass>,
) -> f32 {
    let mut always_delta = feature_adjustment(ifc, measurer, tokens);
    let apply_trim = |idx: usize, trimmed: &mut [bool], acc: &mut f32| {
        if trimmed[idx] {
            return;
        }
        let tok = tokens[idx];
        let Some(class) = tok.class else {
            return;
        };
        if !tok.fullwidth || tok.mode == TextSpacingTrim::SpaceAll {
            return;
        }
        let Some(text) = item_text(ifc, tok.item_idx) else {
            return;
        };
        if let Some(halt) = resolve_trim(
            text,
            tok.byte as usize,
            tok.ch,
            class,
            measurer,
            ifc.mode.has_central_baseline(),
        ) {
            trimmed[idx] = true;
            *acc += halt.advance_delta;
        }
    };

    // Rule D (TrimAll) + Rule B (line start) + Rule A (adjacent pairs).
    for i in 0..tokens.len() {
        let tok = tokens[i];
        if !tok.fullwidth || tok.mode == TextSpacingTrim::SpaceAll {
            continue;
        }
        let Some(cls) = tok.class else {
            continue;
        };
        if tok.mode == TextSpacingTrim::TrimAll && cls.trims_everywhere(tok.ch) {
            apply_trim(i, trimmed, &mut always_delta);
            continue;
        }
        if i == 0
            && !current.content
            && !tok.barrier_before
            && cls == PunctClass::Open
            && trims_line_start(tok.mode, current.first, current.after_forced)
        {
            apply_trim(i, trimmed, &mut always_delta);
            continue;
        }
        if cls == PunctClass::Open && !tok.barrier_before {
            let prev = if i == 0 {
                prev_cls
            } else {
                tokens[i - 1].class
            };
            if prev.is_some_and(PunctClass::trims_open_after) {
                apply_trim(i, trimmed, &mut always_delta);
            }
        } else if cls == PunctClass::Close
            && i + 1 < tokens.len()
            && !tokens[i + 1].barrier_before
            && (tokens[i + 1].class).is_some_and(PunctClass::trims_close_before)
        {
            apply_trim(i, trimmed, &mut always_delta);
        }
    }

    always_delta
}

fn effective_chunk_ends(ifc: &Ifc, chunk: ChunkRef<'_>, wrap_width: f32) -> Vec<Option<usize>> {
    // Locate where collapsible trailing spaces begin in the chunk so line-end closing punctuation
    // before collapsible trailing spaces is recognized accurately.
    let mut effective_ends: Vec<Option<usize>> = vec![None; chunk.pieces.len()];
    for (idx, piece) in chunk.pieces.iter().enumerate().rev() {
        match *piece {
            Piece::Text { item, a, b } => {
                let Some(text) = item_text(ifc, item) else {
                    break;
                };
                if !trims(text.style.white_space) {
                    break;
                }
                let (a_u, b_u) = (a as usize, b as usize);
                let bytes = text.processed.text.as_bytes();
                let mut end = b_u;
                while end > a_u && bytes[end - 1] == b' ' {
                    end -= 1;
                }
                effective_ends[idx] = Some(end);
                if end > a_u {
                    break;
                }
            }
            Piece::Break => {}
            other if piece_width(ifc, &other, wrap_width) == 0. => {}
            _ => break,
        }
    }

    effective_ends
}

fn chunk_tokens(ifc: &Ifc, chunk: ChunkRef<'_>, wrap_width: f32) -> (Vec<LineToken>, bool) {
    // Collect tokens for the chunk (excluding collapsible trailing spaces at the end of the chunk).
    let mut tokens: Vec<LineToken> = Vec::new();
    let mut pending_barrier = false;
    let mut trailing_barrier = false;

    let effective_ends = effective_chunk_ends(ifc, chunk, wrap_width);
    for (p_idx, piece) in chunk.pieces.iter().enumerate() {
        match *piece {
            Piece::Text { item, a, b } => {
                let Some(text) = item_text(ifc, item) else {
                    continue;
                };
                let b_u = effective_ends[p_idx].unwrap_or(b as usize);
                let a_u = a as usize;
                if a_u >= b_u {
                    continue;
                }
                let mode = text.style.text_spacing_trim;
                for (rel, ch) in text.processed.text[a_u..b_u].char_indices() {
                    let byte = a_u + rel;
                    let class = class_in_font(text, byte, ch);
                    let fullwidth = classify(ch).is_some() && is_fullwidth_char(text, byte, ch);
                    tokens.push(LineToken {
                        placed_idx: p_idx,
                        item_idx: item,
                        byte: byte as u32,
                        ch,
                        class,
                        mode,
                        fullwidth,
                        barrier_before: pending_barrier,
                    });
                    pending_barrier = false;
                    trailing_barrier = false;
                }
            }
            Piece::Atomic(_) | Piece::Break => {
                pending_barrier = true;
                trailing_barrier = true;
            }
            other => {
                if piece_width(ifc, &other, wrap_width) > 0. {
                    pending_barrier = true;
                    trailing_barrier = true;
                }
            }
        }
    }

    (tokens, trailing_barrier)
}

/// Computes `(always_delta, optional_end_save)` when considering placing `chunk` onto `current`
/// during greedy line breaking in `lines.rs`.
///
/// - `always_delta <= 0.0` accounts for deterministic trims (line-start rule B when `!current.content`,
///   boundary pair rule A with `current`'s trailing char, intra-chunk pairs rule A, `trim-all` rule D,
///   and unconditional line-end rule C when `chunk.forced` with `trim-both`).
/// - `optional_end_save >= 0.0` is the additional positive width saved if trimming a trailing
///   untrimmed fullwidth `Close` (for `normal` / `space-first` / `trim-start` / `trim-both`) allows
///   this chunk to fit without wrapping.
pub(super) fn chunk_trim_adjustment(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    current: &Acc,
    chunk: ChunkRef<'_>,
    wrap_width: f32,
) -> (f32, f32) {
    let (tokens, trailing_barrier) = chunk_tokens(ifc, chunk, wrap_width);
    if tokens.is_empty() {
        return (0., 0.);
    }

    let mut trimmed = vec![false; tokens.len()];
    // Neighbor immediately preceding this chunk on the current line.
    let (prev_cls, prev_barrier) = if current.content {
        trailing_neighbor(ifc, &current.placed)
    } else {
        (None, false)
    };
    let line_empty = !current.content;

    let mut always_delta = chunk_pair_adjustment(
        ifc,
        measurer,
        current,
        &tokens,
        &mut trimmed,
        if prev_barrier { None } else { prev_cls },
    );
    // Also handle the case where `current` ended with an untrimmed `Close` and this chunk starts
    // with a fullwidth `Close | Colon | MiddleDot` (no barrier between them): placing this chunk
    // collapses that trailing `Close` on the current line!
    if !line_empty
        && !prev_barrier
        && !tokens[0].barrier_before
        && prev_cls == Some(PunctClass::Close)
        && (tokens[0].class).is_some_and(PunctClass::trims_close_before)
        && let Some(save) = trailing_close_delta(ifc, measurer, &current.placed)
    {
        always_delta += save;
    }

    // Rule C (line-end closing punctuation).
    let last_idx = tokens.len() - 1;
    let last = tokens[last_idx];
    let mut optional_end_save = 0.0_f32;
    if !trimmed[last_idx]
        && !trailing_barrier
        && !chunk.soft_hyphen
        && last.fullwidth
        && last.class == Some(PunctClass::Close)
        && last.mode != TextSpacingTrim::SpaceAll
        && let Some(text) = item_text(ifc, last.item_idx)
        && let Some(halt) = resolve_trim(
            text,
            last.byte as usize,
            last.ch,
            PunctClass::Close,
            measurer,
            ifc.mode.has_central_baseline(),
        )
    {
        if chunk.forced && last.mode == TextSpacingTrim::TrimBoth {
            always_delta += halt.advance_delta;
        } else if matches!(
            last.mode,
            TextSpacingTrim::Normal
                | TextSpacingTrim::SpaceFirst
                | TextSpacingTrim::TrimStart
                | TextSpacingTrim::TrimBoth
        ) {
            optional_end_save = -halt.advance_delta;
        }
    }

    (always_delta, optional_end_save)
}

/// Computes the negative advance delta of the trailing fullwidth `Close` at the end of `placed`
/// when it has not already been trimmed by `TrimAll`.
fn trailing_close_delta(ifc: &Ifc, measurer: &dyn TextMeasurer, placed: &[Placed]) -> Option<f32> {
    for p in placed.iter().rev() {
        match p.piece {
            Piece::Text { item, a, b } => {
                let text = item_text(ifc, item)?;
                let mode = text.style.text_spacing_trim;
                if matches!(
                    mode,
                    TextSpacingTrim::SpaceAll | TextSpacingTrim::TrimAll | TextSpacingTrim::Halt
                ) {
                    return None;
                }
                let slice = &text.processed.text[a as usize..b as usize];
                let (rel, ch) = slice.char_indices().next_back()?;
                let byte = a as usize + rel;
                if class_in_font(text, byte, ch) != Some(PunctClass::Close) {
                    return None;
                }
                let halt = resolve_trim(
                    text,
                    byte,
                    ch,
                    PunctClass::Close,
                    measurer,
                    ifc.mode.has_central_baseline(),
                )?;
                return Some(halt.advance_delta);
            }
            Piece::Open(_) | Piece::Close(_) if p.width == 0. => {}
            _ => return None,
        }
    }
    None
}

/// Computes all punctuation trims for a finished line `acc` (after trailing space trimming and
/// before alignment / geometry), updating `acc.placed[*].width`, `acc.placed[*].x`, and `acc.x`.
pub(super) fn compute_line_trims(
    ifc: &Ifc,
    measurer: &dyn TextMeasurer,
    acc: &mut Acc,
    start_x: f32,
) -> LineTrims {
    let mut trims = LineTrims {
        per_placed: vec![Vec::new(); acc.placed.len()],
    };
    let (tokens, trailing_barrier) = placed_tokens(ifc, acc);
    if tokens.is_empty() {
        return trims;
    }

    let len = tokens.len();
    let trim = |tok: LineToken, halt: GlyphHalt, acc: &mut Acc, trims: &mut LineTrims| {
        trims.per_placed[tok.placed_idx].push(CharTrim {
            byte: tok.byte,
            halt,
        });
        let width = &mut acc.placed[tok.placed_idx].width;
        *width = (*width + halt.advance_delta).max(0.);
    };

    for i in 0..len {
        let tok = tokens[i];
        if tok.mode == TextSpacingTrim::Halt {
            if let Some(text) = item_text(ifc, tok.item_idx)
                && let Some(halt) = feature_halt(
                    text,
                    tok.byte as usize,
                    tok.ch,
                    measurer,
                    ifc.mode.has_central_baseline(),
                )
            {
                trim(tok, halt, acc, &mut trims);
            }
            continue;
        }
        if !tok.fullwidth || tok.mode == TextSpacingTrim::SpaceAll {
            continue;
        }
        let Some(cls) = tok.class else {
            continue;
        };
        let should_trim = if tok.mode == TextSpacingTrim::TrimAll && cls.trims_everywhere(tok.ch) {
            true
        } else if i == 0 && !tok.barrier_before && cls == PunctClass::Open {
            trims_line_start(tok.mode, acc.first, acc.after_forced)
        } else if cls == PunctClass::Open && i > 0 && !tok.barrier_before {
            (tokens[i - 1].class).is_some_and(PunctClass::trims_open_after)
        } else if cls == PunctClass::Close {
            let pair_after = i + 1 < len
                && !tokens[i + 1].barrier_before
                && (tokens[i + 1].class).is_some_and(PunctClass::trims_close_before);
            let line_end = i + 1 == len
                && !trailing_barrier
                && acc.trailing_hyphen.is_none()
                && (tok.mode == TextSpacingTrim::TrimBoth || acc.trim_end_punct);
            pair_after || line_end
        } else {
            false
        };

        if should_trim
            && let Some(text) = item_text(ifc, tok.item_idx)
            && let Some(halt) = resolve_trim(
                text,
                tok.byte as usize,
                tok.ch,
                cls,
                measurer,
                ifc.mode.has_central_baseline(),
            )
        {
            trim(tok, halt, acc, &mut trims);
        }
    }

    if trims.has_any() {
        let mut x = start_x;
        for p in &mut acc.placed {
            p.x = x;
            x += p.width;
        }
        acc.x = x;
    }

    trims
}

fn placed_tokens(ifc: &Ifc, acc: &Acc) -> (Vec<LineToken>, bool) {
    let mut tokens: Vec<LineToken> = Vec::new();
    let mut pending_barrier = false;
    let mut trailing_barrier = false;

    for (p_idx, p) in acc.placed.iter().enumerate() {
        match p.piece {
            Piece::Text { item, a, b } => {
                let Some(text) = item_text(ifc, item) else {
                    continue;
                };
                let (a_u, b_u) = (a as usize, b as usize);
                if a_u >= b_u {
                    continue;
                }
                let mode = text.style.text_spacing_trim;
                for (rel, ch) in text.processed.text[a_u..b_u].char_indices() {
                    let byte = a_u + rel;
                    let class = class_in_font(text, byte, ch);
                    let fullwidth = classify(ch).is_some() && is_fullwidth_char(text, byte, ch);
                    tokens.push(LineToken {
                        placed_idx: p_idx,
                        item_idx: item,
                        byte: byte as u32,
                        ch,
                        class,
                        mode,
                        fullwidth,
                        barrier_before: pending_barrier,
                    });
                    pending_barrier = false;
                    trailing_barrier = false;
                }
            }
            Piece::Atomic(_) | Piece::Break => {
                pending_barrier = true;
                trailing_barrier = true;
            }
            Piece::Open(_) | Piece::Close(_) => {
                if p.width > 0. {
                    pending_barrier = true;
                    trailing_barrier = true;
                }
            }
        }
    }

    (tokens, trailing_barrier)
}
