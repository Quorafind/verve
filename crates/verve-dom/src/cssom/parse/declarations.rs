//! Declaration blocks read: a style rule's declarations and the descriptors of each
//! at-rule's block, checked as the rule keeps them; `@font-feature-values`' blocks and
//! family names.

use super::preludes::{quoted_at, split_commas};
use super::{Raw, Reader};
use crate::cssom::{Body, Decl};

/// A value's text and whether it ends in `!important`.
pub(super) fn split_important(text: &str) -> (&str, bool) {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(stem) = lower.strip_suffix("important") {
        let stem = stem.trim_end();
        if let Some(stem) = stem.strip_suffix('!') {
            return (trimmed[..stem.len()].trim(), true);
        }
    }
    (trimmed, false)
}

/// A property declaration's value as a style rule keeps it, or `None` when the property
/// does not take it.
pub(crate) fn valid_declaration(name: &str, value: &str) -> Option<String> {
    if name.starts_with("--") {
        return (name.len() > 2 && crate::css::substitutions_parse(value))
            .then(|| crate::css::custom_value(value).to_owned());
    }
    let value = value.trim();
    // A value that refers to a custom property is checked once it is substituted: any the
    // property is known for stands, an unclosed `var(` at the end of the sheet and all.
    if refers_to_custom(value) {
        return (crate::css::supports::declaration_supported(name, "inherit")
            && crate::css::substitutions_parse(value))
        .then(|| value.to_owned());
    }
    if value.is_empty() || !crate::css::supports::declaration_supported(name, value) {
        return None;
    }
    crate::cssom::checked_value(name, value)
}

/// Whether `value` has a `var(--name…)` in it.
fn refers_to_custom(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.match_indices("var(").any(|(at, found)| {
        let before = lower[..at].chars().last();
        before.is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            && lower[at + found.len()..].trim_start().starts_with("--")
    })
}

/// A descriptor of an at-rule's block (`src` of `@font-face`, `system` of `@counter-style`):
/// kept when it is one the rule has and its value is not empty.
pub(super) fn descriptor(known: &'static [&'static str]) -> impl Fn(&str, &str) -> Option<String> {
    move |name, value| {
        let value = value.trim();
        (known.contains(&name) && !value.is_empty()).then(|| value.to_owned())
    }
}

/// An `@font-face` descriptor's value as kept, or `None` when the descriptor does not take
/// it. `font-weight`, `font-width` and `font-style` take a range (`100 900`) or `auto`; the
/// rest are kept as written.
pub(super) fn font_face_descriptor(name: &str, value: &str) -> Option<String> {
    let value = value.trim();
    if !FONT_FACE.contains(&name) || value.is_empty() {
        return None;
    }
    let parts = space_separated(value);
    match name {
        "font-weight" => range(&parts, |part| {
            matches!(part.to_ascii_lowercase().as_str(), "normal" | "bold")
                || number_calc(part)
                || part
                    .parse::<f64>()
                    .is_ok_and(|n| (1.0..=1000.0).contains(&n))
        }),
        "font-stretch" | "font-width" => range(&parts, |part| {
            WIDTH_KEYWORDS.contains(&part.to_ascii_lowercase().as_str())
                || percent_calc(part)
                || part
                    .strip_suffix('%')
                    .and_then(|n| n.parse::<f64>().ok())
                    .is_some_and(|n| n >= 0.0)
        }),
        "font-style" => font_face_style(&parts),
        _ => Some(value.to_owned()),
    }
}

const WIDTH_KEYWORDS: &[&str] = &[
    "ultra-condensed",
    "extra-condensed",
    "condensed",
    "semi-condensed",
    "normal",
    "semi-expanded",
    "expanded",
    "extra-expanded",
    "ultra-expanded",
];

/// `auto`, or one or two values `each` takes; two the same are written once.
fn range(parts: &[String], each: impl Fn(&str) -> bool) -> Option<String> {
    match parts {
        [one] if one.eq_ignore_ascii_case("auto") => Some("auto".to_owned()),
        [one] if each(one) => Some(one.clone()),
        [low, high] if each(low) && each(high) => Some(if low == high {
            low.clone()
        } else {
            format!("{low} {high}")
        }),
        _ => None,
    }
}

