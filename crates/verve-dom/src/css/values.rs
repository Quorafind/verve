//! Property values: shorthands opened up, `var()`, the initial values, the user agent's sheet.

use super::calc::{length, length_calc};
use super::cascade::Style;
use super::media::Environment;
use super::shorthand::{expansion, pending};
use super::syntax::{decimal, matching_parenthesis, split_outside};

/// The properties a child takes from its parent unless something says otherwise.
#[cfg(test)]
const INHERITED: &[&str] = &[
    "color",
    "font",
    "font-family",
    "font-size",
    "font-style",
    "font-variant",
    "font-weight",
    "font-stretch",
    "font-width",
    "font-size-adjust",
    "font-optical-sizing",
    "font-kerning",
    "font-palette",
    "font-language-override",
    "font-variant-ligatures",
    "font-variant-caps",
    "font-variant-numeric",
    "font-variant-east-asian",
    "font-variant-position",
    "font-variant-emoji",
    "font-variant-alternates",
    "font-synthesis",
    "font-synthesis-weight",
    "font-synthesis-style",
    "font-synthesis-small-caps",
    "font-synthesis-position",
    "font-feature-settings",
    "font-variation-settings",
    "line-height",
    "letter-spacing",
    "word-spacing",
    "text-align",
    "text-align-last",
    "text-indent",
    "text-justify",
    "text-transform",
    "text-shadow",
    "text-rendering",
    "text-wrap",
    "text-wrap-mode",
    "text-wrap-style",
    "text-autospace",
    "text-spacing",
    "text-spacing-trim",
    "hanging-punctuation",
    "white-space",
    "white-space-collapse",
    "white-space-trim",
    "word-break",
    "overflow-wrap",
    "line-break",
    "hyphens",
    "hyphenate-character",
    "hyphenate-limit-chars",
    "hyphenate-limit-lines",
    "tab-size",
    "interpolate-size",
    "direction",
    "writing-mode",
    "visibility",
    "cursor",
    "caret-color",
    "accent-color",
    "list-style",
    "list-style-type",
    "list-style-position",
    "list-style-image",
    "quotes",
    "pointer-events",
    "border-collapse",
    "border-spacing",
    "empty-cells",
    "caption-side",
    "color-scheme",
    "-webkit-font-smoothing",
    "-moz-osx-font-smoothing",
    "user-select",
    // SVG's painting properties are inherited, from an HTML ancestor too: Electron 39.8.10 paints
    // a `<rect>` red under `.btn { fill: red }` on a `<div>`, and `getComputedStyle(rect).fill`
    // is `rgb(255, 0, 0)`.
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-width",
    "stroke-opacity",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-miterlimit",
    "stroke-dasharray",
    "stroke-dashoffset",
    "clip-rule",
    "paint-order",
    "shape-rendering",
    "text-anchor",
    "marker-start",
    "marker-mid",
    "marker-end",
];

/// Whether `property` is a non-custom CSS inherited property (first-byte dispatched for O(1)
/// rejection of hot non-inherited properties like `display`, `margin-*`, `padding-*`, `flex-*`,
/// `grid-*`, `background-*`, `width`, `height`).
#[inline]
pub(crate) fn is_plain_inherited(property: &str) -> bool {
    let bytes = property.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    match first {
        b'a' => property == "accent-color",
        b'b' => matches!(property, "border-collapse" | "border-spacing"),
        b'c' => matches!(
            property,
            "color" | "cursor" | "caret-color" | "caption-side" | "color-scheme" | "clip-rule"
        ),
        b'd' => property == "direction",
        b'e' => property == "empty-cells",
        b'f' => {
            if property.starts_with("font") {
                matches!(
                    property,
                    "font"
                        | "font-family"
                        | "font-size"
                        | "font-style"
                        | "font-variant"
                        | "font-weight"
                        | "font-stretch"
                        | "font-width"
                        | "font-size-adjust"
                        | "font-optical-sizing"
                        | "font-kerning"
                        | "font-palette"
                        | "font-language-override"
                        | "font-variant-ligatures"
                        | "font-variant-caps"
                        | "font-variant-numeric"
                        | "font-variant-east-asian"
                        | "font-variant-position"
                        | "font-variant-emoji"
                        | "font-variant-alternates"
                        | "font-synthesis"
                        | "font-synthesis-weight"
                        | "font-synthesis-style"
                        | "font-synthesis-small-caps"
                        | "font-synthesis-position"
                        | "font-feature-settings"
                        | "font-variation-settings"
                )
            } else {
                matches!(property, "fill" | "fill-opacity" | "fill-rule")
            }
        }
        b'h' => matches!(
            property,
            "hyphens"
                | "hanging-punctuation"
                | "hyphenate-character"
                | "hyphenate-limit-chars"
                | "hyphenate-limit-lines"
        ),
        b'i' => property == "interpolate-size",
        b'l' => matches!(
            property,
            "line-height"
                | "letter-spacing"
                | "line-break"
                | "list-style"
                | "list-style-type"
                | "list-style-position"
                | "list-style-image"
        ),
        b'm' => matches!(property, "marker-start" | "marker-mid" | "marker-end"),
        b'o' => property == "overflow-wrap",
        b'p' => matches!(property, "pointer-events" | "paint-order"),
        b'q' => property == "quotes",
        b's' => {
            if property.starts_with("stroke") {
                matches!(
                    property,
                    "stroke"
                        | "stroke-width"
                        | "stroke-opacity"
                        | "stroke-linecap"
                        | "stroke-linejoin"
                        | "stroke-miterlimit"
                        | "stroke-dasharray"
                        | "stroke-dashoffset"
                )
            } else {
                property == "shape-rendering"
            }
        }
        b't' => {
            if property.starts_with("text-") {
                matches!(
                    property,
                    "text-align"
                        | "text-align-last"
                        | "text-indent"
                        | "text-justify"
                        | "text-transform"
                        | "text-shadow"
                        | "text-rendering"
                        | "text-wrap"
                        | "text-wrap-mode"
                        | "text-wrap-style"
                        | "text-autospace"
                        | "text-spacing"
                        | "text-spacing-trim"
                        | "text-anchor"
                )
            } else {
                property == "tab-size"
            }
        }
        b'u' => property == "user-select",
        b'v' => property == "visibility",
        b'w' => matches!(
            property,
            "white-space"
                | "white-space-collapse"
                | "white-space-trim"
                | "word-spacing"
                | "word-break"
                | "writing-mode"
        ),
        b'-' => matches!(
            property,
            "-webkit-font-smoothing" | "-moz-osx-font-smoothing"
        ),
        _ => false,
    }
}

