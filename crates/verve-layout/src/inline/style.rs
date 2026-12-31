//! What text takes from its element's computed style: the font, the spacing, the way lines break
//! and align, the colour and the decorations.
//!
//! The cascade leaves a value as text, and it passes an inherited length down as written (`1.5em`
//! on a parent reaches the child as `1.5em`, though CSS says the child gets what it came to on the
//! parent). [`Reader::inherited_length`] therefore finds the element the value was written on and
//! reads it against that element's font size.

use std::rc::Rc;
use std::sync::Arc;

use taffy::WritingMode;
use verve_dom::css::{Style, color_with};
use verve_dom::{NodeId, Snapshot};

use super::axes;
use super::breaks::{Hyphens, LineBreak, OverflowWrap, WordBreak};
use super::space::{Transform, WhiteSpace};
use crate::cache::{LayoutCache, is_cacheable_text};
use crate::display_list::{Border, DecorationKind, Rgba};
use crate::fonts::FamilyStacks;
use crate::measure::{FontKey, FontMetrics, FontRequest, Slant, TextMeasurer};
use crate::paint_style::{Paint, border_side_width};
use crate::shadow;
use crate::value::{Dim, Units, length_percent, number, pixels, words};

/// `line-height`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum LineHeight {
    /// The font's own: ascent, descent and line gap.
    Normal,
    /// A multiple of the font size.
    Number(f32),
    Length(f32),
}

/// `text-align`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum TextAlign {
    Left,
    Right,
    Center,
    Justify,
    Start,
    End,
}

/// `text-align-last` (CSS Text 3 §7.2).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum TextAlignLast {
    #[default]
    Auto,
    Left,
    Right,
    Center,
    Justify,
    Start,
    End,
}

/// `text-wrap-style` (CSS Text 4 §5.3).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum TextWrapStyle {
    #[default]
    Auto,
    Balance,
    Pretty,
}

/// `text-spacing-trim` (CSS Text 4 §8.2).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum TextSpacingTrim {
    #[default]
    Normal,
    SpaceAll,
    SpaceFirst,
    TrimStart,
    TrimBoth,
    TrimAll,
    /// The font's own half-width forms, wherever it has one: the feature `halt`, or `vhal` in
    /// vertical text.
    Halt,
}

impl TextSpacingTrim {
    /// What the `text-spacing-trim` of `raw` is where `features` (`font-feature-settings`) and
    /// `east_asian` (`font-variant-east-asian`) hold. A feature that sets the widths of the glyphs
    /// itself leaves nothing to trim (CSS Text 4 §8.2).
    fn with_features(raw: &str, features: &str, east_asian: &str, vertical: bool) -> Self {
        let is_on = |name: &str| {
            features.split(',').any(|setting| {
                let mut words = setting.split_whitespace();
                let tag = words.next().unwrap_or("").trim_matches(['"', '\'']);
                tag == name && !matches!(words.next(), Some("0" | "off"))
            })
        };
        let widths = [
            "halt", "vhal", "palt", "vpal", "valt", "hwid", "pwid", "qwid", "twid",
        ];
        if is_on(if vertical { "vhal" } else { "halt" }) {
            Self::Halt
        } else if widths.into_iter().any(is_on)
            || east_asian
                .split_whitespace()
                .any(|word| word.eq_ignore_ascii_case("proportional-width"))
        {
            Self::SpaceAll
        } else {
            Self::parse(raw)
        }
    }

    pub(crate) fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "space-all" => Self::SpaceAll,
            "space-first" => Self::SpaceFirst,
            "trim-start" => Self::TrimStart,
            "trim-both" => Self::TrimBoth,
            "trim-all" => Self::TrimAll,
            _ => Self::Normal,
        }
    }
}

/// `vertical-align`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum VerticalAlign {
    Baseline,
    Sub,
    Super,
    TextTop,
    TextBottom,
    Middle,
    /// The middle of the box on the baseline (`align=middle` of a picture).
    BaselineMiddle,
    Top,
    Bottom,
    /// Raised by this many pixels.
    Length(f32),
    /// Raised by this share of the box's `line-height`.
    Percent(f32),
}

/// The line a `text-decoration` draws.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DecorationStyle {
    Solid,
    Double,
    Dotted,
    Dashed,
    Wavy,
}

/// One decoration of a piece of text: `text-decoration: underline wavy red`.
#[derive(Clone, Debug, PartialEq)]
pub struct TextDecoration {
    pub kind: DecorationKind,
    pub color: Rgba,
    pub style: DecorationStyle,
    /// `text-decoration-thickness` as a length; `None` is `auto` (the font's).
    pub thickness: Option<f32>,
    /// `text-underline-offset` as a length; `None` is `auto`.
    pub offset: Option<f32>,
}

