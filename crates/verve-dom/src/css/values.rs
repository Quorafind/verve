//! Property values: shorthands opened up, `var()`, the initial values, the user agent's sheet.

use std::collections::{HashMap, HashSet};

use super::calc::{length, length_calc};
use super::cascade::Style;
use super::media::Environment;
use super::shorthand::{expansion, pending};
use super::syntax::{decimal, split_outside};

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
    "word-wrap",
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
    "-webkit-user-select",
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
                | "word-wrap"
                | "writing-mode"
        ),
        b'-' => matches!(
            property,
            "-webkit-font-smoothing" | "-moz-osx-font-smoothing" | "-webkit-user-select"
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
pub(super) const FONT_LONGHANDS: &[&str] = &[
    "font-style",
    "font-variant",
    "font-weight",
    "font-stretch",
    "font-size",
    "line-height",
    "font-family",
];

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
        return Cow::Borrowed(value);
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

/// Strips legacy `-webkit-` prefixes for properties that alias directly to their unprefixed
/// standard counterparts in Chromium/WebKit.
pub(crate) fn unprefix_property(key: &str) -> &str {
    key.strip_prefix("-webkit-")
        .filter(|rest| {
            rest.starts_with("mask")
                || rest.starts_with("transition")
                || rest.starts_with("animation")
                || rest.starts_with("transform")
                || matches!(
                    *rest,
                    "background-clip"
                        | "backdrop-filter"
                        | "clip-path"
                        | "filter"
                        | "perspective"
                        | "backface-visibility"
                )
        })
        .unwrap_or(key)
}

/// Writes a declaration, opening up the shorthands this engine reads as their longhands, and
/// the keywords every property takes.
pub(super) fn set_declared(style: &mut Style, key: &str, value: &str, inherited: &Style) {
    let key = unprefix_property(key);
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
                if key == "display" {
                    style.insert("display".to_owned(), "inline".to_owned());
                } else {
                    style.remove(key);
                }
            }
            CssKeyword::Unset => {
                style.clear_explicit_inherit(key);
                if is_inherited(key) {
                    match inherited.get(key) {
                        Some(parent) => style.insert(key.to_owned(), parent.clone()),
                        None => style.remove(key),
                    };
                } else if key == "display" {
                    style.insert("display".to_owned(), "inline".to_owned());
                } else {
                    style.remove(key);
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
            style.insert(key.to_owned(), value.to_owned());
        }
    }
}

// One substitution yields at most 64 KiB; a cycle or an overrun makes the value invalid, so
// the blow-up is never passed on to descendants.
pub(super) const MAX_VARIABLE_BYTES: usize = 64 * 1024;

fn next_var(value: &str, from: usize) -> Option<usize> {
    next_substitution(value, from).and_then(|(at, is_if)| (!is_if).then_some(at))
}

/// The next place in `value`, from `from` on, where `var(` or `if(` starts: its index and
/// whether it is `if(`.
fn next_substitution(value: &str, from: usize) -> Option<(usize, bool)> {
    let mut quote = None;
    let mut escaped = false;
    for (offset, c) in value[from..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
        } else if matches!(c, '\'' | '"') {
            quote = Some(c);
        } else if value[from + offset..].starts_with("var(") {
            return Some((from + offset, false));
        } else if value[from + offset..].starts_with("if(") {
            return Some((from + offset, true));
        }
    }
    None
}

/// `custom`, worked out among themselves and against what `resolved` holds already, which they
/// are added to as they come out: the ones that read each other in a cycle, or a `var()` that
/// cannot be filled, are left out.
///
/// A value with an `if()` in it is worked out after the others: which branch it takes may read
/// them, and only the branch taken is read at all, so a cycle in a branch not taken is none.
pub(super) fn resolve_custom_into(
    custom: &HashMap<String, String>,
    resolved: &mut Style,
    env: &Environment,
) {
    let plain: HashMap<String, String> = custom
        .iter()
        .filter(|(_, value)| !value.contains("if("))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let dependencies = var_dependencies(&plain);
    let order = finishing_order(&plain, &dependencies);
    let invalid = cyclic_names(&order, &dependencies);
    for name in order {
        if !invalid.contains(&name)
            && let Some(value) = substitute(&plain[&name], &*resolved, 0)
        {
            resolved.insert(name, value);
        }
    }
    let mut pending: Vec<&String> = custom
        .iter()
        .filter_map(|(name, value)| {
            (value.contains("if(") && resolved.get(name).is_none()).then_some(name)
        })
        .collect();
    loop {
        let mut progress = false;
        let mut still = Vec::new();
        for name in pending {
            match substitute_env(&custom[name], &*resolved, env, 0) {
                Some(value) => {
                    resolved.insert(name.clone(), value);
                    progress = true;
                }
                None => still.push(name),
            }
        }
        pending = still;
        if !progress {
            break;
        }
    }
}