/// Whether `property` is inherited.
#[inline]
pub fn is_inherited(property: &str) -> bool {
    property.starts_with("--") || is_plain_inherited(property)
}

/// What the `font` shorthand sets.
/// The `font` shorthand opened into its longhands: `[style] [variant] [weight] [stretch]
/// size[/line-height] family`, every longhand it leaves out reset to `normal`. A system font
/// (`caption`, `menu`…) or a value with no size answers `None`, and the shorthand is left as
/// written.
pub(crate) fn font_longhands(value: &str) -> Option<Vec<(&'static str, String)>> {
    let trimmed = value.trim();
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "caption" | "icon" | "menu" | "message-box" | "small-caption" | "status-bar"
    ) {
        return Some(vec![
            ("font-style", "normal".to_owned()),
            ("font-variant", "normal".to_owned()),
            ("font-variant-caps", "normal".to_owned()),
            ("font-weight", "400".to_owned()),
            ("font-stretch", "100%".to_owned()),
            ("font-size", "16px".to_owned()),
            ("line-height", "normal".to_owned()),
            ("font-family", "sans-serif".to_owned()),
        ]);
    }
    let mut style = "normal".to_owned();
    let mut variant = "normal".to_owned();
    let mut weight = "normal".to_owned();
    let mut stretch = "normal".to_owned();
    let words = split_outside(trimmed, ' ');
    let mut words = words
        .iter()
        .map(|w| w.trim())
        .filter(|w| !w.is_empty())
        .peekable();
    while let Some(word) = words.next() {
        match word {
            "normal" => {}
            "italic" => style = word.to_owned(),
            "oblique" => {
                if let Some(&next) = words.peek()
                    && super::transform::parse_angle_rad(next).is_some()
                {
                    let angle = words.next().unwrap_or_default();
                    style = format!("oblique {angle}");
                } else {
                    style = word.to_owned();
                }
            }
            "small-caps" => variant = word.to_owned(),
            "bold" | "bolder" | "lighter" => weight = word.to_owned(),
            "condensed" | "expanded" | "semi-condensed" | "semi-expanded" | "extra-condensed"
            | "extra-expanded" | "ultra-condensed" | "ultra-expanded" => stretch = word.to_owned(),
            w if w.parse::<f32>().is_ok_and(|n| (1. ..=1000.).contains(&n)) => {
                weight = w.to_owned()
            }
            size => {
                let (size, line_height) = match size.split_once('/') {
                    Some((size, line)) if !line.is_empty() => (size.to_owned(), line.to_owned()),
                    Some((size, _)) => {
                        let line = words.next()?.to_owned();
                        (size.to_owned(), line)
                    }
                    None if words.peek() == Some(&"/") => {
                        words.next();
                        let line = words.next()?.to_owned();
                        (size.to_owned(), line)
                    }
                    None if words.peek().is_some_and(|w| w.starts_with('/')) => {
                        let rest = words.next()?.trim_start_matches('/').to_owned();
                        (size.to_owned(), rest)
                    }
                    None => (size.to_owned(), "normal".to_owned()),
                };
                if size.is_empty() {
                    return None;
                }
                let family: Vec<&str> = words.collect();
                if family.is_empty() {
                    return None;
                }
                return Some(vec![
                    ("font-style", style),
                    ("font-variant", variant.clone()),
                    ("font-variant-caps", variant),
                    ("font-weight", weight),
                    ("font-stretch", stretch),
                    ("font-size", size),
                    ("line-height", line_height),
                    ("font-family", family.join(" ")),
                ]);
            }
        }
    }
    None
}

/// What `1rem` is on a page that does not say otherwise: the initial `font-size`.
pub(crate) const ROOT_FONT_SIZE: f32 = 16.;

/// A font size in pixels, against the parent's: lengths, percentages, `em`, `rem`, and the
/// keywords.
pub(crate) fn font_size_px(value: &str, parent: f32) -> Option<f32> {
    let value = value.trim();
    let keyword = match value {
        "xx-small" => Some(9.),
        "x-small" => Some(10.),
        "small" => Some(13.),
        "medium" => Some(16.),
        "large" => Some(18.),
        "x-large" => Some(24.),
        "xx-large" => Some(32.),
        "xxx-large" => Some(48.),
        "smaller" => Some(parent / 1.2),
        "larger" => Some(parent * 1.2),
        _ => None,
    };
    if keyword.is_some() {
        return keyword;
    }
    if let Some(percent) = value.strip_suffix('%') {
        return percent
            .trim()
            .parse::<f32>()
            .ok()
            .map(|p| p / 100. * parent);
    }
    if value.ends_with("px") && !value.contains('(') {
        return None;
    }
    length(value, parent)
}

/// The units a computed length leaves as pixels: everything but `px` itself.
const RELATIVE_UNITS: [&str; 9] = ["em", "ex", "ch", "rem", "pt", "pc", "in", "cm", "mm"];

/// Whether `word` is a number with one of the [`RELATIVE_UNITS`].
fn is_relative_length(word: &str) -> bool {
    let unit = word.trim_start_matches(|c: char| c.is_ascii_digit() || "+-.".contains(c));
    word.len() > unit.len() && RELATIVE_UNITS.contains(&unit.to_ascii_lowercase().as_str())
}

