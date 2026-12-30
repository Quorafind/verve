//! Measuring text without a text system: the trait layout asks, and the stand-in tests answer with.
//!
//! Fonts and glyphs belong to whoever draws (GPUI's `TextSystem` on a desktop), and layout runs on
//! another thread, so it only sees them through [`TextMeasurer`]: a font is an opaque
//! [`FontKey`], a run of text comes back shaped. [`HeadlessMeasurer`] is the measurer for runs with
//! no window: every character half an em wide, the ascent four fifths of an em.

use std::ops::Range;
use std::sync::{Arc, OnceLock};

pub use verve_dom::{FaceDescriptors, Slant};

/// A font, as the measurer that resolved it names it: opaque, and good on any thread (GPUI's
/// implementation keeps a `gpui::FontId` in it).
#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq)]
pub struct FontKey(pub u64);

/// What text asks of a font beyond its families: its `font-weight`, `font-style`,
/// `font-stretch`, and resolved OpenType language system tag (for `locl` glyph selection).
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct FontRequest {
    pub weight: f32,
    pub slant: Slant,
    /// The width, in percent of normal.
    pub stretch: f32,
    /// 4-byte ASCII OpenType language system tag (space-padded, e.g. `b"ZHS "`, `b"JAN "`),
    /// or `[0; 4]` when no element language applies.
    pub lang: [u8; 4],
}

impl Default for FontRequest {
    fn default() -> Self {
        Self {
            weight: 400.,
            slant: Slant::Normal,
            stretch: 100.,
            lang: [0; 4],
        }
    }
}

impl FontRequest {
    /// The request at `weight`, upright and of normal width.
    pub fn weight(weight: f32) -> Self {
        Self {
            weight,
            ..Self::default()
        }
    }

    /// Whether it asks for a slanted face (italic or oblique).
    pub fn slanted(&self) -> bool {
        self.slant != Slant::Normal
    }

    /// The request as bits, for a key: equal requests, equal bits.
    pub fn bits(&self) -> [u32; 5] {
        let (kind, angle) = match self.slant {
            Slant::Normal => (0, 0.),
            Slant::Italic => (1, 0.),
            Slant::Oblique(angle, _) => (2, angle),
        };
        [
            self.weight.to_bits(),
            kind,
            angle.to_bits(),
            self.stretch.to_bits(),
            u32::from_be_bytes(self.lang),
        ]
    }
}

/// Maps an HTML `lang` attribute (BCP-47 tag) and optional CSS `font-language-override` string
/// to a 4-byte OpenType Language System Tag (for `locl` localized glyph variants), or `[0; 4]`
/// when unspecified.
pub fn ot_lang_tag(lang: Option<&str>, lang_override: Option<&str>) -> [u8; 4] {
    if let Some(raw) = lang_override.map(str::trim)
        && !raw.is_empty()
        && !raw.eq_ignore_ascii_case("normal")
    {
        let unquoted = raw
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(raw);
        let bytes = unquoted.as_bytes();
        if (1..=4).contains(&bytes.len()) && bytes.iter().all(|byte| (b' '..=b'~').contains(byte)) {
            let mut tag = [b' '; 4];
            tag[..bytes.len()].copy_from_slice(bytes);
            return tag;
        }
    }
    let Some(lang) = lang.map(str::trim).filter(|l| !l.is_empty()) else {
        return [0; 4];
    };
    let lower = lang.to_ascii_lowercase();
    let mut parts = lower.split(['-', '_']);
    match parts.next() {
        Some("zh") => {
            let subtags: Vec<&str> = parts.collect();
            if subtags.iter().any(|p| *p == "hk" || *p == "mo") {
                *b"ZHH "
            } else if subtags.iter().any(|p| *p == "tw" || *p == "hant") {
                *b"ZHT "
            } else {
                *b"ZHS "
            }
        }
        Some("ja") => *b"JAN ",
        Some("ko") => *b"KOR ",
        Some("sr") => *b"SRB ",
        Some("bg") => *b"BGR ",
        Some("mk") => *b"MKD ",
        Some("tr") => *b"TRK ",
        Some("az") => *b"AZE ",
        Some("ro") => *b"ROM ",
        Some("vi") => *b"VIT ",
        Some("pl") => *b"PLK ",
        Some("nl") => *b"NLD ",
        Some("ca") => *b"CAT ",
        Some("cs") => *b"CSY ",
        Some("sk") => *b"SKY ",
        Some("de") => *b"DEU ",
        Some("fr") => *b"FRA ",
        Some("ru") => *b"RUS ",
        Some("ar") => *b"ARA ",
        Some("fa") => *b"FAR ",
        Some("ur") => *b"URD ",
        Some("he" | "iw") => *b"IWR ",
        Some("hi") => *b"HIN ",
        Some("th") => *b"THA ",
        Some("en") => *b"ENG ",
        _ => [0; 4],
    }
}