/// What an inline element paints of its own box: see [`SpanBox::paint`](super::SpanBox).
#[derive(Clone, Debug, PartialEq)]
pub struct SpanPaint {
    pub background: Rgba,
    pub border: Border,
    /// The radii that are lengths, top left, top right, bottom right, bottom left.
    pub radii: [f32; 4],
    /// `box-decoration-break: clone`: keep borders and corner radii on every wrapped fragment.
    pub clone_decoration: bool,
    /// Optional inline outline (including `:focus-visible` focus rings on `<a>` / `<span tabindex>`).
    pub(crate) outline: Option<crate::paint_style::Outline>,
}

/// One `text-shadow`.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct TextShadow {
    pub offset: [f32; 2],
    pub blur: f32,
    pub color: Rgba,
}

/// How a run of text is painted: its colour, the decorations drawn through it (those of its
/// element and of every ancestor that propagates them) and its shadow.
#[derive(Clone, Debug, PartialEq)]
pub struct TextPaint {
    pub color: Rgba,
    pub decorations: Vec<TextDecoration>,
    pub shadows: Vec<TextShadow>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum TextOrientation {
    #[default]
    Mixed,
    Upright,
    Sideways,
}

impl TextOrientation {
    pub(super) fn sideways(self, text: &str) -> bool {
        self == Self::Sideways
            || (self == Self::Mixed
                && (text.is_ascii() || text.chars().all(|ch| ch.is_ascii() || ch == '\u{a0}')))
    }

    fn parse(value: &str) -> Self {
        let value = value.trim();
        if value.eq_ignore_ascii_case("upright") {
            Self::Upright
        } else if value.eq_ignore_ascii_case("sideways") {
            Self::Sideways
        } else {
            Self::Mixed
        }
    }
}

/// Everything layout reads of an element to lay its text out.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TextStyle {
    pub size: f32,
    /// The font the families, weight and slant come to, and what it measures at `size`.
    pub font: FontKey,
    pub metrics: FontMetrics,
    pub line_height: LineHeight,
    pub white_space: WhiteSpace,
    pub word_break: WordBreak,
    pub line_break: LineBreak,
    pub overflow_wrap: OverflowWrap,
    pub hyphens: Hyphens,
    pub align: TextAlign,
    pub align_last: TextAlignLast,
    pub text_wrap_style: TextWrapStyle,
    pub text_spacing_trim: TextSpacingTrim,
    pub punctuation: super::spacing_trim::Punctuation,
    pub orientation: TextOrientation,
    /// `text-indent`: pixels or a share of the containing block.
    pub indent: Dim,
    /// `text-indent: ... hanging`.
    pub indent_hanging: bool,
    /// `text-indent: ... each-line`.
    pub indent_each_line: bool,
    pub transform: Transform,
    pub letter_spacing: f32,
    pub word_spacing: f32,
    pub vertical_align: VerticalAlign,
    pub color: Rgba,
    pub rtl: bool,
    pub tab_size: usize,
    /// `text-overflow: ellipsis`.
    pub ellipsis: bool,
    /// `-webkit-line-clamp`.
    pub line_clamp: Option<u32>,
    /// Shared default paint (`color` + own `decorations` + own `shadows`), reused directly by text
    /// items that have no decorations inherited from ancestor inline/block elements.
    pub default_paint: Arc<TextPaint>,
    /// `user-select: none`: the text takes no part in hit testing for selections.
    pub select_none: bool,
}

impl TextStyle {
    /// Own `text-decoration` lines declared on this element.
    #[inline]
    pub(crate) fn decorations(&self) -> &[TextDecoration] {
        &self.default_paint.decorations
    }

    /// How the text is painted, given the decorations that come down from the ancestors.
    pub(crate) fn paint(&self, inherited: &[TextDecoration]) -> TextPaint {
        let mut decorations = inherited.to_vec();
        decorations.extend(self.default_paint.decorations.iter().cloned());
        TextPaint {
            color: self.color,
            decorations,
            shadows: self.default_paint.shadows.clone(),
        }
    }

    /// Returns a shared [`TextPaint`], cloning [`Self::default_paint`] without heap allocation when
    /// no ancestor decorations apply.
    pub(crate) fn paint_arc(&self, inherited: &[TextDecoration]) -> Arc<TextPaint> {
        if inherited.is_empty() {
            Arc::clone(&self.default_paint)
        } else {
            Arc::new(self.paint(inherited))
        }
    }
}