/// `calc()` of plain numbers.
fn number_calc(part: &str) -> bool {
    part.to_ascii_lowercase().starts_with("calc(")
        && part[5..]
            .chars()
            .all(|c| c.is_ascii_digit() || " .+-*/()".contains(c))
}

/// `calc()` of percentages, and numbers only beside them.
fn percent_calc(part: &str) -> bool {
    part.to_ascii_lowercase().starts_with("calc(")
        && part.contains('%')
        && part[5..]
            .chars()
            .all(|c| c.is_ascii_digit() || " .+-*/()%".contains(c))
}

/// `@font-face`'s `font-style`: `auto`, `normal`, `italic`, or `oblique` with up to two angles
/// from -90deg to 90deg (none, or nothing but zero, is `normal`).
fn font_face_style(parts: &[String]) -> Option<String> {
    let lower: Vec<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
    let words: Vec<&str> = lower.iter().map(String::as_str).collect();
    match words.as_slice() {
        [one @ ("auto" | "normal" | "italic" | "oblique")] => Some((*one).to_owned()),
        ["oblique", angles @ ..] if !angles.is_empty() && angles.len() <= 2 => {
            let mut degrees = Vec::new();
            for (angle, written) in angles.iter().zip(&parts[1..]) {
                if let Some(inner) = angle.strip_prefix("calc(") {
                    if !(inner.contains("deg") || inner.contains("rad") || inner.contains("turn")) {
                        return None;
                    }
                    degrees.push((None, written.clone()));
                    continue;
                }
                let value = angle_degrees(angle)?;
                if !(-90.0..=90.0).contains(&value) {
                    return None;
                }
                degrees.push((Some(value), written.clone()));
            }
            if degrees.iter().all(|(d, _)| *d == Some(0.0)) {
                return Some("normal".to_owned());
            }
            if degrees.len() == 2 && degrees[0].1 == degrees[1].1 {
                degrees.pop();
            }
            let angles: Vec<String> = degrees.into_iter().map(|(_, text)| text).collect();
            Some(format!("oblique {}", angles.join(" ")))
        }
        _ => None,
    }
}

/// An angle (`20deg`, `0.5rad`, `0.25turn`, `100grad`) in degrees.
fn angle_degrees(text: &str) -> Option<f64> {
    let (number, unit) = text
        .find(|c: char| c.is_ascii_alphabetic())
        .map(|at| text.split_at(at))?;
    let number: f64 = number.parse().ok()?;
    Some(match unit {
        "deg" => number,
        "rad" => number.to_degrees(),
        "grad" => number * 0.9,
        "turn" => number * 360.0,
        _ => return None,
    })
}

/// `text`'s parts between runs of white space outside parentheses.
pub(super) fn space_separated(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        if c.is_whitespace() && depth == 0 {
            if !part.is_empty() {
                parts.push(std::mem::take(&mut part));
            }
        } else {
            part.push(c);
        }
    }
    if !part.is_empty() {
        parts.push(part);
    }
    parts
}

/// A declaration's check: the value as it is kept (`name`, `value`), or `None` when invalid.
pub(crate) type Check = Box<dyn Fn(&str, &str) -> Option<String>>;

/// The check a declaration in the rule `body` goes through: a style property's, or the
/// descriptors of an at-rule's.
pub(crate) fn checker(body: &Body) -> Check {
    match body {
        Body::FontFace { .. } => Box::new(font_face_descriptor),
        Body::Page { .. } => Box::new(page_declaration),
        Body::CounterStyle { .. } => Box::new(descriptor(COUNTER_STYLE)),
        Body::Property { .. } => Box::new(descriptor(PROPERTY)),
        Body::FontPaletteValues { .. } => Box::new(descriptor(PALETTE)),
        _ => Box::new(valid_declaration),
    }
}

/// A rule's declaration block's text (`style.cssText`) read as `check` takes it.
pub(crate) fn declarations_checked(
    text: &str,
    check: &dyn Fn(&str, &str) -> Option<String>,
) -> Vec<Decl> {
    declarations_with(text, check, put)
}

/// How many numbers a name in each kind of feature block may have.
const FEATURE_LIMITS: [usize; 7] = [1, 1, 1, 1, 2, usize::MAX, 1];