/// What a font measures at one size, in CSS pixels.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct FontMetrics {
    /// The distance from the baseline up to the top of the line the font asks for.
    pub ascent: f32,
    /// The distance from the baseline down to the bottom of that line.
    pub descent: f32,
    /// The space between lines the font asks for on top of ascent and descent.
    pub line_gap: f32,
    pub x_height: f32,
    pub cap_height: f32,
}

/// One glyph of a shaped run.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PlacedGlyph {
    /// The font's own number for the glyph.
    pub id: u32,
    /// Where the glyph starts along the run, in CSS pixels.
    pub x: f32,
    /// The UTF-8 byte of the text the glyph is for.
    pub byte: u32,
    pub is_emoji: bool,
    /// The font that draws the glyph. When the requested font lacks a character the platform
    /// takes another one for it, so this differs from [`ShapedRun::font`] for such a glyph.
    pub font: FontKey,
}

/// The positions are never NaN, so equality is total. It matters for speed: `Arc<GlyphBuf>`
/// compares by pointer first when the glyphs are `Eq`, and the shaping cache hands the same
/// buffer to every use of a run.
impl Eq for PlacedGlyph {}

/// Compact 8-byte glyph record for the 99.9% fast path (`id <= u16::MAX` and `byte <= u16::MAX`).
#[derive(Copy, Clone, Debug, PartialEq)]
struct PackedGlyph {
    x: f32,
    id: u16,
    byte: u16,
}

impl Eq for PackedGlyph {}

/// Fallback 12-byte glyph record for non-BMP headless ids or single text nodes over 64 KiB.
#[derive(Copy, Clone, Debug, PartialEq)]
struct WideGlyph {
    id: u32,
    x: f32,
    byte: u32,
}

impl Eq for WideGlyph {}

/// Contiguous range `[prev_end..end)` of glyphs sharing a `(font, is_emoji)` pair.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct FontSpan {
    end: u32,
    font: FontKey,
    is_emoji: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum GlyphData {
    Packed(Box<[PackedGlyph]>),
    Wide(Box<[WideGlyph]>),
}

/// Compact, immutable glyph array stored at 8 B/glyph for standard runs (matching Blink/HarfBuzz)
/// with automatic fallback to 12 B/glyph when glyph ids or byte offsets exceed `u16::MAX`.
/// Font and emoji attributes are stored per contiguous run rather than per glyph.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GlyphBuf {
    data: GlyphData,
    primary_font: FontKey,
    primary_emoji: bool,
    spans: Option<Box<[FontSpan]>>,
}

fn empty_glyph_buf() -> &'static Arc<GlyphBuf> {
    static EMPTY: OnceLock<Arc<GlyphBuf>> = OnceLock::new();
    EMPTY.get_or_init(|| {
        Arc::new(GlyphBuf {
            data: GlyphData::Packed(Box::new([])),
            primary_font: FontKey(0),
            primary_emoji: false,
            spans: None,
        })
    })
}

impl GlyphBuf {
    /// Shared zero-allocation empty glyph buffer.
    pub fn empty() -> Arc<Self> {
        Arc::clone(empty_glyph_buf())
    }

