//! Specified values as CSSOM writes them back (`style.font`, `getPropertyValue('flex')`).
//!
//! A declaration keeps the text it was given, which the cascade reads in full. Reading it back
//! through `style` writes it the way CSSOM's "serialize a CSS value" has it: keywords in lower
//! case and in the order the grammar gives them, values a property would have anyway left out
//! (`flex: none` is `0 0 auto`, `font: normal medium/normal serif` is `medium serif`), a lone
//! `0` length as `0px`, and a mathematical function of absolute units worked out
//! (`clamp(1px, 2px, 3px)` is `calc(2px)`).
//!
//! [`specified`] answers only for the properties it knows, and only for values it can read
//! whole; anything else is written back as it was set.

mod math;
pub(crate) use math::computed_position;
use math::{MATH_FUNCTIONS, math};

use super::color_value::number_text;

/// `value` of `property` as CSSOM serializes a specified value, or `None` to write it back as
/// it was set.
pub(crate) fn specified(property: &str, value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() || value.contains("var(") || value.contains("env(") {
        return None;
    }
    if super::calc_size::has_calc_size(value) {
        return super::calc_size::serialize_specified(property, value);
    }
    let lower = value.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "initial" | "inherit" | "unset" | "revert" | "revert-layer"
    ) {
        return Some(lower);
    }
    let parts = parts(value);
    match property {
        "font" => font(&parts),
        "font-family" => family_list(&parts),
        "font-style" => font_style(&parts),
        "font-stretch" | "font-width" => font_stretch_specified(&parts),
        "font-size-adjust" => font_size_adjust(&parts),
        "font-palette" => super::palette::serialize_font_palette(value, false),
        "font-feature-settings" => feature_settings(&parts),
        "font-variation-settings" => variation_settings(&parts),
        "font-synthesis" => in_order(
            &parts,
            &[
                &["weight"],
                &["style", "oblique-only"],
                &["small-caps"],
                &["position"],
            ],
        ),
        "text-transform" => in_order(
            &parts,
            &[
                &["none", "capitalize", "uppercase", "lowercase", "math-auto"],
                &["full-width"],
                &["full-size-kana"],
            ],
        ),
        "text-autospace" => in_order(
            &parts,
            &[
                &["normal", "auto", "no-autospace"],
                &["ideograph-alpha"],
                &["ideograph-numeric"],
                &["punctuation"],
                &["insert", "replace"],
            ],
        ),
        "text-indent" => text_indent(&parts),
        "flex" => flex(&parts),
        "white-space" => white_space(&parts),
        "text-wrap" => text_wrap(&parts),
        "display" => display(&parts),
        "rotate" => rotate(&parts),
        "scale" => scale(&parts),
        "translate" => translate(&parts),
        "transform" => transform(&parts),
        "aspect-ratio" => aspect_ratio(&parts),
        "object-position" | "perspective-origin" => position(&parts),
        "grid-row" | "grid-column" => grid_lines(&parts, 2),
        "grid-area" => grid_lines(&parts, 4),
        "grid-row-start" | "grid-row-end" | "grid-column-start" | "grid-column-end" => {
            grid_line(&parts)
        }
        "grid-template" | "grid" | "grid-template-rows" | "grid-template-columns" => {
            grid_template(&parts)
        }
        "grid-template-areas" => grid_template_areas(&parts),
        "animation-range" => animation_range(&parts),
        "animation-range-start" => range_list(&parts, "0%"),
        "animation-range-end" => range_list(&parts, "100%"),
        "animation-name" => animation_name(&parts),
        "transition-timing-function" | "animation-timing-function" => timing_list(&parts),
        "transition" => transition(&parts),
        _ if LENGTH_PROPERTIES.contains(&property) => lengths(&parts),
        _ => {
            if parts.len() == 1
                && let Some(simplified) = math(&parts[0])
            {
                Some(simplified)
            } else {
                None
            }
        }
    }
}

/// A computed value as `getComputedStyle` writes it, for the properties whose computed value is
/// written the way their specified value is (`flex: none` is `0 0 auto` either way); `None` to
/// write it as the cascade left it. Lengths, positions and transforms are not among them: their
/// computed values are pixels, percentages and matrices.
pub(crate) fn computed(property: &str, value: &str) -> Option<String> {
    // A computed family list is left as the cascade has it: the engine's own tests hold it to
    // the quoted form Chromium writes.
    if property == "font" {
        return font_with(&parts(value), families_as_written);
    }
    if property == "font-palette" {
        return super::palette::serialize_font_palette(value, true);
    }
    if super::calc_size::has_calc_size(value) {
        return super::calc_size::serialize_specified(property, value);
    }
    const SAME_AS_SPECIFIED: &[&str] = &[
        "font-synthesis",
        "font-feature-settings",
        "font-variation-settings",
        "font-size-adjust",
        "text-transform",
        "text-autospace",
        "flex",
        "white-space",
        "text-wrap",
        "display",
        "aspect-ratio",
        "rotate",
        "scale",
        "translate",
        "grid-row",
        "grid-column",
        "grid-area",
        "grid-row-start",
        "grid-row-end",
        "grid-column-start",
        "grid-column-end",
        "grid-template-areas",
        "animation-range",
        "animation-range-start",
        "animation-range-end",
        "animation-name",
        "transition",
        "transition-timing-function",
        "animation-timing-function",
    ];
    if !SAME_AS_SPECIFIED.contains(&property) {
        return None;
    }
    specified(property, value)
}