/// `word` (a length in one of the [`RELATIVE_UNITS`]) as pixels, against `font_size` and `root`.
fn absolute_length(word: &str, font_size: f32, root: f32) -> Option<String> {
    let length = length_calc(word, font_size, root, &Environment::default())?;
    (length.percent == 0.).then(|| format_px(length.px))
}

/// The properties a child inherits as the length they come to, not as the text that was written:
/// a `line-height: 2em` is 20px for a box of 10px and for the 20px box inside it alike.
const INHERITED_LENGTHS: [&str; 4] = [
    "line-height",
    "letter-spacing",
    "word-spacing",
    "text-indent",
];

/// Computes the inherited lengths of `style` that are written in `em`, `rem`, `pt`… (and a
/// `line-height` that is a percentage) to pixels, against the element's own font size, so that
/// what inherits them inherits the pixels. A unitless `line-height` stays a number, which is
/// inherited as one.
pub(super) fn absolutize_inherited_lengths(
    style: &mut Style,
    inherited: &Style,
    font_size: f32,
    root: f32,
) {
    if style.shares_inherited_with(inherited) {
        return;
    }
    for property in INHERITED_LENGTHS {
        let computed = {
            let Some(value) = style.get(property) else {
                continue;
            };
            let text = value.trim();
            if text.contains('(') {
                continue;
            }
            if is_relative_length(text) {
                absolute_length(text, font_size, root)
            } else if property == "line-height" {
                text.strip_suffix('%')
                    .and_then(|percent| percent.trim().parse::<f32>().ok())
                    .map(|percent| format_px(percent / 100. * font_size))
            } else {
                None
            }
        };
        if let Some(computed) = computed {
            style.insert(property.to_owned(), computed);
        }
    }
}

/// Resolves one property's lengths into pixels as `getComputedStyle` returns them (`1em`, `0 2em`,
/// `1.5em solid`, unitless `line-height`, `font` shorthand size, bare `0` on length properties).
/// Returns [`std::borrow::Cow::Borrowed`] with zero allocations when `value` needs no rewriting.
pub(crate) fn computed_length_value<'a>(
    name: &str,
    value: &'a str,
    font_size: f32,
    root: impl FnOnce() -> f32,
) -> std::borrow::Cow<'a, str> {
    use std::borrow::Cow;

    if name.starts_with("--") || name == "font-size" {
        return Cow::Borrowed(value);
    }
    if super::serialize::is_time_property(name) {
        return Cow::Owned(super::serialize::times_in_seconds(value));
    }
    if name == "font" {
        if let Some(longhands) = font_longhands(value) {
            let mut root = Some(root);
            let mut style_v = None;
            let mut variant_v = None;
            let mut weight_v = None;
            let mut stretch_v = None;
            let mut line_h = None;
            let mut family_v = None;
            for (n, v) in longhands {
                match n {
                    "font-style" if !v.eq_ignore_ascii_case("normal") => style_v = Some(v),
                    "font-variant" if !v.eq_ignore_ascii_case("normal") => variant_v = Some(v),
                    "font-weight" => {
                        let w = match v.to_ascii_lowercase().as_str() {
                            "normal" | "400" => None,
                            _ => Some(v),
                        };
                        weight_v = w;
                    }
                    "font-stretch" if !v.eq_ignore_ascii_case("normal") && v.trim() != "100%" => {
                        stretch_v = Some(v);
                    }
                    "line-height" if !v.eq_ignore_ascii_case("normal") => {
                        let lh = if let Ok(factor) = v.trim().parse::<f32>()
                            && factor.is_finite()
                        {
                            format_px(factor * font_size)
                        } else if let Some(pct) = v
                            .trim()
                            .strip_suffix('%')
                            .and_then(|p| p.trim().parse::<f32>().ok())
                        {
                            format_px(pct / 100. * font_size)
                        } else if v.contains('(') {
                            let r = root.take().map_or(font_size, |f| f());
                            let metrics = super::calc::Metrics::from_fonts(font_size, r);
                            super::calc::math_text_with_metrics(
                                &v,
                                metrics,
                                &Environment::default(),
                            )
                            .unwrap_or(v)
                        } else if is_relative_length(v.trim()) {
                            let r = root.take().map_or(font_size, |f| f());
                            absolute_length(v.trim(), font_size, r).unwrap_or(v)
                        } else if v.trim() == "0" {
                            "0px".to_owned()
                        } else {
                            v
                        };
                        line_h = Some(lh);
                    }
                    "font-family" => family_v = Some(v),
                    _ => {}
                }
            }
            if let Some(family) = family_v {
                let mut out: Vec<String> = [style_v, variant_v, weight_v, stretch_v]
                    .into_iter()
                    .flatten()
                    .collect();
                out.push(format_px(font_size));
                if let Some(lh) = line_h {
                    out.push("/".to_owned());
                    out.push(lh);
                }
                out.push(family);
                return Cow::Owned(out.join(" "));
            }
        }
        return Cow::Borrowed(value);
    }
    if value.contains(['(', '"', '\'']) {
        // A grid's tracks and names are resolved with its layout.
        if name.starts_with("grid") || !value.contains('(') {
            return Cow::Borrowed(value);
        }
        return pixels_within(value, font_size, root).map_or(Cow::Borrowed(value), Cow::Owned);
    }
    if name == "line-height"
        && let Ok(number) = value.trim().parse::<f32>()
    {
        return Cow::Owned(format_px(number * font_size));
    }
    let zero = |word: &str| word.trim_end_matches(',') == "0";
    let mut current: Cow<'a, str> = if takes_lengths(name) && value.split_whitespace().any(zero) {
        let words: Vec<String> = value
            .split_whitespace()
            .map(|word| {
                if zero(word) {
                    format!("0px{}", &word[1..])
                } else {
                    word.to_owned()
                }
            })
            .collect();
        Cow::Owned(words.join(" "))
    } else {
        Cow::Borrowed(value)
    };
    let relative = |word: &str| is_relative_length(word.trim_end_matches(','));
    if !current.split_whitespace().any(relative) {
        return current;
    }
    let mut root = Some(root);
    let mut root_size = None;
    let words: Vec<String> = current
        .split_whitespace()
        .map(|word| {
            if !relative(word) {
                return word.to_owned();
            }
            let bare = word.trim_end_matches(',');
            let root = *root_size.get_or_insert_with(|| root.take().map_or(font_size, |f| f()));
            absolute_length(bare, font_size, root).map_or_else(
                || word.to_owned(),
                |px| format!("{px}{}", &word[bare.len()..]),
            )
        })
        .collect();
    current = Cow::Owned(words.join(" "));
    current
}