/// What reading a style needs besides the node.
pub(crate) struct Env<'a> {
    pub measurer: &'a dyn TextMeasurer,
    pub snapshot: &'a Snapshot,
    pub root_font_size: f32,
    pub families: Rc<FamilyStacks<'a>>,
}

struct Reader<'a> {
    env: &'a Env<'a>,
    /// The element the values are of (a generated box reads its owner's chain).
    node: NodeId,
    style: Option<&'a Style>,
    units: Units,
}

impl<'a> Reader<'a> {
    #[inline]
    fn text(&self, property: &str) -> Option<&'a str> {
        self.style.and_then(|s| s.get(property)).map(String::as_str)
    }

    #[inline]
    fn text_or(&self, property: &str, default: &'a str) -> &'a str {
        self.text(property).unwrap_or(default)
    }

    /// A length written on this element or inherited from an ancestor, in pixels. An inherited
    /// `em` is the font size of the ancestor it was written on.
    fn inherited_length(&self, property: &str) -> Option<Dim> {
        self.inherited_with_size(property).map(|(dim, _)| dim)
    }

    /// For a percentage also return the writer's font size, which may differ from the reader's.
    fn inherited_with_size(&self, property: &str) -> Option<(Dim, f32)> {
        let raw = self.text(property)?;
        // 普通像素值和零不依赖声明处的字号。仍用原解析器处理数字及舍入，
        // 百分比、相对单位和表达式则继续向上查找声明者。
        let value = raw.trim();
        if value == "normal" {
            return None;
        }
        if value == "0"
            || value.strip_suffix("px").is_some_and(|v| {
                v.bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-'))
            })
        {
            return Some((length_percent(raw, &self.units)?, self.units.font_size));
        }
        let mut at = self.node;
        let snapshot = self.env.snapshot;
        while let Some(parent) = snapshot.parent_of(at) {
            if snapshot.style(parent, property) == Some(raw) {
                at = parent;
            } else {
                break;
            }
        }
        let size = if at == self.node {
            self.units.font_size
        } else {
            font_size_of(self.env, at)
        };
        let units = Units::new(size, self.env.root_font_size, self.env.snapshot.viewport);
        Some((length_percent(raw, &units)?, size))
    }
}

/// An element's computed font size in pixels, from its resolved style map.
fn font_size_from(env: &Env, style: Option<&Style>) -> f32 {
    style
        .and_then(|s| s.get("font-size"))
        .and_then(|text| {
            pixels(
                text,
                &Units::new(16., env.root_font_size, env.snapshot.viewport),
            )
        })
        .unwrap_or(16.)
}

/// An element's computed font size in pixels.
fn font_size_of(env: &Env, node: NodeId) -> f32 {
    font_size_from(env, env.snapshot.node_style(node))
}

/// The numeric weight a `font-weight` value comes to on `node`: `bolder` and `lighter` step from
/// the parent's.
fn weight_from(env: &Env, node: NodeId, style: Option<&Style>, depth: u32) -> f32 {
    let text = style
        .and_then(|s| s.get("font-weight"))
        .map_or("normal", String::as_str);
    match text.trim() {
        "normal" => 400.,
        "bold" => 700.,
        "bolder" | "lighter" if depth < 64 => {
            // The value is inherited as it was written, so the step is taken once, from the
            // parent of the element that wrote it.
            let snapshot = env.snapshot;
            let mut writer = node;
            while let Some(parent) = snapshot.parent_of(writer) {
                if snapshot.style(parent, "font-weight") == Some(text) {
                    writer = parent;
                } else {
                    break;
                }
            }
            let parent = snapshot
                .parent_of(writer)
                .map_or(400., |parent| weight_of(env, parent, depth + 1));
            step_weight(parent, text.trim() == "bolder")
        }
        other => number(other).map_or(400., |w| w.clamp(1., 1000.)),
    }
}

fn weight_of(env: &Env, node: NodeId, depth: u32) -> f32 {
    weight_from(env, node, env.snapshot.node_style(node), depth)
}

/// CSS Fonts 4's relative weight table.
fn step_weight(parent: f32, bolder: bool) -> f32 {
    match (bolder, parent) {
        (true, w) if w < 350. => 400.,
        (true, w) if w < 550. => 700.,
        (true, w) => w.max(900.),
        (false, w) if w < 100. => w,
        (false, w) if w < 550. => 100.,
        (false, w) if w < 750. => 400.,
        (false, _) => 700.,
    }
}

