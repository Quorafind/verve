//! Specified-value math simplification and CSS Values 5 `<position>` computed-value resolution.

use super::super::calc::{Metrics, length_calc_with_metrics, mix_shares, specified_math_text};
use super::super::color_value::has_relative_length;
use super::super::media::Environment;
use super::super::syntax::{css_words, decimal, split_outside};

pub(super) const MATH_FUNCTIONS: &[&str] = &[
    "calc", "min", "max", "clamp", "round", "mod", "rem", "abs", "sign", "sin", "cos", "tan",
    "asin", "acos", "atan", "atan2", "pow", "sqrt", "hypot", "log", "exp", "progress", "calc-mix",
];

/// Evaluates a mathematical function of absolute values for CSSOM specified-value serialization
/// (`calc(20px + calc(80px))` -> `calc(100px)`, `cos(0)` -> `calc(1)`, `acos(2)` -> `calc(NaN * 1deg)`).
/// Returns `None` when the expression depends on element/layout/runtime metrics.
pub(super) fn math(part: &str) -> Option<String> {
    let lower = part.to_ascii_lowercase();
    let name = lower.split('(').next()?;
    if name == "calc-mix" {
        return mix(&lower);
    }
    if !MATH_FUNCTIONS.contains(&name)
        || lower.contains("sibling-")
        || lower.contains("random")
        || lower.contains("anchor")
    {
        return None;
    }
    if has_relative_length(&lower) || lower.contains("cq") {
        return match name {
            "calc" => simplify_calc_sum_order(&lower),
            "round" | "mod" | "rem" | "abs" | "sign" | "min" | "max" | "clamp" | "hypot"
            | "atan2" => simplify_math_call(name, &lower),
            _ => None,
        };
    }
    specified_math_text(&lower)
}

/// Canonicalizes a CSS math function call whose arguments retain relative/viewport/container units
/// (`round(nearest, 1em, 2px)` -> `round(1em, 2px)`, `round(up, 2em + 3em, calc(1px + 2px))` ->
/// `round(up, 5em, 3px)`, `abs(calc(10em / 2))` -> `abs(5em)`).
fn simplify_math_call(name: &str, lower: &str) -> Option<String> {
    let prefix = format!("{name}(");
    let inner = lower.strip_prefix(&prefix)?.strip_suffix(')')?.trim();
    if inner.is_empty() {
        return None;
    }
    let raw_args = split_outside(inner, ',');
    if raw_args.is_empty() {
        return None;
    }
    let mut changed = false;
    let mut out_args: Vec<String> = Vec::with_capacity(raw_args.len());
    for (idx, raw) in raw_args.iter().enumerate() {
        let arg = raw.trim();
        if name == "round" && idx == 0 {
            if arg == "nearest" {
                // CSS Values 4 §10.10: default `nearest` rounding strategy is omitted on serialization.
                changed = true;
                continue;
            }
            if matches!(arg, "up" | "down" | "to-zero") {
                out_args.push(arg.to_owned());
                continue;
            }
        }
        let simplified = simplify_math_arg(arg);
        if simplified != arg {
            changed = true;
        }
        out_args.push(simplified);
    }
    if !changed {
        return None;
    }
    Some(format!("{name}({})", out_args.join(", ")))
}

fn simplify_math_arg(arg: &str) -> String {
    let trimmed = arg.trim();
    if !has_relative_length(trimmed) && !trimmed.contains("cq") {
        let wrapped = if trimmed.contains('(') {
            trimmed.to_owned()
        } else {
            format!("calc({trimmed})")
        };
        if let Some(eval) = specified_math_text(&wrapped)
            && let Some(unwrapped) = eval.strip_prefix("calc(").and_then(|s| s.strip_suffix(')'))
        {
            return unwrapped.to_owned();
        }
    }
    if let Some(sub) = math(trimmed) {
        if let Some(unwrapped) = sub.strip_prefix("calc(").and_then(|s| s.strip_suffix(')')) {
            return unwrapped.to_owned();
        }
        return sub;
    }
    if let Some(sum) = simplify_calc_sum_order(&format!("calc({trimmed})"))
        && let Some(unwrapped) = sum.strip_prefix("calc(").and_then(|s| s.strip_suffix(')'))
    {
        return unwrapped.to_owned();
    }
    trimmed.to_owned()
}