/// For each custom property, the custom properties its value reads through `var()`.
fn var_dependencies(custom: &HashMap<String, String>) -> HashMap<String, Vec<String>> {
    custom
        .iter()
        .map(|(name, value)| {
            let mut dependencies = Vec::new();
            let mut from = 0;
            while let Some(start) = next_var(value, from) {
                from = start + 4;
                let name = value[from..].split([',', ')']).next().unwrap_or("").trim();
                if custom.contains_key(name) {
                    dependencies.push(name.to_owned());
                }
            }
            (name.clone(), dependencies)
        })
        .collect()
}

/// The names in the order a depth-first walk over `dependencies` finishes them: what a name
/// reads before it, unless they read each other.
fn finishing_order(
    custom: &HashMap<String, String>,
    dependencies: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let mut visited = HashSet::new();
    let mut order = Vec::new();
    for name in custom.keys() {
        if visited.insert(name.clone()) {
            finish_from(name, dependencies, &mut visited, &mut order);
        }
    }
    order
}

/// The depth-first walk from `start`: each name is pushed on `order` once all it reads is.
fn finish_from(
    start: &str,
    dependencies: &HashMap<String, Vec<String>>,
    visited: &mut HashSet<String>,
    order: &mut Vec<String>,
) {
    let mut stack = vec![(start.to_owned(), 0)];
    while let Some((name, index)) = stack.last().cloned() {
        let Some(next) = dependencies[&name].get(index) else {
            stack.pop();
            order.push(name);
            continue;
        };
        stack.last_mut().expect("the stack was just read from").1 += 1;
        if visited.insert(next.clone()) {
            stack.push((next.clone(), 0));
        }
    }
}

/// The names that read themselves, directly or through others: each strongly connected component
/// of more than one name, or of one that reads itself. Walks back over the whole component, not
/// only the path one back edge came along.
fn cyclic_names(order: &[String], dependencies: &HashMap<String, Vec<String>>) -> HashSet<String> {
    let mut reversed = HashMap::<String, Vec<String>>::new();
    for (name, dependencies) in dependencies {
        for dependency in dependencies {
            reversed
                .entry(dependency.clone())
                .or_default()
                .push(name.clone());
        }
    }
    let mut visited = HashSet::new();
    let mut invalid = HashSet::new();
    for name in order.iter().rev() {
        if !visited.insert(name.clone()) {
            continue;
        }
        let component = component_of(name, &reversed, &mut visited);
        if component.len() > 1 || dependencies[name].contains(name) {
            invalid.extend(component);
        }
    }
    invalid
}

/// Everything that can reach `start` by reading, not yet `visited`: its strongly connected
/// component, when the walk goes in finishing order.
fn component_of(
    start: &str,
    reversed: &HashMap<String, Vec<String>>,
    visited: &mut HashSet<String>,
) -> Vec<String> {
    let mut component = Vec::new();
    let mut stack = vec![start.to_owned()];
    while let Some(at) = stack.pop() {
        component.push(at.clone());
        for next in reversed.get(&at).into_iter().flatten() {
            if visited.insert(next.clone()) {
                stack.push(next.clone());
            }
        }
    }
    component
}

/// Where a custom property is looked up when a `var()` is read: a style, or a map of them.
pub(super) trait Lookup {
    fn custom(&self, name: &str) -> Option<&String>;
}

impl Lookup for HashMap<String, String> {
    fn custom(&self, name: &str) -> Option<&String> {
        self.get(name)
    }
}

impl Lookup for Style {
    fn custom(&self, name: &str) -> Option<&String> {
        self.get(name)
    }
}

pub(super) fn substitute<L: Lookup + ?Sized>(
    value: &str,
    custom: &L,
    depth: usize,
) -> Option<String> {
    substitute_env(value, custom, &Environment::default(), depth)
}

/// [`substitute`], with the environment an `if()`'s `media()` tests are asked of: `var()` is
/// filled in from `custom`, and `if()` is replaced by the branch of its first test that holds.
pub(super) fn substitute_env<L: Lookup + ?Sized>(
    value: &str,
    custom: &L,
    env: &Environment,
    depth: usize,
) -> Option<String> {
    if value.len() > MAX_VARIABLE_BYTES || depth >= 64 {
        return None;
    }
    let mut out = String::new();
    let mut from = 0;
    while let Some((start, is_if)) = next_substitution(value, from) {
        out.push_str(&value[from..start]);
        let inner_start = start + if is_if { 3 } else { 4 };
        let end = super::if_fn::matching_close(value, inner_start)?;
        let inner = &value[inner_start..end];
        let replacement = if is_if {
            let chosen = super::if_fn::choose_branch(inner, custom, env, depth)?;
            substitute_env(&chosen, custom, env, depth + 1)?
        } else {
            let (name, fallback) = match inner.split_once(',') {
                Some((name, fallback)) => (name.trim(), Some(fallback.trim())),
                None => (inner.trim(), None),
            };
            if !name.starts_with("--") || name.chars().any(char::is_whitespace) {
                return None;
            }
            match custom.custom(name) {
                Some(value) => value.clone(),
                None => substitute_env(fallback?, custom, env, depth + 1)?,
            }
        };
        if out.len().saturating_add(replacement.len()) > MAX_VARIABLE_BYTES {
            return None;
        }
        out.push_str(&replacement);
        from = end + 1;
    }
    if out.len().saturating_add(value.len() - from) > MAX_VARIABLE_BYTES {
        return None;
    }
    out.push_str(&value[from..]);
    Some(out)
}