/// The text style of an element, read from the snapshot and shared via `cache` when pure.
pub(crate) fn read_cached(env: &Env, node: NodeId, cache: &mut LayoutCache) -> Arc<TextStyle> {
    if let Some(arc) = env.snapshot.node_style_arc(node)
        && is_cacheable_text(arc)
    {
        let rtl = is_rtl_of(env.snapshot, node, Some(&**arc));
        let lang = lang_of(env.snapshot, node);
        if let Some(cached) = cache.get_text(arc, rtl, lang) {
            return cached;
        }
        let size = font_size_from(env, Some(&**arc));
        let reader = Reader {
            env,
            node,
            style: Some(&**arc),
            units: Units::new(size, env.root_font_size, env.snapshot.viewport),
        };
        let weight = weight_from(env, node, Some(&**arc), 0);
        let made = Arc::new(from_reader(&reader, size, weight, rtl, lang));
        cache.insert_text(arc, rtl, lang, &made);
        return made;
    }
    Arc::new(read(env, node))
}

/// The text style of an element, read from the snapshot.
pub(crate) fn read(env: &Env, node: NodeId) -> TextStyle {
    let style = env.snapshot.node_style(node);
    let size = font_size_from(env, style);
    let reader = Reader {
        env,
        node,
        style,
        units: Units::new(size, env.root_font_size, env.snapshot.viewport),
    };
    let rtl = is_rtl_of(env.snapshot, node, style);
    let lang = lang_of(env.snapshot, node);
    from_reader(&reader, size, weight_from(env, node, style, 0), rtl, lang)
}

/// The text style of a generated box (`::before`, `::after`) of `owner`: the box's own computed
/// style.
pub(crate) fn read_generated(env: &Env, owner: NodeId, style: &Style) -> TextStyle {
    let size = style
        .get("font-size")
        .and_then(|text| {
            pixels(
                text,
                &Units::new(16., env.root_font_size, env.snapshot.viewport),
            )
        })
        .unwrap_or_else(|| font_size_of(env, owner));
    let reader = Reader {
        env,
        node: owner,
        style: Some(style),
        units: Units::new(size, env.root_font_size, env.snapshot.viewport),
    };
    let weight = match style.get("font-weight").map(|t| t.trim()) {
        Some("bold") => 700.,
        Some("normal") | None => weight_of(env, owner, 0),
        Some(other) => number(other).unwrap_or(400.),
    };
    let rtl = is_rtl_of(env.snapshot, owner, Some(style));
    let lang = lang_of(env.snapshot, owner);
    from_reader(&reader, size, weight, rtl, lang)
}

fn resolve_white_space(reader: &Reader) -> WhiteSpace {
    let mut white_space = WhiteSpace::parse(reader.text_or("white-space", "normal"));
    if let Some(collapse) = reader.text("white-space-collapse").map(str::trim) {
        let wraps = white_space.wraps();
        white_space = if collapse.eq_ignore_ascii_case("preserve") {
            if wraps {
                WhiteSpace::PreWrap
            } else {
                WhiteSpace::Pre
            }
        } else if collapse.eq_ignore_ascii_case("preserve-breaks") {
            if wraps {
                WhiteSpace::PreLine
            } else {
                WhiteSpace::Pre
            }
        } else if collapse.eq_ignore_ascii_case("break-spaces") {
            WhiteSpace::BreakSpaces
        } else if collapse.eq_ignore_ascii_case("collapse") {
            if wraps {
                WhiteSpace::Normal
            } else {
                WhiteSpace::Nowrap
            }
        } else {
            white_space
        };
    }
    let wrap_mode = reader
        .text("text-wrap-mode")
        .or_else(|| {
            reader.text("text-wrap").and_then(|v| {
                words(v)
                    .into_iter()
                    .find(|w| w.eq_ignore_ascii_case("wrap") || w.eq_ignore_ascii_case("nowrap"))
            })
        })
        .map(str::trim);
    if let Some(mode) = wrap_mode {
        if mode.eq_ignore_ascii_case("nowrap") {
            white_space = match white_space {
                WhiteSpace::Normal => WhiteSpace::Nowrap,
                WhiteSpace::PreWrap | WhiteSpace::BreakSpaces | WhiteSpace::PreLine => {
                    WhiteSpace::Pre
                }
                other => other,
            };
        } else if mode.eq_ignore_ascii_case("wrap") {
            white_space = match white_space {
                WhiteSpace::Nowrap => WhiteSpace::Normal,
                WhiteSpace::Pre => WhiteSpace::PreWrap,
                other => other,
            };
        }
    }
    white_space
}