/// `@font-feature-values families { … }`: its `font-display` and feature blocks; at-rules of
/// other names, and anything else, are left out. `None` when the families are no list of
/// family names.
pub(super) fn feature_values_rule(prelude: &str, block: &str) -> Option<Body> {
    let families = family_names(prelude)?;
    let mut values: Vec<crate::cssom::FeatureValues> =
        vec![Vec::new(); crate::cssom::FEATURE_KINDS.len()];
    let mut font_display = None;
    let mut reader = Reader::new(block);
    loop {
        reader.skip_space();
        let start = reader.at;
        match reader.peek() {
            None => break,
            Some(';') => reader.at += 1,
            Some('@') => {
                if let Some(Some(Raw::At {
                    name,
                    prelude,
                    block: Some(block),
                })) = reader.next_rule(true)
                    && prelude.trim().is_empty()
                    && let Some(kind) = crate::cssom::FEATURE_KINDS
                        .iter()
                        .position(|known| known.eq_ignore_ascii_case(&name))
                {
                    feature_declarations(&block, FEATURE_LIMITS[kind], &mut values[kind]);
                }
            }
            _ => {
                let check = |name: &str, value: &str| {
                    let value = value.trim().to_ascii_lowercase();
                    (name == "font-display"
                        && matches!(
                            value.as_str(),
                            "auto" | "block" | "swap" | "fallback" | "optional"
                        ))
                    .then_some(value)
                };
                match reader.declaration(&check) {
                    Some(Some(decl)) => font_display = Some(decl.value),
                    Some(None) => {}
                    None => {
                        reader.at = start;
                        let _ = reader.next_rule(true);
                    }
                }
            }
        }
        if reader.at == start {
            reader.at += 1;
        }
    }
    Some(Body::FontFeatureValues {
        families,
        font_display,
        values,
    })
}

/// A feature block's `name: numbers;` declarations into `out`: a name given again takes the
/// new numbers in its first place; a declaration with other than one to `limit` whole numbers
/// is left out.
fn feature_declarations(text: &str, limit: usize, out: &mut crate::cssom::FeatureValues) {
    let mut reader = Reader::new(text);
    loop {
        reader.skip_space();
        let start = reader.at;
        if reader.done() {
            break;
        }
        if reader.peek() == Some(';') {
            reader.at += 1;
            continue;
        }
        let name = reader.ident();
        reader.skip_space();
        let named = name.is_some() && reader.peek() == Some(':');
        if named {
            reader.at += 1;
        }
        let read = reader.component_text(&[';'], true);
        if reader.peek() == Some(';') {
            reader.at += 1;
        }
        if let (true, Some(name), Some(numbers)) = (named, name, feature_numbers(&read.text, limit))
        {
            match out.iter_mut().find(|(known, _)| *known == name) {
                Some(entry) => entry.1 = numbers,
                None => out.push((name, numbers)),
            }
        }
        if reader.at == start {
            reader.at += 1;
        }
    }
}

/// One to `limit` whole numbers, not below zero, between white space.
pub(crate) fn feature_numbers(text: &str, limit: usize) -> Option<Vec<u32>> {
    let numbers: Option<Vec<u32>> = text
        .split_ascii_whitespace()
        .map(|word| {
            word.chars()
                .all(|c| c.is_ascii_digit())
                .then(|| word.parse::<u32>().ok())
                .flatten()
        })
        .collect();
    numbers.filter(|n| !n.is_empty() && n.len() <= limit)
}

/// A list of family names (`bongo, "super bongo", bongo the supreme`) each as written back:
/// a string, or names that are not a generic family's nor a keyword.
pub(crate) fn family_names(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for piece in split_commas(text) {
        let piece = piece.trim();
        if piece.starts_with(['"', '\'']) {
            let (name, rest) = quoted_at(piece)?;
            if !rest.trim().is_empty() {
                return None;
            }
            out.push(crate::cssom::selector_text::serialize_string(&name));
            continue;
        }
        let mut reader = Reader::new(piece);
        let mut words = Vec::new();
        loop {
            reader.skip_space();
            if reader.done() {
                break;
            }
            words.push(reader.ident()?);
        }
        let generic = |word: &str| {
            matches!(
                word.to_ascii_lowercase().as_str(),
                "serif"
                    | "sans-serif"
                    | "cursive"
                    | "fantasy"
                    | "monospace"
                    | "system-ui"
                    | "emoji"
                    | "math"
                    | "fangsong"
                    | "ui-serif"
                    | "ui-sans-serif"
                    | "ui-monospace"
                    | "ui-rounded"
                    | "initial"
                    | "inherit"
                    | "unset"
                    | "default"
                    | "revert"
                    | "revert-layer"
            )
        };
        match words.as_slice() {
            [] => return None,
            [one] if generic(one) || one.starts_with("--") => return None,
            _ => {}
        }
        let written: Vec<String> = words
            .iter()
            .map(|word| crate::cssom::selector_text::serialize_identifier(word))
            .collect();
        out.push(written.join(" "));
    }
    (!out.is_empty()).then_some(out)
}

