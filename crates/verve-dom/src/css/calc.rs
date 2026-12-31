//! `calc()` and its family (CSS Values 4): what a mathematical value comes to, in pixels and
//! a share of the basis the drawer resolves it against, and the one table of units every
//! length, angle and duration in this engine is read with.
//!
//! A value that is all absolute lengths is computed to `14px`; one with `%` in it keeps its
//! percentage — `calc(50% - 12px)` — for whoever knows what it is a percentage of. `var()` is
//! substituted before a value gets here. Only a value that is a single dimension or a single
//! mathematical function is read at all: `16 / 9` and `1 / -1`, a `grid-column` and an
//! `aspect-ratio`, are not arithmetic.

use super::font_units::FontUnits;
use super::media::Environment;
use super::syntax::{decimal, matching_parenthesis, stands_at};
use super::values::ROOT_FONT_SIZE;

/// The largest length, in pixels: what an infinite one is, as in Chrome.
const MAX_LENGTH: f32 = 33_554_400.;
/// Finite clamp for infinite percentages so both layout lengths and percentage-based numbers
/// (such as `scale: calc(infinity * 100%)` -> `3355440`) exceed `1e6` without overflowing `f32`.
const MAX_PERCENT: f32 = 335_544_000.;

/// A length as the drawer resolves it against its containing block: `px + percent% of basis`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LengthCalc {
    /// The part that is already pixels.
    pub px: f32,
    /// The part that is a percentage of the basis, `50.` for `50%`.
    pub percent: f32,
    /// Whether this value carried a percentage component (so `0%` remains distinct from `0px`).
    pub has_percent: bool,
}

/// Font, line-height, viewport, sibling, and query-container metrics used to resolve relative
/// units (`em`, `rem`, `lh`, `rlh`, `vi`, `vb`, `cqw`, `cqh`, `cqi`, `cqb`, `cqmin`, `cqmax`) and
/// tree-counting functions (`sibling-index()`, `sibling-count()`).
#[derive(Clone, Copy, Debug)]
pub(super) struct Metrics {
    pub font_size: f32,
    pub root_font_size: f32,
    pub line_height: f32,
    pub root_line_height: f32,
    pub container_width: Option<f32>,
    pub container_height: Option<f32>,
    /// What the font measures, and the root's.
    pub units: FontUnits,
    pub root_units: FontUnits,
    /// Whether the root element has a vertical `writing-mode` (swaps `vi`/`vb` axes).
    pub root_vertical: bool,
    /// Reserved root scrollbar gutter `[width, height]` subtracted from viewport length units.
    pub viewport_gutter: [f32; 2],
    /// 1-based element index among its parent's element children (`sibling-index()`).
    pub sibling_index: u32,
    /// Total element children under its parent (`sibling-count()`).
    pub sibling_count: u32,
}

impl Metrics {
    pub(super) fn from_fonts(font_size: f32, root_font_size: f32) -> Self {
        Self {
            font_size,
            root_font_size,
            line_height: font_size * 1.2,
            root_line_height: root_font_size * 1.2,
            container_width: None,
            container_height: None,
            units: FontUnits::of_size(font_size),
            root_units: FontUnits::of_size(root_font_size),
            root_vertical: false,
            viewport_gutter: [0., 0.],
            sibling_index: 1,
            sibling_count: 1,
        }
    }
}

/// Zero-allocation ASCII case-insensitive check for `sibling-index(` or `sibling-count(`.
#[inline]
pub(super) fn has_sibling_fn(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 14
        && text.match_indices('(').any(|(at, _)| {
            // 从左括号回看固定长度的 ASCII 函数名，避免遍历值里每个可能的前缀。
            at >= 13
                && (bytes[at - 13..at].eq_ignore_ascii_case(b"sibling-index")
                    || bytes[at - 13..at].eq_ignore_ascii_case(b"sibling-count"))
        })
}

/// Zero-allocation ASCII case-insensitive check for `sibling-count(`.
#[inline]
pub(super) fn has_sibling_count_fn(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 14
        && bytes.contains(&b'(')
        && bytes
            .windows(14)
            .any(|w| w.eq_ignore_ascii_case(b"sibling-count("))
}

/// A length in pixels: `12px`, `0.5em` against `font_size`, `1rem` against 16, `pt`, a bare
/// number or `0`, or a `calc()` that comes to one. A percentage, which is of something, is
/// not a length here.
pub fn length(text: &str, font_size: f32) -> Option<f32> {
    let length = length_calc(text, font_size, ROOT_FONT_SIZE, &Environment::default())?;
    (!length.has_percent).then_some(length.px)
}

/// A length as `px + percent%`, computed from `text`: `12px`, `1.5em`, `calc(100% - 2rem)`.
/// Answers `None` for a value this engine cannot resolve without a layout — a container unit —
/// or that is not a length at all.
pub fn length_calc(
    text: &str,
    font_size: f32,
    root_font_size: f32,
    env: &Environment,
) -> Option<LengthCalc> {
    length_calc_with_metrics(text, Metrics::from_fonts(font_size, root_font_size), env)
}

pub(super) fn length_calc_with_metrics(
    text: &str,
    metrics: Metrics,
    env: &Environment,
) -> Option<LengthCalc> {
    match value(text, metrics, env, &[])? {
        Amount::Length(length) => Some(length),
        Amount::Number(number)
            if !is_function(text.trim()) && (number == 0. || !text.contains(['e', 'E'])) =>
        {
            Some(LengthCalc {
                px: number,
                percent: 0.,
                has_percent: false,
            })
        }
        Amount::Number(_) | Amount::Angle(_) | Amount::Time(_) | Amount::Typed(..) => None,
    }
}

/// Evaluates a CSS math function that resolves to a plain `<number>` (including typed arithmetic
/// ratios such as `calc(10px / 2px)`).
pub(super) fn math_number(text: &str, metrics: Metrics, env: &Environment) -> Option<f32> {
    if !is_function(text.trim()) {
        return None;
    }
    match value(text, metrics, env, &[])? {
        Amount::Number(n) => Some(n),
        _ => None,
    }
}

/// The computed text of a value that is a mathematical function: `14px` when it is all
/// absolute, `25%` when it is a share alone, and `calc(50% - 12px)` when it is both. `None`
/// for any other value, and for a function this engine cannot work out, whose text is then
/// kept as written.
pub(super) fn math_text(
    text: &str,
    font_size: f32,
    root_font_size: f32,
    env: &Environment,
) -> Option<String> {
    math_text_with_metrics(text, Metrics::from_fonts(font_size, root_font_size), env)
}

