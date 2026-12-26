//! Colours parsed strictly: keywords, hex colours, the colour functions in their modern
//! and comma syntaxes, relative colours and `color-mix()`.

use super::resolve::SYSTEM_COLORS;
use super::write::number_text;
use super::{Color, HueMethod, Mix, Notation, Relative, Space, Term, Value, Weight};
use crate::css::calc::color_math;
use crate::css::syntax::matching_parenthesis;

/// One piece of a colour function's arguments.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Token {
    Ident(String),
    /// A number, with its unit (`%`, `deg`…), as written.
    Number(f64, String),
    Function(String, String),
    Hash(String),
    Comma,
    Slash,
}

/// The arguments split into tokens; `None` for text that is not one (an unclosed function, a
/// stray character).
#[allow(clippy::too_many_lines)]
pub(super) fn tokens(text: &str) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c.is_whitespace() {
            at += 1;
            continue;
        }
        if c == '/' && chars.get(at + 1) == Some(&'*') {
            let rest: String = chars[at + 2..].iter().collect();
            let end = rest.find("*/")?;
            at += 2 + rest[..end].chars().count() + 2;
            continue;
        }
        match c {
            ',' => {
                out.push(Token::Comma);
                at += 1;
                continue;
            }
            '/' => {
                out.push(Token::Slash);
                at += 1;
                continue;
            }
            '#' => {
                let start = at + 1;
                at = start;
                while at < chars.len() && (chars[at].is_alphanumeric() || chars[at] == '-') {
                    at += 1;
                }
                out.push(Token::Hash(chars[start..at].iter().collect()));
                continue;
            }
            _ => {}
        }
        let starts_number = c.is_ascii_digit()
            || (c == '.' && chars.get(at + 1).is_some_and(char::is_ascii_digit))
            || ((c == '+' || c == '-')
                && (chars.get(at + 1).is_some_and(char::is_ascii_digit)
                    || (chars.get(at + 1) == Some(&'.')
                        && chars.get(at + 2).is_some_and(char::is_ascii_digit))));
        if starts_number {
            let start = at;
            if matches!(c, '+' | '-') {
                at += 1;
            }
            while chars.get(at).is_some_and(char::is_ascii_digit) {
                at += 1;
            }
            if chars.get(at) == Some(&'.') && chars.get(at + 1).is_some_and(char::is_ascii_digit) {
                at += 1;
                while chars.get(at).is_some_and(char::is_ascii_digit) {
                    at += 1;
                }
            }
            if at < chars.len()
                && (chars[at] == 'e' || chars[at] == 'E')
                && (chars.get(at + 1).is_some_and(char::is_ascii_digit)
                    || (matches!(chars.get(at + 1), Some('+' | '-'))
                        && chars.get(at + 2).is_some_and(char::is_ascii_digit)))
            {
                at += 2;
                while at < chars.len() && chars[at].is_ascii_digit() {
                    at += 1;
                }
            }
            let number: String = chars[start..at].iter().collect();
            let value: f64 = number.parse().ok()?;
            let unit_start = at;
            if at < chars.len() && chars[at] == '%' {
                at += 1;
            } else {
                while at < chars.len() && (chars[at].is_ascii_alphabetic()) {
                    at += 1;
                }
            }
            let unit: String = chars[unit_start..at].iter().collect();
            out.push(Token::Number(value, unit.to_ascii_lowercase()));
            continue;
        }
        if c.is_alphabetic() || c == '-' || c == '_' {
            let start = at;
            while at < chars.len()
                && (chars[at].is_alphanumeric() || chars[at] == '-' || chars[at] == '_')
            {
                at += 1;
            }
            let name: String = chars[start..at]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase();
            if at < chars.len() && chars[at] == '(' {
                let text: String = chars[at..].iter().collect();
                let close = matching_parenthesis(&text, 0)?;
                let inner: String = text[1..close].to_owned();
                at += text[..=close].chars().count();
                out.push(Token::Function(name, inner));
            } else {
                out.push(Token::Ident(name));
            }
            continue;
        }
        if c == '(' {
            // A bare parenthesis is no part of a colour.
            return None;
        }
        return None;
    }
    Some(out)
}

const MATH_FUNCTIONS: &[&str] = &[
    "calc", "min", "max", "clamp", "round", "mod", "rem", "sin", "cos", "tan", "asin", "acos",
    "atan", "atan2", "pow", "sqrt", "hypot", "log", "exp", "abs", "sign", "progress",
];