/// `value` with the lengths in its functions in pixels (`circle(2em)` is `circle(32px)`), its
/// strings and addresses left alone; `None` when none needs it.
fn pixels_within(value: &str, font_size: f32, root: impl FnOnce() -> f32) -> Option<String> {
    let mut root = Some(root);
    let mut root_size = None;
    let mut out = String::with_capacity(value.len());
    let mut changed = false;
    let mut rest = value;
    while let Some(c) = rest.chars().next() {
        let word = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ',' | '/' | '"' | '\''))
            .unwrap_or(rest.len());
        let end = if matches!(c, '"' | '\'') {
            rest[1..].find(c).map_or(rest.len(), |at| at + 2)
        } else if rest[word..].starts_with('(') && rest[..word].eq_ignore_ascii_case("url") {
            matching_parenthesis(rest, word).map_or(rest.len(), |at| at + 1)
        } else {
            word.max(c.len_utf8())
        };
        let (text, after) = rest.split_at(end);
        rest = after;
        if is_relative_length(text) {
            let root = *root_size.get_or_insert_with(|| root.take().map_or(font_size, |f| f()));
            if let Some(px) = absolute_length(text, font_size, root) {
                out.push_str(&px);
                changed = true;
                continue;
            }
        }
        out.push_str(text);
    }
    changed.then_some(out)
}

pub(super) fn format_px(px: f32) -> String {
    format!("{}px", decimal(px))
}

/// Whether the longhand `name` holds lengths, so that a bare `0` in it is `0px` when read.
fn takes_lengths(name: &str) -> bool {
    matches!(
        name,
        "top"
            | "right"
            | "bottom"
            | "left"
            | "width"
            | "height"
            | "min-width"
            | "min-height"
            | "max-width"
            | "max-height"
            | "gap"
            | "row-gap"
            | "column-gap"
            | "column-width"
            | "column-rule-width"
            | "outline-width"
            | "outline-offset"
            | "letter-spacing"
            | "word-spacing"
            | "text-indent"
            | "flex-basis"
            | "background-position"
            | "background-position-x"
            | "background-position-y"
            | "border-spacing"
            | "vertical-align"
            | "contain-intrinsic-width"
            | "contain-intrinsic-height"
            | "contain-intrinsic-size"
            | "contain-intrinsic-inline-size"
            | "contain-intrinsic-block-size"
            | "box-shadow"
            | "text-shadow"
    ) || name.starts_with("margin-")
        || name.starts_with("padding-")
        || name.starts_with("inset-")
        || name.starts_with("scroll-margin")
        || name.starts_with("scroll-padding")
        || (name.starts_with("border-") && (name.ends_with("-width") || name.ends_with("-radius")))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CssKeyword {
    Inherit,
    Initial,
    Unset,
    Revert,
    RevertLayer,
}

impl CssKeyword {
    pub(super) fn text(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Initial => "initial",
            Self::Unset => "unset",
            Self::Revert => "revert",
            Self::RevertLayer => "revert-layer",
        }
    }
}