/// `calc-mix()` as specified (CSS Values 5): its shares brought to 100% and its items without one
/// left out, or what it comes to when that needs no element. A share that is a function is not
/// worked out before computed-value time, and the shares beside it stay as they are written.
fn mix(lower: &str) -> Option<String> {
    let inner = lower.strip_prefix("calc-mix(")?.strip_suffix(')')?;
    let (mut values, mut weights) = (Vec::new(), Vec::new());
    for item in split_outside(inner, ',') {
        let words = css_words(item.trim());
        let last = words.last()?;
        let weight = match last.strip_suffix('%') {
            Some(share) if words.len() > 1 => Some(share.parse::<f32>().ok()?),
            _ if words.len() > 1 && last.contains('%') && !is_operator(words[words.len() - 2]) => {
                return None;
            }
            _ => None,
        };
        let value = &words[..words.len() - usize::from(weight.is_some())];
        values.push(value.join(" "));
        weights.push(weight);
    }
    let shares = mix_shares(&weights);
    let mut kept: Vec<String> = values
        .iter()
        .zip(&shares)
        .filter(|(_, share)| **share > 0.)
        .map(|(value, share)| format!("{value} {}%", decimal(*share)))
        .collect();
    if kept.is_empty() {
        // A zero of what the first value is.
        let first = css_words(values.first()?).first()?.to_ascii_lowercase();
        let unit = match split_dim_token(&first) {
            Some((_, "%")) => "%",
            Some(_) => "px",
            None => "",
        };
        kept.push(format!("0{unit} 100%"));
    }
    let text = format!("calc-mix({})", kept.join(", "));
    if text.contains("sibling-") || has_relative_length(&text) || text.contains("cq") {
        return Some(text);
    }
    specified_math_text(&text)
}

fn is_operator(word: &str) -> bool {
    matches!(word, "+" | "-" | "*" | "/")
}

/// Canonicalizes a linear `calc(term1 + term2 ...)` sum (with optional scalar `*`/`/` factors)
/// containing relative/viewport/container units per CSS Values 4 §10.10: `%` first, then
/// dimensions sorted ASCII case-insensitively by unit name, folding absolute length units
/// (`cm`/`in`/`mm`/`pc`/`pt`/`q`) into `px`.
fn simplify_calc_sum_order(lower: &str) -> Option<String> {
    let inner = lower.strip_prefix("calc(")?.strip_suffix(')')?.trim();
    if inner.is_empty() {
        return None;
    }
    let simplified = divided_parenthesized_sum(inner);
    let inner = simplified.as_deref().unwrap_or(inner);
    if inner.contains(['(', ')']) {
        return None;
    }
    let mut terms: Vec<(String, f64)> = Vec::new();
    let tokens: Vec<&str> = inner.split_whitespace().collect();
    let mut i = 0usize;
    let mut sign = 1.0f64;
    let mut raw_term_count = 0usize;
    let mut had_mul_div = false;
    while i < tokens.len() {
        let (next, factor, unit) = calc_product(&tokens, i, sign, &mut had_mul_div)?;
        i = next;
        raw_term_count += 1;
        if let Some(slot) = terms.iter_mut().find(|(u, _)| u == unit) {
            slot.1 += factor;
        } else {
            terms.push((unit.to_owned(), factor));
        }
        if i >= tokens.len() {
            break;
        }
        match tokens[i] {
            "+" => sign = 1.0,
            "-" => sign = -1.0,
            _ => return None,
        }
        i += 1;
        if i >= tokens.len() {
            return None;
        }
    }
    if terms.is_empty() || (terms.len() < 2 && raw_term_count < 2 && !had_mul_div) {
        return None;
    }
    terms.sort_by(|(ua, _), (ub, _)| match (ua == "%", ub == "%") {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => ua.cmp(ub),
    });
    let mut out = String::from("calc(");
    for (idx, (unit, val)) in terms.iter().enumerate() {
        if idx == 0 {
            out.push_str(&super::super::color_value::number_text(*val));
            out.push_str(unit);
        } else if *val < 0.0 {
            out.push_str(" - ");
            out.push_str(&super::super::color_value::number_text(-*val));
            out.push_str(unit);
        } else {
            out.push_str(" + ");
            out.push_str(&super::super::color_value::number_text(*val));
            out.push_str(unit);
        }
    }
    out.push(')');
    Some(out)
}