pub(super) fn math_text_with_metrics(
    text: &str,
    metrics: Metrics,
    env: &Environment,
) -> Option<String> {
    math_text_with_vars(text, metrics, env, &[])
}

/// Evaluates a CSS math function for CSSOM specified-value serialization, preserving `calc(...)`
/// wrappers and CSS Values 4 §10.9 `NaN`/`infinity` canonical forms (`calc(NaN * 1px)`,
/// `calc(NaN * 1deg)`, `calc(infinity)`).
pub(crate) fn specified_math_text(text: &str) -> Option<String> {
    if !is_function(text.trim()) {
        return None;
    }
    let fmt_f = |v: f32| {
        let clean = if v.abs() < 1e-7 { 0. } else { v };
        if clean == 0. {
            return "0".to_owned();
        }
        let s = format!("{clean}");
        if s.contains('e') || s.contains('E') {
            let rounded = (f64::from(clean) * 1e6).round() / 1e6;
            let f = format!("{rounded:.6}");
            f.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s
        }
    };
    let special_dim = |v: f32, unit: &str| -> Option<String> {
        if v.is_nan() {
            Some(format!("calc(NaN * 1{unit})"))
        } else if v.is_infinite() {
            let sign = if v.is_sign_negative() { "-" } else { "" };
            Some(format!("calc({sign}infinity * 1{unit})"))
        } else {
            None
        }
    };
    Some(
        match value(
            text,
            Metrics::from_fonts(16., 16.),
            &Environment::default(),
            &[],
        )? {
            Amount::Number(n) => {
                if n.is_nan() {
                    "calc(NaN)".to_owned()
                } else if n.is_infinite() {
                    if n.is_sign_negative() {
                        "calc(-infinity)".to_owned()
                    } else {
                        "calc(infinity)".to_owned()
                    }
                } else {
                    format!("calc({})", fmt_f(n))
                }
            }
            Amount::Angle(deg) => {
                special_dim(deg, "deg").unwrap_or_else(|| format!("calc({}deg)", fmt_f(deg)))
            }
            Amount::Time(sec) => {
                special_dim(sec, "s").unwrap_or_else(|| format!("calc({}s)", fmt_f(sec)))
            }
            Amount::Length(LengthCalc {
                px,
                percent,
                has_percent,
            }) => {
                if !has_percent {
                    special_dim(px, "px").unwrap_or_else(|| format!("calc({}px)", fmt_f(px)))
                } else if px == 0. {
                    special_dim(percent, "%")
                        .unwrap_or_else(|| format!("calc({}%)", fmt_f(percent)))
                } else if px.is_nan() || percent.is_nan() {
                    "calc(NaN * 1px)".to_owned()
                } else if px > 0. {
                    format!("calc({}% + {}px)", fmt_f(percent), fmt_f(px))
                } else {
                    format!("calc({}% - {}px)", fmt_f(percent), fmt_f(-px))
                }
            }
            Amount::Typed(..) => return None,
        },
    )
}

/// Evaluates a CSS math function with optional named numeric constants (e.g. relative color
/// channel identifiers `r`, `g`, `b`, `h`, `s`, `l`, `alpha`).
pub(super) fn math_text_with_vars(
    text: &str,
    metrics: Metrics,
    env: &Environment,
    vars: &[(&str, f32)],
) -> Option<String> {
    if !is_function(text.trim()) {
        return None;
    }
    math_result(value(text, metrics, env, vars)?)
}

pub(super) fn color_math(text: &str, vars: &[(&str, f32)]) -> Option<String> {
    let amount = read_value(
        text,
        Metrics::from_fonts(16., 16.),
        &Environment::default(),
        vars,
        true,
    )?;
    math_result(amount)
}

fn math_result(amount: Amount) -> Option<String> {
    Some(match amount {
        Amount::Length(LengthCalc {
            px,
            percent,
            has_percent,
        }) => {
            if px.is_nan()
                || percent.is_nan()
                || (px.is_infinite()
                    && percent.is_infinite()
                    && px.is_sign_positive() != percent.is_sign_positive())
            {
                return Some("0px".to_owned());
            }
            if !has_percent {
                format!("{}px", decimal(px.clamp(-MAX_LENGTH, MAX_LENGTH)))
            } else if percent.is_infinite() {
                format!("{}%", decimal(percent.clamp(-MAX_PERCENT, MAX_PERCENT)))
            } else if px.is_infinite() {
                format!("{}px", decimal(px.clamp(-MAX_LENGTH, MAX_LENGTH)))
            } else if px == 0. {
                format!("{}%", decimal(percent))
            } else if px > 0. {
                format!("calc({}% + {}px)", decimal(percent), decimal(px))
            } else {
                format!("calc({}% - {}px)", decimal(percent), decimal(-px))
            }
        }
        Amount::Number(number) => {
            if number.is_infinite() {
                if number.is_sign_negative() {
                    "-infinity".to_owned()
                } else {
                    "infinity".to_owned()
                }
            } else {
                decimal(number)
            }
        }
        Amount::Angle(degrees) => {
            if degrees.is_nan() || degrees.is_infinite() {
                "0deg".to_owned()
            } else {
                format!("{}deg", decimal(degrees))
            }
        }
        Amount::Time(seconds) => {
            if seconds.is_nan() {
                "0s".to_owned()
            } else if seconds.is_infinite() {
                format!("{}s", decimal(seconds.clamp(-MAX_LENGTH, MAX_LENGTH)))
            } else {
                format!("{}s", decimal(seconds))
            }
        }
        Amount::Typed(..) => return None,
    })
}

/// Whether `text` is one call of a mathematical function, as a whole.
fn is_function(text: &str) -> bool {
    let Some(open) = text.find('(') else {
        return false;
    };
    let name = text[..open].to_ascii_lowercase();
    let closes_last = matching_parenthesis(text, open) == Some(text.len() - 1);
    closes_last
        && matches!(
            name.as_str(),
            "calc"
                | "min"
                | "max"
                | "clamp"
                | "round"
                | "mod"
                | "rem"
                | "abs"
                | "sign"
                | "pow"
                | "sqrt"
                | "hypot"
                | "log"
                | "exp"
                | "sin"
                | "cos"
                | "tan"
                | "asin"
                | "acos"
                | "atan"
                | "atan2"
                | "progress"
                | "calc-mix"
                | "sibling-index"
                | "sibling-count"
        )
}