pub(super) fn css_keyword(value: &str) -> Option<CssKeyword> {
    let trimmed = value.trim();
    if trimmed.len() < 5 || trimmed.len() > 12 {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("inherit") {
        Some(CssKeyword::Inherit)
    } else if trimmed.eq_ignore_ascii_case("initial") {
        Some(CssKeyword::Initial)
    } else if trimmed.eq_ignore_ascii_case("unset") {
        Some(CssKeyword::Unset)
    } else if trimmed.eq_ignore_ascii_case("revert") {
        Some(CssKeyword::Revert)
    } else if trimmed.eq_ignore_ascii_case("revert-layer") {
        Some(CssKeyword::RevertLayer)
    } else {
        None
    }
}

/// Writes a declaration, opening up the shorthands this engine reads as their longhands, and
/// the keywords every property takes.
/// Makes `key` its initial value, which a style that says nothing of it has: except for the
/// properties whose value then is what the user agent gives the element.
fn forget(style: &mut Style, key: &str) {
    match key {
        "display" => style.insert(key.to_owned(), "inline".to_owned()),
        "unicode-bidi" => style.insert(key.to_owned(), "normal".to_owned()),
        _ => style.remove(key),
    };
}

pub(super) fn set_declared(style: &mut Style, key: &str, value: &str, inherited: &Style) {
    let key = super::aliases::unaliased(key);
    if let Some(axis) = key.strip_prefix("background-position-") {
        set_position_axis(style, key, axis, value, inherited);
        return;
    }
    // A longhand declared after a shorthand with a `var()` in it is not for that shorthand to
    // set again when the `var()` is read.
    if style.contains_key(super::shorthand::VARIED) {
        style.remove(&pending(key));
    }
    if let Some(keyword) = css_keyword(value) {
        if expansion(key).is_some() {
            // A keyword on a shorthand is the keyword on each of its longhands.
            for longhand in super::shorthand::longhands(key) {
                if longhand != key {
                    set_declared(style, &longhand, value, inherited);
                }
            }
        }
        match keyword {
            CssKeyword::Inherit => {
                if !is_inherited(key) {
                    style.mark_explicit_inherit(key);
                }
                match inherited.get(key) {
                    Some(parent) => style.insert(key.to_owned(), parent.clone()),
                    None => style.remove(key),
                };
            }
            CssKeyword::Initial | CssKeyword::Revert | CssKeyword::RevertLayer => {
                style.clear_explicit_inherit(key);
                forget(style, key);
            }
            CssKeyword::Unset => {
                style.clear_explicit_inherit(key);
                if is_inherited(key) {
                    match inherited.get(key) {
                        Some(parent) => style.insert(key.to_owned(), parent.clone()),
                        None => style.remove(key),
                    };
                } else {
                    forget(style, key);
                }
            }
        }
        return;
    }
    match expansion(key) {
        Some(expand) => {
            if style.has_explicit_inherits() {
                for longhand in super::shorthand::longhands(key) {
                    style.clear_explicit_inherit(&longhand);
                }
            }
            expand(style, key, value);
            // The longhands it marked are its own to set once the `var()` is read: a shorthand
            // declared before it that marked them too (`border` before `border-left`) is not.
            if value.contains("var(") {
                for longhand in super::shorthand::longhands(key) {
                    if let Some(owner) = style.get_mut(&pending(&longhand))
                        && owner.is_empty()
                    {
                        key.clone_into(owner);
                    }
                }
            }
        }
        None => {
            style.clear_explicit_inherit(key);
            if key.starts_with("animation")
                || key.starts_with("transition")
                || key.starts_with("background")
                || key.starts_with("mask")
            {
                style.remove(&pending(key));
            }
            if key == "background-position" {
                forget_position_axes(style);
            }
            style.insert(key.to_owned(), value.to_owned());
        }
    }
}

/// `background-position` is set whole: an axis declared before it says nothing any more.
pub(super) fn forget_position_axes(style: &mut Style) {
    for axis in ["background-position-x", "background-position-y"] {
        if style.contains_key(axis) {
            style.remove(axis);
        }
    }
}

/// `background-position-x` or `-y`: the axis's own place in each layer of
/// `background-position`, which is what is drawn by, and the other axis as it was.
fn set_position_axis(style: &mut Style, key: &str, axis: &str, value: &str, inherited: &Style) {
    const WHOLE: &str = "background-position";
    let axes = |style: &Style| super::layers::axes(value_or_initial(style, WHOLE, None));
    let of = |(x, y): (String, String)| if axis == "x" { x } else { y };
    let value = match css_keyword(value) {
        Some(CssKeyword::Inherit) => of(axes(inherited)),
        Some(_) => "0%".to_owned(),
        None => value.to_owned(),
    };
    let (x, y) = axes(style);
    let whole = if axis == "x" {
        super::layers::position_of_axes(&value, &y)
    } else {
        super::layers::position_of_axes(&x, &value)
    };
    style.clear_explicit_inherit(WHOLE);
    style.insert(WHOLE.to_owned(), whole);
    style.insert(key.to_owned(), value);
}

/// `property` of `style`, or its initial value for an element of `tag` when nothing set it.
pub(crate) fn value_or_initial<'a>(style: &'a Style, property: &str, tag: Option<&str>) -> &'a str {
    let declared = style.get(property).map(String::as_str);
    declared
        .or_else(|| initial_value(property, tag))
        .unwrap_or("")
}

/// How wide a `medium` line is.
pub(crate) const MEDIUM: &str = "3px";

/// How wide an outline or a column's rule is until something says: `medium` when it has a style
/// to be drawn in, and nothing without one. `None` for any other property.
pub(crate) fn unset_line_width<'a>(
    property: &str,
    style: impl Fn(&str) -> Option<&'a str>,
) -> Option<&'static str> {
    let line = match property {
        "outline-width" => "outline-style",
        "column-rule-width" => "column-rule-style",
        _ => return None,
    };
    let drawn = style(line).is_some_and(|s| !matches!(s, "none" | "hidden"));
    Some(if drawn { MEDIUM } else { "0px" })
}

/// The colours that are the text's own until something sets them.
pub(crate) fn starts_at_current_color(property: &str) -> bool {
    matches!(
        property,
        "border-top-color"
            | "border-right-color"
            | "border-bottom-color"
            | "border-left-color"
            | "column-rule-color"
            | "outline-color"
            | "text-decoration-color"
    )
}

