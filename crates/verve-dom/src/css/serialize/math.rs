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
        if name == "calc" {
            return simplify_calc_sum_order(&lower);
        }
        return None;
    }
    specified_math_text(&lower)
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

/// Canonicalizes a linear `calc(term1 + term2 ...)` sum containing relative/viewport/container
/// units per CSS Values 4 §10.10: `%` first, then dimensions sorted ASCII case-insensitively by
/// unit name, folding absolute length units (`cm`/`in`/`mm`/`pc`/`pt`/`q`) into `px`.
fn simplify_calc_sum_order(lower: &str) -> Option<String> {
    let inner = lower.strip_prefix("calc(")?.strip_suffix(')')?.trim();
    if inner.is_empty() || inner.contains(['(', ')', '*', '/']) {
        return None;
    }
    let mut terms: Vec<(String, f64)> = Vec::new();
    let tokens: Vec<&str> = inner.split_whitespace().collect();
    let mut sign = 1.0f64;
    let mut expect_term = true;
    for tok in tokens {
        if !expect_term {
            match tok {
                "+" => sign = 1.0,
                "-" => sign = -1.0,
                _ => return None,
            }
            expect_term = true;
            continue;
        }
        let (val, unit) = split_dim_token(tok)?;
        let (canonical_unit, scaled) = match unit {
            "px" => ("px", val),
            "pt" => ("px", val * (4.0 / 3.0)),
            "pc" => ("px", val * 16.0),
            "in" => ("px", val * 96.0),
            "cm" => ("px", val * (96.0 / 2.54)),
            "mm" => ("px", val * (96.0 / 25.4)),
            "q" => ("px", val * (96.0 / 25.4 / 4.0)),
            other => (other, val),
        };
        let signed = scaled * sign;
        if let Some(slot) = terms.iter_mut().find(|(u, _)| u == canonical_unit) {
            slot.1 += signed;
        } else {
            terms.push((canonical_unit.to_owned(), signed));
        }
        expect_term = false;
    }
    if expect_term || terms.len() < 2 {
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
    let rtl = direction.trim().eq_ignore_ascii_case("rtl");
    let wm = writing_mode.trim().to_ascii_lowercase();
    let (x_start, x_end, y_start, y_end) = match wm.as_str() {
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
    };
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