/// The four longhands a box shorthand is made of, top, right, bottom and left.
pub(crate) fn box_sides(property: &str) -> Option<[&'static str; 4]> {
    Some(match property {
        "margin" => ["margin-top", "margin-right", "margin-bottom", "margin-left"],
        "padding" => [
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
        "inset" => ["top", "right", "bottom", "left"],
        "border-width" => [
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
        ],
        "border-style" => [
            "border-top-style",
            "border-right-style",
            "border-bottom-style",
            "border-left-style",
        ],
        "border-color" => [
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
        ],
        _ => return None,
    })
}

/// Four sides as a box shorthand writes them: a side that is the one opposite it left out,
/// from the left on (`10px 20px 10px 20px` is `10px 20px`).
pub(crate) fn sides_text([top, right, bottom, left]: [&str; 4]) -> String {
    if left != right {
        format!("{top} {right} {bottom} {left}")
    } else if bottom != top {
        format!("{top} {right} {bottom}")
    } else if right != top {
        format!("{top} {right}")
    } else {
        top.to_owned()
    }
}

// ─── Reading a value ────────────────────────────────────────────────────────────────────────

/// The parts of a value as written: words, strings, functions and `[…]` blocks whole, `/` and
/// `,` parts of their own, comments gone.
fn parts(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    let flush = |current: &mut String, out: &mut Vec<String>| {
        if !current.is_empty() {
            out.push(std::mem::take(current));
        }
    };
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            current.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\\' => {
                current.push(c);
                let mut hex = 0;
                while hex < 6 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
                    current.push(chars.next().unwrap_or_default());
                    hex += 1;
                }
                if hex == 0 {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else if chars.peek().is_some_and(|c| c.is_whitespace()) {
                    current.push(chars.next().unwrap_or(' '));
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut previous = ' ';
                for d in chars.by_ref() {
                    if previous == '*' && d == '/' {
                        break;
                    }
                    previous = d;
                }
                if depth == 0 {
                    flush(&mut current, &mut out);
                } else {
                    current.push(' ');
                }
            }
            '"' | '\'' => {
                quote = Some(c);
                current.push(c);
            }
            '(' | '[' => {
                depth += 1;
                current.push(c);
            }
            ')' | ']' => {
                depth = depth.saturating_sub(1);
                current.push(c);
            }
            c if depth == 0 && c.is_whitespace() => flush(&mut current, &mut out),
            '/' | ',' if depth == 0 => {
                flush(&mut current, &mut out);
                out.push(c.to_string());
            }
            _ => current.push(c),
        }
    }
    flush(&mut current, &mut out);
    out
}

/// The parts split at the top-level commas.
fn by_commas(parts: &[String]) -> Vec<&[String]> {
    parts.split(|p| p == ",").collect()
}

/// The parts split at the top-level slashes.
fn by_slashes(parts: &[String]) -> Vec<&[String]> {
    parts.split(|p| p == "/").collect()
}

fn is_keyword(part: &str, words: &[&str]) -> bool {
    words.iter().any(|w| part.eq_ignore_ascii_case(w))
}

/// A number written without a unit.
fn plain_number(part: &str) -> Option<f64> {
    let first = part.chars().next()?;
    if !(first.is_ascii_digit() || matches!(first, '+' | '-' | '.')) {
        return None;
    }
    part.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// A percentage's number: `25%` is `25`.
fn percent(part: &str) -> Option<f64> {
    plain_number(part.strip_suffix('%')?)
}

/// Whether `part` is a dimension or number whose value is zero (`0`, `0px`, `-0%`).
fn is_zero(part: &str) -> bool {
    let digits = part.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%');
    plain_number(digits) == Some(0.)
}

/// Whether `word` can be written as an identifier as it is.
fn is_ident(word: &str) -> bool {
    let mut chars = word.chars();
    let first = match chars.next() {
        Some('-') => match chars.next() {
            Some(c) => c,
            None => return false,
        },
        Some(c) => c,
        None => return false,
    };
    (first.is_ascii_alphabetic() || first == '_' || first == '-' || !first.is_ascii())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || !c.is_ascii())
}

/// The text of a CSS string token (`"a\"b"` is `a"b`), escapes read.
fn string_value(part: &str) -> Option<String> {
    let quote = part.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let inner = part.strip_prefix(quote)?.strip_suffix(quote)?;
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
            hex.push(chars.next()?);
        }
        if hex.is_empty() {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            if chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            let code = u32::from_str_radix(&hex, 16).ok()?;
            out.push(
                char::from_u32(code)
                    .filter(|c| *c != '\0')
                    .unwrap_or('\u{fffd}'),
            );
        }
    }
    Some(out)
}

