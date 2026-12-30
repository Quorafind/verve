//! Reading the text of a computed value: lengths against a font size, numbers, and the splitting
//! that keeps `rgb(0, 0, 0)` and `"a b"` in one piece (verve-dom's own, so quotes and escapes are
//! read as the cascade reads them).
//!
//! The cascade leaves a value as text (`12px`, `0.67em`, `calc(100% - 4px)`, `50%`); what a length
//! comes to is read here, with `verve_dom::css::length_calc` doing the arithmetic and the units.

pub(crate) use verve_dom::css::split_trimmed as split_outside;
use verve_dom::css::{Environment, LengthCalc, length_calc};
pub(crate) use verve_dom::css::{call_arguments, function_name, number, words};

use crate::calc_expr::{CalcExpr, parse_calc_expr};

/// What a length is measured against: the element's font size, the root's, and the viewport.
#[derive(Clone, Debug)]
pub(crate) struct Units {
    pub font_size: f32,
    pub root_font_size: f32,
    pub env: Environment,
}

impl Units {
    pub(crate) fn new(font_size: f32, root_font_size: f32, viewport: (f32, f32)) -> Self {
        Self {
            font_size,
            root_font_size,
            env: Environment {
                width: viewport.0,
                height: viewport.1,
                ..Environment::default()
            },
        }
    }
}

/// A size along one axis, as layout takes it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Dim {
    Auto,
    Px(f32),
    /// A fraction of the containing block: `0.5` for `50%`.
    Percent(f32),
}

impl Dim {
    /// What it comes to against a containing block `basis` wide (an unbounded basis makes a
    /// percentage nothing; `auto` is nothing too).
    pub(crate) fn resolve(self, basis: f32) -> f32 {
        match self {
            Dim::Px(px) => px,
            Dim::Percent(share) if basis.is_finite() => share * basis,
            Dim::Percent(_) | Dim::Auto => 0.,
        }
    }
}

/// A size along one axis, including deferred `calc()` / `min()` / `max()` / `clamp()` expressions
/// that mix lengths with percentages.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DimVal {
    Auto,
    Px(f32),
    Percent(f32),
    Calc(CalcExpr),
}

/// 构树时同一尺寸会反复出现在边距、字体、宽高和圆角中。只直接处理能由
/// f32 精确表示的短整数，保留百分数标志。其余输入交给统一的 CSS 求值器。
#[inline]
fn computed_length(text: &str, units: &Units) -> Option<LengthCalc> {
    let full = || length_calc(text, units.font_size, units.root_font_size, &units.env);
    let (digits, percent) = match text.as_bytes() {
        b"0" => return Some(LengthCalc::default()),
        [digits @ .., b'p', b'x'] => (digits, false),
        [digits @ .., b'%'] => (digits, true),
        _ => return full(),
    };
    if digits.is_empty() || digits.len() > 7 {
        return full();
    }
    let mut amount = 0u32;
    for byte in digits {
        let digit = byte.wrapping_sub(b'0');
        if digit > 9 {
            return full();
        }
        amount = amount * 10 + u32::from(digit);
    }
    Some(LengthCalc {
        px: if percent { 0. } else { amount as f32 },
        percent: if percent { amount as f32 } else { 0. },
        has_percent: percent,
    })
}

/// A length, percentage, or deferred mathematical expression (`calc()`, `min()`, `max()`,
/// `clamp()`) mixing lengths with percentages.
pub(crate) fn length_percent_calc(text: &str, units: &Units) -> Option<DimVal> {
    let trimmed = text.trim();
    if let Some(amount) = computed_length(trimmed, units) {
        return Some(if !amount.has_percent {
            DimVal::Px(amount.px)
        } else if amount.px == 0. {
            DimVal::Percent(amount.percent / 100.)
        } else {
            DimVal::Calc(CalcExpr::Linear {
                px: amount.px,
                share: amount.percent / 100.,
            })
        });
    }
    let expr = parse_calc_expr(trimmed, units)?;
    Some(match expr.as_linear() {
        Some((px, 0.)) => DimVal::Px(px),
        Some((0., share)) => DimVal::Percent(share),
        _ => DimVal::Calc(expr),
    })
}