/// Dimension exponents for CSS Values 4 typed arithmetic (`10px / 2px` -> `<number>`,
/// `10px * 20px / 5px` -> `<length>`, `10px / 2s * 4s` -> `<length>`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DimPowers {
    length: i8,
    angle: i8,
    time: i8,
    percent: i8,
}

impl DimPowers {
    const NUMBER: Self = Self {
        length: 0,
        angle: 0,
        time: 0,
        percent: 0,
    };
    const LENGTH: Self = Self {
        length: 1,
        angle: 0,
        time: 0,
        percent: 0,
    };
    const ANGLE: Self = Self {
        length: 0,
        angle: 1,
        time: 0,
        percent: 0,
    };
    const TIME: Self = Self {
        length: 0,
        angle: 0,
        time: 1,
        percent: 0,
    };
    const PERCENT: Self = Self {
        length: 0,
        angle: 0,
        time: 0,
        percent: 1,
    };

    fn add(self, other: Self) -> Option<Self> {
        Some(Self {
            length: self.length.checked_add(other.length)?,
            angle: self.angle.checked_add(other.angle)?,
            time: self.time.checked_add(other.time)?,
            percent: self.percent.checked_add(other.percent)?,
        })
    }

    fn sub(self, other: Self) -> Option<Self> {
        Some(Self {
            length: self.length.checked_sub(other.length)?,
            angle: self.angle.checked_sub(other.angle)?,
            time: self.time.checked_sub(other.time)?,
            percent: self.percent.checked_sub(other.percent)?,
        })
    }
}

/// What a mathematical value comes to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Amount {
    /// Pixels, and a percentage of whatever it is measured against.
    Length(LengthCalc),
    Number(f32),
    /// Degrees.
    Angle(f32),
    /// Seconds.
    Time(f32),
    /// Intermediate typed product/quotient of dimensions that must cancel out to a canonical CSS
    /// type before leaving the top-level math expression.
    Typed(f32, DimPowers),
}

impl Amount {
    fn to_typed(self) -> Option<(f32, DimPowers)> {
        match self {
            Amount::Number(n) => Some((n, DimPowers::NUMBER)),
            Amount::Length(l) if !l.has_percent => Some((l.px, DimPowers::LENGTH)),
            Amount::Length(l) if l.has_percent && l.px == 0. => {
                Some((l.percent, DimPowers::PERCENT))
            }
            Amount::Length(_) => None,
            Amount::Angle(a) => Some((a, DimPowers::ANGLE)),
            Amount::Time(t) => Some((t, DimPowers::TIME)),
            Amount::Typed(v, p) => Some((v, p)),
        }
    }

    fn from_typed(v: f32, p: DimPowers) -> Self {
        match p {
            DimPowers::NUMBER => Amount::Number(v),
            DimPowers::LENGTH => Amount::Length(LengthCalc {
                px: v,
                percent: 0.,
                has_percent: false,
            }),
            DimPowers::PERCENT => Amount::Length(LengthCalc {
                px: 0.,
                percent: v,
                has_percent: true,
            }),
            DimPowers::ANGLE => Amount::Angle(v),
            DimPowers::TIME => Amount::Time(v),
            other => Amount::Typed(v, other),
        }
    }

    fn add(self, other: Self) -> Option<Self> {
        Some(match (self, other) {
            (Amount::Length(a), Amount::Length(b)) => Amount::Length(LengthCalc {
                px: a.px + b.px,
                percent: a.percent + b.percent,
                has_percent: a.has_percent || b.has_percent,
            }),
            (Amount::Number(a), Amount::Number(b)) => Amount::Number(a + b),
            (Amount::Angle(a), Amount::Angle(b)) => Amount::Angle(a + b),
            (Amount::Time(a), Amount::Time(b)) => Amount::Time(a + b),
            (Amount::Typed(a, pa), Amount::Typed(b, pb)) if pa == pb => Amount::Typed(a + b, pa),
            _ => return None,
        })
    }

    fn mul(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Amount::Number(by), rest) | (rest, Amount::Number(by)) => Some(rest.scale(by)),
            (a, b) => {
                let (va, pa) = a.to_typed()?;
                let (vb, pb) = b.to_typed()?;
                Some(Self::from_typed(va * vb, pa.add(pb)?))
            }
        }
    }

    fn div(self, other: Self) -> Option<Self> {
        match other {
            Amount::Number(by) => Some(self.scale(1. / by)),
            b => {
                let (va, pa) = self.to_typed()?;
                let (vb, pb) = b.to_typed()?;
                Some(Self::from_typed(va / vb, pa.sub(pb)?))
            }
        }
    }

    fn scale(self, by: f32) -> Self {
        // Nothing times infinity stays zero on an unused channel (`calc(infinity * 1px)` has no
        // percentage), while multiplying an active component by `NaN` preserves `NaN`.
        match self {
            Amount::Length(a) => Amount::Length(LengthCalc {
                px: if a.px == 0. && (a.has_percent || by.is_infinite()) {
                    0.
                } else {
                    a.px * by
                },
                percent: if !a.has_percent || (a.percent == 0. && by.is_infinite()) {
                    0.
                } else {
                    a.percent * by
                },
                has_percent: a.has_percent,
            }),
            // One value, no parts: `calc(0 / 0)` is `NaN`, as the standard has it.
            Amount::Number(a) => Amount::Number(a * by),
            Amount::Angle(a) => Amount::Angle(a * by),
            Amount::Time(a) => Amount::Time(a * by),
            Amount::Typed(a, p) => Amount::Typed(a * by, p),
        }
    }

    /// The one number it is, when it has no percentage in it: what `min()`, `round()` and the
    /// rest need to compare two of them.
    fn plain(self) -> Option<f32> {
        match self {
            Amount::Length(a) if !a.has_percent => Some(a.px),
            Amount::Number(a) | Amount::Angle(a) | Amount::Time(a) | Amount::Typed(a, _) => Some(a),
            Amount::Length(_) => None,
        }
    }

    fn same_kind(self, other: Self) -> bool {
        match (self, other) {
            (Amount::Typed(_, pa), Amount::Typed(_, pb)) => pa == pb,
            _ => std::mem::discriminant(&self) == std::mem::discriminant(&other),
        }
    }

    /// `value` as the kind of amount `self` is.
    fn of_kind(self, value: f32) -> Self {
        match self {
            Amount::Number(_) => Amount::Number(value),
            Amount::Length(_) => Amount::Length(LengthCalc {
                px: value,
                percent: 0.,
                has_percent: false,
            }),
            Amount::Angle(_) => Amount::Angle(value),
            Amount::Time(_) => Amount::Time(value),
            Amount::Typed(_, p) => Amount::Typed(value, p),
        }
    }
}

