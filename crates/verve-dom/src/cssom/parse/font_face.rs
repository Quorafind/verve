//! The descriptors of `@font-face` and `@font-palette-values` read and written back (CSS Fonts 4
//! §4 and §9.2): for the rules of a sheet, and for a `FontFace` a script makes.

use std::ops::RangeInclusive;

use super::Reader;
use super::declarations::{family_names, space_separated};
use crate::css::{color_value, split_slices, unquote};
use crate::cssom::selector_text::serialize_string;

/// The value of `@font-face`'s descriptor `name` as kept, or `None` when the descriptor does not
/// take `value`.
pub(crate) fn font_face_descriptor(name: &str, value: &str) -> Option<String> {
    let value = value.trim();
    let parts = space_separated(value);
    match name {
        "font-family" => match family_names(value)?.as_slice() {
            [family] => Some(family.clone()),
            _ => None,
        },
        "src" => {
            let sources: Vec<String> = font_sources(value).into_iter().map(|s| s.text).collect();
            (!sources.is_empty()).then(|| sources.join(", "))
        }
        "unicode-range" => {
            let ranges = unicode_ranges(value)?;
            let written = ranges.into_iter().map(|range| {
                let (start, end) = range.into_inner();
                if start == end {
                    format!("U+{start:X}")
                } else {
                    format!("U+{start:X}-{end:X}")
                }
            });
            Some(written.collect::<Vec<_>>().join(", "))
        }
        "font-weight" => range("font-weight", &parts, |part| {
            matches!(part.to_ascii_lowercase().as_str(), "normal" | "bold")
                || number_calc(part)
                || part
                    .parse::<f64>()
                    .is_ok_and(|n| (1.0..=1000.0).contains(&n))
        }),
        "font-stretch" | "font-width" => range("font-stretch", &parts, |part| {
            WIDTH_KEYWORDS.contains(&part.to_ascii_lowercase().as_str()) || is_percentage(part)
        }),
        "font-style" => font_face_style(&parts),
        "font-display" => keyword(value, &["auto", "block", "swap", "fallback", "optional"]),
        "ascent-override" | "descent-override" | "line-gap-override" => {
            keyword(value, &["normal"]).or_else(|| is_percentage(value).then(|| value.to_owned()))
        }
        "size-adjust" => is_percentage(value).then(|| value.to_owned()),
        // These take what the property of the name takes, less the CSS-wide keywords.
        "font-variant"
        | "font-feature-settings"
        | "font-variation-settings"
        | "font-language-override" => (!is_css_wide(value)
            && crate::css::checked_grammar(name, value) == Some(true))
        .then(|| value.to_owned()),
        "font-named-instance" => (!value.is_empty()).then(|| value.to_owned()),
        _ => None,
    }
}

/// The value of `@font-palette-values`' descriptor `name` as kept, or `None` when the descriptor
/// does not take `value` (CSS Fonts 4 §9.2).
pub(super) fn palette_descriptor(name: &str, value: &str) -> Option<String> {
    let value = value.trim();
    let index = |text: &str| text.parse::<u32>().ok().map(|n| n.to_string());
    match name {
        "font-family" => Some(family_names(value)?.join(", ")),
        "base-palette" => keyword(value, &["light", "dark"]).or_else(|| index(value)),
        "override-colors" => {
            let mut out = Vec::new();
            for entry in split_slices(value, |c| c == ',') {
                let (at, color) = entry.trim().split_once(char::is_whitespace)?;
                let color = color_value::parse(color.trim())?;
                // Only a colour that is the same everywhere: `currentcolor` and the system's
                // colours are not.
                if matches!(color, color_value::Value::System(_)) {
                    return None;
                }
                color_value::resolve(&color, None, false)?;
                out.push(format!(
                    "{} {}",
                    index(at)?,
                    color_value::specified_text(&color)
                ));
            }
            (!out.is_empty()).then(|| out.join(", "))
        }
        _ => None,
    }
}

/// `value` in lower case when it is one of `words`.
fn keyword(value: &str, words: &[&str]) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    words.contains(&lower.as_str()).then_some(lower)
}

fn is_css_wide(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
    )
}

/// A percentage that is not negative, or a `calc()` that comes to one.
fn is_percentage(part: &str) -> bool {
    percent_calc(part)
        || part
            .strip_suffix('%')
            .and_then(|n| n.parse::<f64>().ok())
            .is_some_and(|n| n >= 0.0)
}

/// One source of a `src` descriptor.
pub(crate) struct FontSource {
    /// The source as it is written back.
    pub text: String,
    /// The address of a `url()`; `None` for a `local()` font.
    pub url: Option<String>,
}

/// The sources of a `src` this engine can load, in order. One that does not parse, or whose
/// `format()` or `tech()` is not supported, is left out and spoils none of the others (CSS Fonts 4
/// §4.3.1).
pub(crate) fn font_sources(src: &str) -> Vec<FontSource> {
    split_slices(src, |c| c == ',')
        .into_iter()
        .filter_map(font_source)
        .collect()
}