fn calc_product<'a>(
    tokens: &[&'a str],
    mut i: usize,
    sign: f64,
    had_mul_div: &mut bool,
) -> Option<(usize, f64, &'a str)> {
    let mut factor = sign;
    let mut unit_slot: Option<&str> = None;
    loop {
        let tok = *tokens.get(i)?;
        i += 1;
        if let Ok(num) = tok.parse::<f64>()
            && num.is_finite()
        {
            factor *= num;
        } else if let Some((val, unit)) = split_dim_token(tok) {
            if unit_slot.is_some() {
                return None;
            }
            let (canonical_unit, scaled) = canonicalize_dim_unit(val, unit);
            factor *= scaled;
            unit_slot = Some(canonical_unit);
        } else {
            return None;
        }
        loop {
            match tokens.get(i).copied() {
                Some("*") => {
                    *had_mul_div = true;
                    i += 1;
                    break;
                }
                Some("/") => {
                    *had_mul_div = true;
                    i += 1;
                    let denom = tokens
                        .get(i)?
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite())?;
                    if denom == 0.0 {
                        return None;
                    }
                    factor /= denom;
                    i += 1;
                }
                _ => {
                    // Done with this multiplicative term.
                    break;
                }
            }
        }
        if !matches!(tokens.get(i.saturating_sub(1)).copied(), Some("*")) {
            break;
        }
    }
    Some((i, factor, unit_slot?))
}