/// What a number of a unit is, before the font sizes and the viewport it may be measured
/// against are known.
#[derive(Clone, Copy)]
enum Unit {
    /// A number of times `scale` of what `basis` is in pixels.
    Length {
        basis: Basis,
        scale: f32,
    },
    Percent,
    Number,
    /// Degrees in one of the unit.
    Angle(f32),
    /// Seconds in one of the unit.
    Time(f32),
}

/// What a length unit is measured in.
#[derive(Clone, Copy)]
enum Basis {
    Pixel,
    FontSize,
    RootFontSize,
    Font(FontUnit),
    RootFont(FontUnit),
    LineHeight,
    RootLineHeight,
    ViewportWidth,
    ViewportHeight,
    ViewportInline,
    ViewportBlock,
    ViewportMin,
    ViewportMax,
    ContainerWidth,
    ContainerHeight,
    ContainerMin,
    ContainerMax,
}

/// A unit that is a measure of a font.
#[derive(Clone, Copy)]
enum FontUnit {
    Ex,
    Ch,
    Cap,
    Ic,
}

impl FontUnit {
    fn of(self, units: &FontUnits) -> f32 {
        match self {
            Self::Ex => units.ex,
            Self::Ch => units.ch,
            Self::Cap => units.cap,
            Self::Ic => units.ic,
        }
    }
}

/// The one table of units.
fn unit(name: &str) -> Option<Unit> {
    let length = |basis, scale| Unit::Length { basis, scale };
    Some(match name.to_ascii_lowercase().as_str() {
        "" => Unit::Number,
        "%" => Unit::Percent,
        "px" => length(Basis::Pixel, 1.),
        "pt" => length(Basis::Pixel, 4. / 3.),
        "pc" => length(Basis::Pixel, 16.),
        "in" => length(Basis::Pixel, 96.),
        "cm" => length(Basis::Pixel, 96. / 2.54),
        "mm" => length(Basis::Pixel, 96. / 25.4),
        "q" => length(Basis::Pixel, 96. / 25.4 / 4.),
        "em" => length(Basis::FontSize, 1.),
        "ex" => length(Basis::Font(FontUnit::Ex), 1.),
        "ch" => length(Basis::Font(FontUnit::Ch), 1.),
        "cap" => length(Basis::Font(FontUnit::Cap), 1.),
        "ic" => length(Basis::Font(FontUnit::Ic), 1.),
        "rem" => length(Basis::RootFontSize, 1.),
        "rex" => length(Basis::RootFont(FontUnit::Ex), 1.),
        "rch" => length(Basis::RootFont(FontUnit::Ch), 1.),
        "rcap" => length(Basis::RootFont(FontUnit::Cap), 1.),
        "ric" => length(Basis::RootFont(FontUnit::Ic), 1.),
        "lh" => length(Basis::LineHeight, 1.),
        "rlh" => length(Basis::RootLineHeight, 1.),
        "vw" | "svw" | "lvw" | "dvw" => length(Basis::ViewportWidth, 1.),
        "vh" | "svh" | "lvh" | "dvh" => length(Basis::ViewportHeight, 1.),
        "vi" | "svi" | "lvi" | "dvi" => length(Basis::ViewportInline, 1.),
        "vb" | "svb" | "lvb" | "dvb" => length(Basis::ViewportBlock, 1.),
        "vmin" | "svmin" | "lvmin" | "dvmin" => length(Basis::ViewportMin, 1.),
        "vmax" | "svmax" | "lvmax" | "dvmax" => length(Basis::ViewportMax, 1.),
        "cqw" | "cqi" => length(Basis::ContainerWidth, 1.),
        "cqh" | "cqb" => length(Basis::ContainerHeight, 1.),
        "cqmin" => length(Basis::ContainerMin, 1.),
        "cqmax" => length(Basis::ContainerMax, 1.),
        "deg" => Unit::Angle(1.),
        "grad" => Unit::Angle(0.9),
        "rad" => Unit::Angle(180. / std::f32::consts::PI),
        "turn" => Unit::Angle(360.),
        "s" => Unit::Time(1.),
        "ms" => Unit::Time(0.001),
        _ => return None,
    })
}

/// A value of one dimension or one function, which is what a length or a mathematical value
/// is, never bare arithmetic.
fn value(text: &str, metrics: Metrics, env: &Environment, vars: &[(&str, f32)]) -> Option<Amount> {
    read_value(text, metrics, env, vars, false)
}

fn read_value(
    text: &str,
    metrics: Metrics,
    env: &Environment,
    vars: &[(&str, f32)],
    positive_percent_basis: bool,
) -> Option<Amount> {
    let mut reader = Reader {
        text: text.trim(),
        at: 0,
        metrics,
        env,
        vars,
        positive_percent_basis,
    };
    let amount = reader.unary()?;
    reader.skip_space();
    (reader.at == reader.text.len() && !matches!(amount, Amount::Typed(..))).then_some(amount)
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    metrics: Metrics,
    env: &'a Environment,
    vars: &'a [(&'a str, f32)],
    positive_percent_basis: bool,
}

impl Reader<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn skip_space(&mut self) {
        loop {
            while self.peek().is_some_and(|c| c.is_ascii_whitespace()) {
                self.at += 1;
            }
            if self.text.as_bytes().get(self.at..self.at + 2) == Some(b"/*") {
                self.at += 2;
                while self.at + 1 < self.text.len()
                    && self.text.as_bytes().get(self.at..self.at + 2) != Some(b"*/")
                {
                    self.at += 1;
                }
                if self.text.as_bytes().get(self.at..self.at + 2) == Some(b"*/") {
                    self.at += 2;
                }
            } else {
                break;
            }
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.peek() == Some(c) {
            self.at += 1;
            return true;
        }
        false
    }

    fn sum(&mut self) -> Option<Amount> {
        let mut left = self.product()?;
        loop {
            self.skip_space();
            let sign = match self.peek() {
                Some(b'+') => 1.,
                Some(b'-') => -1.,
                _ => return Some(left),
            };
            self.at += 1;
            left = left.add(self.product()?.scale(sign))?;
        }
    }