/// A value a mathematical function came to, with the variables (relative channel names)
/// standing for their numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Amount {
    Number(f64),
    Percent(f64),
    Degrees(f64),
}

pub(super) fn evaluate(name: &str, inner: &str, vars: &[(&str, f32)]) -> Option<Amount> {
    let text = format!("{name}({inner})");
    let lower = text.to_ascii_lowercase();
    // `infinity` and `NaN` are numbers here, as the math functions have them.
    let out = color_math(&lower, vars)?;
    let out = out.trim();
    if let Some(number) = out.strip_suffix('%') {
        return Some(Amount::Percent(parse_number(number)?));
    }
    if let Some(number) = out.strip_suffix("deg") {
        return Some(Amount::Degrees(parse_number(number)?));
    }
    if out.ends_with("px") || out.ends_with('s') {
        return None;
    }
    Some(Amount::Number(parse_number(out)?))
}

fn parse_number(text: &str) -> Option<f64> {
    match text.trim() {
        "inf" | "infinity" => Some(f64::INFINITY),
        "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
        "NaN" | "nan" => Some(f64::NAN),
        other => other.parse().ok(),
    }
}

/// Degrees in an angle unit, or `None` for one that is not.
pub(super) fn angle_degrees(value: f64, unit: &str) -> Option<f64> {
    Some(match unit {
        "deg" => value,
        "rad" => value.to_degrees(),
        "grad" => value * 0.9,
        "turn" => value * 360.,
        _ => return None,
    })
}

/// A channel of an absolute colour function: a number, a percentage of `full`, an angle when
/// `hue`, `none` when allowed, or a mathematical function coming to one of those.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Read {
    None,
    Number(f64),
    Percent(f64),
    Degrees(f64),
}

pub(super) fn read(token: &Token) -> Option<Read> {
    Some(match token {
        Token::Ident(word) if word == "none" => Read::None,
        Token::Number(value, unit) if unit.is_empty() => Read::Number(*value),
        Token::Number(value, unit) if unit == "%" => Read::Percent(*value),
        Token::Number(value, unit) => Read::Degrees(angle_degrees(*value, unit)?),
        Token::Function(name, inner) if MATH_FUNCTIONS.contains(&name.as_str()) => {
            match evaluate(name, inner, &[])? {
                Amount::Number(n) => Read::Number(n),
                Amount::Percent(p) => Read::Percent(p),
                Amount::Degrees(d) => Read::Degrees(d),
            }
        }
        _ => return None,
    })
}

/// A number in a `calc()` as a specified value writes it: `infinity` and `NaN` by name.
fn calc_number(value: f64) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value.is_infinite() {
        if value > 0. { "infinity" } else { "-infinity" }.into()
    } else {
        number_text(value)
    }
}

/// A mathematical function as a specified value keeps it: `calc()` of what it comes to.
pub(super) fn math_text(token: &Token) -> Option<String> {
    let Token::Function(name, inner) = token else {
        return None;
    };
    if !MATH_FUNCTIONS.contains(&name.as_str()) {
        return None;
    }
    Some(match evaluate(name, inner, &[])? {
        Amount::Number(n) => format!("calc({})", calc_number(n)),
        Amount::Percent(p) => format!("calc({}%)", calc_number(p)),
        Amount::Degrees(d) => format!("calc({}deg)", calc_number(d)),
    })
}

/// The tokens split at the commas, or `None` when commas and spaces are mixed.
fn split_commas(tokens: &[Token]) -> Vec<&[Token]> {
    tokens.split(|t| *t == Token::Comma).collect()
}

/// Parses a colour, strictly: `None` for text that is not one.
pub(crate) fn parse(text: &str) -> Option<Value> {
    let tokens = tokens(text.trim())?;
    let [token] = tokens.as_slice() else {
        return None;
    };
    parse_token(token)
}

fn parse_token(token: &Token) -> Option<Value> {
    match token {
        Token::Hash(hex) => Some(Value::Absolute(hex_color(hex)?, Notation::Rgb)),
        Token::Ident(word) => keyword(word),
        Token::Function(name, inner) => color_function(name, inner),
        _ => None,
    }
}

fn keyword(word: &str) -> Option<Value> {
    match word {
        "transparent" => return Some(Value::Transparent),
        "currentcolor" => return Some(Value::CurrentColor),
        _ => {}
    }
    if let Some((name, hex)) = crate::css::color::named(word) {
        return Some(Value::Named(name, srgb_bytes(hex)));
    }
    SYSTEM_COLORS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(word))
        .map(|(name, _)| Value::System(name))
}