const FONT_FACE: &[&str] = &[
    "font-family",
    "src",
    "font-style",
    "font-weight",
    "font-stretch",
    "font-width",
    "font-display",
    "unicode-range",
    "font-feature-settings",
    "font-variation-settings",
    "font-named-instance",
    "font-language-override",
    "ascent-override",
    "descent-override",
    "line-gap-override",
    "size-adjust",
];
pub(super) const COUNTER_STYLE: &[&str] = &[
    "system",
    "symbols",
    "additive-symbols",
    "negative",
    "prefix",
    "suffix",
    "range",
    "pad",
    "speak-as",
    "fallback",
];
pub(super) const PROPERTY: &[&str] = &["syntax", "inherits", "initial-value"];
pub(super) const PALETTE: &[&str] = &["font-family", "base-palette", "override-colors"];

/// `@page`'s declarations: properties, and its own `size`, `page-orientation`, `marks` and
/// `bleed`.
pub(super) fn page_declaration(name: &str, value: &str) -> Option<String> {
    if matches!(name, "size" | "page-orientation" | "marks" | "bleed") {
        let value = value.trim();
        return (!value.is_empty()).then(|| value.to_owned());
    }
    valid_declaration(name, value)
}

/// Declarations between `;`s, each kept when `check` takes it; a later one of a property
/// replaces an earlier, unless only the earlier is `!important`.
pub(super) fn declarations_with(
    text: &str,
    check: &dyn Fn(&str, &str) -> Option<String>,
    keep: fn(&mut Vec<Decl>, Decl),
) -> Vec<Decl> {
    let mut reader = Reader::new(text);
    let mut out: Vec<Decl> = Vec::new();
    loop {
        reader.skip_space();
        match reader.peek() {
            None => break,
            Some(';') => {
                reader.at += 1;
                continue;
            }
            Some('@') => {
                let _ = reader.next_rule(true);
                continue;
            }
            _ => {}
        }
        let start = reader.at;
        match reader.declaration(check) {
            Some(Some(decl)) => keep(&mut out, decl),
            Some(None) => {}
            None => {
                // No declaration: what is there up to the next `;` is dropped, a stray `}`
                // with it (no block is open for it to close).
                reader.at = start;
                while reader.component_text(&[';'], true).stop == Some('}') {
                    reader.at += 1;
                }
            }
        }
    }
    out
}

/// Puts `decl` in a block being read: in place of one of its property, unless that one is
/// `!important` and it is not.
pub(super) fn put(out: &mut Vec<Decl>, decl: Decl) {
    if let Some(at) = out.iter().position(|d| d.name == decl.name) {
        if out[at].important && !decl.important {
            return;
        }
        out.remove(at);
    }
    out.push(decl);
}

/// A style declaration block's text (`cssText`) read into declarations.
pub(crate) fn parse_declarations(text: &str) -> Vec<Decl> {
    declarations_with(text, &valid_declaration, put)
}

/// The declarations in `text` (a `style` attribute's) as written, every one of a property
/// kept: whether what each says is understood is the cascade's to judge, an earlier one
/// standing in for a later it cannot read.
pub(crate) fn split_declarations(text: &str) -> Vec<Decl> {
    let check = |name: &str, value: &str| {
        if name == "--" || !crate::css::substitutions_parse(value) {
            return None;
        }
        if name.starts_with("--") {
            return Some(crate::css::custom_value(value).to_owned());
        }
        let value = value.trim();
        if value.is_empty() || (name == "float" && !crate::css::valid_float_value(value)) {
            return None;
        }
        Some(value.to_owned())
    };
    declarations_with(text, &check, |out, decl| out.push(decl))
}