    fn product(&mut self) -> Option<Amount> {
        let mut left = self.unary()?;
        loop {
            self.skip_space();
            let divide = match self.peek() {
                Some(b'*') => false,
                Some(b'/') => true,
                _ => return Some(left),
            };
            self.at += 1;
            let right = self.unary()?;
            left = if divide {
                left.div(right)?
            } else {
                left.mul(right)?
            };
        }
    }

    fn unary(&mut self) -> Option<Amount> {
        self.skip_space();
        if self.eat(b'-') {
            return Some(self.unary()?.scale(-1.));
        }
        self.eat(b'+');
        self.primary()
    }

    fn primary(&mut self) -> Option<Amount> {
        self.skip_space();
        if self.eat(b'(') {
            let inner = self.sum()?;
            self.skip_space();
            return self.eat(b')').then_some(inner);
        }
        if self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
            return self.function();
        }
        self.dimension()
    }

    /// `12px`, `.5em`, `1e2px`, `50%`, `2`, `45deg`, `200ms`.
    fn dimension(&mut self) -> Option<Amount> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit() || c == b'.') {
            self.at += 1;
        }
        if self.at == start {
            return None;
        }
        // Scientific notation exponent (`1e1`, `1.5e-2`, `1E+3`): only consume when digits follow.
        if self.peek().is_some_and(|c| matches!(c, b'e' | b'E')) {
            let saved = self.at;
            self.at += 1;
            if self.peek().is_some_and(|c| matches!(c, b'+' | b'-')) {
                self.at += 1;
            }
            let exp_digits = self.at;
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.at += 1;
            }
            if self.at == exp_digits {
                self.at = saved;
            }
        }
        let number: f32 = self.text[start..self.at].parse().ok()?;
        let unit_start = self.at;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'%')
        {
            self.at += 1;
        }
        Some(self.scaled(number, unit(&self.text[unit_start..self.at])?))
    }

    /// `number` of `unit`, as the amount it is.
    fn scaled(&self, number: f32, unit: Unit) -> Amount {
        match unit {
            Unit::Number => Amount::Number(number),
            Unit::Percent => Amount::Length(LengthCalc {
                px: 0.,
                percent: number,
                has_percent: true,
            }),
            Unit::Length { basis, scale } => {
                let vw = (self.env.width - self.metrics.viewport_gutter[0]).max(0.);
                let vh = (self.env.height - self.metrics.viewport_gutter[1]).max(0.);
                let basis = match basis {
                    Basis::Pixel => 1.,
                    Basis::FontSize => self.metrics.font_size,
                    Basis::RootFontSize => self.metrics.root_font_size,
                    Basis::Font(unit) => unit.of(&self.metrics.units),
                    Basis::RootFont(unit) => unit.of(&self.metrics.root_units),
                    Basis::LineHeight => self.metrics.line_height,
                    Basis::RootLineHeight => self.metrics.root_line_height,
                    Basis::ViewportWidth => vw / 100.,
                    Basis::ViewportHeight => vh / 100.,
                    Basis::ViewportInline => {
                        (if self.metrics.root_vertical { vh } else { vw }) / 100.
                    }
                    Basis::ViewportBlock => {
                        (if self.metrics.root_vertical { vw } else { vh }) / 100.
                    }
                    Basis::ViewportMin => vw.min(vh) / 100.,
                    Basis::ViewportMax => vw.max(vh) / 100.,
                    Basis::ContainerWidth => {
                        self.metrics.container_width.unwrap_or(self.env.width) / 100.
                    }
                    Basis::ContainerHeight => {
                        self.metrics.container_height.unwrap_or(self.env.height) / 100.
                    }
                    Basis::ContainerMin => {
                        let cw = self.metrics.container_width.unwrap_or(self.env.width);
                        let ch = self.metrics.container_height.unwrap_or(self.env.height);
                        cw.min(ch) / 100.
                    }
                    Basis::ContainerMax => {
                        let cw = self.metrics.container_width.unwrap_or(self.env.width);
                        let ch = self.metrics.container_height.unwrap_or(self.env.height);
                        cw.max(ch) / 100.
                    }
                };
                Amount::Length(LengthCalc {
                    px: number * scale * basis,
                    percent: 0.,
                    has_percent: false,
                })
            }
            Unit::Angle(degrees) => Amount::Angle(number * degrees),
            Unit::Time(seconds) => Amount::Time(number * seconds),
        }
    }

    /// `calc(…)`, `min(…)`, `max(…)`, `clamp(…)`, `round(…)`, `mod(…)`, `rem(…)`, `abs(…)`,
    /// `sign(…)`.
    fn function_name(&mut self) -> String {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_alphanumeric()) {
            self.at += 1;
        }
        let mut name = self.text[start..self.at].to_ascii_lowercase();
        // Hyphenated math function names (`calc-mix(`, `sibling-index(`, `sibling-count(`),
        // without consuming `-` as a subtraction operator after identifiers such as `pi`.
        let rest_bytes = &self.text.as_bytes()[self.at..];
        if name == "calc"
            && rest_bytes
                .get(..5)
                .is_some_and(|rest| rest.eq_ignore_ascii_case(b"-mix("))
        {
            self.at += 4;
            name.push_str("-mix");
        } else if name == "sibling"
            && rest_bytes
                .get(..7)
                .is_some_and(|rest| rest.eq_ignore_ascii_case(b"-index("))
        {
            self.at += 6;
            name.push_str("-index");
        } else if name == "sibling"
            && rest_bytes
                .get(..7)
                .is_some_and(|rest| rest.eq_ignore_ascii_case(b"-count("))
        {
            self.at += 6;
            name.push_str("-count");
        }
        name
    }

    fn function(&mut self) -> Option<Amount> {
        let name = self.function_name();
        // The constants of CSS Values 4 §10.7: `infinity` is what Tailwind's `rounded-full`
        // multiplies a length by.
        let constant = match name.as_str() {
            "infinity" => Some(f32::INFINITY),
            "pi" => Some(std::f32::consts::PI),
            "e" => Some(std::f32::consts::E),
            "nan" => Some(f32::NAN),
            _ => None,
        };
        if let Some(constant) = constant {
            return Some(Amount::Number(constant));
        }
        if let Some((_, val)) = self
            .vars
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(&name))
        {
            return Some(Amount::Number(*val));
        }
        self.skip_space();
        if !self.eat(b'(') {
            return None;
        }
        if name == "sibling-index" {
            self.skip_space();
            return self
                .eat(b')')
                .then(|| Amount::Number(self.metrics.sibling_index.max(1) as f32));
        }
        if name == "sibling-count" {
            self.skip_space();
            return self
                .eat(b')')
                .then(|| Amount::Number(self.metrics.sibling_count.max(1) as f32));
        }
        if name == "round" {
            return self.round_call();
        }
        if name == "calc-mix" {
            return self.mix_call();
        }
        // `progress([no-clamp]? value, start, end)`: how far `value` is from `start` to `end`.
        let mut clamped = true;
        if name == "progress" {
            self.skip_space();
            let rest = &self.text[self.at..];
            if stands_at(rest, 0, "no-clamp") && rest[8..].starts_with(char::is_whitespace) {
                clamped = false;
                self.at += 8;
            }
        }
        let mut args = Vec::new();
        loop {
            args.push(self.sum()?);
            self.skip_space();
            if self.eat(b')') {
                break;
            }
            if !self.eat(b',') {
                return None;
            }
        }
        if name == "progress" {
            return progress(&args, clamped);
        }
        apply(&name, &args, self.positive_percent_basis)
    }

    /// Reads `calc-mix([<value> <percentage>?]#)`: the sum of each value's share.
    fn mix_call(&mut self) -> Option<Amount> {
        let (mut values, mut weights) = (Vec::new(), Vec::new());
        loop {
            values.push(self.sum()?);
            self.skip_space();
            weights.push(match self.peek()? {
                b',' | b')' => None,
                _ => match self.unary()? {
                    Amount::Length(share) if share.has_percent && share.px == 0. => {
                        Some(share.percent.clamp(0., 100.))
                    }
                    _ => return None,
                },
            });
            self.skip_space();
            if self.eat(b')') {
                break;
            }
            if !self.eat(b',') {
                return None;
            }
        }
        let shares = mix_shares(&weights);
        // With no share at all it is a zero of what the first value is.
        let mut mixed = values.first()?.scale(shares.first()? / 100.);
        for (value, share) in values.iter().zip(&shares).skip(1) {
            if !value.same_kind(mixed) {
                return None;
            }
            if *share > 0. {
                mixed = mixed.add(value.scale(share / 100.))?;
            }
        }
        Some(mixed)
    }

    /// Reads `round([nearest | up | down | to-zero,] value[, step])`.
    fn round_call(&mut self) -> Option<Amount> {
        self.skip_space();
        let saved = self.at;
        let kw_start = self.at;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'-')
        {
            self.at += 1;
        }
        let strategy = if self.at > kw_start {
            let word = self.text[kw_start..self.at].to_ascii_lowercase();
            let parsed = match word.as_str() {
                "nearest" => Some(RoundStrategy::Nearest),
                "up" => Some(RoundStrategy::Up),
                "down" => Some(RoundStrategy::Down),
                "to-zero" => Some(RoundStrategy::ToZero),
                _ => None,
            };
            self.skip_space();
            if let Some(s) = parsed
                && self.eat(b',')
            {
                s
            } else {
                self.at = saved;
                RoundStrategy::Nearest
            }
        } else {
            RoundStrategy::Nearest
        };
        let mut args = Vec::new();
        loop {
            args.push(self.sum()?);
            self.skip_space();
            if self.eat(b')') {
                break;
            }
            if !self.eat(b',') {
                return None;
            }
        }
        apply_round(strategy, &args)
    }
}