pub(super) fn srgb_bytes(hex: u32) -> Color {
    let byte = |shift: u32| Some(f64::from((hex >> shift) & 0xff) / 255.);
    Color::new(Space::Srgb, [byte(16), byte(8), byte(0)], Some(1.))
}

fn hex_color(hex: &str) -> Option<Color> {
    let digits: Vec<u32> = hex.chars().map(|c| c.to_digit(16)).collect::<Option<_>>()?;
    let single = |d: u32| Some(f64::from(d * 17) / 255.);
    let pair = |a: u32, b: u32| Some(f64::from(a * 16 + b) / 255.);
    let (channels, alpha) = match digits.as_slice() {
        [r, g, b] => ([single(*r), single(*g), single(*b)], Some(1.)),
        [r, g, b, a] => ([single(*r), single(*g), single(*b)], single(*a)),
        [r1, r2, g1, g2, b1, b2] => ([pair(*r1, *r2), pair(*g1, *g2), pair(*b1, *b2)], Some(1.)),
        [r1, r2, g1, g2, b1, b2, a1, a2] => (
            [pair(*r1, *r2), pair(*g1, *g2), pair(*b1, *b2)],
            pair(*a1, *a2),
        ),
        _ => return None,
    };
    Some(Color::new(Space::Srgb, channels, alpha))
}

fn color_function(name: &str, inner: &str) -> Option<Value> {
    let tokens = tokens(inner)?;
    match name {
        "rgb" | "rgba" | "hsl" | "hsla" | "hwb" | "lab" | "lch" | "oklab" | "oklch" | "color" => {
            if matches!(tokens.first(), Some(Token::Ident(word)) if word == "from") {
                return relative(name, &tokens[1..]);
            }
            absolute(name, &tokens)
        }
        "color-mix" => mix(&tokens),
        "alpha" => match tokens.as_slice() {
            [Token::Ident(from), base, Token::Slash, alpha] if from == "from" => {
                let base = parse_token(base)?;
                let alpha = match alpha {
                    Token::Ident(word) if word == "none" => Term::None,
                    Token::Ident(word) if word == "alpha" => Term::Keyword(word.clone()),
                    Token::Number(value, unit) if unit.is_empty() => Term::Number(*value),
                    Token::Number(value, unit) if unit == "%" => Term::Percent(*value),
                    Token::Function(name, inner) if MATH_FUNCTIONS.contains(&name.as_str()) => {
                        match evaluate(name, inner, &[("alpha", 1.)])? {
                            Amount::Degrees(_) => return None,
                            _ => Term::Math(format!("{name}({})", normalize_space(inner))),
                        }
                    }
                    _ => return None,
                };
                Some(Value::Alpha(Box::new(base), alpha))
            }
            _ => None,
        },
        "color-layers" => {
            let parts = split_commas(&tokens);
            let (blend, colors) = match parts.split_first()? {
                ([Token::Ident(word)], rest) if !rest.is_empty() => {
                    match BLEND_MODES.iter().find(|mode| **mode == word.as_str()) {
                        Some(mode) => (Some(*mode), rest),
                        None => (None, &parts[..]),
                    }
                }
                _ => (None, &parts[..]),
            };
            let mut layers = Vec::new();
            for part in colors {
                let [token] = part else {
                    return None;
                };
                layers.push(parse_token(token)?);
            }
            (!layers.is_empty()).then_some(Value::Layers(blend.filter(|b| *b != "normal"), layers))
        }
        "contrast-color" => match tokens.as_slice() {
            [color] => Some(Value::Contrast(Box::new(parse_token(color)?))),
            _ => None,
        },
        "light-dark" => {
            let parts = split_commas(&tokens);
            let [light, dark] = parts.as_slice() else {
                return None;
            };
            let one = |part: &[Token]| match part {
                [token] => parse_token(token),
                _ => None,
            };
            Some(Value::LightDark(
                Box::new(one(light)?),
                Box::new(one(dark)?),
            ))
        }
        _ => None,
    }
}

/// The alpha after a `/`: a number or percentage, clamped into `0..=1`, or `none`.
fn alpha_of(token: &Token) -> Option<Option<f64>> {
    Some(match read(token)? {
        Read::None => None,
        Read::Number(n) => Some(clamp_unit(n)),
        Read::Percent(p) => Some(clamp_unit(p / 100.)),
        Read::Degrees(_) => return None,
    })
}