fn font_source(text: &str) -> Option<FontSource> {
    let mut parts = calls(text)?.into_iter().peekable();
    let (first, inside) = parts.next()?;
    if first == "local" {
        let name = local_name(inside)?;
        return parts.next().is_none().then(|| FontSource {
            text: format!("local({})", serialize_string(&name)),
            url: None,
        });
    }
    if first != "url" {
        return None;
    }
    let url = match unquote(inside) {
        Some(url) => url,
        None if inside.contains(|c: char| c.is_whitespace() || "\"'(".contains(c)) => return None,
        None => inside.to_owned(),
    };
    let mut text = format!("url({})", serialize_string(&url));
    if let Some((_, format)) = parts.next_if(|(name, _)| name == "format") {
        text.push_str(&format!(
            " format({})",
            serialize_string(&font_format(format)?)
        ));
    }
    if let Some((_, tech)) = parts.next_if(|(name, _)| name == "tech") {
        let known = |word: &str| keyword(word.trim(), TECHNOLOGIES);
        let tech: Option<Vec<String>> = tech.split(',').map(known).collect();
        text.push_str(&format!(" tech({})", tech?.join(", ")));
    }
    parts.next().is_none().then_some(FontSource {
        text,
        url: Some(url),
    })
}

/// What a `format()` may name: the word or the string, and as a string the older names of
/// variable fonts.
const FORMATS: &[&str] = &["collection", "opentype", "truetype", "woff", "woff2"];
const VARIABLE_FORMATS: &[&str] = &[
    "opentype-variations",
    "truetype-variations",
    "woff-variations",
    "woff2-variations",
];
/// What a `tech()` may ask for that the text systems do.
const TECHNOLOGIES: &[&str] = &[
    "features-aat",
    "features-opentype",
    "variations",
    "palettes",
    "color-colrv0",
    "color-colrv1",
    "color-cbdt",
    "color-sbix",
];

fn font_format(text: &str) -> Option<String> {
    match unquote(text) {
        Some(name) => keyword(&name, FORMATS)
            .or_else(|| keyword(&name, VARIABLE_FORMATS))
            .map(|_| name),
        None => keyword(text, FORMATS),
    }
}

/// The name in a `local()`: a string, or identifiers that are not one CSS-wide keyword alone.
fn local_name(text: &str) -> Option<String> {
    if let Some(name) = unquote(text) {
        return Some(name);
    }
    let mut reader = Reader::new(text);
    let mut words = Vec::new();
    loop {
        reader.skip_space();
        if reader.done() {
            break;
        }
        words.push(reader.ident()?);
    }
    match words.as_slice() {
        [] => None,
        [one] if is_css_wide(one) => None,
        _ => Some(words.join(" ")),
    }
}

/// `text` as calls one after another (`url(a.woff) format(woff)`): the lower-case name of each and
/// what is in its parentheses, trimmed. `None` for text with anything else in it.
fn calls(text: &str) -> Option<Vec<(String, &str)>> {
    let mut rest = text.trim();
    let mut out = Vec::new();
    while !rest.is_empty() {
        let open = rest.find('(')?;
        let name = &rest[..open];
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
        let close = open + closing(&rest[open..])?;
        out.push((name.to_ascii_lowercase(), rest[open + 1..close].trim()));
        rest = rest[close + 1..].trim_start();
    }
    Some(out)
}

/// Where the parenthesis `text` opens with is closed, those in quotes left aside.
fn closing(text: &str) -> Option<usize> {
    let (mut depth, mut quote, mut escaped) = (0, None, false);
    for (at, c) in text.char_indices() {
        match (quote, c) {
            _ if escaped => escaped = false,
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// The code points a `unicode-range` names (`U+0-7F, U+4??`), or `None` when one of its ranges is
/// not a range of Unicode (CSS Syntax 3 §7).
pub(crate) fn unicode_ranges(text: &str) -> Option<Vec<RangeInclusive<u32>>> {
    let hex = |digits: &str| {
        let written = (1..=6).contains(&digits.len());
        (written && digits.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| u32::from_str_radix(digits, 16).ok())
            .flatten()
    };
    let ranges: Option<Vec<_>> = text
        .split(',')
        .map(|range| {
            let range = range.trim();
            let digits = range
                .strip_prefix("U+")
                .or_else(|| range.strip_prefix("u+"))?;
            let known = digits.trim_end_matches('?');
            let (start, end) = match digits.split_once('-') {
                Some((start, end)) => (hex(start)?, hex(end)?),
                None => {
                    let any = digits.len() - known.len();
                    let with = |digit: &str| hex(&format!("{known}{}", digit.repeat(any)));
                    (with("0")?, with("F")?)
                }
            };
            (start <= end && end <= 0x10_FFFF).then_some(start..=end)
        })
        .collect();
    ranges.filter(|ranges| !ranges.is_empty())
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
fn range(property: &str, parts: &[String], each: impl Fn(&str) -> bool) -> Option<String> {
    match parts {
        [one] if one.eq_ignore_ascii_case("auto") => Some("auto".to_owned()),
        [one] if each(one) => Some(simplified(property, one)),
        [low, high] if each(low) && each(high) => {
            let a = simplified(property, low);
            let b = simplified(property, high);
            Some(if a == b { a } else { format!("{a} {b}") })
        }
        _ => None,
    }
}

/// A `calc()` with what can be worked out of it worked out; anything else as it is.
fn simplified(property: &str, part: &str) -> String {
    let math = part.contains('(');
    math.then(|| crate::css::specified_text(property, part))
        .flatten()
        .unwrap_or_else(|| part.to_owned())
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
                    if !(inner.contains("deg")
                        || inner.contains("rad")
                        || inner.contains("grad")
                        || inner.contains("turn"))
                    {
                        return None;
                    }
                    let folded =
                        crate::css::specified_math_text(written).unwrap_or_else(|| written.clone());
                    let folded_deg = folded
                        .strip_prefix("calc(")
                        .and_then(|s| s.strip_suffix(')'))
                        .and_then(angle_degrees);
                    if let Some(val) = folded_deg
                        && !(-90.0..=90.0).contains(&val)
                    {
                        return None;
                    }
                    degrees.push((folded_deg, folded));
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