/// `property` of `style`, or its initial value for an element of `tag` when nothing set it.
pub(crate) fn value_or_initial<'a>(style: &'a Style, property: &str, tag: Option<&str>) -> &'a str {
    let declared = style.get(property).map(String::as_str);
    declared
        .or_else(|| initial_value(property, tag))
        .unwrap_or("")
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
        "float" | "-webkit-app-region" | "app-region" => "none",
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
        "align-items" | "justify-items" | "align-self" | "justify-self" | "align-content"
        | "justify-content" => "normal",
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
        "unicode-bidi" => "normal",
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
        | "word-wrap"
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
        "column-fill" => "balance",
        "appearance" | "-webkit-appearance" => "none",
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

/// The user agent's own sheet: what an element looks like before any author says otherwise —
/// enough of a browser's for a drawer to lay a page out by (`display`, the headings' sizes, the
/// lists' indents, what is never drawn).
pub const USER_AGENT_SHEET: &str = r#"
html, body, div, p, h1, h2, h3, h4, h5, h6, ul, ol, dl, dt, dd, pre, blockquote, section, article,
aside, header, footer, nav, main, form, fieldset, figure, figcaption, address, details, summary,
hr, legend, menu, dir, dialog, search, hgroup, center, optgroup { display: block }
head, script, style, template, title, meta, link, base, noscript, datalist, param, area, rp, source, track { display: none }
[hidden] { display: none }
dialog:not([open]) { display: none }
dialog:modal { position: fixed; inset: 0; margin: auto; max-width: calc(100% - 6px - 2em); max-height: calc(100% - 6px - 2em) }
:fullscreen { position: fixed !important; top: 0 !important; right: 0 !important; bottom: 0 !important; left: 0 !important; box-sizing: border-box !important; min-width: 0 !important; max-width: none !important; min-height: 0 !important; max-height: none !important; width: 100% !important; height: 100% !important; margin: 0 !important; transform: none !important; z-index: 2147483647 !important }
li { display: list-item }
table { display: table; border-collapse: separate; border-spacing: 2px; text-align: initial }
caption { display: table-caption; text-align: center }
thead { display: table-header-group }
tbody { display: table-row-group }
tfoot { display: table-footer-group }
tr { display: table-row }
td, th { display: table-cell; padding: 1px }
th { font-weight: bold; text-align: center }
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
code, kbd, samp, tt, pre { font-family: monospace }
pre { white-space: pre; margin-block: 1em }
textarea { white-space: pre-wrap }
a:any-link { color: #0000ee; text-decoration: underline; cursor: pointer }
mark { background-color: yellow; color: black }
hr { border: 1px inset; margin-block: 0.5em }
button { cursor: default }
center { text-align: -webkit-center }
input[type=hidden] { display: none }
input, select, textarea, button { font-size: 13.3333px; font-family: Arial; font-weight: 400; font-style: normal; line-height: normal; color: #000; letter-spacing: normal; word-spacing: normal; text-align: start; text-indent: 0; text-transform: none; margin: 0 }
input { padding: 1px 2px; border: 2px inset #767676; background-color: #fff; white-space: pre }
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
input[type=button], input[type=submit], input[type=reset], button { box-sizing: border-box; padding: 1px 6px; border: 2px outset #767676; background-color: #f0f0f0; text-align: center }
textarea { padding: 2px; border: 1px solid #767676; background-color: #fff; font-family: monospace; overflow: auto }
textarea[wrap=off i] { white-space: pre }
select { box-sizing: border-box; padding: 0; border: 1px solid #767676; background-color: #fff; white-space: pre }
select[multiple], select[size] { overflow-x: hidden; overflow-y: auto }
progress { box-sizing: border-box; width: 10em; height: 1em; vertical-align: -0.2em }
meter { box-sizing: border-box; width: 5em; height: 1em; vertical-align: -0.2em }
input:disabled, textarea:disabled, select:disabled { color: rgb(84, 84, 84); cursor: default }
input:disabled, textarea:disabled { background-color: rgba(239, 239, 239, 0.3); border-color: rgba(118, 118, 118, 0.3) }
button:disabled { color: rgba(16, 16, 16, 0.3); cursor: default }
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