pub(super) fn clamp_unit(value: f64) -> f64 {
    if value.is_nan() {
        0.
    } else {
        value.clamp(0., 1.)
    }
}

/// The channels and alpha of the modern syntax: three tokens, then `/ alpha` or nothing.
fn modern_parts(tokens: &[Token]) -> Option<([&Token; 3], Option<&Token>)> {
    match tokens {
        [a, b, c] => Some(([a, b, c], None)),
        [a, b, c, Token::Slash, alpha] => Some(([a, b, c], Some(alpha))),
        _ => None,
    }
}

fn absolute(name: &str, tokens: &[Token]) -> Option<Value> {
    if name == "color" {
        let (Token::Ident(space), rest) = tokens.split_first()? else {
            return None;
        };
        let space = Space::predefined(space)?;
        let (channels, alpha) = modern_parts(rest)?;
        let mut out = [None; 3];
        for (slot, token) in out.iter_mut().zip(channels) {
            *slot = match read(token)? {
                Read::None => None,
                Read::Number(n) => Some(n),
                Read::Percent(p) => Some(p / 100.),
                Read::Degrees(_) => return None,
            };
        }
        let alpha_token = alpha;
        let alpha = match alpha {
            Some(token) => alpha_of(token)?,
            None => Some(1.),
        };
        let color = Color::new(space, clamp_channels(space, out), alpha);
        return Some(with_math(color, channels, alpha_token));
    }
    let commas = tokens.contains(&Token::Comma);
    if commas {
        return legacy(name, tokens);
    }
    let (channels, alpha) = modern_parts(tokens)?;
    let alpha_token = alpha;
    let alpha = match alpha {
        Some(token) => alpha_of(token)?,
        None => Some(1.),
    };
    let reads: Vec<Read> = channels.iter().map(|t| read(t)).collect::<Option<_>>()?;
    let (space, notation) = match name {
        "rgb" | "rgba" => (Space::Srgb, Notation::Rgb),
        "hsl" | "hsla" => (Space::Hsl, Notation::Hsl),
        "hwb" => (Space::Hwb, Notation::Hwb),
        "lab" => (Space::Lab, Notation::Modern),
        "lch" => (Space::Lch, Notation::Modern),
        "oklab" => (Space::Oklab, Notation::Modern),
        "oklch" => (Space::Oklch, Notation::Modern),
        _ => return None,
    };
    let mut out = [None; 3];
    for (at, (slot, read)) in out.iter_mut().zip(reads).enumerate() {
        *slot = channel(space, at, read)?;
    }
    let color = Color::new(space, clamp_channels(space, out), alpha);
    if notation == Notation::Modern {
        return Some(with_math(color, channels, alpha_token));
    }
    Some(Value::Absolute(color, notation))
}

/// A modern colour, keeping as written any channel or alpha given by a mathematical function.
fn with_math(color: Color, channels: [&Token; 3], alpha: Option<&Token>) -> Value {
    let math = [
        math_text(channels[0]),
        math_text(channels[1]),
        math_text(channels[2]),
        alpha.and_then(math_text),
    ];
    if math.iter().all(Option::is_none) {
        Value::Absolute(color, Notation::Modern)
    } else {
        Value::Calc(color, Box::new(math))
    }
}

/// A channel of a colour function, in the space's own units: `None` inside for `none`, and
/// `None` outside for a value of a type the channel does not take.
fn channel(space: Space, at: usize, read: Read) -> Option<Option<f64>> {
    let hue = space.hue() == Some(at);
    Some(
        match read {
            Read::None => None,
            Read::Degrees(d) if hue => Some(d),
            Read::Degrees(_) => return None,
            Read::Number(n) => Some(n),
            Read::Percent(_) if hue => return None,
            Read::Percent(p) => Some(match (space, at) {
                (Space::Srgb, _) => p / 100.,
                (Space::Hsl | Space::Hwb, _) => p,
                (Space::Lab, 0) | (Space::Lch, 0) => p,
                (Space::Lab, _) => p * 1.25,
                (Space::Lch, _) => p * 1.5,
                (Space::Oklab, 0) | (Space::Oklch, 0) => p / 100.,
                (Space::Oklab, _) => p * 0.004,
                (Space::Oklch, _) => p * 0.004,
                _ => p / 100.,
            }),
        }
        .map(|v| {
            // `rgb()` takes its numbers out of 255.
            if space == Space::Srgb && matches!(read, Read::Number(_)) {
                v / 255.
            } else {
                v
            }
        }),
    )
}