fn resolve_breaks(reader: &Reader) -> (WordBreak, OverflowWrap) {
    let wrap = reader.text("overflow-wrap").unwrap_or("normal");
    let mut word_break = reader.text_or("word-break", "normal").trim();
    let mut overflow_wrap = OverflowWrap::parse(wrap);
    // The old `word-break: break-word` is `overflow-wrap: anywhere` with the normal word-break.
    if word_break == "break-word" {
        overflow_wrap = OverflowWrap::Anywhere;
        word_break = "normal";
    }
    (WordBreak::parse(word_break), overflow_wrap)
}

fn from_reader(
    reader: &Reader,
    size: f32,
    weight: f32,
    rtl: bool,
    lang: Option<&str>,
) -> TextStyle {
    let color = reader
        .text("color")
        .and_then(|text| color_with(text, [0., 0., 0., 1.]))
        .unwrap_or([0., 0., 0., 1.]);
    let families = reader
        .env
        .families
        .get(reader.text_or("font-family", ""), lang);
    let request = FontRequest {
        weight,
        slant: Slant::parse(reader.text_or("font-style", "normal")),
        stretch: reader
            .text("font-stretch")
            .or_else(|| reader.text("font-width"))
            .and_then(verve_dom::stretch_percent)
            .unwrap_or(100.),
        lang: crate::measure::ot_lang_tag(lang, reader.text("font-language-override")),
    };
    let (word_break, overflow_wrap) = resolve_breaks(reader);
    let font = reader.env.measurer.resolve(&families, request);
    let default_paint = Arc::new(TextPaint {
        color,
        decorations: decorations(reader, color),
        shadows: text_shadows(reader, color),
    });
    let white_space = resolve_white_space(reader);
    let text_wrap_style = text_wrap_style(reader);
    let (indent, indent_hanging, indent_each_line) = parse_text_indent(reader);
    let orientation = TextOrientation::parse(reader.text_or("text-orientation", "mixed"));
    let vertical = reader
        .text_or("writing-mode", "horizontal-tb")
        .starts_with("vertical")
        && orientation != TextOrientation::Sideways;
    TextStyle {
        size,
        font,
        metrics: reader.env.measurer.metrics(font, size),
        line_height: line_height(reader),
        white_space,
        word_break,
        line_break: LineBreak::parse(reader.text_or("line-break", "auto"), lang),
        overflow_wrap,
        hyphens: Hyphens::parse(
            reader
                .text("hyphens")
                .or_else(|| reader.text("-webkit-hyphens"))
                .unwrap_or("manual"),
        ),
        align: text_align(reader.text_or("text-align", "start")),
        align_last: text_align_last(reader.text_or("text-align-last", "auto")),
        text_wrap_style,
        text_spacing_trim: TextSpacingTrim::with_features(
            reader.text_or("text-spacing-trim", "normal"),
            reader.text_or("font-feature-settings", "normal"),
            reader.text_or("font-variant-east-asian", "normal"),
            vertical,
        ),
        punctuation: super::spacing_trim::Punctuation::new(request.lang, vertical),
        orientation,
        indent,
        indent_hanging,
        indent_each_line,
        transform: Transform::parse(reader.text_or("text-transform", "none")),
        letter_spacing: spacing(reader, "letter-spacing"),
        word_spacing: spacing(reader, "word-spacing"),
        vertical_align: vertical_align(reader),
        color,
        rtl,
        tab_size: tab_size(reader, font, size),
        ellipsis: reader.text_or("text-overflow", "clip").trim() == "ellipsis",
        line_clamp: reader
            .text("line-clamp")
            .or_else(|| reader.text("-webkit-line-clamp"))
            .and_then(|text| text.split_whitespace().next())
            .and_then(|tok| tok.parse::<u32>().ok())
            .filter(|lines| *lines > 0),
        default_paint,
        select_none: reader.text("user-select") == Some("none"),
    }
}