/// The share of each item of a `calc-mix()` in percent (CSS Values 5 §"calc-mix()"): an item
/// without one has an equal part of what the others leave of 100, and shares that come to more
/// than 100 are scaled down to it. Shares that come to less stay as they are.
pub(super) fn mix_shares(weights: &[Option<f32>]) -> Vec<f32> {
    let given: f32 = weights.iter().flatten().sum();
    let open = weights.iter().filter(|weight| weight.is_none()).count();
    let rest = (100. - given).max(0.) / open.max(1) as f32;
    let scale = if given > 100. { 100. / given } else { 1. };
    weights
        .iter()
        .map(|weight| weight.map_or(rest, |weight| weight * scale))
        .collect()
}

#[derive(Clone, Copy)]
enum RoundStrategy {
    Nearest,
    Up,
    Down,
    ToZero,
}

fn apply_round(strategy: RoundStrategy, args: &[Amount]) -> Option<Amount> {
    let (kind, vals) = numbers(args)?;
    let (val, step) = match *vals.as_slice() {
        // CSS Values 4 §10.6: omitting the step defaults to `1` only for `<number>` values.
        [v] if matches!(kind, Amount::Number(_)) => (v, 1.),
        [v, s] => (v, s.abs()),
        _ => return None,
    };
    let rounded = if step.is_nan() {
        f32::NAN
    } else if step.is_infinite() {
        round_to_infinite_step(strategy, val)
    } else if val.is_infinite() && step != 0. {
        val
    } else {
        // A step of zero is NaN, which dividing by it comes to for zero but not for the rest.
        let q = if step == 0. { f32::NAN } else { val / step };
        step * match strategy {
            // CSS Values 4 §10.6: half-way rounds toward +infinity.
            RoundStrategy::Nearest => (q + 0.5).floor(),
            RoundStrategy::Up => q.ceil(),
            RoundStrategy::Down => q.floor(),
            RoundStrategy::ToZero => q.trunc(),
        }
    };
    Some(kind.of_kind(rounded))
}

/// `round()` by an infinite step (CSS Values 4 §10.6.1): a zero of the value's sign, unless the
/// strategy rounds away from it.
fn round_to_infinite_step(strategy: RoundStrategy, val: f32) -> f32 {
    match strategy {
        _ if val.is_infinite() || val.is_nan() => f32::NAN,
        RoundStrategy::Up if val > 0. => f32::INFINITY,
        RoundStrategy::Down if val < 0. => f32::NEG_INFINITY,
        _ => 0_f32.copysign(val),
    }
}