/// A length or a percentage: `None` for a value that is neither, and for `calc()` that mixes a
/// length with a percentage.
pub(crate) fn length_percent(text: &str, units: &Units) -> Option<Dim> {
    let amount = computed_length(text.trim(), units)?;
    if !amount.has_percent {
        Some(Dim::Px(amount.px))
    } else if amount.px == 0. {
        Some(Dim::Percent(amount.percent / 100.))
    } else {
        None
    }
}

/// A length in pixels; a percentage is not one.
pub(crate) fn pixels(text: &str, units: &Units) -> Option<f32> {
    match length_percent(text, units)? {
        Dim::Px(px) => Some(px),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units() -> Units {
        Units::new(20., 16., (800., 600.))
    }

    #[test]
    fn short_lengths_and_fallbacks_match_css_evaluation() {
        let units = units();
        for value in [
            "0",
            "0px",
            "0%",
            "0001px",
            "9999999%",
            "9999999px",
            "10000000px",
            "-0px",
            "-12%",
            "+17px",
            ".5px",
            "100.0%",
            "1e2px",
            "1PX",
            "2em",
            "calc(20% + 1px)",
            "3/*x*/px",
            "px",
            "%",
            " 2px",
            "1 px",
            "1%%",
            "１px",
            "1💬px",
        ] {
            let reference = length_calc(value, units.font_size, units.root_font_size, &units.env);
            let bits = |v: LengthCalc| (v.px.to_bits(), v.percent.to_bits(), v.has_percent);
            assert_eq!(
                computed_length(value, &units).map(bits),
                reference.map(bits),
                "{value}"
            );
        }
    }

    #[test]
    fn lengths_read_against_the_font_and_the_viewport() {
        let units = units();
        assert_eq!(length_percent("12px", &units), Some(Dim::Px(12.)));
        assert_eq!(length_percent("1.5em", &units), Some(Dim::Px(30.)));
        assert_eq!(length_percent("2rem", &units), Some(Dim::Px(32.)));
        assert_eq!(length_percent("10vw", &units), Some(Dim::Px(80.)));
        assert_eq!(length_percent("50%", &units), Some(Dim::Percent(0.5)));
        assert_eq!(length_percent("0%", &units), Some(Dim::Percent(0.)));
        assert_eq!(length_percent_calc("0%", &units), Some(DimVal::Percent(0.)));
        assert_eq!(length_percent("0", &units), Some(Dim::Px(0.)));
        assert_eq!(length_percent("auto", &units), None);
    }

    #[test]
    fn a_calc_of_both_a_length_and_a_percentage_is_not_held() {
        let units = units();
        assert_eq!(length_percent("calc(100% - 10px)", &units), None);
        assert_eq!(
            length_percent("calc(10px + 5px)", &units),
            Some(Dim::Px(15.))
        );
        assert_eq!(
            length_percent("calc(50% * 2)", &units),
            Some(Dim::Percent(1.))
        );
        assert_eq!(pixels("50%", &units), None);
    }

    #[test]
    fn splitting_keeps_calls_and_quotes_whole() {
        assert_eq!(
            split_outside("rgb(1, 2, 3) 4px, red", ','),
            vec!["rgb(1, 2, 3) 4px", "red"]
        );
        assert_eq!(
            words("1px solid rgb(0, 0, 0)"),
            vec!["1px", "solid", "rgb(0, 0, 0)"]
        );
        assert_eq!(split_outside("'a, b', c", ','), vec!["'a, b'", "c"]);
        assert_eq!(
            call_arguments("minmax(1px, 2fr)", "minmax"),
            Some("1px, 2fr")
        );
        assert_eq!(call_arguments("repeat (2, 1px)", "repeat"), Some("2, 1px"));
        assert_eq!(call_arguments("repeat(2, 1px) 1px", "repeat"), None);
        assert_eq!(
            function_name("Linear-Gradient(red, blue)").as_deref(),
            Some("linear-gradient")
        );
        assert_eq!(function_name("red"), None);
    }
}