fn divided_parenthesized_sum(inner: &str) -> Option<String> {
    let inner = inner.strip_prefix('(')?;
    let mut depth = 1usize;
    let mut close = None;
    for (at, character) in inner.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(at);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    let sum = inner[..close].trim();
    let divisor = inner[close + 1..]
        .trim()
        .strip_prefix('/')?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value != 0.)?;
    let words: Vec<&str> = sum.split_whitespace().collect();
    if words.is_empty()
        || words.len().is_multiple_of(2)
        || words.iter().enumerate().any(|(index, word)| {
            if index % 2 == 1 {
                !matches!(*word, "+" | "-")
            } else {
                split_dim_token(word).is_none()
            }
        })
    {
        return None;
    }
    Some(
        words
            .iter()
            .enumerate()
            .map(|(index, word)| {
                if index % 2 == 0 {
                    format!("{word} / {divisor}")
                } else {
                    (*word).to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn canonicalize_dim_unit(val: f64, unit: &str) -> (&str, f64) {
    match unit {
        "px" => ("px", val),
        "pt" => ("px", val * (4.0 / 3.0)),
        "pc" => ("px", val * 16.0),
        "in" => ("px", val * 96.0),
        "cm" => ("px", val * (96.0 / 2.54)),
        "mm" => ("px", val * (96.0 / 25.4)),
        "q" => ("px", val * (96.0 / 25.4 / 4.0)),
        other => (other, val),
    }
}

fn split_dim_token(tok: &str) -> Option<(f64, &str)> {
    let split = tok
        .trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%')
        .len();
    let num = tok[..split].parse::<f64>().ok().filter(|v| v.is_finite())?;
    let unit = &tok[split..];
    if unit.is_empty() {
        return None;
    }
    Some((num, unit))
}

/// Computes a CSS Values 5 `<position>` value (e.g. `object-position`, `perspective-origin`)
/// into its canonical two-component `<length-percentage> <length-percentage>` form, resolving
/// physical and flow-relative (`x-start`/`x-end`/`y-start`/`y-end`) keywords against the
/// element's `writing-mode` and `direction`.
pub(crate) fn computed_position(
    value: &str,
    writing_mode: &str,
    direction: &str,
) -> Option<String> {
    let raw_words = css_words(value.trim());
    if raw_words.is_empty() || raw_words.len() > 4 {
        return None;
    }
    let (x_start, x_end, y_start, y_end) = position_edges(writing_mode, direction);
    let resolve_kw = |w: &str| -> String {
        match w.to_ascii_lowercase().as_str() {
            "x-start" => x_start.to_owned(),
            "x-end" => x_end.to_owned(),
            "y-start" => y_start.to_owned(),
            "y-end" => y_end.to_owned(),
            other => other.to_owned(),
        }
    };
    let tokens: Vec<String> = raw_words.iter().map(|w| resolve_kw(w)).collect();
    let is_h = |s: &str| matches!(s, "left" | "right");
    let is_v = |s: &str| matches!(s, "top" | "bottom");
    let is_kw = |s: &str| matches!(s, "left" | "right" | "top" | "bottom" | "center");

    let (x, y) = match tokens.as_slice() {
        [a] if is_v(a) => ("50%".to_owned(), kw_to_pct(a)),
        [a] if is_kw(a) => (kw_to_pct(a), "50%".to_owned()),
        [a] => (clean_lp(a), "50%".to_owned()),
        [a, b] if is_v(a) || is_h(b) => (kw_or_lp(b), kw_or_lp(a)),
        [a, b] => (kw_or_lp(a), kw_or_lp(b)),
        [a, b, c] => {
            // Either `<edge> <offset> <edge>` or `<edge> <edge> <offset>`.
            if is_kw(a) && !is_kw(b) && is_kw(c) {
                let first = edge_offset(a, b)?;
                let second = kw_to_pct(c);
                if is_v(a) || is_h(c) {
                    (second, first)
                } else {
                    (first, second)
                }
            } else if is_kw(a) && is_kw(b) && !is_kw(c) {
                let first = kw_to_pct(a);
                let second = edge_offset(b, c)?;
                if is_v(a) || is_h(b) {
                    (second, first)
                } else {
                    (first, second)
                }
            } else {
                return None;
            }
        }
        [a, b, c, d] => {
            let first = edge_offset(a, b)?;
            let second = edge_offset(c, d)?;
            if is_v(a) || is_h(c) {
                (second, first)
            } else {
                (first, second)
            }
        }
        _ => return None,
    };
    Some(format!("{x} {y}"))
}

fn position_edges(
    writing_mode: &str,
    direction: &str,
) -> (&'static str, &'static str, &'static str, &'static str) {
    let rtl = direction.trim().eq_ignore_ascii_case("rtl");
    let wm = writing_mode.trim().to_ascii_lowercase();
    match wm.as_str() {
        "vertical-rl" | "sideways-rl" => {
            if rtl {
                ("right", "left", "bottom", "top")
            } else {
                ("right", "left", "top", "bottom")
            }
        }
        "vertical-lr" => {
            if rtl {
                ("left", "right", "bottom", "top")
            } else {
                ("left", "right", "top", "bottom")
            }
        }
        "sideways-lr" => {
            if rtl {
                ("left", "right", "top", "bottom")
            } else {
                ("left", "right", "bottom", "top")
            }
        }
        _ => {
            if rtl {
                ("right", "left", "top", "bottom")
            } else {
                ("left", "right", "top", "bottom")
            }
        }
    }
}

/// [`computed_position`] for one axis of it, `x` or `y` (`background-position-x`): the other
/// axis is left at its start.
pub(crate) fn computed_edge(
    value: &str,
    axis: &str,
    writing_mode: &str,
    direction: &str,
) -> Option<String> {
    let value = value.trim();
    // An offset alone is on either axis; an edge with one names its own.
    let both = match (value.contains(' '), axis) {
        (true, "x") => format!("{value} top 0px"),
        (true, _) => format!("left 0px {value}"),
        (false, "x") => format!("{value} top"),
        (false, _) => format!("left {value}"),
    };
    if value.starts_with("calc(") || value.contains('(') {
        return Some(value.to_owned());
    }
    let position = computed_position(&both, writing_mode, direction)?;
    let (x, y) = position.split_at(match position.strip_prefix("calc(") {
        Some(rest) => rest.find(')')? + "calc(".len() + 1,
        None => position.find(' ')?,
    });
    Some(if axis == "x" { x } else { y.trim_start() }.to_owned())
}

fn kw_to_pct(kw: &str) -> String {
    match kw {
        "left" | "top" => "0%".to_owned(),
        "center" => "50%".to_owned(),
        "right" | "bottom" => "100%".to_owned(),
        other => other.to_owned(),
    }
}

fn clean_lp(val: &str) -> String {
    if val == "0" {
        "0px".to_owned()
    } else {
        val.to_owned()
    }
}

fn kw_or_lp(tok: &str) -> String {
    match tok {
        "left" | "top" => "0%".to_owned(),
        "center" => "50%".to_owned(),
        "right" | "bottom" => "100%".to_owned(),
        other => clean_lp(other),
    }
}

fn edge_offset(edge: &str, offset: &str) -> Option<String> {
    match edge {
        "left" | "top" => Some(clean_lp(offset)),
        "right" | "bottom" => {
            let calc = length_calc_with_metrics(
                offset,
                Metrics::from_fonts(16., 16.),
                &Environment::default(),
            )?;
            let pct = 100. - calc.percent;
            let px = -calc.px;
            if px.abs() < 1e-4 {
                Some(format!("{}%", decimal(pct)))
            } else if px > 0. {
                Some(format!("calc({}% + {}px)", decimal(pct), decimal(px)))
            } else {
                Some(format!("calc({}% - {}px)", decimal(pct), decimal(-px)))
            }
        }
        _ => None,
    }
}