/// `mod()` and `rem()` (CSS Values 4 §10.6.1): NaN of an infinite value or by zero; by an
/// infinite divisor the value itself, except that `mod()` of the other sign is NaN.
fn modulus(name: &str, a: f32, b: f32) -> f32 {
    if b == 0. || a.is_infinite() {
        f32::NAN
    } else if b.is_infinite() {
        if name == "mod" && a.is_sign_negative() != b.is_sign_negative() {
            f32::NAN
        } else {
            a
        }
    } else if name == "mod" {
        let r = a - b * (a / b).floor();
        if r == 0. { 0_f32.copysign(b) } else { r }
    } else {
        let r = a % b;
        if r == 0. { 0_f32.copysign(a) } else { r }
    }
}

/// The lesser of two numbers as CSS Values 4 § 10.9 orders them: −0 is less than 0, and NaN
/// in either is NaN.
fn least(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == b {
        if a.is_sign_negative() { a } else { b }
    } else {
        a.min(b)
    }
}

/// The greater of two numbers, ordered as [`least`] orders them.
fn most(a: f32, b: f32) -> f32 {
    if a.is_nan() || b.is_nan() {
        f32::NAN
    } else if a == b {
        if a.is_sign_negative() { b } else { a }
    } else {
        a.max(b)
    }
}

/// `progress()` of its three arguments, which are of one kind: a number, 0 at `start` and 1 at
/// `end`, held between the two unless `clamped` is off. When `start` is `end` it is ±∞ past
/// them and 0 at them, and 0 held.
fn progress(args: &[Amount], clamped: bool) -> Option<Amount> {
    let &[value, start, end] = args else {
        return None;
    };
    if !value.same_kind(start) || !value.same_kind(end) {
        return None;
    }
    // Lengths with percentages compare when every one is a percentage, or none is.
    let parts = |a: Amount| match a {
        Amount::Length(l) => (l.px, l.percent),
        other => (other.plain().unwrap_or(f32::NAN), 0.),
    };
    let ((v, vp), (s, sp), (e, ep)) = (parts(value), parts(start), parts(end));
    let (v, s, e) = if vp == 0. && sp == 0. && ep == 0. {
        (v, s, e)
    } else if v == 0. && s == 0. && e == 0. {
        (vp, sp, ep)
    } else {
        return None;
    };
    let mut ratio = (v - s) / (e - s);
    if ratio.is_nan() {
        ratio = 0.;
    }
    if clamped {
        ratio = if e == s { 0. } else { ratio.clamp(0., 1.) };
    }
    Some(Amount::Number(ratio))
}

/// The exponential functions of CSS Values 4 § 10.8, of numbers: `pow()`, `sqrt()`, `log()`,
/// `exp()`.
fn apply_exponential(name: &str, args: &[Amount]) -> Option<Amount> {
    let number = match (name, args) {
        ("pow", &[Amount::Number(base), Amount::Number(power)]) => base.powf(power),
        ("sqrt", &[Amount::Number(n)]) => n.sqrt(),
        ("exp", &[Amount::Number(n)]) => n.exp(),
        ("log", &[Amount::Number(n)]) => n.ln(),
        ("log", &[Amount::Number(n), Amount::Number(base)]) => n.ln() / base.ln(),
        _ => return None,
    };
    Some(Amount::Number(number))
}

/// The function `name` of `args`. Most compare numbers, which a percentage is not until a
/// layout says what it is a percentage of: `min(50%, 10px)` keeps its text.
fn apply(name: &str, args: &[Amount], positive_percent_basis: bool) -> Option<Amount> {
    if name == "calc" {
        return match args {
            [one] => Some(*one),
            _ => None,
        };
    }
    if let Some(trig) = apply_trig(name, args) {
        return Some(trig);
    }
    if let Some(exponential) = apply_exponential(name, args) {
        return Some(exponential);
    }
    if matches!(name, "min" | "max" | "clamp")
        && !args.is_empty()
        && args.iter().all(|a| matches!(a, Amount::Length(_)))
    {
        if args
            .iter()
            .any(|a| matches!(a, Amount::Length(l) if l.px.is_nan() || l.percent.is_nan()))
        {
            return Some(Amount::Length(LengthCalc {
                px: f32::NAN,
                percent: 0.,
                has_percent: false,
            }));
        }
        if args
            .iter()
            .all(|a| matches!(a, Amount::Length(l) if l.has_percent && l.px == 0.))
            // 颜色通道的百分比基准为正；布局中的百分比需等待实际参考长度。
            && (positive_percent_basis || args
                .iter()
                .any(|a| matches!(a, Amount::Length(l) if l.percent.is_infinite())))
        {
            let pcts: Vec<f32> = args
                .iter()
                .map(|a| match a {
                    Amount::Length(l) => l.percent,
                    _ => unreachable!(),
                })
                .collect();
            let res = match (name, pcts.as_slice()) {
                ("min", _) => pcts.iter().copied().fold(f32::INFINITY, least),
                ("max", _) => pcts.iter().copied().fold(f32::NEG_INFINITY, most),
                ("clamp", &[lo, v, hi]) => most(lo, least(v, hi)),
                _ => return None,
            };
            return Some(Amount::Length(LengthCalc {
                px: 0.,
                percent: res,
                has_percent: true,
            }));
        }
        // Mixed px + infinite percent: `-infinity * 1%` wins `min`, `+infinity * 1%` wins `max`.
        if name == "min"
            && args
                .iter()
                .any(|a| matches!(a, Amount::Length(l) if l.percent == f32::NEG_INFINITY))
        {
            return Some(Amount::Length(LengthCalc {
                px: 0.,
                percent: f32::NEG_INFINITY,
                has_percent: true,
            }));
        }
        if name == "max"
            && args
                .iter()
                .any(|a| matches!(a, Amount::Length(l) if l.percent == f32::INFINITY))
        {
            return Some(Amount::Length(LengthCalc {
                px: 0.,
                percent: f32::INFINITY,
                has_percent: true,
            }));
        }
    }
    apply_numeric(name, args)
}

fn apply_numeric(name: &str, args: &[Amount]) -> Option<Amount> {
    let (kind, numbers) = numbers(args)?;
    match (name, numbers[..].as_ref()) {
        ("min", _) => Some(kind.of_kind(numbers.iter().copied().fold(f32::INFINITY, least))),
        ("max", _) => Some(kind.of_kind(numbers.iter().copied().fold(f32::NEG_INFINITY, most))),
        // The value held between the bounds, and the lower bound when they cross (CSS Values 4
        // §10.3: `clamp(MIN, VAL, MAX)` is `max(MIN, min(VAL, MAX))`).
        ("clamp", &[low, value, high]) => Some(kind.of_kind(most(low, least(value, high)))),
        ("abs", &[one]) => Some(kind.of_kind(if one == 0. { 0. } else { one.abs() })),
        ("hypot", _) => Some(kind.of_kind(numbers.iter().map(|n| n * n).sum::<f32>().sqrt())),
        // `sign(0)` is 0 and `sign(-0)` is −0, where `signum` gives ±1.
        ("sign", &[one]) => Some(Amount::Number(if one == 0. || one.is_nan() {
            one
        } else {
            one.signum()
        })),
        // `round()` is read by `round_call`, strategy and all, so it never gets here.
        ("mod" | "rem", &[a, b]) => Some(kind.of_kind(modulus(name, a, b))),
        _ => None,
    }
}