/// What a property is when nothing set it, as `getComputedStyle` answers it.
pub fn initial_value(property: &str, tag: Option<&str>) -> Option<&'static str> {
    Some(match property {
        "display" => match tag {
            Some(tag) if BLOCK_TAGS.contains(&tag) => "block",
            Some("li") => "list-item",
            Some("table") => "table",
            Some("tr") => "table-row",
            Some("td" | "th") => "table-cell",
            Some("slot") => "contents",
            Some("thead") => "table-header-group",
            Some("tbody") => "table-row-group",
            Some("tfoot") => "table-footer-group",
            Some("head" | "script" | "style" | "template" | "title" | "meta" | "link") => "none",
            _ => "inline",
        },
        "position" => "static",
        "visibility" => "visible",
        "opacity" => "1",
        "color" => "rgb(0, 0, 0)",
        "background-color" => "rgba(0, 0, 0, 0)",
        "background-image" => "none",
        "background-size" => "auto",
        "background-position" => "0% 0%",
        "background-repeat" => "repeat",
        "background-origin" => "padding-box",
        "background-clip" => "border-box",
        "background-attachment" => "scroll",
        "mask-image" => "none",
        "mask-size" => "auto",
        "mask-position" => "0% 0%",
        "mask-repeat" => "repeat",
        "mask-origin" | "mask-clip" => "border-box",
        "mask-composite" => "add",
        "mask-mode" => "match-source",
        "mask-type" => "luminance",
        "font-size" => "16px",
        "font-weight" => "400",
        "font-style" => "normal",
        "line-height" => "normal",
        "overflow" | "overflow-x" | "overflow-y" => "visible",
        "float" | "app-region" => "none",
        "z-index" | "width" | "height" | "top" | "left" | "right" | "bottom" => "auto",
        "box-sizing" => "content-box",
        "pointer-events" | "cursor" => "auto",
        "white-space" => "normal",
        "text-align" => "start",
        "direction" => "ltr",
        "transform" | "translate" | "rotate" | "scale" | "filter" | "backdrop-filter"
        | "box-shadow" | "text-shadow" | "max-width" | "max-height" | "border-style"
        | "max-inline-size" | "max-block-size" | "clip-path" | "perspective" | "stroke" => "none",
        "min-width" | "min-height" | "min-inline-size" | "min-block-size" => "auto",
        "background-position-x" | "background-position-y" => "0%",
        "object-position" | "transform-origin" => "50% 50%",
        "fill" => "rgb(0, 0, 0)",
        "stroke-width" => "1px",
        "fill-opacity" | "stroke-opacity" | "stop-opacity" | "flood-opacity" => "1",
        "outline-offset" | "stroke-dashoffset" => "0px",
        _ if property.starts_with("border-") && property.ends_with("-style") => "none",
        _ if property.starts_with("border-") && property.ends_with("-radius") => "0px",
        "margin-top"
        | "margin-right"
        | "margin-bottom"
        | "margin-left"
        | "padding-top"
        | "padding-right"
        | "padding-bottom"
        | "padding-left"
        | "border-top-width"
        | "border-right-width"
        | "border-bottom-width"
        | "border-left-width" => "0px",
        "flex-direction" => "row",
        "flex-wrap" => "nowrap",
        "flex-grow" => "0",
        "flex-shrink" => "1",
        "flex-basis" => "auto",
        "order" => "0",
        "align-self" | "justify-self" => "auto",
        "align-items" | "justify-items" | "align-content" | "justify-content" => "normal",
        "gap" | "row-gap" | "column-gap" => "normal",
        "grid-template-columns" | "grid-template-rows" | "grid-template-areas" => "none",
        "grid-auto-flow" => "row",
        "grid-auto-columns" | "grid-auto-rows" | "grid-column-start" | "grid-column-end"
        | "grid-row-start" | "grid-row-end" => "auto",
        "aspect-ratio" => "auto",
        "border-collapse" => "separate",
        "border-spacing" => "0px 0px",
        "table-layout" => "auto",
        "caption-side" => "top",
        "empty-cells" => "show",
        "writing-mode" => "horizontal-tb",
        "unicode-bidi" => match tag {
            Some(tag) if ISOLATED_TAGS.contains(&tag) => "isolate",
            _ => "normal",
        },
        "text-orientation" => "mixed",
        "object-fit" => "fill",
        "mix-blend-mode" | "background-blend-mode" => "normal",
        "isolation" => "auto",
        "contain" | "container-name" | "shape-outside" | "margin-trim" => "none",
        "container-type" => "normal",
        "shape-margin" => "0px",
        "perspective-origin" => "50% 50%",
        "backface-visibility" => "visible",
        "transform-style" => "flat",
        "transform-box" => "view-box",
        "text-decoration-line" => "none",
        "text-decoration-style" => "solid",
        "text-decoration-thickness" | "text-underline-offset" => "auto",
        "text-transform"
        | "text-group-align"
        | "clear"
        | "resize"
        | "list-style-image"
        | "column-span"
        | "column-rule-style"
        | "outline-style"
        | "border-image-source"
        | "counter-reset"
        | "counter-increment"
        | "counter-set" => "none",
        "text-indent" | "column-rule-width" | "outline-width" => "0px",
        "text-overflow" => "clip",
        "text-wrap" | "text-wrap-mode" => "wrap",
        "text-wrap-style" | "text-align-last" => "auto",
        "white-space-collapse" => "collapse",
        "letter-spacing"
        | "word-spacing"
        | "word-break"
        | "overflow-wrap"
        | "content"
        | "color-scheme"
        | "font-variant"
        | "font-variant-ligatures"
        | "font-variant-caps"
        | "font-variant-numeric"
        | "font-variant-east-asian"
        | "font-variant-position"
        | "font-variant-emoji"
        | "font-variant-alternates"
        | "font-palette"
        | "font-language-override"
        | "font-feature-settings"
        | "font-variation-settings"
        | "text-autospace"
        | "text-spacing"
        | "text-spacing-trim"
        | "transition-behavior"
        | "animation-range"
        | "animation-range-start"
        | "animation-range-end" => "normal",
        "font-stretch" | "font-width" => "100%",
        "font-size-adjust"
        | "contain-intrinsic-width"
        | "contain-intrinsic-height"
        | "contain-intrinsic-inline-size"
        | "contain-intrinsic-block-size"
        | "contain-intrinsic-size"
        | "hanging-punctuation"
        | "white-space-trim"
        | "overlay"
        | "view-transition-name" => "none",
        "font-synthesis" => "weight style small-caps position",
        "font-synthesis-weight"
        | "font-synthesis-style"
        | "font-synthesis-small-caps"
        | "font-synthesis-position"
        | "font-optical-sizing"
        | "text-justify"
        | "hyphenate-character"
        | "hyphenate-limit-chars"
        | "line-break"
        | "wrap-inside"
        | "animation-timeline" => "auto",
        "hyphenate-limit-lines" => "no-limit",
        "interpolate-size" => "numeric-only",
        "hyphens" => "manual",
        "tab-size" => "8",
        "vertical-align" => "baseline",
        "box-decoration-break" => "slice",
        "list-style-type" => "disc",
        "list-style-position" => "outside",
        "column-count"
        | "column-width"
        | "break-inside"
        | "break-before"
        | "break-after"
        | "user-select"
        | "will-change"
        | "scroll-behavior"
        | "overscroll-behavior"
        | "overscroll-behavior-x"
        | "overscroll-behavior-y"
        | "overflow-anchor"
        | "touch-action"
        | "accent-color"
        | "caret-color"
        | "font-kerning"
        | "image-rendering" => "auto",
        "clip" | "scrollbar-color" | "scrollbar-gutter" | "scrollbar-width" => "auto",
        "clip-rule" | "fill-rule" => "nonzero",
        "scroll-snap-align" | "scroll-snap-type" | "scroll-timeline" | "view-timeline" => "none",
        "content-visibility" => "visible",
        "column-fill" => "balance",
        "appearance" => "none",
        "border-image-slice" => "100%",
        "border-image-width" => "1",
        "border-image-outset" => "0",
        "border-image-repeat" => "stretch",
        "transition-property" => "all",
        "transition-timing-function" | "animation-timing-function" => "ease",
        "transition-duration" | "animation-duration" | "transition-delay" | "animation-delay" => {
            "0s"
        }
        "animation-name" | "animation-fill-mode" => "none",
        "animation-iteration-count" => "1",
        "animation-direction" => "normal",
        "animation-play-state" => "running",
        "animation-composition" => "replace",
        "font-family" => "sans-serif",
        "widows" | "orphans" => "2",
        "quotes" => "auto",
        "scroll-margin-top"
        | "scroll-margin-right"
        | "scroll-margin-bottom"
        | "scroll-margin-left" => "0px",
        "scroll-padding-top"
        | "scroll-padding-right"
        | "scroll-padding-bottom"
        | "scroll-padding-left" => "auto",
        _ => return None,
    })
}