fn text_shadows(reader: &Reader, color: Rgba) -> Vec<TextShadow> {
    reader
        .text("text-shadow")
        .map(|text| {
            shadow::parse(text, color, &reader.units)
                .into_iter()
                .filter(|shadow| !shadow.inset)
                .map(|shadow| TextShadow {
                    offset: shadow.offset,
                    blur: shadow.blur,
                    color: shadow.color,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn line_height(reader: &Reader) -> LineHeight {
    let Some(text) = reader.text("line-height").map(str::trim) else {
        return LineHeight::Normal;
    };
    if text == "normal" || text.is_empty() {
        return LineHeight::Normal;
    }
    if let Some(factor) = number(text) {
        return if factor >= 0. {
            LineHeight::Number(factor)
        } else {
            LineHeight::Normal
        };
    }
    match reader.inherited_with_size("line-height") {
        Some((Dim::Px(px), _)) if px >= 0. => LineHeight::Length(px),
        Some((Dim::Percent(share), writer)) if share >= 0. => LineHeight::Length(share * writer),
        _ => LineHeight::Normal,
    }
}

fn spacing(reader: &Reader, property: &str) -> f32 {
    match reader.inherited_length(property) {
        Some(Dim::Px(px)) => px,
        _ => 0.,
    }
}

fn text_align(text: &str) -> TextAlign {
    match text.split_whitespace().next() {
        Some("left" | "-webkit-left" | "-moz-left") => TextAlign::Left,
        Some("right" | "-webkit-right" | "-moz-right") => TextAlign::Right,
        Some("center" | "-webkit-center" | "-moz-center") => TextAlign::Center,
        Some("justify") => TextAlign::Justify,
        Some("end") => TextAlign::End,
        _ => TextAlign::Start,
    }
}

fn text_align_last(text: &str) -> TextAlignLast {
    match text
        .split_whitespace()
        .next()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("left") => TextAlignLast::Left,
        Some("right") => TextAlignLast::Right,
        Some("center") => TextAlignLast::Center,
        Some("justify") => TextAlignLast::Justify,
        Some("start") => TextAlignLast::Start,
        Some("end") => TextAlignLast::End,
        _ => TextAlignLast::Auto,
    }
}

fn text_wrap_style(reader: &Reader) -> TextWrapStyle {
    let raw = reader
        .text("text-wrap-style")
        .or_else(|| reader.text("text-wrap"))
        .unwrap_or("auto");
    for tok in words(raw) {
        if tok.eq_ignore_ascii_case("balance") {
            return TextWrapStyle::Balance;
        }
        if tok.eq_ignore_ascii_case("pretty") {
            return TextWrapStyle::Pretty;
        }
    }
    TextWrapStyle::Auto
}

fn vertical_align(reader: &Reader) -> VerticalAlign {
    let Some(text) = reader.text("vertical-align").map(str::trim) else {
        return VerticalAlign::Baseline;
    };
    match text {
        "sub" => VerticalAlign::Sub,
        "super" => VerticalAlign::Super,
        "text-top" => VerticalAlign::TextTop,
        "text-bottom" => VerticalAlign::TextBottom,
        "middle" => VerticalAlign::Middle,
        "-webkit-baseline-middle" => VerticalAlign::BaselineMiddle,
        "top" => VerticalAlign::Top,
        "bottom" => VerticalAlign::Bottom,
        other => match length_percent(other, &reader.units) {
            Some(Dim::Px(px)) => VerticalAlign::Length(px),
            Some(Dim::Percent(share)) => VerticalAlign::Percent(share),
            _ => VerticalAlign::Baseline,
        },
    }
}

fn parse_text_indent(reader: &Reader) -> (Dim, bool, bool) {
    let Some(raw) = reader.text("text-indent") else {
        return (Dim::Px(0.), false, false);
    };
    let mut hanging = false;
    let mut each_line = false;
    let mut dim_tok: Option<&str> = None;
    for tok in words(raw) {
        if tok.eq_ignore_ascii_case("hanging") {
            hanging = true;
        } else if tok.eq_ignore_ascii_case("each-line") {
            each_line = true;
        } else if dim_tok.is_none() {
            dim_tok = Some(tok);
        }
    }
    let dim = if !hanging && !each_line {
        reader
            .inherited_length("text-indent")
            .unwrap_or(Dim::Px(0.))
    } else {
        dim_tok
            .and_then(|t| length_percent(t, &reader.units))
            .unwrap_or(Dim::Px(0.))
    };
    (dim, hanging, each_line)
}

fn tab_size(reader: &Reader, font: FontKey, size: f32) -> usize {
    let Some(raw) = reader.text("tab-size").map(str::trim) else {
        return 8;
    };
    if let Ok(n) = raw.parse::<f32>()
        && n.is_finite()
        && n >= 0.
    {
        return n.round() as usize;
    }
    if let Some(px) = pixels(raw, &reader.units)
        && px >= 0.
    {
        let space_w = reader.env.measurer.shape(" ", font, size).width.max(1.);
        return (px / space_w).round() as usize;
    }
    8
}

/// Whether text runs right to left: the `direction` the cascade gives it (the user agent's sheet
/// turns a `dir` attribute into one), or, where it has none, the nearest `dir` attribute that
/// says so.
fn is_rtl_of(snapshot: &Snapshot, node: NodeId, style: Option<&Style>) -> bool {
    if let Some(direction) = style.and_then(|s| s.get("direction")).map(|s| s.trim()) {
        return direction.eq_ignore_ascii_case("rtl");
    }
    let mut at = Some(node);
    while let Some(node) = at {
        match snapshot.dom.get(node).and_then(|n| n.attr("dir")) {
            Some("rtl") => return true,
            Some("ltr") => return false,
            _ => {}
        }
        at = snapshot.parent_of(node);
    }
    false
}

/// The language of the nearest ancestor (or the element itself) with a `lang` or `xml:lang`
/// attribute.
pub(crate) fn lang_of(snapshot: &Snapshot, node: NodeId) -> Option<&str> {
    let mut at = Some(node);
    while let Some(id) = at {
        if let Some(found) = snapshot.dom.get(id)
            && let Some(lang) = found
                .attr("lang")
                .or_else(|| found.attr("xml:lang"))
                .filter(|lang| !lang.is_empty())
        {
            return Some(lang);
        }
        at = snapshot.parent_of(id);
    }
    None
}

/// The `text-decoration` of one element: lines, style, colour and thickness, from the shorthand
/// and the longhands (a longhand wins).
fn decorations(reader: &Reader, current: Rgba) -> Vec<TextDecoration> {
    let mut lines: Vec<DecorationKind> = Vec::new();
    let mut style = DecorationStyle::Solid;
    let mut color: Option<Rgba> = None;
    let mut thickness: Option<f32> = None;
    let mut parts: Vec<&str> = Vec::new();
    if let Some(short) = reader.text("text-decoration") {
        parts.extend(words(short));
    }
    if let Some(line) = reader.text("text-decoration-line") {
        // A longhand replaces the lines the shorthand named.
        parts.retain(|word| !is_line_word(word));
        parts.extend(words(line));
    }
    if let Some(value) = reader.text("text-decoration-style") {
        parts.extend(words(value));
    }
    if let Some(value) = reader.text("text-decoration-color") {
        parts.push(value.trim());
    }
    if let Some(value) = reader.text("text-decoration-thickness") {
        parts.push(value.trim());
    }
    for word in parts {
        match word {
            "underline" => lines.push(DecorationKind::Underline),
            "overline" => lines.push(DecorationKind::Overline),
            "line-through" => lines.push(DecorationKind::LineThrough),
            "none" | "blink" | "spelling-error" | "grammar-error" => {}
            "solid" => style = DecorationStyle::Solid,
            "double" => style = DecorationStyle::Double,
            "dotted" => style = DecorationStyle::Dotted,
            "dashed" => style = DecorationStyle::Dashed,
            "wavy" => style = DecorationStyle::Wavy,
            "auto" => thickness = None,
            "from-font" => thickness = Some((reader.units.font_size / 14.).max(1.)),
            other => {
                if let Some(pct) = other.strip_suffix('%').and_then(number) {
                    thickness = Some((pct / 100. * reader.units.font_size).max(0.));
                } else if let Some(px) = pixels(other, &reader.units) {
                    thickness = Some(px);
                } else if let Some(found) = color_with(other, current) {
                    color = Some(found);
                }
            }
        }
    }
    let offset = reader.text("text-underline-offset").and_then(|text| {
        let t = text.trim();
        if let Some(pct) = t.strip_suffix('%').and_then(number) {
            Some(pct / 100. * reader.units.font_size)
        } else {
            pixels(t, &reader.units)
        }
    });
    lines.dedup();
    lines
        .into_iter()
        .map(|kind| TextDecoration {
            kind,
            color: color.unwrap_or(current),
            style,
            thickness,
            offset,
        })
        .collect()
}

fn is_line_word(word: &str) -> bool {
    matches!(
        word,
        "underline" | "overline" | "line-through" | "none" | "blink"
    )
}

const MARGIN_SIDES: [&str; 4] = ["margin-top", "margin-right", "margin-bottom", "margin-left"];
const PADDING_SIDES: [&str; 4] = [
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
];
const BORDER_WIDTH_SIDES: [&str; 4] = [
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
];
const BORDER_STYLE_SIDES: [&str; 4] = [
    "border-top-style",
    "border-right-style",
    "border-bottom-style",
    "border-left-style",
];

/// Whether an inline element has a margin, a border or padding on any side, so that it takes
/// room on a line even with nothing in it.
pub(crate) fn has_edges(snapshot: &Snapshot, node: NodeId) -> bool {
    let Some(style) = snapshot.node_style(node) else {
        return false;
    };
    let units = Units::new(16., 16., snapshot.viewport);
    (0..4).any(|side| {
        let sized = |property: &str| {
            style
                .get(property)
                .and_then(|text| length_percent(text, &units))
                .is_some_and(|dim| dim != Dim::Px(0.) && dim != Dim::Percent(0.))
        };
        let border = border_side_width(
            style.get(BORDER_WIDTH_SIDES[side]).map(String::as_str),
            style.get(BORDER_STYLE_SIDES[side]).map(String::as_str),
            &units,
        );
        border > 0. || sized(MARGIN_SIDES[side]) || sized(PADDING_SIDES[side])
    })
}

/// The margins, borders and paddings of an inline box, top, right, bottom and left.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct Edges {
    pub margin: [Dim; 4],
    pub padding: [Dim; 4],
    pub border: [f32; 4],
}

impl Edges {
    /// Whether all margins, paddings, and border widths are zero.
    pub(crate) fn is_zero(&self) -> bool {
        let zero_dim = |d: Dim| matches!(d, Dim::Px(v) | Dim::Percent(v) if v == 0.);
        self.border == [0.; 4]
            && self.margin.into_iter().all(zero_dim)
            && self.padding.into_iter().all(zero_dim)
    }

    /// Takes away the margin, border and padding of one side (0 top, 1 right, 2 bottom, 3 left).
    pub(crate) fn cut(&mut self, side: usize) {
        self.margin[side] = Dim::Px(0.);
        self.padding[side] = Dim::Px(0.);
        self.border[side] = 0.;
    }
}

/// The margins of an element (an `auto` margin is none on an inline box).
pub(crate) fn margins_of(env: &Env, node: NodeId) -> [Dim; 4] {
    let reader = unit_reader(env, node);
    std::array::from_fn(|side| {
        reader
            .text(MARGIN_SIDES[side])
            .and_then(|text| length_percent(text, &reader.units))
            .unwrap_or(Dim::Px(0.))
    })
}

/// The margins, paddings and border widths of an inline element on a line of `mode`: over it, at
/// its right, under it and at its left. `None` when all are zero.
pub(crate) fn edges_of(env: &Env, node: NodeId, mode: WritingMode) -> Option<Box<Edges>> {
    let reader = unit_reader(env, node);
    let margin = std::array::from_fn(|side| {
        reader
            .text(MARGIN_SIDES[side])
            .and_then(|text| length_percent(text, &reader.units))
            .unwrap_or(Dim::Px(0.))
    });
    let padding = std::array::from_fn(|side| {
        reader
            .text(PADDING_SIDES[side])
            .and_then(|text| length_percent(text, &reader.units))
            .unwrap_or(Dim::Px(0.))
    });
    let border = std::array::from_fn(|side| {
        border_side_width(
            reader.text(BORDER_WIDTH_SIDES[side]),
            reader.text(BORDER_STYLE_SIDES[side]),
            &reader.units,
        )
    });
    let edges = Edges {
        margin: axes::line_sides(mode, margin),
        padding: axes::line_sides(mode, padding),
        border: axes::line_sides(mode, border),
    };
    (!edges.is_zero()).then(|| Box::new(edges))
}

/// What an inline element paints of its own box: a plain background colour, a border and rounded
/// corners; `None` when it has none of them.
pub(crate) fn span_paint(env: &Env, node: NodeId) -> Option<Arc<SpanPaint>> {
    let reader = unit_reader(env, node);
    let color = reader
        .text("color")
        .and_then(|text| color_with(text, [0., 0., 0., 1.]))
        .unwrap_or([0., 0., 0., 1.]);
    let (background, border, radii, outline) =
        Paint::read_span(reader.style, &reader.units, color)?;
    let clone_decoration = reader
        .text("box-decoration-break")
        .or_else(|| reader.text("-webkit-box-decoration-break"))
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("clone"));
    Some(Arc::new(SpanPaint {
        background,
        border,
        radii,
        clone_decoration,
        outline,
    }))
}

/// The decorations an element's own `text-decoration` draws.
pub(crate) fn decorations_of(env: &Env, node: NodeId) -> Vec<TextDecoration> {
    let Some(style) = env.snapshot.node_style(node) else {
        return Vec::new();
    };
    if style.get("text-decoration").is_none() && style.get("text-decoration-line").is_none() {
        return Vec::new();
    }
    let reader = unit_reader(env, node);
    let color = reader
        .text("color")
        .and_then(|text| color_with(text, [0., 0., 0., 1.]))
        .unwrap_or([0., 0., 0., 1.]);
    decorations(&reader, color)
}

/// A reader of `node`'s style for the properties that take only units.
fn unit_reader<'a>(env: &'a Env<'a>, node: NodeId) -> Reader<'a> {
    let style = env.snapshot.node_style(node);
    let size = font_size_from(env, style);
    Reader {
        env,
        node,
        style,
        units: Units::new(size, env.root_font_size, env.snapshot.viewport),
    }
}