fn apply_trig(name: &str, args: &[Amount]) -> Option<Amount> {
    let exact_deg = |arg: Amount| match arg {
        Amount::Angle(deg) if deg.is_finite() => Some(deg),
        _ => None,
    };
    let radians = |arg: Amount| match arg {
        Amount::Angle(deg) => Some(deg.to_radians()),
        Amount::Number(rad) => Some(rad),
        _ => None,
    };
    match (name, args) {
        ("sin", &[arg]) => {
            if let Some(deg) = exact_deg(arg) {
                if deg == 0. {
                    return Some(Amount::Number(deg));
                }
                let rem = deg.rem_euclid(360.);
                if (rem - 0.).abs() < 1e-6 || (rem - 180.).abs() < 1e-6 || (rem - 360.).abs() < 1e-6
                {
                    return Some(Amount::Number(0.));
                }
                if (rem - 90.).abs() < 1e-6 {
                    return Some(Amount::Number(1.));
                }
                if (rem - 270.).abs() < 1e-6 {
                    return Some(Amount::Number(-1.));
                }
            }
            Some(Amount::Number(radians(arg)?.sin()))
        }
        ("cos", &[arg]) => {
            if let Some(deg) = exact_deg(arg) {
                let rem = deg.rem_euclid(360.);
                if (rem - 0.).abs() < 1e-6 || (rem - 360.).abs() < 1e-6 {
                    return Some(Amount::Number(1.));
                }
                if (rem - 90.).abs() < 1e-6 || (rem - 270.).abs() < 1e-6 {
                    return Some(Amount::Number(0.));
                }
                if (rem - 180.).abs() < 1e-6 {
                    return Some(Amount::Number(-1.));
                }
            }
            Some(Amount::Number(radians(arg)?.cos()))
        }
        ("tan", &[arg]) => {
            if let Some(deg) = exact_deg(arg) {
                if deg == 0. {
                    return Some(Amount::Number(deg));
                }
                let rem = deg.rem_euclid(360.);
                if (rem - 0.).abs() < 1e-6 || (rem - 180.).abs() < 1e-6 || (rem - 360.).abs() < 1e-6
                {
                    return Some(Amount::Number(0.));
                }
                if (rem - 45.).abs() < 1e-6 || (rem - 225.).abs() < 1e-6 {
                    return Some(Amount::Number(1.));
                }
                if (rem - 135.).abs() < 1e-6 || (rem - 315.).abs() < 1e-6 {
                    return Some(Amount::Number(-1.));
                }
                if (rem - 90.).abs() < 1e-6 {
                    return Some(Amount::Number(f32::INFINITY));
                }
                if (rem - 270.).abs() < 1e-6 {
                    return Some(Amount::Number(f32::NEG_INFINITY));
                }
            }
            Some(Amount::Number(radians(arg)?.tan()))
        }
        ("asin", &[Amount::Number(n)]) => Some(Amount::Angle(n.asin().to_degrees())),
        ("acos", &[Amount::Number(n)]) => Some(Amount::Angle(n.acos().to_degrees())),
        ("atan", &[Amount::Number(n)]) => Some(Amount::Angle(n.atan().to_degrees())),
        ("atan2", &[y, x]) if y.same_kind(x) => {
            Some(Amount::Angle(y.plain()?.atan2(x.plain()?).to_degrees()))
        }
        _ => None,
    }
}

/// The arguments as plain numbers, and the kind they all are.
fn numbers(args: &[Amount]) -> Option<(Amount, Vec<f32>)> {
    let first = *args.first()?;
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if !arg.same_kind(first) {
            return None;
        }
        out.push(arg.plain()?);
    }
    Some((first, out))
}

/// A plain number: `2`, `0.5`, `-1`; not `inf`, not `NaN`, not one with a unit.
pub fn number(text: &str) -> Option<f32> {
    text.trim().parse::<f32>().ok().filter(|n| n.is_finite())
}

/// A number and its unit split apart: `45deg` as `(45, Unit::Angle(1.))`.
fn dimension(token: &str) -> Option<(f32, Unit)> {
    let token = token.trim();
    if let Some(number) = number(token) {
        return Some((number, Unit::Number));
    }
    // The unit is the letters at the end, so that the `e` of `1e2deg` stays in the number.
    let split = token
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .len();
    let digits = &token[..split];
    // The unit touches its number (CSS Syntax 3 section 4.3.3), which `number` would not insist on.
    if digits.ends_with(char::is_whitespace) {
        return None;
    }
    Some((number(digits)?, unit(&token[split..])?))
}

/// An angle in degrees: a number and one of the angle units (`45deg`, `100grad`, `1.5708rad`,
/// `0.25turn`), never a bare number.
pub fn angle(token: &str) -> Option<f32> {
    match dimension(token)? {
        (number, Unit::Angle(degrees)) => Some(number * degrees),
        _ => None,
    }
}

/// An angle in degrees: [`angle`], or a bare number.
pub(super) fn degrees(token: &str) -> Option<f32> {
    match dimension(token)? {
        (number, Unit::Angle(degrees)) => Some(number * degrees),
        (number, Unit::Number) => Some(number),
        _ => None,
    }
}

/// A time in milliseconds: `150ms`, `0.15s`. A bare number is no time, nor is a word that
/// happens to end in `s` (`spin-forms`).
pub(super) fn milliseconds(token: &str) -> Option<f64> {
    let token = token.trim();
    let split = token.find(|c: char| c.is_ascii_alphabetic())?;
    let number: f64 = token[..split].parse().ok()?;
    match unit(&token[split..])? {
        Unit::Time(seconds) => Some((number * f64::from(seconds) * 1e6).round() / 1e3),
        _ => None,
    }
}

#[cfg(test)]
#[path = "calc_tests.rs"]
mod tests;