/// What the spaces clamp as they are parsed: `NaN` to zero, an infinite hue to zero, lightness
/// into its range, chroma and saturation at zero.
pub(super) fn clamp_channels(space: Space, c: [Option<f64>; 3]) -> [Option<f64>; 3] {
    let mut c = c.map(|v| v.map(|v| if v.is_nan() { 0. } else { v }));
    if let Some(at) = space.hue() {
        c[at] = c[at].map(|h| if h.is_finite() { h } else { 0. });
    }
    match space {
        Space::Lab | Space::Lch => c[0] = c[0].map(|l| l.clamp(0., 100.)),
        Space::Oklab | Space::Oklch => c[0] = c[0].map(|l| l.clamp(0., 1.)),
        _ => {}
    }
    if matches!(space, Space::Lch | Space::Oklch | Space::Hsl) {
        c[1] = c[1].map(|v| v.max(0.));
    }
    c
}

/// The comma syntax of `rgb()` and `hsl()`: no `none`, all percentages or all numbers for
/// `rgb()`, percentages for saturation and lightness.
fn legacy(name: &str, tokens: &[Token]) -> Option<Value> {
    let parts = split_commas(tokens);
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    let mut reads = Vec::new();
    for part in &parts {
        let [token] = part else {
            return None;
        };
        let value = read(token)?;
        if value == Read::None {
            return None;
        }
        reads.push(value);
    }
    let alpha = match reads.get(3) {
        Some(Read::Number(n)) => Some(clamp_unit(*n)),
        Some(Read::Percent(p)) => Some(clamp_unit(p / 100.)),
        Some(_) => return None,
        None => Some(1.),
    };
    match name {
        "rgb" | "rgba" => {
            let percent = matches!(reads[0], Read::Percent(_));
            let mut out = [None; 3];
            for (slot, value) in out.iter_mut().zip(&reads[..3]) {
                *slot = Some(match (value, percent) {
                    (Read::Number(n), false) => n / 255.,
                    (Read::Percent(p), true) => p / 100.,
                    _ => return None,
                });
            }
            Some(Value::Absolute(
                Color::new(Space::Srgb, clamp_channels(Space::Srgb, out), alpha),
                Notation::Rgb,
            ))
        }
        "hsl" | "hsla" => {
            let hue = match reads[0] {
                Read::Number(n) | Read::Degrees(n) => n,
                _ => return None,
            };
            let (Read::Percent(s), Read::Percent(l)) = (reads[1], reads[2]) else {
                return None;
            };
            Some(Value::Absolute(
                Color::new(
                    Space::Hsl,
                    clamp_channels(Space::Hsl, [Some(hue), Some(s), Some(l)]),
                    alpha,
                ),
                Notation::Hsl,
            ))
        }
        _ => None,
    }
}

/// The channel names a relative colour of `space` may use, `alpha` among them.
pub(super) fn channel_names(space: Space) -> [&'static str; 3] {
    match space {
        Space::Hsl => ["h", "s", "l"],
        Space::Hwb => ["h", "w", "b"],
        Space::Lab | Space::Oklab => ["l", "a", "b"],
        Space::Lch | Space::Oklch => ["l", "c", "h"],
        Space::XyzD50 | Space::XyzD65 => ["x", "y", "z"],
        _ => ["r", "g", "b"],
    }
}