/// A string as CSSOM writes one: in double quotes, `"` and `\` escaped.
fn string_text(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push_str(&format!("\\{:x} ", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A length as it is written back: a unitless zero as `0px`, a mathematical function worked
/// out, the rest in lower case.
fn length_text(part: &str) -> String {
    if plain_number(part) == Some(0.) {
        return "0px".to_owned();
    }
    if let Some(math) = math(part) {
        return math;
    }
    if part.contains(['"', '\'']) {
        part.to_owned()
    } else {
        part.to_ascii_lowercase()
    }
}

/// Every part a length or a keyword: `margin: 0 AUTO` is `0px auto`.
fn lengths(parts: &[String]) -> Option<String> {
    let out: Vec<String> = parts
        .iter()
        .map(|p| match p.as_str() {
            "/" => "/".to_owned(),
            "," => ",".to_owned(),
            other => length_text(other),
        })
        .collect();
    Some(join(&out))
}

/// The parts joined with spaces, a comma only after the word before it.
fn join(parts: &[String]) -> String {
    let mut out = String::new();
    for part in parts {
        if part == "," {
            out.push(',');
        } else {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(part);
        }
    }
    out
}

/// The properties whose every value is lengths and keywords.
const LENGTH_PROPERTIES: &[&str] = &[
    "width",
    "height",
    "min-width",
    "min-height",
    "max-width",
    "max-height",
    "inline-size",
    "block-size",
    "min-inline-size",
    "min-block-size",
    "max-inline-size",
    "max-block-size",
    "margin",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "margin-block",
    "margin-inline",
    "margin-block-start",
    "margin-block-end",
    "margin-inline-start",
    "margin-inline-end",
    "padding",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "padding-block",
    "padding-inline",
    "padding-block-start",
    "padding-block-end",
    "padding-inline-start",
    "padding-inline-end",
    "top",
    "right",
    "bottom",
    "left",
    "inset",
    "inset-block",
    "inset-inline",
    "inset-block-start",
    "inset-block-end",
    "inset-inline-start",
    "inset-inline-end",
    "border-width",
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "outline-width",
    "outline-offset",
    "column-width",
    "column-gap",
    "row-gap",
    "gap",
    "letter-spacing",
    "word-spacing",
    "flex-basis",
    "font-size",
    "border-radius",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
    "border-spacing",
    "perspective",
    "text-underline-offset",
    "text-decoration-thickness",
    "shape-margin",
    "scroll-margin",
    "scroll-padding",
];

/// Keyword parts put in the order of `groups`, one from each at most: what `||` and `&&`
/// grammars write back. A part in no group (a length) goes first.
fn in_order(parts: &[String], groups: &[&[&str]]) -> Option<String> {
    let mut slots: Vec<Option<String>> = vec![None; groups.len()];
    let mut other = Vec::new();
    for part in parts {
        let lower = part.to_ascii_lowercase();
        match groups.iter().position(|g| g.contains(&lower.as_str())) {
            Some(at) if slots[at].is_none() => slots[at] = Some(lower),
            Some(_) => return None,
            None => other.push(length_text(part)),
        }
    }
    other.extend(slots.into_iter().flatten());
    Some(other.join(" "))
}

// ─── Fonts ──────────────────────────────────────────────────────────────────────────────────

/// The words an identifier cannot be, which a string of them stays.
const RESERVED: &[&str] = &[
    "default",
    "initial",
    "inherit",
    "unset",
    "revert",
    "revert-layer",
    "revert-rule",
];

const GENERIC_FAMILIES: &[&str] = &[
    "serif",
    "sans-serif",
    "cursive",
    "fantasy",
    "monospace",
    "system-ui",
    "math",
    "emoji",
    "fangsong",
    "ui-serif",
    "ui-sans-serif",
    "ui-monospace",
    "ui-rounded",
];

const STRETCH_KEYWORDS: &[&str] = &[
    "ultra-condensed",
    "extra-condensed",
    "condensed",
    "semi-condensed",
    "semi-expanded",
    "expanded",
    "extra-expanded",
    "ultra-expanded",
];

const SYSTEM_FONTS: &[&str] = &[
    "caption",
    "icon",
    "menu",
    "message-box",
    "small-caption",
    "status-bar",
];

/// `font`: style, variant, weight and stretch when not `normal`, the size, the line height
/// when not `normal`, and the families.
fn font(parts: &[String]) -> Option<String> {
    font_with(parts, family_list)
}

/// [`font`], its families written by `families`.
fn font_with(parts: &[String], families: fn(&[String]) -> Option<String>) -> Option<String> {
    if let [one] = parts
        && is_keyword(one, SYSTEM_FONTS)
    {
        return Some(one.to_ascii_lowercase());
    }
    let (mut style, mut variant, mut weight, mut stretch) = (None, None, None, None);
    let mut at = 0;
    while let Some(part) = parts.get(at) {
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "normal" => {}
            "italic" => style = Some(lower),
            "oblique" => {
                let angle = parts.get(at + 1).filter(|p| is_angle(p));
                style = Some(match angle {
                    Some(angle) => {
                        at += 1;
                        format!("oblique {}", angle.to_ascii_lowercase())
                    }
                    None => lower,
                });
            }
            "small-caps" => variant = Some(lower),
            "bold" | "bolder" | "lighter" => weight = Some(lower),
            _ if plain_number(part).is_some() => weight = Some(part.clone()),
            _ if STRETCH_KEYWORDS.contains(&lower.as_str()) => stretch = Some(lower),
            _ => break,
        }
        at += 1;
    }
    let size = parts.get(at)?.to_ascii_lowercase();
    at += 1;
    let mut line_height = None;
    if parts.get(at).map(String::as_str) == Some("/") {
        let lh = parts.get(at + 1)?;
        if !lh.eq_ignore_ascii_case("normal") {
            line_height = Some(lh.to_ascii_lowercase());
        }
        at += 2;
    }
    let family = families(&parts[at..])?;
    let mut out: Vec<String> = [style, variant, weight, stretch]
        .into_iter()
        .flatten()
        .collect();
    out.push(size);
    if let Some(lh) = line_height {
        out.push("/".to_owned());
        out.push(lh);
    }
    out.push(family);
    Some(out.join(" "))
}

fn is_angle(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    ["deg", "grad", "rad", "turn"].iter().any(|unit| {
        lower
            .strip_suffix(unit)
            .is_some_and(|n| plain_number(n).is_some())
    }) || MATH_FUNCTIONS.contains(&lower.split('(').next().unwrap_or(""))
}

/// The families as they were written, one space between words and `, ` between families.
fn families_as_written(parts: &[String]) -> Option<String> {
    let families: Vec<String> = by_commas(parts).into_iter().map(|f| f.join(" ")).collect();
    (!families.iter().any(String::is_empty)).then(|| families.join(", "))
}

/// `font-family`: each family as identifiers when it can be (a generic one in lower case),
/// in double quotes otherwise.
fn family_list(parts: &[String]) -> Option<String> {
    let mut out = Vec::new();
    for family in by_commas(parts) {
        let text = match family {
            [] => return None,
            [one] if one.starts_with(['"', '\'']) => {
                let name = string_value(one)?;
                let words: Vec<&str> = name.split(' ').collect();
                let plain = words.iter().all(|w| is_ident(w))
                    && !is_keyword(&name, GENERIC_FAMILIES)
                    && !is_keyword(&name, RESERVED);
                if plain {
                    name.clone()
                } else {
                    string_text(&name)
                }
            }
            [one] if is_keyword(one, GENERIC_FAMILIES) => one.to_ascii_lowercase(),
            words => {
                if words.iter().any(|w| w.starts_with(['"', '\''])) {
                    return None;
                }
                words.join(" ")
            }
        };
        out.push(text);
    }
    Some(out.join(", "))
}

fn font_stretch_specified(parts: &[String]) -> Option<String> {
    let [one] = parts else {
        return None;
    };
    if let Some(m) = math(one) {
        return Some(m);
    }
    if let Some(p) = percent(one) {
        return Some(format!("{}%", number_text(p)));
    }
    None
}

fn font_style(parts: &[String]) -> Option<String> {
    match parts {
        [oblique, angle] if oblique.eq_ignore_ascii_case("oblique") && is_zero(angle) => {
            Some("normal".to_owned())
        }
        _ => None,
    }
}

fn font_size_adjust(parts: &[String]) -> Option<String> {
    match parts {
        [metric, value] if metric.eq_ignore_ascii_case("ex-height") => {
            Some(value.to_ascii_lowercase())
        }
        _ => None,
    }
}

/// `font-feature-settings`: each tag in double quotes, `1` and `on` left out, `off` as `0`.
fn feature_settings(parts: &[String]) -> Option<String> {
    if let [one] = parts
        && one.eq_ignore_ascii_case("normal")
    {
        return Some("normal".to_owned());
    }
    let mut out = Vec::new();
    for feature in by_commas(parts) {
        let (tag, value) = match feature {
            [tag] => (tag, None),
            [tag, value] => (tag, Some(value.to_ascii_lowercase())),
            _ => return None,
        };
        let tag = string_text(&string_value(tag)?);
        out.push(match value.as_deref() {
            None | Some("1" | "on") => tag,
            Some("off") => format!("{tag} 0"),
            Some(value) => format!("{tag} {value}"),
        });
    }
    Some(out.join(", "))
}

/// `font-variation-settings`: double-quoted 4-char tags deduplicated (last wins) and sorted.
fn variation_settings(parts: &[String]) -> Option<String> {
    if let [one] = parts
        && one.eq_ignore_ascii_case("normal")
    {
        return Some("normal".to_owned());
    }
    let mut entries: Vec<(String, String)> = Vec::new();
    for item in by_commas(parts) {
        let [tag, num] = item else { return None };
        let name = string_value(tag)?;
        let n = plain_number(num)?;
        let val = number_text(n);
        if let Some(slot) = entries.iter_mut().find(|(k, _)| *k == name) {
            slot.1 = val;
        } else {
            entries.push((name, val));
        }
    }
    Some(
        entries
            .into_iter()
            .map(|(k, v)| format!("{} {v}", string_text(&k)))
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn text_indent(parts: &[String]) -> Option<String> {
    in_order(parts, &[&["hanging"], &["each-line"]])
}

// ─── Boxes ──────────────────────────────────────────────────────────────────────────────────

/// `flex`: grow, shrink and basis, all three.
fn flex(parts: &[String]) -> Option<String> {
    if let [one] = parts {
        match one.to_ascii_lowercase().as_str() {
            "none" => return Some("0 0 auto".to_owned()),
            "auto" => return Some("1 1 auto".to_owned()),
            _ => {}
        }
    }
    let (mut grow, mut shrink, mut basis) = (None, None, None);
    for part in parts {
        if let Some(n) = plain_number(part) {
            if grow.is_none() {
                grow = Some(n);
            } else if shrink.is_none() {
                shrink = Some(n);
            } else {
                // A third number is the basis: only a zero can be one.
                basis = Some(length_text(part));
            }
        } else {
            basis = Some(length_text(part));
        }
    }
    Some(format!(
        "{} {} {}",
        number_text(grow.unwrap_or(1.)),
        number_text(shrink.unwrap_or(1.)),
        basis.unwrap_or_else(|| "0%".to_owned())
    ))
}

/// `white-space`: the keyword the collapsing and the wrapping make, when there is one.
fn white_space(parts: &[String]) -> Option<String> {
    let lower: Vec<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
    if let [one] = lower.as_slice()
        && matches!(
            one.as_str(),
            "normal" | "pre" | "pre-wrap" | "pre-line" | "nowrap" | "break-spaces"
        )
    {
        return Some(one.clone());
    }
    let (mut collapse, mut wrap) = ("collapse", "wrap");
    let mut trims: Vec<&str> = Vec::new();
    for word in &lower {
        match word.as_str() {
            "wrap" | "nowrap" => wrap = if word == "wrap" { "wrap" } else { "nowrap" },
            "collapse" | "preserve" | "preserve-breaks" | "preserve-spaces" | "break-spaces" => {
                collapse = match word.as_str() {
                    "collapse" => "collapse",
                    "preserve" => "preserve",
                    "preserve-breaks" => "preserve-breaks",
                    "preserve-spaces" => "preserve-spaces",
                    _ => "break-spaces",
                };
            }
            "none" => {}
            "discard-before" => trims.push("discard-before"),
            "discard-after" => trims.push("discard-after"),
            "discard-inner" => trims.push("discard-inner"),
            _ => return None,
        }
    }
    let mut out = Vec::new();
    if trims.is_empty() {
        return Some(
            match (collapse, wrap) {
                ("collapse", "wrap") => "normal",
                ("preserve", "nowrap") => "pre",
                ("preserve", "wrap") => "pre-wrap",
                ("preserve-breaks", "wrap") => "pre-line",
                ("collapse", "nowrap") => "nowrap",
                ("break-spaces", "wrap") => "break-spaces",
                (collapse, "wrap") => collapse,
                (collapse, _) => return Some(format!("{collapse} nowrap")),
            }
            .to_owned(),
        );
    }
    if collapse != "collapse" {
        out.push(collapse);
    }
    if wrap != "wrap" {
        out.push(wrap);
    }
    for kw in ["discard-before", "discard-after", "discard-inner"] {
        if trims.contains(&kw) {
            out.push(kw);
        }
    }
    Some(out.join(" "))
}

/// `text-wrap`: the wrap mode, and the style when it is not `auto`.
fn text_wrap(parts: &[String]) -> Option<String> {
    let (mut mode, mut style) = (None, None);
    for part in parts {
        let lower = part.to_ascii_lowercase();
        match lower.as_str() {
            "wrap" | "nowrap" => mode = Some(lower),
            "auto" | "balance" | "stable" | "pretty" | "avoid-orphans" => style = Some(lower),
            _ => return None,
        }
    }
    Some(match (mode.as_deref(), style.as_deref()) {
        (mode, None | Some("auto")) => mode.unwrap_or("wrap").to_owned(),
        (None | Some("wrap"), Some(style)) => style.to_owned(),
        (Some(mode), Some(style)) => format!("{mode} {style}"),
    })
}

/// `display`: the shortest keywords for the outer and inner display types.
fn display(parts: &[String]) -> Option<String> {
    let lower: Vec<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
    let (mut outside, mut inside, mut list_item) = (None, None, false);
    for word in &lower {
        match word.as_str() {
            "block" | "inline" | "run-in" if outside.is_none() => outside = Some(word.as_str()),
            "flow" | "flow-root" | "table" | "flex" | "grid" | "ruby" | "math" | "grid-lanes"
                if inside.is_none() =>
            {
                inside = Some(word.as_str());
            }
            "list-item" if !list_item => list_item = true,
            _ if lower.len() == 1 => return Some(word.clone()),
            _ => return None,
        }
    }
    let inside_or_flow = inside.unwrap_or("flow");
    let outside = outside.unwrap_or(match inside_or_flow {
        "ruby" | "math" => "inline",
        _ => "block",
    });
    if list_item {
        let mut out = Vec::new();
        if outside != "block" {
            out.push(outside);
        }
        if inside_or_flow != "flow" {
            out.push(inside_or_flow);
        }
        out.push("list-item");
        return Some(out.join(" "));
    }
    Some(match (outside, inside_or_flow) {
        (outside, "flow") => outside.to_owned(),
        ("block", "ruby" | "math") => format!("block {inside_or_flow}"),
        ("block", inside) => inside.to_owned(),
        ("inline", "flow-root") => "inline-block".to_owned(),
        ("inline", "table") => "inline-table".to_owned(),
        ("inline", "flex") => "inline-flex".to_owned(),
        ("inline", "grid") => "inline-grid".to_owned(),
        ("inline", "ruby" | "math") => inside_or_flow.to_owned(),
        (outside, inside) => format!("{outside} {inside}"),
    })
}

fn aspect_ratio(parts: &[String]) -> Option<String> {
    let mut auto = false;
    let mut ratio = Vec::new();
    for part in parts {
        if part.eq_ignore_ascii_case("auto") {
            auto = true;
        } else {
            ratio.push(part.as_str());
        }
    }
    let ratio = match ratio.as_slice() {
        [] => None,
        [a] => Some(format!("{a} / 1")),
        [a, "/", b] => Some(format!("{a} / {b}")),
        _ => return None,
    };
    Some(match (auto, ratio) {
        (true, Some(ratio)) => format!("auto {ratio}"),
        (false, Some(ratio)) => ratio,
        (true, None) => "auto".to_owned(),
        (false, None) => return None,
    })
}

/// `<position>`: the horizontal part first, and `center` for the one left out.
fn position(parts: &[String]) -> Option<String> {
    const HORIZONTAL: &[&str] = &["left", "right", "x-start", "x-end"];
    const VERTICAL: &[&str] = &["top", "bottom", "y-start", "y-end"];
    let lower: Vec<String> = parts.iter().map(|p| length_text(p)).collect();
    let is = |part: &str, words: &[&str]| words.contains(&part);
    Some(match lower.as_slice() {
        [one] if is(one, VERTICAL) => format!("center {one}"),
        [one] => format!("{one} center"),
        [a, b] if is(a, VERTICAL) || is(b, HORIZONTAL) => format!("{b} {a}"),
        [a, b] => format!("{a} {b}"),
        [a, x, b, y] if is(a, VERTICAL) => format!("{b} {y} {a} {x}"),
        other => other.join(" "),
    })
}

// ─── Transforms ─────────────────────────────────────────────────────────────────────────────

/// `rotate`: the axis by its name when it is one, and the angle.
fn rotate(parts: &[String]) -> Option<String> {
    let lower: Vec<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
    let negate = |angle: &str| match angle.strip_prefix('-') {
        Some(positive) => Some(positive.to_owned()),
        None if !angle.contains('(') => Some(format!("-{angle}")),
        None => None,
    };
    let (axis, angle): (Vec<&str>, &str) = match lower.as_slice() {
        [one] => {
            if let Some(m) = math(one) {
                return Some(m);
            }
            return Some(one.clone());
        }
        [a, b] if is_angle(a) => (vec![b.as_str()], a.as_str()),
        [a, b] => (vec![a.as_str()], b.as_str()),
        [x, y, z, angle] if is_angle(angle) => (vec![x.as_str(), y, z], angle.as_str()),
        [angle, x, y, z] if is_angle(angle) => (vec![x.as_str(), y, z], angle.as_str()),
        _ => return None,
    };
    let simplified_angle = math(angle);
    let angle = simplified_angle.as_deref().unwrap_or(angle);
    let numbers: Option<Vec<f64>> = match axis.as_slice() {
        ["x"] => Some(vec![1., 0., 0.]),
        ["y"] => Some(vec![0., 1., 0.]),
        ["z"] => Some(vec![0., 0., 1.]),
        [x, y, z] => [x, y, z].iter().map(|p| plain_number(p)).collect(),
        _ => None,
    };
    let numbers = numbers?;
    let (x, y, z) = (numbers[0], numbers[1], numbers[2]);
    let signed = |sign: f64| {
        if sign < 0. {
            negate(angle)
        } else {
            Some(angle.to_owned())
        }
    };
    Some(match (x, y, z) {
        (x, 0., 0.) if x != 0. => format!("x {}", signed(x)?),
        (0., y, 0.) if y != 0. => format!("y {}", signed(y)?),
        (0., 0., z) if z != 0. => signed(z)?,
        _ => format!("{} {} {} {angle}", axis[0], axis[1], axis[2]),
    })
}

/// `scale`: numbers for percentages, and the y and z left out when they are the x and 1.
fn scale(parts: &[String]) -> Option<String> {
    if let [one] = parts
        && one.eq_ignore_ascii_case("none")
    {
        return Some("none".to_owned());
    }
    if parts.iter().any(|p| p.contains('(')) {
        let out: Vec<String> = parts
            .iter()
            .map(|p| {
                math(p)
                    .or_else(|| percent(p).map(|v| number_text(v / 100.)))
                    .or_else(|| plain_number(p).map(number_text))
                    .unwrap_or_else(|| p.to_ascii_lowercase())
            })
            .collect();
        return Some(out.join(" "));
    }
    let mut numbers: Vec<f64> = parts
        .iter()
        .map(|p| percent(p).map(|p| p / 100.).or_else(|| plain_number(p)))
        .collect::<Option<_>>()?;
    if numbers.len() == 3 && numbers[2] == 1. {
        numbers.pop();
    }
    if numbers.len() == 2 && numbers[0] == numbers[1] {
        numbers.pop();
    }
    Some(
        numbers
            .into_iter()
            .map(number_text)
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// `translate`: the z left out when it is 0, and the y too when it is 0 then.
fn translate(parts: &[String]) -> Option<String> {
    let mut out: Vec<String> = parts.iter().map(|p| length_text(p)).collect();
    if out.len() == 3 && is_zero(&out[2]) {
        out.pop();
    }
    if out.len() == 2 && is_zero(&out[1]) && !out[1].ends_with('%') {
        out.pop();
    }
    Some(out.join(" "))
}

/// `transform`: the arguments after `, `, the scales and skews in lower case, and the scales
/// of a percentage as numbers.
fn transform(parts: &[String]) -> Option<String> {
    let mut out = Vec::new();
    for part in parts {
        let Some((name, rest)) = part.split_once('(') else {
            out.push(part.to_ascii_lowercase());
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let name = if lower.starts_with("scale") || lower.starts_with("skew") {
            lower
        } else {
            name.to_owned()
        };
        let inner = rest.strip_suffix(')')?;
        let args: Vec<String> = by_commas(&self::parts(inner))
            .into_iter()
            .map(|arg| {
                let text = join(arg);
                if let Some(m) = math(&text) {
                    m
                } else if name.starts_with("scale")
                    && let Some(p) = percent(&text)
                {
                    number_text(p / 100.)
                } else {
                    text
                }
            })
            .collect();
        out.push(format!("{name}({})", args.join(", ")));
    }
    Some(out.join(" "))
}

// ─── Grids ──────────────────────────────────────────────────────────────────────────────────

/// One `<grid-line>`: `span`, the number and the name, in that order; a `span 1` with a name
/// has no number.
fn grid_line(parts: &[String]) -> Option<String> {
    if let [one] = parts
        && one.eq_ignore_ascii_case("auto")
    {
        return Some("auto".to_owned());
    }
    let (mut span, mut number, mut name) = (false, None, None);
    for part in parts {
        if part.eq_ignore_ascii_case("span") {
            span = true;
        } else if let Some(n) = plain_number(part) {
            number = Some(number_text(n));
        } else if let Some(math) = math(part) {
            number = Some(math);
        } else if part.contains('(') {
            return None;
        } else {
            name = Some(part.clone());
        }
    }
    if span && number.as_deref() == Some("1") && name.is_some() {
        number = None;
    }
    let mut out = Vec::new();
    if span {
        out.push("span".to_owned());
    }
    out.extend(number);
    out.extend(name);
    Some(out.join(" "))
}

/// Whether a grid line is a name alone, which a line left out after it repeats.
fn is_line_name(line: &str) -> bool {
    !line.contains(' ') && line != "auto" && plain_number(line).is_none()
}

/// `grid-row`, `grid-column` (`count` 2) and `grid-area` (4): the lines, those left out at the
/// end that would be filled in as they are.
fn grid_lines(parts: &[String], count: usize) -> Option<String> {
    let lines: Vec<String> = by_slashes(parts)
        .into_iter()
        .map(grid_line)
        .collect::<Option<_>>()?;
    if lines.is_empty() || lines.len() > count {
        return None;
    }
    let fill = |of: &str| {
        if is_line_name(of) {
            of.to_owned()
        } else {
            "auto".to_owned()
        }
    };
    let mut lines = lines;
    if count == 2 {
        if lines.len() == 2 && lines[1] == fill(&lines[0]) {
            lines.pop();
        }
    } else {
        // Row start, column start, row end, column end: a column end left out is the column
        // start's, the others the row start's.
        loop {
            let n = lines.len();
            let filled = match n {
                4 => fill(&lines[1]),
                3 | 2 => fill(&lines[0]),
                _ => break,
            };
            if lines[n - 1] != filled {
                break;
            }
            lines.pop();
        }
    }
    Some(lines.join(" / "))
}

/// The grid templates: `none / none` as `none`, empty `[]` left out and neighbouring line
/// names put together, a lone `0` as `0px`, and an area row's `auto` size left out.
fn grid_template(parts: &[String]) -> Option<String> {
    let lower: Vec<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
    if matches!(lower.as_slice(), [a, slash, b] if a == "none" && slash == "/" && b == "none") {
        return Some("none".to_owned());
    }
    if lower.first().is_some_and(|p| p == "subgrid") {
        // Each `[…]` of a subgrid is a line of its own, an empty one too.
        let out: Vec<String> = parts
            .iter()
            .map(
                |p| match p.strip_prefix('[').and_then(|p| p.strip_suffix(']')) {
                    Some(inner) => format!(
                        "[{}]",
                        inner.split_whitespace().collect::<Vec<_>>().join(" ")
                    ),
                    None => p.to_ascii_lowercase(),
                },
            )
            .collect();
        return Some(out.join(" "));
    }
    let mut out: Vec<String> = Vec::new();
    for part in parts {
        if let Some(inner) = part.strip_prefix('[').and_then(|p| p.strip_suffix(']')) {
            let names: Vec<&str> = inner.split_whitespace().collect();
            if names.is_empty() {
                continue;
            }
            if let Some(last) = out.last_mut()
                && last.starts_with('[')
            {
                last.pop();
                for name in names {
                    last.push(' ');
                    last.push_str(name);
                }
                last.push(']');
            } else {
                out.push(format!("[{}]", names.join(" ")));
            }
        } else if part.eq_ignore_ascii_case("auto")
            && out.last().is_some_and(|p| p.starts_with(['"', '\'']))
        {
            continue;
        } else if part.starts_with(['"', '\'']) {
            out.push(string_text(&string_value(part)?));
        } else {
            out.push(length_text(part));
        }
    }
    Some(out.join(" "))
}

// ─── Animations and transitions ─────────────────────────────────────────────────────────────

const RANGE_NAMES: &[&str] = &[
    "cover",
    "contain",
    "entry",
    "exit",
    "entry-crossing",
    "exit-crossing",
    "scroll",
];

/// One range boundary from `at`: its name and its offset, and where it ends.
fn range_item(parts: &[String], at: usize) -> Option<(Option<String>, Option<String>, usize)> {
    let first = parts.get(at)?;
    let lower = first.to_ascii_lowercase();
    if lower == "normal" {
        return Some((None, Some(lower), at + 1));
    }
    if RANGE_NAMES.contains(&lower.as_str()) {
        let offset = parts.get(at + 1).filter(|p| {
            !matches!(p.as_str(), "," | "/")
                && !is_keyword(p, RANGE_NAMES)
                && !p.eq_ignore_ascii_case("normal")
        });
        return Some(match offset {
            Some(offset) => (Some(lower), Some(length_text(offset)), at + 2),
            None => (Some(lower), None, at + 1),
        });
    }
    Some((None, Some(length_text(first)), at + 1))
}

/// A boundary as written back: a name with its default offset is the name alone.
fn range_text(name: &Option<String>, offset: &Option<String>, default: &str) -> String {
    match (name, offset) {
        (Some(name), Some(offset)) if offset != default => format!("{name} {offset}"),
        (Some(name), _) => name.clone(),
        (None, Some(offset)) => offset.clone(),
        (None, None) => "normal".to_owned(),
    }
}

fn range_list(parts: &[String], default: &str) -> Option<String> {
    let mut out = Vec::new();
    for item in by_commas(parts) {
        let (name, offset, end) = range_item(item, 0)?;
        if end != item.len() {
            return None;
        }
        out.push(range_text(&name, &offset, default));
    }
    Some(out.join(", "))
}

/// `animation-range`: the start, and the end unless it is the one the start implies.
fn animation_range(parts: &[String]) -> Option<String> {
    let mut out = Vec::new();
    for item in by_commas(parts) {
        let (start_name, start_offset, at) = range_item(item, 0)?;
        let start = range_text(&start_name, &start_offset, "0%");
        if at == item.len() {
            out.push(start);
            continue;
        }
        let (end_name, end_offset, end) = range_item(item, at)?;
        if end != item.len() {
            return None;
        }
        let end = range_text(&end_name, &end_offset, "100%");
        let implied = match &start_name {
            Some(name) => end == *name,
            None => end == "normal" || end == "100%",
        };
        out.push(if implied {
            start
        } else {
            format!("{start} {end}")
        });
    }
    Some(out.join(", "))
}

fn animation_name(parts: &[String]) -> Option<String> {
    let mut out = Vec::new();
    for item in by_commas(parts) {
        let [name] = item else {
            return None;
        };
        out.push(if let Some(text) = string_value(name) {
            let reserved = text.eq_ignore_ascii_case("none") || is_keyword(&text, RESERVED);
            if is_ident(&text) && !reserved {
                text
            } else {
                return None;
            }
        } else if name.eq_ignore_ascii_case("none") {
            "none".to_owned()
        } else {
            name.clone()
        });
    }
    Some(out.join(", "))
}

/// An easing function as written back: `step-start` is `steps(1, start)`, and a `steps()`
/// that jumps at the end does not say so.
fn easing_text(part: &str) -> String {
    let lower = part.to_ascii_lowercase();
    match lower.as_str() {
        "step-start" => return "steps(1, start)".to_owned(),
        "step-end" => return "steps(1)".to_owned(),
        _ => {}
    }
    if let Some(inner) = lower
        .strip_prefix("steps(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let args: Vec<&str> = inner.split(',').map(str::trim).collect();
        return match args.as_slice() {
            [n] | [n, "end" | "jump-end"] => format!("steps({n})"),
            [n, position] => format!("steps({n}, {position})"),
            _ => lower,
        };
    }
    if let Some((name, rest)) = lower.split_once('(') {
        let inner = rest.trim_end_matches(')');
        let args: Vec<&str> = inner.split(',').map(str::trim).collect();
        return format!("{name}({})", args.join(", "));
    }
    lower
}

fn timing_list(parts: &[String]) -> Option<String> {
    let mut out = Vec::new();
    for item in by_commas(parts) {
        let [one] = item else {
            return None;
        };
        out.push(easing_text(one));
    }
    Some(out.join(", "))
}

fn is_time(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    lower
        .strip_suffix("ms")
        .or_else(|| lower.strip_suffix('s'))
        .is_some_and(|n| plain_number(n).is_some())
}

fn is_easing(part: &str) -> bool {
    let lower = part.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "linear" | "ease" | "ease-in" | "ease-out" | "ease-in-out" | "step-start" | "step-end"
    ) || ["cubic-bezier(", "steps(", "linear("]
        .iter()
        .any(|f| lower.starts_with(f))
}

/// `transition`: property, duration, easing, delay and behavior in that order, those that are
/// the initial ones left out.
fn transition(parts: &[String]) -> Option<String> {
    let mut out = Vec::new();
    for item in by_commas(parts) {
        let (mut property, mut duration, mut easing, mut delay, mut behavior) =
            (None, None, None, None, None);
        for part in item {
            let lower = part.to_ascii_lowercase();
            if is_time(part) {
                if duration.is_none() {
                    duration = Some(lower);
                } else if delay.is_none() {
                    delay = Some(lower);
                } else {
                    return None;
                }
            } else if is_easing(part) && easing.is_none() {
                easing = Some(easing_text(part));
            } else if (lower == "normal" || lower == "allow-discrete") && behavior.is_none() {
                behavior = Some(lower);
            } else if property.is_none() {
                property = Some(if lower == "all" || lower == "none" {
                    lower
                } else {
                    part.clone()
                });
            } else {
                return None;
            }
        }
        let zero = |t: &Option<String>| t.as_deref().is_none_or(is_zero);
        let mut words = Vec::new();
        if let Some(p) = property.filter(|p| p != "all") {
            words.push(p);
        }
        if !zero(&duration) || !zero(&delay) {
            words.push(duration.unwrap_or_else(|| "0s".to_owned()));
        }
        if let Some(e) = easing.filter(|e| e != "ease") {
            words.push(e);
        }
        if !zero(&delay) {
            words.extend(delay);
        }
        if let Some(b) = behavior.filter(|b| b != "normal") {
            words.push(b);
        }
        if words.is_empty() {
            words.push("all".to_owned());
        }
        out.push(words.join(" "));
    }
    Some(out.join(", "))
}

/// `grid-template-areas`: `none` or quoted row strings with runs of internal whitespace collapsed
/// to a single space and double quotes normalized (CSS Grid 1 §7.3).
fn grid_template_areas(parts: &[String]) -> Option<String> {
    if parts.len() == 1 && parts[0].eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let mut rows = Vec::with_capacity(parts.len());
    for part in parts {
        let bytes = part.as_bytes();
        if bytes.len() < 2
            || !matches!(bytes[0], b'"' | b'\'')
            || bytes[0] != bytes[bytes.len() - 1]
        {
            return None;
        }
        let inner = &part[1..part.len() - 1];
        let cols: Vec<&str> = inner.split_whitespace().collect();
        if cols.is_empty() {
            return None;
        }
        rows.push(format!("\"{}\"", cols.join(" ")));
    }
    (!rows.is_empty()).then(|| rows.join(" "))
}

#[cfg(test)]
mod tests;