/// The elements whose text is laid out by itself among text of the other direction (HTML §15.3.5).
const ISOLATED_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "bdi",
    "blockquote",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "dir",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "legend",
    "li",
    "listing",
    "main",
    "menu",
    "nav",
    "ol",
    "output",
    "p",
    "plaintext",
    "pre",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "ul",
    "xmp",
];

const BLOCK_TAGS: &[&str] = &[
    "html",
    "body",
    "div",
    "p",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "ul",
    "ol",
    "dl",
    "dt",
    "dd",
    "pre",
    "blockquote",
    "section",
    "article",
    "aside",
    "header",
    "footer",
    "nav",
    "main",
    "form",
    "fieldset",
    "figure",
    "figcaption",
    "address",
    "details",
    "summary",
    "hr",
    "legend",
    "menu",
    "dialog",
    "search",
    "hgroup",
    "center",
    "optgroup",
];

/// What a document in quirks mode has besides, as Chromium 142 has it: tables start afresh and do
/// not inherit the font and the alignment of what they are in (HTML §15.3.11).
pub(crate) const QUIRKS_SHEET: &str = r#"
img[align=left i] { margin-right: 3px }
img[align=right i] { margin-left: 3px }
table { white-space: normal; line-height: normal; font-weight: normal; font-size: medium; font-variant: normal; font-style: normal; text-align: start }
input:not([type=image i]), textarea { box-sizing: border-box }
form { margin-block-end: 1em }
"#;