    /// Packs `glyphs` into a compact shared buffer.
    pub fn from_placed(glyphs: &[PlacedGlyph]) -> Arc<Self> {
        if glyphs.is_empty() {
            return Self::empty();
        }
        let first = glyphs[0];
        let (primary_font, primary_emoji) = (first.font, first.is_emoji);
        let spans = build_font_spans(glyphs, primary_font, primary_emoji);
        let fits_packed = glyphs
            .iter()
            .all(|g| g.id <= u32::from(u16::MAX) && g.byte <= u32::from(u16::MAX));
        let data = if fits_packed {
            GlyphData::Packed(
                glyphs
                    .iter()
                    .map(|g| PackedGlyph {
                        x: g.x,
                        id: g.id as u16,
                        byte: g.byte as u16,
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            )
        } else {
            GlyphData::Wide(
                glyphs
                    .iter()
                    .map(|g| WideGlyph {
                        id: g.id,
                        x: g.x,
                        byte: g.byte,
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            )
        };
        Arc::new(Self {
            data,
            primary_font,
            primary_emoji,
            spans,
        })
    }

    #[inline]
    pub fn len(&self) -> usize {
        match &self.data {
            GlyphData::Packed(g) => g.len(),
            GlyphData::Wide(g) => g.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn x_at(&self, at: usize) -> f32 {
        match &self.data {
            GlyphData::Packed(g) => g[at].x,
            GlyphData::Wide(g) => g[at].x,
        }
    }

    #[inline]
    pub fn byte_at(&self, at: usize) -> u32 {
        match &self.data {
            GlyphData::Packed(g) => u32::from(g[at].byte),
            GlyphData::Wide(g) => g[at].byte,
        }
    }

    #[inline]
    fn font_and_emoji(&self, at: usize) -> (FontKey, bool) {
        match &self.spans {
            None => (self.primary_font, self.primary_emoji),
            Some(spans) => {
                let idx = spans.partition_point(|s| (s.end as usize) <= at);
                let span = spans[idx];
                (span.font, span.is_emoji)
            }
        }
    }

    #[inline]
    pub fn get(&self, at: usize) -> Option<PlacedGlyph> {
        let (id, x, byte) = match &self.data {
            GlyphData::Packed(g) => {
                let p = g.get(at)?;
                (u32::from(p.id), p.x, u32::from(p.byte))
            }
            GlyphData::Wide(g) => {
                let w = g.get(at)?;
                (w.id, w.x, w.byte)
            }
        };
        let (font, is_emoji) = self.font_and_emoji(at);
        Some(PlacedGlyph {
            id,
            x,
            byte,
            is_emoji,
            font,
        })
    }

    #[inline]
    pub fn first(&self) -> Option<PlacedGlyph> {
        self.get(0)
    }

    #[inline]
    pub fn last(&self) -> Option<PlacedGlyph> {
        self.len().checked_sub(1).and_then(|at| self.get(at))
    }

    /// Whether any glyph in the buffer is a colour emoji.
    #[inline]
    pub fn has_emoji(&self) -> bool {
        match &self.spans {
            None => !self.is_empty() && self.primary_emoji,
            Some(spans) => spans.iter().any(|s| s.is_emoji),
        }
    }

    /// Whether glyph byte offsets are non-decreasing throughout the buffer.
    pub fn is_byte_ordered(&self) -> bool {
        match &self.data {
            GlyphData::Packed(g) => g.windows(2).all(|w| w[0].byte <= w[1].byte),
            GlyphData::Wide(g) => g.windows(2).all(|w| w[0].byte <= w[1].byte),
        }
    }

    /// First glyph index whose `byte >= target` (requires `is_byte_ordered()`).
    pub fn partition_point_byte(&self, target: u32) -> usize {
        match &self.data {
            GlyphData::Packed(g) => {
                if target > u32::from(u16::MAX) {
                    g.len()
                } else {
                    g.partition_point(|p| p.byte < target as u16)
                }
            }
            GlyphData::Wide(g) => g.partition_point(|w| w.byte < target),
        }
    }

    /// Approximate heap bytes owned by this buffer (including the `GlyphBuf` struct).
    pub fn byte_size(&self) -> usize {
        let glyphs = match &self.data {
            GlyphData::Packed(g) => std::mem::size_of_val(&**g),
            GlyphData::Wide(g) => std::mem::size_of_val(&**g),
        };
        let spans = self.spans.as_deref().map_or(0, std::mem::size_of_val);
        std::mem::size_of::<Self>() + glyphs + spans
    }

    /// Iterates over all placed glyphs in order.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = PlacedGlyph> + ExactSizeIterator + '_ {
        (0..self.len()).map(|at| self.get(at).expect("index in bounds"))
    }
}

fn build_font_spans(
    glyphs: &[PlacedGlyph],
    primary_font: FontKey,
    primary_emoji: bool,
) -> Option<Box<[FontSpan]>> {
    if glyphs
        .iter()
        .all(|g| g.font == primary_font && g.is_emoji == primary_emoji)
    {
        return None;
    }
    let mut spans = Vec::new();
    let mut cur_font = primary_font;
    let mut cur_emoji = primary_emoji;
    for (idx, g) in glyphs.iter().enumerate() {
        if g.font != cur_font || g.is_emoji != cur_emoji {
            spans.push(FontSpan {
                end: idx as u32,
                font: cur_font,
                is_emoji: cur_emoji,
            });
            cur_font = g.font;
            cur_emoji = g.is_emoji;
        }
    }
    spans.push(FontSpan {
        end: glyphs.len() as u32,
        font: cur_font,
        is_emoji: cur_emoji,
    });
    Some(spans.into_boxed_slice())
}

/// Glyphs to draw from the start of a piece of text: a compact buffer a run was shaped into, or
/// the slice of one that a line holds, read as if that slice had been shaped alone. A line shares
/// the buffer of the text it shows (and the display list shares it with the line) instead of each
/// holding a copy.
#[derive(Clone, Debug)]
pub struct Glyphs {
    all: Arc<GlyphBuf>,
    from: u32,
    to: u32,
    /// Added to each glyph's `x`.
    dx: f32,
    /// Taken off each glyph's `byte`.
    bytes: u32,
}

impl Glyphs {
    /// 切片持有的整段排版缓冲。缓存估算应按此缓冲去重，不能只计算可见字形。
    #[inline]
    pub fn backing(&self) -> &GlyphBuf {
        &self.all
    }

    /// `all[range]`, each glyph moved by `dx` and its byte counted from `bytes`.
    pub fn part(all: &Arc<GlyphBuf>, range: Range<usize>, dx: f32, bytes: u32) -> Self {
        Self {
            all: Arc::clone(all),
            from: range.start as u32,
            to: range.end as u32,
            dx,
            bytes,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        (self.to - self.from) as usize
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.to == self.from
    }

    #[inline]
    pub fn has_emoji(&self) -> bool {
        !self.is_empty() && self.all.has_emoji()
    }

    #[inline]
    pub fn x_at(&self, at: usize) -> f32 {
        self.all.x_at(self.from as usize + at) + self.dx
    }

    #[inline]
    pub fn byte_at(&self, at: usize) -> u32 {
        self.all.byte_at(self.from as usize + at) - self.bytes
    }

    #[inline]
    pub fn get(&self, at: usize) -> Option<PlacedGlyph> {
        let index = self.from as usize + at;
        if index >= self.to as usize {
            return None;
        }
        let mut glyph = self.all.get(index)?;
        glyph.x += self.dx;
        glyph.byte -= self.bytes;
        Some(glyph)
    }

    #[inline]
    pub fn first(&self) -> Option<PlacedGlyph> {
        self.get(0)
    }

    #[inline]
    pub fn last(&self) -> Option<PlacedGlyph> {
        self.len().checked_sub(1).and_then(|at| self.get(at))
    }

    /// The glyphs in order, placed.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = PlacedGlyph> + ExactSizeIterator + '_ {
        (self.from as usize..self.to as usize).map(|index| {
            let mut glyph = self.all.get(index).expect("slice in bounds");
            glyph.x += self.dx;
            glyph.byte -= self.bytes;
            glyph
        })
    }
}

impl Default for Glyphs {
    fn default() -> Self {
        Self {
            all: GlyphBuf::empty(),
            from: 0,
            to: 0,
            dx: 0.,
            bytes: 0,
        }
    }
}

impl From<Arc<GlyphBuf>> for Glyphs {
    fn from(all: Arc<GlyphBuf>) -> Self {
        let to = all.len() as u32;
        Self {
            all,
            from: 0,
            to,
            dx: 0.,
            bytes: 0,
        }
    }
}

impl From<Vec<PlacedGlyph>> for Glyphs {
    fn from(glyphs: Vec<PlacedGlyph>) -> Self {
        GlyphBuf::from_placed(&glyphs).into()
    }
}

impl FromIterator<PlacedGlyph> for Glyphs {
    fn from_iter<I: IntoIterator<Item = PlacedGlyph>>(glyphs: I) -> Self {
        glyphs.into_iter().collect::<Vec<_>>().into()
    }
}

/// The same glyphs placed the same: by pointer first, as a list is compared with the one before
/// it after every change.
impl PartialEq for Glyphs {
    fn eq(&self, other: &Self) -> bool {
        let same = Arc::ptr_eq(&self.all, &other.all)
            && (self.from, self.to, self.bytes) == (other.from, other.to, other.bytes)
            && self.dx.to_bits() == other.dx.to_bits();
        same || (self.len() == other.len() && self.iter().eq(other.iter()))
    }
}

/// OpenType `halt`/`vhal` half-width adjustment for a single fullwidth punctuation glyph.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct GlyphHalt {
    /// Replacement glyph ID (`GSUB` `halt`/`vhal`), or original glyph ID (`GPOS` `halt`/`vhal`).
    pub glyph_id: u32,
    /// Advance width change in CSS pixels (typically negative, e.g. `-0.5 * font_size`).
    pub advance_delta: f32,
    /// Visual ink placement shift along the inline axis in CSS pixels (e.g. `-0.5 * font_size` for
    /// fullwidth opening punctuation whose ink sits in the trailing half).
    pub offset_delta: f32,
}

/// A run of text in one font, shaped.
#[derive(Clone, Debug, PartialEq)]
pub struct ShapedRun {
    pub font: FontKey,
    pub size: f32,
    pub glyphs: Arc<GlyphBuf>,
    /// The run's advance.
    pub width: f32,
}

/// What layout asks of whoever owns the fonts. Calls come from the renderer's thread; an
/// implementation caches, because layout asks for the same run again after every change.
pub trait TextMeasurer: Send + Sync + 'static {
    /// The font a `font-family` list (already split) names for a weight, slant and width; when
    /// none of them is found, the fallback chain's.
    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey;
    /// What `font` measures at `size`.
    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics;
    /// `text` shaped in one font.
    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun>;
    /// 直立竖排的等宽替代字形；没有替换时沿用原始缓存。
    fn vertical_forms(&self, _glyphs: &GlyphBuf) -> Option<Arc<GlyphBuf>> {
        None
    }
    /// Queries the OpenType `halt` (horizontal) or `vhal` (vertical) half-width adjustment for
    /// `glyph_id` drawn in `glyph_font` at `size` CSS pixels. Returns `None` when the font lacks
    /// an entry for this glyph or the measurer does not expose OpenType tables.
    fn glyph_halt(
        &self,
        _font: FontKey,
        _glyph_font: FontKey,
        _glyph_id: u32,
        _size: f32,
        _vertical: bool,
    ) -> Option<GlyphHalt> {
        None
    }
    /// Takes the bytes of a face a page declared (`FontFace`, `@font-face`) to draw with as
    /// `family`, for what its descriptors say; answers whether they were a font it can use. The
    /// faces are the page's: another page does not see the name. A measurer with no fonts at all
    /// takes any bytes, as [`HeadlessMeasurer`] does.
    fn add_face(&self, _family: &str, _face: &FaceDescriptors, _bytes: Arc<[u8]>) -> bool {
        false
    }
    /// The measurer a page uses: its own faces, over what the measurer shares among pages (the
    /// text system and its caches). A measurer with nothing per page is its own.
    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer>;
    /// Says a layout is finished, the moment to let go of what shaping it kept (GPUI's
    /// `WindowTextSystem::finish_frame` once that is public). Called at the end of every
    /// [`crate::LayoutEngine::update`] that laid out again, and of every placing again.
    fn finish_layout(&self) {}
}

/// The measurer for headless runs and tests: no fonts, so every character is half an em wide and
/// every font's ascent is four fifths of an em. The same numbers on every machine.
#[derive(Copy, Clone, Debug, Default)]
pub struct HeadlessMeasurer;

impl HeadlessMeasurer {
    /// How wide a character is, in ems.
    pub const ADVANCE: f32 = 0.5;
    /// How far above the baseline a line reaches, in ems.
    pub const ASCENT: f32 = 0.8;
}

impl TextMeasurer for HeadlessMeasurer {
    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        self
    }

    fn resolve(&self, _families: &[String], request: FontRequest) -> FontKey {
        let low = (u64::from(request.weight.round() as u32) << 1) | u64::from(request.slanted());
        let lang = u64::from(u32::from_be_bytes(request.lang));
        FontKey((lang << 32) | low)
    }

    fn metrics(&self, _font: FontKey, size: f32) -> FontMetrics {
        FontMetrics {
            ascent: size * Self::ASCENT,
            descent: size * (1. - Self::ASCENT),
            line_gap: 0.,
            x_height: size * 0.5,
            cap_height: size * 0.7,
        }
    }

    fn add_face(&self, _family: &str, _face: &FaceDescriptors, _bytes: Arc<[u8]>) -> bool {
        // No fonts to refuse a face: a headless page's fonts all load, and measure the same.
        true
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        let advance = size * Self::ADVANCE;
        let glyphs: Vec<PlacedGlyph> = text
            .char_indices()
            .enumerate()
            .map(|(place, (byte, ch))| PlacedGlyph {
                id: u32::from(ch),
                x: place as f32 * advance,
                byte: byte as u32,
                is_emoji: false,
                font,
            })
            .collect();
        let width = glyphs.len() as f32 * advance;
        Arc::new(ShapedRun {
            font,
            size,
            width,
            glyphs: GlyphBuf::from_placed(&glyphs),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_glyph_and_glyphs_handle_stay_compact() {
        assert_eq!(std::mem::size_of::<PackedGlyph>(), 8);
        assert_eq!(std::mem::size_of::<WideGlyph>(), 12);
        assert!(std::mem::size_of::<Glyphs>() <= 24);
    }

    #[test]
    fn headless_runs_are_half_an_em_a_character() {
        let measurer = HeadlessMeasurer;
        let font = measurer.resolve(&["serif".into()], FontRequest::default());
        let run = measurer.shape("héllo", font, 20.);
        assert_eq!(run.width, 50.);
        assert_eq!(run.glyphs.len(), 5);
        let g2 = run.glyphs.get(2).expect("glyph 2");
        assert_eq!(g2.byte, 3);
        assert_eq!(g2.x, 20.);
        assert_eq!(g2.font, font);
        assert_eq!(measurer.metrics(font, 10.).ascent, 8.);
    }

    #[test]
    fn headless_fonts_differ_by_weight_and_slant() {
        let measurer = HeadlessMeasurer;
        let plain = measurer.resolve(&[], FontRequest::default());
        assert_ne!(plain, measurer.resolve(&[], FontRequest::weight(700.)));
        let italic = FontRequest {
            slant: Slant::Italic,
            ..FontRequest::default()
        };
        assert_ne!(plain, measurer.resolve(&[], italic));
        assert_eq!(
            plain,
            measurer.resolve(&["a".into()], FontRequest::default())
        );
        let ja = FontRequest {
            lang: ot_lang_tag(Some("ja"), None),
            ..FontRequest::default()
        };
        let zhs = FontRequest {
            lang: ot_lang_tag(Some("zh-Hans"), None),
            ..FontRequest::default()
        };
        let zht = FontRequest {
            lang: ot_lang_tag(Some("zh-Hant"), None),
            ..FontRequest::default()
        };
        assert_eq!(ja.lang, *b"JAN ");
        assert_eq!(zhs.lang, *b"ZHS ");
        assert_eq!(zht.lang, *b"ZHT ");
        assert_eq!(ot_lang_tag(Some("zh-HK"), None), *b"ZHH ");
        assert_eq!(ot_lang_tag(Some("ja"), Some("\"SRB\"")), *b"SRB ");
        assert_eq!(ot_lang_tag(Some("ja"), Some("\"SRB \"")), *b"SRB ");
        assert_eq!(ot_lang_tag(None, Some("\" En \"")), *b" En ");
        assert_ne!(measurer.resolve(&[], ja), measurer.resolve(&[], zhs));
        assert_ne!(measurer.resolve(&[], zhs), measurer.resolve(&[], zht));
    }

    #[test]
    fn mixed_fonts_emoji_and_wide_ids_round_trip() {
        let mixed = vec![
            PlacedGlyph {
                id: 10,
                x: 0.,
                byte: 0,
                is_emoji: false,
                font: FontKey(1),
            },
            PlacedGlyph {
                id: 20,
                x: 8.,
                byte: 3,
                is_emoji: false,
                font: FontKey(2),
            },
            PlacedGlyph {
                id: 0x1F600,
                x: 16.,
                byte: 6,
                is_emoji: true,
                font: FontKey(3),
            },
        ];
        let buf = GlyphBuf::from_placed(&mixed);
        assert!(buf.has_emoji());
        assert_eq!(buf.iter().collect::<Vec<_>>(), mixed);
        let slice = Glyphs::part(&buf, 1..3, -8., 3);
        assert_eq!(slice.len(), 2);
        let first = slice.first().expect("first");
        assert_eq!(
            (first.id, first.x, first.byte, first.font),
            (20, 0., 0, FontKey(2))
        );
        let last = slice.last().expect("last");
        assert_eq!(
            (last.id, last.x, last.byte, last.is_emoji, last.font),
            (0x1F600, 8., 3, true, FontKey(3))
        );
    }
}