fn relative(name: &str, tokens: &[Token]) -> Option<Value> {
    let (base, rest) = tokens.split_first()?;
    let base = parse_token(base)?;
    let (function, space, rest) = match name {
        "color" => {
            let (Token::Ident(space), rest) = rest.split_first()? else {
                return None;
            };
            ("color", Space::predefined(space)?, rest)
        }
        "rgb" | "rgba" => ("rgb", Space::Srgb, rest),
        "hsl" | "hsla" => ("hsl", Space::Hsl, rest),
        "hwb" => ("hwb", Space::Hwb, rest),
        "lab" => ("lab", Space::Lab, rest),
        "lch" => ("lch", Space::Lch, rest),
        "oklab" => ("oklab", Space::Oklab, rest),
        "oklch" => ("oklch", Space::Oklch, rest),
        _ => return None,
    };
    let (channels, alpha) = modern_parts(rest)?;
    let names = channel_names(space);
    let term = |token: &Token, hue: bool| -> Option<Term> {
        Some(match token {
            Token::Ident(word) if word == "none" => Term::None,
            Token::Ident(word) if names.contains(&word.as_str()) || word == "alpha" => {
                Term::Keyword(word.clone())
            }
            Token::Number(value, unit) if unit.is_empty() => Term::Number(*value),
            Token::Number(value, unit) if unit == "%" && !hue => Term::Percent(*value),
            Token::Number(value, unit) if hue => {
                angle_degrees(*value, unit)?;
                Term::Degrees(*value, unit.clone())
            }
            Token::Function(name, inner) if MATH_FUNCTIONS.contains(&name.as_str()) => {
                // The function must come to a type the channel takes, its channel names as
                // numbers.
                let vars: Vec<(&str, f32)> = names
                    .iter()
                    .chain(std::iter::once(&"alpha"))
                    .map(|n| (*n, 1.))
                    .collect();
                match evaluate(name, inner, &vars)? {
                    Amount::Degrees(_) if !hue => return None,
                    Amount::Percent(_) if hue => return None,
                    _ => {}
                }
                Term::Math(format!("{name}({})", normalize_space(inner)))
            }
            _ => return None,
        })
    };
    let hue_at = space.hue();
    let mut out: Vec<Term> = Vec::new();
    for (at, token) in channels.iter().enumerate() {
        out.push(term(token, hue_at == Some(at))?);
    }
    let alpha = match alpha {
        Some(token) => Some(term(token, false)?),
        None => None,
    };
    let channels: [Term; 3] = out.try_into().ok()?;
    Some(Value::Relative(Box::new(Relative {
        function,
        space,
        base,
        channels,
        alpha,
    })))
}

fn normalize_space(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn mix(tokens: &[Token]) -> Option<Value> {
    let parts = split_commas(tokens);
    let (space, hue, items) = match parts.first() {
        Some(first) if matches!(first.first(), Some(Token::Ident(word)) if word == "in") => {
            let (space, hue) = interpolation(&first[1..])?;
            (Some(space), hue, &parts[1..])
        }
        _ => (None, HueMethod::Shorter, &parts[..]),
    };
    if items.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for item in items {
        let (color, weight) = match item {
            [color] => (color, None),
            [color, weight] if !is_weight(color) => (color, Some(weight)),
            [weight, color] => (color, Some(weight)),
            _ => return None,
        };
        let color = parse_token(color)?;
        let weight = match weight {
            Some(token) => Some(mix_weight(token)?),
            None => None,
        };
        out.push((color, weight));
    }
    Some(Value::Mix(Box::new(Mix {
        space,
        hue,
        items: out,
    })))
}

fn is_weight(token: &Token) -> bool {
    match token {
        Token::Number(_, unit) => unit == "%",
        Token::Function(name, _) => MATH_FUNCTIONS.contains(&name.as_str()),
        _ => false,
    }
}

/// A weight: a percentage in `0..=100`.
fn mix_weight(token: &Token) -> Option<Weight> {
    let (percent, text) = match token {
        Token::Number(value, unit) if unit == "%" => (*value, None),
        Token::Function(name, inner) if MATH_FUNCTIONS.contains(&name.as_str()) => {
            match evaluate(name, inner, &[])? {
                Amount::Percent(p) => (p, Some(format!("calc({}%)", number_text(p)))),
                _ => return None,
            }
        }
        _ => return None,
    };
    (0. ..=100.)
        .contains(&percent)
        .then_some(Weight { percent, text })
}

/// `in <space> [<method> hue]`.
fn interpolation(tokens: &[Token]) -> Option<(Space, HueMethod)> {
    let (Token::Ident(space), rest) = tokens.split_first()? else {
        return None;
    };
    let space = Space::mixing(space)?;
    let hue = match rest {
        [] => HueMethod::Shorter,
        [Token::Ident(method), Token::Ident(word)] if word == "hue" && space.hue().is_some() => {
            match method.as_str() {
                "shorter" => HueMethod::Shorter,
                "longer" => HueMethod::Longer,
                "increasing" => HueMethod::Increasing,
                "decreasing" => HueMethod::Decreasing,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some((space, hue))
}

/// The blend modes `color-layers()` takes.
const BLEND_MODES: &[&str] = &[
    "normal",
    "multiply",
    "screen",
    "overlay",
    "darken",
    "lighten",
    "color-dodge",
    "color-burn",
    "hard-light",
    "soft-light",
    "difference",
    "exclusion",
    "hue",
    "saturation",
    "color",
    "luminosity",
];