/// The user agent's own sheet: what an element looks like before any author says otherwise —
/// enough of a browser's for a drawer to lay a page out by (`display`, the headings' sizes, the
/// lists' indents, what is never drawn).
pub const USER_AGENT_SHEET: &str = r#"
html, body, div, p, h1, h2, h3, h4, h5, h6, ul, ol, dl, dt, dd, pre, blockquote, section, article,
aside, header, footer, nav, main, form, fieldset, figure, figcaption, address, details, summary,
hr, legend, menu, dir, dialog, search, hgroup, center, optgroup, listing, plaintext, xmp, frameset,
frame { display: block }
head, script, style, template, title, meta, link, base, noscript, datalist, param, area, rp, basefont, noembed, noframes { display: none }
[hidden]:not(embed) { display: none }
slot { display: contents }
marquee { display: inline-block; width: -webkit-fill-available }
dialog { position: absolute; inset-inline: 0; width: fit-content; height: fit-content; margin: auto; border: solid; padding: 1em; background-color: Canvas; color: CanvasText }
[popover] { position: fixed; inset: 0; width: fit-content; height: fit-content; margin: auto; border: solid; padding: 0.25em; overflow: auto; background-color: Canvas; color: CanvasText }
dialog:not([open]), [popover]:where(:not(:popover-open)) { display: none }
dialog:modal { position: fixed; inset-block: 0; overflow: auto; max-width: calc(100% - 6px - 2em); max-height: calc(100% - 6px - 2em) }
:fullscreen { position: fixed !important; top: 0 !important; right: 0 !important; bottom: 0 !important; left: 0 !important; box-sizing: border-box !important; min-width: 0 !important; max-width: none !important; min-height: 0 !important; max-height: none !important; width: 100% !important; height: 100% !important; margin: 0 !important; transform: none !important; z-index: 2147483647 !important }
li { display: list-item }
table { display: table; border-collapse: separate; border-spacing: 2px; border-color: gray; box-sizing: border-box; text-indent: initial }
caption { display: table-caption; text-align: -webkit-center }
thead { display: table-header-group; vertical-align: middle; border-color: inherit }
tbody { display: table-row-group; vertical-align: middle; border-color: inherit }
tfoot { display: table-footer-group; vertical-align: middle; border-color: inherit }
table > tr { vertical-align: middle }
tr { display: table-row; vertical-align: inherit; border-color: inherit }
td, th { display: table-cell; vertical-align: inherit; padding: 1px }
th { font-weight: bold; text-align: -internal-center }
table > form, thead > form, tbody > form, tfoot > form, tr > form { display: none !important }
col { display: table-column }
colgroup { display: table-column-group }
input, select, textarea, button, img, video, canvas, iframe, svg, audio, progress, meter { display: inline-block }
video { object-fit: contain }
audio:not([controls]) { display: none }
body { margin: 8px }
[dir=ltr i] { direction: ltr }
[dir=rtl i] { direction: rtl }
p, blockquote, figure, dl, menu { margin-block: 1em }
ul, ol, menu, dir { margin-block: 1em; padding-inline-start: 40px }
ul, menu, dir { list-style-type: disc }
ol { list-style-type: decimal }
:is(dir, dl, menu, ol, ul) :is(dir, dl, menu, ol, ul) { margin-block: 0 }
:is(dir, menu, ol, ul) ul { list-style-type: circle }
:is(dir, menu, ol, ul) :is(dir, menu, ol, ul) ul { list-style-type: square }
details > summary:first-of-type { display: list-item; counter-increment: list-item 0; list-style-type: disclosure-closed; list-style-position: inside }
details[open] > summary:first-of-type { list-style-type: disclosure-open }
blockquote, figure { margin-inline: 40px }
dd { margin-inline-start: 40px }
h1 { font-size: 2em; margin-block: 0.67em; font-weight: bold }
h2 { font-size: 1.5em; margin-block: 0.83em; font-weight: bold }
h3 { font-size: 1.17em; margin-block: 1em; font-weight: bold }
h4 { margin-block: 1.33em; font-weight: bold }
h5 { font-size: 0.83em; margin-block: 1.67em; font-weight: bold }
h6 { font-size: 0.67em; margin-block: 2.33em; font-weight: bold }
b, strong { font-weight: bold }
i, em, cite, var, dfn, address { font-style: italic }
u, ins { text-decoration: underline }
s, strike, del { text-decoration: line-through }
small { font-size: smaller }
big { font-size: larger }
sub { vertical-align: sub; font-size: smaller }
sup { vertical-align: super; font-size: smaller }
code, kbd, samp, tt, pre, listing, plaintext, xmp { font-family: monospace }
pre, listing, plaintext, xmp { white-space: pre; margin-block: 1em }
nobr { white-space: nowrap }
textarea { white-space: pre-wrap }
a:any-link { color: LinkText; text-decoration: underline; cursor: pointer }
a:any-link:active { color: ActiveText }
mark { background-color: Mark; color: MarkText }
hr { border: 1px inset; margin-block: 0.5em; margin-inline: auto; overflow: hidden; color: gray }
iframe { border: 2px inset }
bdo { unicode-bidi: isolate-override }
[dir=ltr i], [dir=rtl i], [dir=auto i] { unicode-bidi: isolate }
bdo[dir] { unicode-bidi: isolate-override }
textarea[dir=auto i], pre[dir=auto i] { unicode-bidi: plaintext }
fieldset { margin-inline: 2px; border: 2px groove ThreeDFace; padding-block: 0.35em 0.625em; padding-inline: 0.75em; min-inline-size: min-content }
legend { padding-inline: 2px }
legend[align=left i] { justify-self: left }
legend[align=center i] { justify-self: center }
legend[align=right i] { justify-self: right }
button { cursor: default }
center { text-align: -webkit-center }
input, button, select, textarea, meter, progress { appearance: auto }
input[type=image i], input[type=file i] { appearance: none }
input[type=hidden i] { appearance: none; display: none }
input, select, textarea, button { font-size: 13.3333px; font-family: Arial; font-weight: 400; font-style: normal; line-height: normal; color: #000; letter-spacing: normal; word-spacing: normal; text-align: start; text-indent: 0; text-transform: none; margin: 0 }
input { padding-block: 1px; padding-inline: 2px; border: 2px inset #767676; background-color: #fff; white-space: pre }
input:not([type=image]):not([type=range]):not([type=checkbox]):not([type=radio]) { overflow: clip !important }
input[type=search] { box-sizing: border-box }
input[type=image] { padding: 0; border: 0 none }
input[type=checkbox], input[type=radio] { box-sizing: border-box; margin: 3px 3px 3px 4px; padding: 0; border: 0 none; background-color: transparent }
input[type=radio] { margin: 3px 3px 0 5px }
input[type=range] { margin: 2px; padding: 0; border: 0 none; background-color: transparent }
input[type=color] { box-sizing: border-box; padding: 1px 2px; border: 1px solid #767676; background-color: #f0f0f0 }
input[type=date], input[type=time], input[type=datetime-local] { font-family: monospace; padding: 0 0 0 1px }
input[type=file] { padding: 0; border: 0 none; background-color: transparent }
input[type=button], input[type=submit], input[type=reset] { white-space: pre }
input[type=button], input[type=submit], input[type=reset], button { box-sizing: border-box; padding-block: 1px; padding-inline: 6px; border: 2px outset #767676; background-color: #f0f0f0; text-align: center }
textarea { padding: 2px; border: 1px solid #767676; background-color: #fff; font-family: monospace; overflow: auto }
textarea[wrap=off i] { white-space: pre }
select { box-sizing: border-box; padding: 0; border: 1px solid #767676; background-color: #fff; white-space: pre }
select[multiple], select[size] { overflow-x: hidden; overflow-y: auto }
progress { box-sizing: border-box; width: 10em; height: 1em; vertical-align: -0.2em }
meter { box-sizing: border-box; width: 5em; height: 1em; vertical-align: -0.2em }
input:disabled, textarea:disabled, select:disabled { color: rgb(84, 84, 84); cursor: default }
input:disabled, textarea:disabled { background-color: rgba(239, 239, 239, 0.3); border-color: rgba(118, 118, 118, 0.3) }
button:disabled { color: rgba(16, 16, 16, 0.3); cursor: default }
:focus-visible { outline: auto 1px }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_predicate_matches_table() {
        for prop in INHERITED {
            assert!(is_plain_inherited(prop), "missing inherited prop: {prop}");
            assert!(is_inherited(prop));
        }
        assert!(is_inherited("--custom-var"));
        assert!(!is_plain_inherited("--custom-var"));
        for prop in [
            "display",
            "margin-top",
            "width",
            "background-color",
            "opacity",
        ] {
            assert!(!is_plain_inherited(prop));
            assert!(!is_inherited(prop));
        }
    }
}
