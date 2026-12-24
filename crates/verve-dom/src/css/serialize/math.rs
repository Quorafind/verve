//! Specified-value math simplification and CSS Values 5 `<position>` computed-value resolution.

use super::super::calc::{Metrics, length_calc_with_metrics, specified_math_text};
use super::super::color_value::has_relative_length;
use super::super::media::Environment;
use super::super::syntax::{css_words, decimal};

pub(super) const MATH_FUNCTIONS: &[&str] = &[
    "calc", "min", "max", "clamp", "round", "mod", "rem", "abs", "sign", "sin", "cos", "tan",
    "asin", "acos", "atan", "atan2", "pow", "sqrt", "hypot", "log", "exp", "progress",
];

/// Evaluates a mathematical function of absolute values for CSSOM specified-value serialization
/// (`calc(20px + calc(80px))` -> `calc(100px)`, `cos(0)` -> `calc(1)`, `acos(2)` -> `calc(NaN * 1deg)`).
/// Returns `None` when the expression depends on element/layout/runtime metrics.
pub(super) fn math(part: &str) -> Option<String> {
    let lower = part.to_ascii_lowercase();
    let name = lower.split('(').next()?;
    if !MATH_FUNCTIONS.contains(&name)
        || has_relative_length(&lower)
        || lower.contains("sibling-")
        || lower.contains("random")
        || lower.contains("cq")
        || lower.contains("anchor")
    {
        return None;
    }
    specified_math_text(&lower)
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
