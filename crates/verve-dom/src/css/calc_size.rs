//! CSS Values and Units Level 5 `calc-size()` parsing, canonical serialization, computed-value
//! simplification, interpolation, composition, and layout evaluation support, together with
//! `interpolate-size: allow-keywords` keyword-to-length interpolation.

use super::calc::{Metrics, length_calc_with_metrics};
use super::color_value::number_text;
use super::interpolate::Composite;
use super::media::Environment;
use super::syntax::{matching_parenthesis, split_outside};

/// Maximum AST node budget when expanding nested `calc-size()` expressions for interpolation
/// (prevents exponential blowup; CSSWG #10369).
const MAX_EXPAND_NODES: usize = 128;
/// Maximum nested `calc-size(calc-size(...))` depth allowed for interpolation expansion.
const MAX_NEST_DEPTH: usize = 16;

/// Zero-allocation case-insensitive check for `calc-size(`.
#[inline]
pub fn has_calc_size(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 10
        && bytes.contains(&b'(')
        && bytes
            .windows(10)
            .any(|w| w.eq_ignore_ascii_case(b"calc-size("))
}

/// Whether `property` accepts `calc-size()` and participates in `interpolate-size`.
#[inline]
pub fn is_calc_size_property(property: &str) -> bool {
    matches!(
        property,
        "width"
            | "height"
            | "min-width"
            | "max-width"
            | "min-height"
            | "max-height"
            | "inline-size"
            | "block-size"
            | "min-inline-size"
            | "max-inline-size"
            | "min-block-size"
            | "max-block-size"
            | "flex-basis"
    )
}

/// Whether `property` is a `max-*` sizing property (which forbids `auto` as a basis/keyword).
#[inline]
fn is_max_size_property(property: &str) -> bool {
    matches!(
        property,
        "max-width" | "max-height" | "max-inline-size" | "max-block-size"
    )
}

/// Intrinsic sizing keyword usable as a `calc-size()` basis or `interpolate-size` endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BasisKeyword {
    Auto,
    MinContent,
    MaxContent,
    FitContent,
    Stretch,
    Content,
}

impl BasisKeyword {
    pub fn parse(property: &str, text: &str) -> Option<Self> {
        let lower = text.trim().to_ascii_lowercase();
        match lower.as_str() {
            "auto" if !is_max_size_property(property) => Some(Self::Auto),
            "min-content" | "-webkit-min-content" => Some(Self::MinContent),
            "max-content" | "-webkit-max-content" => Some(Self::MaxContent),
            "fit-content" | "-webkit-fit-content" => Some(Self::FitContent),
            "stretch" | "-webkit-fill-available" | "-moz-available" => Some(Self::Stretch),
            "content" if property == "flex-basis" => Some(Self::Content),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::MinContent => "min-content",
            Self::MaxContent => "max-content",
            Self::FitContent => "fit-content",
            Self::Stretch => "stretch",
            Self::Content => "content",
        }
    }
}

/// The first argument (`<calc-size-basis>`) of `calc-size(<basis>, <calc-sum>)`.
#[derive(Clone, Debug, PartialEq)]
pub enum CalcSizeBasis {
    Any,
    Keyword(BasisKeyword),
    Length(f64, String),
    Percent(f64),
    Calc(Box<SizeExpr>),
    Nested(Box<CalcSize>),
}

/// A parsed `calc-size(<basis>, <expr>)` value.
#[derive(Clone, Debug, PartialEq)]
pub struct CalcSize {
    pub basis: CalcSizeBasis,
    pub expr: SizeExpr,
}

/// Expression node inside `calc-size()` calculation or `<calc-size-basis>`.
#[derive(Clone, Debug, PartialEq)]
pub enum SizeExpr {
    Dim(f64, String),
    Percent(f64),
    Number(f64),
    Size,
    Add(Vec<SizeExpr>),
    /// Product `coeff * factors[0] * factors[1] * ...`.
    Mul(f64, Vec<SizeExpr>),
    Div(Box<SizeExpr>, Box<SizeExpr>),
    Func(String, Vec<SizeExpr>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ValType {
    Number,
    LengthPercent,
}

/// Validates a top-level `calc-size(...)` declaration for `property`.
pub(crate) fn validate(property: &str, value: &str) -> bool {
    parse(property, value).is_some()
}

/// Parses and canonically serializes a specified `calc-size(...)` value.
pub(crate) fn serialize_specified(property: &str, value: &str) -> Option<String> {
    let cs = parse(property, value)?;
    Some(cs.format_specified())
}

/// Computes a `calc-size(...)` value against element font/viewport metrics (resolving relative
/// length units to `px` and simplifying linear combinations).
pub(super) fn compute(
    property: &str,
    value: &str,
    metrics: Metrics,
    env: &Environment,
) -> Option<String> {
    let mut cs = parse(property, value)?;
    cs.resolve_units(metrics, env)?;
    cs.simplify();
    Some(cs.format_computed())
}

/// Parses a `calc-size(...)` string for `property`.
pub fn parse(property: &str, text: &str) -> Option<CalcSize> {
    if !is_calc_size_property(property) {
        return None;
    }
    let trimmed = text.trim();
    if trimmed.len() < 11 || !trimmed[..10].eq_ignore_ascii_case("calc-size(") {
        return None;
    }
    let close = matching_parenthesis(trimmed, 9)?;
    if close + 1 != trimmed.len() {
        return None;
    }
    let inner = &trimmed[10..close];
    let args = split_outside(inner, ',');
    if args.len() != 2 {
        return None;
    }
    let basis = parse_basis(property, args[0].trim())?;
    let allow_size = !matches!(basis, CalcSizeBasis::Any);
    let (expr, ty) = parse_expr(args[1].trim(), allow_size)?;
    if ty != ValType::LengthPercent {
        return None;
    }
    Some(CalcSize { basis, expr })
}

fn parse_basis(property: &str, text: &str) -> Option<CalcSizeBasis> {
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if lower == "any" {
        return Some(CalcSizeBasis::Any);
    }
    if lower.starts_with("calc-size(") {
        return Some(CalcSizeBasis::Nested(Box::new(parse(property, text)?)));
    }
    if let Some(kw) = BasisKeyword::parse(property, text) {
        return Some(CalcSizeBasis::Keyword(kw));
    }
    if lower.contains('(') {
        let (expr, ty) = parse_expr(text, false)?;
        if ty != ValType::LengthPercent {
            return None;
        }
        return Some(CalcSizeBasis::Calc(Box::new(expr)));
    }
    if let Some(pct) = text.strip_suffix('%') {
        let v: f64 = pct.trim().parse().ok()?;
        if v.is_finite() {
            return Some(CalcSizeBasis::Percent(v));
        }
        return None;
    }
    let (v, unit) = parse_length_dim(text)?;
    Some(CalcSizeBasis::Length(v, unit))
}

fn parse_length_dim(text: &str) -> Option<(f64, String)> {
    let bytes = text.as_bytes();
    let mut i = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let num_start = i;
    let mut saw_digit = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        saw_digit = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            saw_digit = true;
            i += 1;
        }
    }
    if !saw_digit || i == num_start {
        return None;
    }
    if i + 1 < bytes.len()
        && matches!(bytes[i], b'e' | b'E')
        && (bytes[i + 1].is_ascii_digit() || matches!(bytes[i + 1], b'+' | b'-'))
    {
        let exp_start = i;
        i += 1;
        if matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let d_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == d_start {
            i = exp_start;
        }
    }
    let unit = text[i..].to_ascii_lowercase();
    if unit.is_empty() || !is_length_unit(&unit) {
        return None;
    }
    let val: f64 = text[..i].parse().ok()?;
    if !val.is_finite() {
        return None;
    }
    // Canonicalize absolute CSS length units to `px` at parse time (CSS Values 4 §10.9).
    if let Some(px) = abs_unit_to_px(val, &unit) {
        Some((px, "px".to_owned()))
    } else {
        Some((val, unit))
    }
}

fn abs_unit_to_px(val: f64, unit: &str) -> Option<f64> {
    Some(match unit {
        "px" => val,
        "in" => val * 96.0,
        "cm" => val * (96.0 / 2.54),
        "mm" => val * (96.0 / 25.4),
        "q" => val * (96.0 / 101.6),
        "pt" => val * (96.0 / 72.0),
        "pc" => val * 16.0,
        _ => return None,
    })
}

fn is_length_unit(unit: &str) -> bool {
    matches!(
        unit,
        "px" | "cm"
            | "mm"
            | "q"
            | "in"
            | "pc"
            | "pt"
            | "em"
            | "rem"
            | "ex"
            | "rex"
            | "cap"
            | "rcap"
            | "ch"
            | "rch"
            | "ic"
            | "ric"
            | "lh"
            | "rlh"
            | "vw"
            | "vh"
            | "vi"
            | "vb"
            | "vmin"
            | "vmax"
            | "svw"
            | "svh"
            | "svi"
            | "svb"
            | "svmin"
            | "svmax"
            | "lvw"
            | "lvh"
            | "lvi"
            | "lvb"
            | "lvmin"
            | "lvmax"
            | "dvw"
            | "dvh"
            | "dvi"
            | "dvb"
            | "dvmin"
            | "dvmax"
            | "cqw"
            | "cqh"
            | "cqi"
            | "cqb"
            | "cqmin"
            | "cqmax"
    )
}

// ---------------------------------------------------------------------------
// Recursive-descent `<calc-sum>` parser
// ---------------------------------------------------------------------------

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    allow_size: bool,
}

fn parse_expr(text: &str, allow_size: bool) -> Option<(SizeExpr, ValType)> {
    let mut p = Parser {
        src: text,
        pos: 0,
        allow_size,
    };
    let out = p.parse_sum()?;
    p.skip_ws();
    if p.pos != p.src.len() {
        return None;
    }
    Some(out)
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        let bytes = self.src.as_bytes();
        while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn parse_sum(&mut self) -> Option<(SizeExpr, ValType)> {
        let (first, ty) = self.parse_product()?;
        let mut terms = vec![first];
        loop {
            let saved = self.pos;
            let bytes = self.src.as_bytes();
            let had_ws_before = self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace();
            self.skip_ws();
            if self.pos >= bytes.len() {
                break;
            }
            let op = bytes[self.pos];
            if (op == b'+' || op == b'-')
                && had_ws_before
                && self.pos + 1 < bytes.len()
                && bytes[self.pos + 1].is_ascii_whitespace()
            {
                self.pos += 1;
                let (mut rhs, rhs_ty) = self.parse_product()?;
                if rhs_ty != ty {
                    return None;
                }
                if op == b'-' {
                    rhs = negate_expr(rhs);
                }
                terms.push(rhs);
            } else {
                self.pos = saved;
                break;
            }
        }
        if terms.len() == 1 {
            Some((terms.pop()?, ty))
        } else {
            Some((SizeExpr::Add(terms), ty))
        }
    }

    fn parse_product(&mut self) -> Option<(SizeExpr, ValType)> {
        let (first, mut ty) = self.parse_value()?;
        let mut coeff = 1.0_f64;
        let mut factors: Vec<SizeExpr> = Vec::new();
        push_factor(&mut coeff, &mut factors, first);
        loop {
            let saved = self.pos;
            self.skip_ws();
            let bytes = self.src.as_bytes();
            if self.pos >= bytes.len() {
                break;
            }
            let op = bytes[self.pos];
            if op == b'*' {
                self.pos += 1;
                let (rhs, rhs_ty) = self.parse_value()?;
                ty = match (ty, rhs_ty) {
                    (ValType::Number, ValType::Number) => ValType::Number,
                    (ValType::LengthPercent, ValType::Number)
                    | (ValType::Number, ValType::LengthPercent) => ValType::LengthPercent,
                    (ValType::LengthPercent, ValType::LengthPercent) => return None,
                };
                push_factor(&mut coeff, &mut factors, rhs);
            } else if op == b'/' {
                self.pos += 1;
                let (rhs, rhs_ty) = self.parse_value()?;
                if rhs_ty != ValType::Number {
                    return None;
                }
                if let SizeExpr::Number(d) = rhs {
                    if d == 0.0 || !d.is_finite() {
                        return None;
                    }
                    coeff /= d;
                } else {
                    let lhs = build_product(coeff, std::mem::take(&mut factors));
                    coeff = 1.0;
                    factors.push(SizeExpr::Div(Box::new(lhs), Box::new(rhs)));
                }
            } else {
                self.pos = saved;
                break;
            }
        }
        Some((build_product(coeff, factors), ty))
    }

    fn parse_value(&mut self) -> Option<(SizeExpr, ValType)> {
        self.skip_ws();
        let bytes = self.src.as_bytes();
        if self.pos >= bytes.len() {
            return None;
        }
        if bytes[self.pos] == b'(' {
            let close = matching_parenthesis(self.src, self.pos)?;
            let inner = &self.src[self.pos + 1..close];
            self.pos = close + 1;
            return parse_expr(inner, self.allow_size);
        }
        // Check function call or keyword identifier.
        if bytes[self.pos].is_ascii_alphabetic()
            || bytes[self.pos] == b'-'
                && self
                    .rest()
                    .as_bytes()
                    .get(1)
                    .is_some_and(u8::is_ascii_alphabetic)
        {
            let start = self.pos;
            while self.pos < bytes.len()
                && (bytes[self.pos].is_ascii_alphanumeric()
                    || bytes[self.pos] == b'-'
                    || bytes[self.pos] == b'_')
            {
                self.pos += 1;
            }
            let ident = &self.src[start..self.pos];
            let lower = ident.to_ascii_lowercase();
            if self.pos < bytes.len() && bytes[self.pos] == b'(' {
                let close = matching_parenthesis(self.src, self.pos)?;
                let inner = &self.src[self.pos + 1..close];
                self.pos = close + 1;
                return self.parse_func(&lower, inner);
            }
            if lower == "size" {
                return self
                    .allow_size
                    .then_some((SizeExpr::Size, ValType::LengthPercent));
            }
            if lower == "pi" {
                return Some((SizeExpr::Number(std::f64::consts::PI), ValType::Number));
            }
            if lower == "e" {
                return Some((SizeExpr::Number(std::f64::consts::E), ValType::Number));
            }
            return None;
        }
        // Parse numeric literal + optional `%` or length unit.
        let start = self.pos;
        if matches!(bytes[self.pos], b'+' | b'-') {
            self.pos += 1;
        }
        let mut saw_digit = false;
        while self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
            saw_digit = true;
            self.pos += 1;
        }
        if self.pos < bytes.len() && bytes[self.pos] == b'.' {
            self.pos += 1;
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
                saw_digit = true;
                self.pos += 1;
            }
        }
        if !saw_digit {
            return None;
        }
        if self.pos + 1 < bytes.len()
            && matches!(bytes[self.pos], b'e' | b'E')
            && (bytes[self.pos + 1].is_ascii_digit() || matches!(bytes[self.pos + 1], b'+' | b'-'))
        {
            let exp_start = self.pos;
            self.pos += 1;
            if matches!(bytes[self.pos], b'+' | b'-') {
                self.pos += 1;
            }
            let d_start = self.pos;
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == d_start {
                self.pos = exp_start;
            }
        }
        let num_end = self.pos;
        let val: f64 = self.src[start..num_end].parse().ok()?;
        if !val.is_finite() {
            return None;
        }
        if self.pos < bytes.len() && bytes[self.pos] == b'%' {
            self.pos += 1;
            return Some((SizeExpr::Percent(val), ValType::LengthPercent));
        }
        let unit_start = self.pos;
        while self.pos < bytes.len()
            && (bytes[self.pos].is_ascii_alphabetic() || bytes[self.pos] == b'-')
        {
            self.pos += 1;
        }
        if self.pos == unit_start {
            return Some((SizeExpr::Number(val), ValType::Number));
        }
        let unit = self.src[unit_start..self.pos].to_ascii_lowercase();
        if !is_length_unit(&unit) {
            return None;
        }
        if let Some(px) = abs_unit_to_px(val, &unit) {
            Some((SizeExpr::Dim(px, "px".to_owned()), ValType::LengthPercent))
        } else {
            Some((SizeExpr::Dim(val, unit), ValType::LengthPercent))
        }
    }

    fn parse_func(&mut self, name: &str, inner: &str) -> Option<(SizeExpr, ValType)> {
        // Nested `calc-size()` is forbidden inside calculation expressions.
        if name == "calc-size" {
            return None;
        }
        if name == "calc" {
            return parse_expr(inner, self.allow_size);
        }
        let raw_args = split_outside(inner, ',');
        if raw_args.is_empty() {
            return None;
        }
        match name {
            "sign" => {
                if raw_args.len() != 1 {
                    return None;
                }
                let (arg, _) = parse_expr(raw_args[0].trim(), self.allow_size)?;
                Some((
                    SizeExpr::Func("sign".to_owned(), vec![arg]),
                    ValType::Number,
                ))
            }
            "abs" => {
                if raw_args.len() != 1 {
                    return None;
                }
                let (arg, ty) = parse_expr(raw_args[0].trim(), self.allow_size)?;
                Some((SizeExpr::Func("abs".to_owned(), vec![arg]), ty))
            }
            "min" | "max" | "hypot" => {
                let mut args = Vec::with_capacity(raw_args.len());
                let mut common_ty: Option<ValType> = None;
                for raw in raw_args {
                    let (arg, ty) = parse_expr(raw.trim(), self.allow_size)?;
                    if let Some(prev) = common_ty {
                        if prev != ty {
                            return None;
                        }
                    } else {
                        common_ty = Some(ty);
                    }
                    args.push(arg);
                }
                Some((SizeExpr::Func(name.to_owned(), args), common_ty?))
            }
            "clamp" => {
                if raw_args.len() != 3 {
                    return None;
                }
                let mut args = Vec::with_capacity(3);
                let mut common_ty: Option<ValType> = None;
                for raw in raw_args {
                    let (arg, ty) = parse_expr(raw.trim(), self.allow_size)?;
                    if let Some(prev) = common_ty {
                        if prev != ty {
                            return None;
                        }
                    } else {
                        common_ty = Some(ty);
                    }
                    args.push(arg);
                }
                Some((SizeExpr::Func("clamp".to_owned(), args), common_ty?))
            }
            "mod" | "rem" => {
                if raw_args.len() != 2 {
                    return None;
                }
                let (a, ta) = parse_expr(raw_args[0].trim(), self.allow_size)?;
                let (b, tb) = parse_expr(raw_args[1].trim(), self.allow_size)?;
                if ta != tb {
                    return None;
                }
                Some((SizeExpr::Func(name.to_owned(), vec![a, b]), ta))
            }
            _ => None,
        }
    }
}

fn push_factor(coeff: &mut f64, factors: &mut Vec<SizeExpr>, expr: SizeExpr) {
    match expr {
        SizeExpr::Number(n) => *coeff *= n,
        SizeExpr::Mul(c, inner) => {
            *coeff *= c;
            factors.extend(inner);
        }
        other => factors.push(other),
    }
}

fn build_product(coeff: f64, mut factors: Vec<SizeExpr>) -> SizeExpr {
    if factors.is_empty() {
        return SizeExpr::Number(coeff);
    }
    if factors.len() == 1 {
        match &mut factors[0] {
            SizeExpr::Dim(v, _) => {
                *v *= coeff;
                return factors.pop().expect("len 1");
            }
            SizeExpr::Percent(v) => {
                *v *= coeff;
                return factors.pop().expect("len 1");
            }
            SizeExpr::Number(v) => {
                *v *= coeff;
                return factors.pop().expect("len 1");
            }
            _ => {}
        }
        if (coeff - 1.0).abs() < 1e-12 {
            return factors.pop().expect("len 1");
        }
    }
    SizeExpr::Mul(coeff, factors)
}

fn negate_expr(expr: SizeExpr) -> SizeExpr {
    match expr {
        SizeExpr::Dim(v, u) => SizeExpr::Dim(-v, u),
        SizeExpr::Percent(v) => SizeExpr::Percent(-v),
        SizeExpr::Number(v) => SizeExpr::Number(-v),
        SizeExpr::Mul(c, fs) => build_product(-c, fs),
        SizeExpr::Add(terms) => SizeExpr::Add(terms.into_iter().map(negate_expr).collect()),
        other => SizeExpr::Mul(-1.0, vec![other]),
    }
}

fn scale_expr(expr: SizeExpr, factor: f64) -> SizeExpr {
    if (factor - 1.0).abs() < 1e-12 {
        return expr;
    }
    match expr {
        SizeExpr::Dim(v, u) => SizeExpr::Dim(v * factor, u),
        SizeExpr::Percent(v) => SizeExpr::Percent(v * factor),
        SizeExpr::Number(v) => SizeExpr::Number(v * factor),
        SizeExpr::Mul(c, fs) => build_product(c * factor, fs),
        SizeExpr::Add(terms) => {
            SizeExpr::Add(terms.into_iter().map(|t| scale_expr(t, factor)).collect())
        }
        other => SizeExpr::Mul(factor, vec![other]),
    }
}

// ---------------------------------------------------------------------------
// Simplification, unit resolution, flattening, and canonical serialization
// ---------------------------------------------------------------------------

impl CalcSize {
    fn resolve_units(&mut self, metrics: Metrics, env: &Environment) -> Option<()> {
        match &mut self.basis {
            CalcSizeBasis::Any | CalcSizeBasis::Keyword(_) | CalcSizeBasis::Percent(_) => {}
            CalcSizeBasis::Length(v, u) => {
                if u != "px" {
                    let raw = format!("{v}{u}");
                    let c = length_calc_with_metrics(&raw, metrics, env)?;
                    *v = f64::from(c.px);
                    *u = "px".to_owned();
                }
            }
            CalcSizeBasis::Calc(e) => e.resolve_units(metrics, env)?,
            CalcSizeBasis::Nested(inner) => inner.resolve_units(metrics, env)?,
        }
        self.expr.resolve_units(metrics, env)
    }

    fn simplify(&mut self) {
        match &mut self.basis {
            CalcSizeBasis::Calc(e) => **e = e.clone().simplified(),
            CalcSizeBasis::Nested(inner) => inner.simplify(),
            _ => {}
        }
        self.expr = self.expr.clone().simplified();
    }

    fn format_specified(&self) -> String {
        let mut copy = self.clone();
        copy.simplify();
        format!(
            "calc-size({}, {})",
            copy.basis.format_specified(),
            copy.expr.format(false)
        )
    }

    fn format_computed(&self) -> String {
        format!(
            "calc-size({}, {})",
            self.basis.format_specified(),
            self.expr.format(false)
        )
    }

    /// Evaluates this `calc-size()` to pixels given a callback to measure keyword bases and an
    /// optional containing-block percentage basis `cb_px`.
    ///
    /// Per CSS Values 5 §10.5.3:
    /// - A `<percentage>` basis on an indefinite axis (`cb_px == None`) makes the entire
    ///   `calc-size()` fall back to `auto` (returns `None`).
    /// - Percentages inside `<calc-sum>` when `cb_px == None` resolve to `0px`.
    pub fn eval(
        &self,
        measure_basis: &mut impl FnMut(BasisKeyword) -> Option<f64>,
        cb_px: Option<f64>,
    ) -> Option<f64> {
        let basis_val = match &self.basis {
            CalcSizeBasis::Any => 0.0,
            CalcSizeBasis::Keyword(kw) => measure_basis(*kw)?,
            CalcSizeBasis::Length(v, _) => *v,
            CalcSizeBasis::Percent(p) => (p / 100.0) * cb_px?,
            CalcSizeBasis::Calc(e) => {
                if cb_px.is_none() && e.contains_percent() {
                    return None;
                }
                e.eval(0.0, cb_px)?
            }
            CalcSizeBasis::Nested(inner) => inner.eval(measure_basis, cb_px)?,
        };
        let out = self.expr.eval(basis_val, cb_px)?;
        out.is_finite().then(|| out.max(0.0))
    }

    /// Whether this `calc-size()` can be statically resolved without measuring any keyword basis
    /// or percentage.
    pub fn static_px(&self) -> Option<f64> {
        if self.expr.contains_percent() || self.basis_uses_percent_or_keyword() {
            return None;
        }
        self.eval(&mut |_| None, None)
    }

    fn basis_uses_percent_or_keyword(&self) -> bool {
        match &self.basis {
            CalcSizeBasis::Any | CalcSizeBasis::Length(_, _) => false,
            CalcSizeBasis::Keyword(_) | CalcSizeBasis::Percent(_) => true,
            CalcSizeBasis::Calc(e) => e.contains_percent(),
            CalcSizeBasis::Nested(inner) => inner.basis_uses_percent_or_keyword(),
        }
    }
}

impl CalcSizeBasis {
    fn format_specified(&self) -> String {
        match self {
            Self::Any => "any".to_owned(),
            Self::Keyword(kw) => kw.as_str().to_owned(),
            Self::Length(v, u) => format!("{}{u}", fmt_num(*v)),
            Self::Percent(p) => format!("{}%", fmt_num(*p)),
            Self::Calc(e) => format!("calc({})", e.format(false)),
            Self::Nested(inner) => inner.format_computed(),
        }
    }
}

impl SizeExpr {
    fn node_count(&self) -> usize {
        match self {
            Self::Dim(..) | Self::Percent(_) | Self::Number(_) | Self::Size => 1,
            Self::Add(terms) => 1 + terms.iter().map(Self::node_count).sum::<usize>(),
            Self::Mul(_, fs) => 1 + fs.iter().map(Self::node_count).sum::<usize>(),
            Self::Div(a, b) => 1 + a.node_count() + b.node_count(),
            Self::Func(_, args) => 1 + args.iter().map(Self::node_count).sum::<usize>(),
        }
    }

    fn contains_percent(&self) -> bool {
        match self {
            Self::Percent(_) => true,
            Self::Dim(..) | Self::Number(_) | Self::Size => false,
            Self::Add(terms) | Self::Mul(_, terms) | Self::Func(_, terms) => {
                terms.iter().any(Self::contains_percent)
            }
            Self::Div(a, b) => a.contains_percent() || b.contains_percent(),
        }
    }

    fn resolve_units(&mut self, metrics: Metrics, env: &Environment) -> Option<()> {
        match self {
            Self::Dim(v, u) if u != "px" => {
                let raw = format!("{v}{u}");
                let c = length_calc_with_metrics(&raw, metrics, env)?;
                *v = f64::from(c.px);
                *u = "px".to_owned();
            }
            Self::Add(terms) | Self::Mul(_, terms) | Self::Func(_, terms) => {
                for t in terms {
                    t.resolve_units(metrics, env)?;
                }
            }
            Self::Div(a, b) => {
                a.resolve_units(metrics, env)?;
                b.resolve_units(metrics, env)?;
            }
            _ => {}
        }
        Some(())
    }

    fn substitute_size(&self, replacement: &SizeExpr, budget: &mut usize) -> Option<SizeExpr> {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        Some(match self {
            Self::Size => {
                let cost = replacement.node_count();
                if cost > *budget + 1 {
                    return None;
                }
                *budget = (*budget + 1).saturating_sub(cost);
                replacement.clone()
            }
            Self::Dim(..) | Self::Percent(_) | Self::Number(_) => self.clone(),
            Self::Add(terms) => {
                let mut out = Vec::with_capacity(terms.len());
                for t in terms {
                    out.push(t.substitute_size(replacement, budget)?);
                }
                SizeExpr::Add(out)
            }
            Self::Mul(c, fs) => {
                let mut out = Vec::with_capacity(fs.len());
                for f in fs {
                    out.push(f.substitute_size(replacement, budget)?);
                }
                build_product(*c, out)
            }
            Self::Div(a, b) => SizeExpr::Div(
                Box::new(a.substitute_size(replacement, budget)?),
                Box::new(b.substitute_size(replacement, budget)?),
            ),
            Self::Func(name, args) => {
                let mut out = Vec::with_capacity(args.len());
                for a in args {
                    out.push(a.substitute_size(replacement, budget)?);
                }
                SizeExpr::Func(name.clone(), out)
            }
        })
    }

    fn simplified(self) -> SizeExpr {
        match self {
            Self::Add(terms) => {
                let mut flat = Vec::new();
                for t in terms {
                    let s = t.simplified();
                    if let Self::Add(inner) = s {
                        flat.extend(inner);
                    } else {
                        flat.push(s);
                    }
                }
                let mut pct = 0.0_f64;
                let mut has_pct = false;
                let mut size_coeff = 0.0_f64;
                let mut has_size = false;
                let mut dims: Vec<(String, f64)> = Vec::new();
                let mut others: Vec<SizeExpr> = Vec::new();
                for t in flat {
                    match t {
                        Self::Percent(p) => {
                            pct += p;
                            has_pct = true;
                        }
                        Self::Dim(v, u) => {
                            if let Some(entry) = dims.iter_mut().find(|(du, _)| *du == u) {
                                entry.1 += v;
                            } else {
                                dims.push((u, v));
                            }
                        }
                        Self::Size => {
                            size_coeff += 1.0;
                            has_size = true;
                        }
                        Self::Mul(c, fs) if fs.len() == 1 && fs[0] == Self::Size => {
                            size_coeff += c;
                            has_size = true;
                        }
                        other => others.push(other),
                    }
                }
                // Canonical order: `%` first, then dimensions in ASCII unit order, then `size` / complex terms.
                dims.sort_by(|a, b| a.0.cmp(&b.0));
                let mut out: Vec<SizeExpr> = Vec::new();
                if has_pct && pct.abs() > 1e-9 {
                    out.push(Self::Percent(pct));
                }
                for (u, v) in dims {
                    if v.abs() > 1e-9 {
                        out.push(Self::Dim(v, u));
                    }
                }
                if has_size && size_coeff.abs() > 1e-9 {
                    if (size_coeff - 1.0).abs() < 1e-9 {
                        out.push(Self::Size);
                    } else {
                        out.push(Self::Mul(size_coeff, vec![Self::Size]));
                    }
                }
                out.extend(others);
                if out.is_empty() {
                    // Preserve `0%` only if percentages were the sole term, else `0px`.
                    if has_pct && !has_size {
                        return Self::Percent(0.0);
                    }
                    return Self::Dim(0.0, "px".to_owned());
                }
                if out.len() == 1 {
                    out.pop().expect("len 1")
                } else {
                    Self::Add(out)
                }
            }
            Self::Mul(mut coeff, fs) => {
                let mut flat = Vec::new();
                for f in fs {
                    let s = f.simplified();
                    match s {
                        Self::Number(n) => coeff *= n,
                        Self::Mul(c, inner) => {
                            coeff *= c;
                            flat.extend(inner);
                        }
                        other => flat.push(other),
                    }
                }
                if coeff.abs() < 1e-12 && flat.len() == 1 && flat[0] == Self::Size {
                    return Self::Dim(0.0, "px".to_owned());
                }
                // Distribute scalar across pure linear `Add` (`0.5 * (10px + size)` -> `5px + (0.5 * size)`).
                if flat.len() == 1
                    && let Self::Add(terms) = &flat[0]
                {
                    let scaled = terms
                        .iter()
                        .cloned()
                        .map(|t| scale_expr(t, coeff))
                        .collect();
                    return Self::Add(scaled).simplified();
                }
                build_product(coeff, flat)
            }
            Self::Div(a, b) => {
                let a = a.simplified();
                let b = b.simplified();
                if let Self::Number(d) = b
                    && d.abs() > 1e-12
                {
                    return scale_expr(a, 1.0 / d).simplified();
                }
                Self::Div(Box::new(a), Box::new(b))
            }
            Self::Func(name, args) => {
                let args: Vec<SizeExpr> = args.into_iter().map(Self::simplified).collect();
                Self::Func(name, args)
            }
            other => other,
        }
    }

    fn format(&self, in_sum: bool) -> String {
        match self {
            Self::Dim(v, u) => format!("{}{u}", fmt_num(*v)),
            Self::Percent(p) => format!("{}%", fmt_num(*p)),
            Self::Number(n) => fmt_num(*n),
            Self::Size => "size".to_owned(),
            Self::Add(terms) => {
                let mut s = String::new();
                for (i, t) in terms.iter().enumerate() {
                    if i == 0 {
                        s.push_str(&t.format(true));
                    } else {
                        s.push_str(" + ");
                        s.push_str(&t.format(true));
                    }
                }
                if in_sum { format!("({s})") } else { s }
            }
            Self::Mul(c, fs) => {
                let mut parts = Vec::with_capacity(fs.len() + 1);
                if (*c - 1.0).abs() > 1e-9 || fs.is_empty() {
                    parts.push(fmt_num(*c));
                }
                for f in fs {
                    let text = match f {
                        Self::Add(_) => format!("({})", f.format(false)),
                        _ => f.format(false),
                    };
                    parts.push(text);
                }
                let body = parts.join(" * ");
                if in_sum && parts.len() > 1 {
                    format!("({body})")
                } else {
                    body
                }
            }
            Self::Div(a, b) => {
                let body = format!("{} / {}", a.format(true), b.format(true));
                if in_sum { format!("({body})") } else { body }
            }
            Self::Func(name, args) => {
                let joined = args
                    .iter()
                    .map(|a| a.format(false))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{name}({joined})")
            }
        }
    }

    fn eval(&self, size_val: f64, cb_px: Option<f64>) -> Option<f64> {
        Some(match self {
            Self::Dim(v, _) => *v,
            Self::Percent(p) => cb_px.map_or(0.0, |cb| (p / 100.0) * cb),
            Self::Number(n) => *n,
            Self::Size => size_val,
            Self::Add(terms) => {
                let mut sum = 0.0;
                for t in terms {
                    sum += t.eval(size_val, cb_px)?;
                }
                sum
            }
            Self::Mul(c, fs) => {
                let mut prod = *c;
                for f in fs {
                    prod *= f.eval(size_val, cb_px)?;
                }
                prod
            }
            Self::Div(a, b) => {
                let num = a.eval(size_val, cb_px)?;
                let den = b.eval(size_val, cb_px)?;
                if den == 0.0 {
                    return None;
                }
                num / den
            }
            Self::Func(name, args) => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(a.eval(size_val, cb_px)?);
                }
                match name.as_str() {
                    "sign" => {
                        let x = *vals.first()?;
                        if x > 0.0 {
                            1.0
                        } else if x < 0.0 {
                            -1.0
                        } else {
                            0.0
                        }
                    }
                    "abs" => vals.first()?.abs(),
                    "min" => vals.into_iter().fold(f64::INFINITY, f64::min),
                    "max" => vals.into_iter().fold(f64::NEG_INFINITY, f64::max),
                    "clamp" if vals.len() == 3 => vals[0].max(vals[1].min(vals[2])),
                    "hypot" => vals.iter().map(|v| v * v).sum::<f64>().sqrt(),
                    "mod" if vals.len() == 2 && vals[1] != 0.0 => {
                        let (a, b) = (vals[0], vals[1]);
                        a - b * (a / b).floor()
                    }
                    "rem" if vals.len() == 2 && vals[1] != 0.0 => vals[0] % vals[1],
                    _ => return None,
                }
            }
        })
    }
}

fn fmt_num(v: f64) -> String {
    let clean = if v.abs() < 1e-9 { 0.0 } else { v };
    let rounded = (clean * 1e6).round() / 1e6;
    number_text(rounded)
}

// ---------------------------------------------------------------------------
// Normalization, Interpolation, and Composition
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FlatBasis {
    Any,
    Keyword(BasisKeyword),
    Percent100,
}

struct FlatCalcSize {
    basis: FlatBasis,
    expr: SizeExpr,
}

fn to_flat_calc_size(
    property: &str,
    text: &str,
    allow_plain_keyword: bool,
) -> Option<FlatCalcSize> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if has_calc_size(trimmed) {
        let cs = parse(property, trimmed)?;
        return flatten_calc_size(&cs);
    }
    if let Some(kw) = BasisKeyword::parse(property, trimmed) {
        if !allow_plain_keyword {
            return None;
        }
        return Some(FlatCalcSize {
            basis: FlatBasis::Keyword(kw),
            expr: SizeExpr::Size,
        });
    }
    // Bare `0` is a valid length in sizing properties.
    if trimmed == "0" {
        return Some(FlatCalcSize {
            basis: FlatBasis::Any,
            expr: SizeExpr::Dim(0.0, "px".to_owned()),
        });
    }
    let (expr, ty) = parse_expr(trimmed, false)?;
    if ty != ValType::LengthPercent {
        return None;
    }
    Some(FlatCalcSize {
        basis: FlatBasis::Any,
        expr: expr.simplified(),
    })
}

fn flatten_calc_size(cs: &CalcSize) -> Option<FlatCalcSize> {
    let mut budget = MAX_EXPAND_NODES;
    flatten_inner(cs, &mut budget, 0)
}

fn flatten_inner(cs: &CalcSize, budget: &mut usize, depth: usize) -> Option<FlatCalcSize> {
    if depth > MAX_NEST_DEPTH {
        return None;
    }
    match &cs.basis {
        CalcSizeBasis::Any => Some(FlatCalcSize {
            basis: FlatBasis::Any,
            expr: cs.expr.clone().simplified(),
        }),
        CalcSizeBasis::Keyword(kw) => Some(FlatCalcSize {
            basis: FlatBasis::Keyword(*kw),
            expr: cs.expr.clone().simplified(),
        }),
        CalcSizeBasis::Length(v, u) => {
            let sub = cs
                .expr
                .substitute_size(&SizeExpr::Dim(*v, u.clone()), budget)?;
            Some(FlatCalcSize {
                basis: FlatBasis::Any,
                expr: sub.simplified(),
            })
        }
        CalcSizeBasis::Percent(p) => {
            let scaled = if (*p - 100.0).abs() < 1e-9 {
                SizeExpr::Size
            } else {
                SizeExpr::Mul(*p / 100.0, vec![SizeExpr::Size])
            };
            let sub = cs.expr.substitute_size(&scaled, budget)?;
            Some(FlatCalcSize {
                basis: FlatBasis::Percent100,
                expr: sub.simplified(),
            })
        }
        CalcSizeBasis::Calc(basis_expr) => {
            if basis_expr.contains_percent() {
                // Percentage-containing calc basis cannot combine with keyword bases.
                let sub = cs.expr.substitute_size(basis_expr, budget)?;
                Some(FlatCalcSize {
                    basis: FlatBasis::Percent100,
                    expr: sub.simplified(),
                })
            } else {
                let sub = cs.expr.substitute_size(basis_expr, budget)?;
                Some(FlatCalcSize {
                    basis: FlatBasis::Any,
                    expr: sub.simplified(),
                })
            }
        }
        CalcSizeBasis::Nested(inner) => {
            let flat_inner = flatten_inner(inner, budget, depth + 1)?;
            let sub = cs.expr.substitute_size(&flat_inner.expr, budget)?;
            Some(FlatCalcSize {
                basis: flat_inner.basis,
                expr: sub.simplified(),
            })
        }
    }
}

fn compatible_basis(a: FlatBasis, b: FlatBasis) -> Option<FlatBasis> {
    match (a, b) {
        (FlatBasis::Any, other) | (other, FlatBasis::Any) => Some(other),
        (x, y) if x == y => Some(x),
        _ => None,
    }
}

fn flat_basis_to_basis(b: FlatBasis) -> CalcSizeBasis {
    match b {
        FlatBasis::Any => CalcSizeBasis::Any,
        FlatBasis::Keyword(kw) => CalcSizeBasis::Keyword(kw),
        FlatBasis::Percent100 => CalcSizeBasis::Percent(100.0),
    }
}

/// Whether `from` and `to` can smoothly interpolate via `calc-size()` (either because one end is
/// already `calc-size()` or because `allow_keywords` is true).
pub(crate) fn can_interpolate(property: &str, from: &str, to: &str, allow_keywords: bool) -> bool {
    if !is_calc_size_property(property) {
        return false;
    }
    let either_calc_size = has_calc_size(from) || has_calc_size(to);
    if !either_calc_size && !allow_keywords {
        return false;
    }
    let Some(a) = to_flat_calc_size(property, from, true) else {
        return false;
    };
    let Some(b) = to_flat_calc_size(property, to, true) else {
        return false;
    };
    compatible_basis(a.basis, b.basis).is_some()
}

/// Interpolates `from` and `to` for sizing `property` using `calc-size()` when applicable.
/// Returns `None` if standard numeric/discrete interpolation should handle the pair instead.
pub(crate) fn interpolate(
    property: &str,
    from: &str,
    to: &str,
    t: f32,
    allow_keywords: bool,
) -> Option<String> {
    if !is_calc_size_property(property) {
        return None;
    }
    let either_calc_size = has_calc_size(from) || has_calc_size(to);
    let from_kw = BasisKeyword::parse(property, from).is_some();
    let to_kw = BasisKeyword::parse(property, to).is_some();
    if !either_calc_size {
        if !allow_keywords || (!from_kw && !to_kw) {
            return None;
        }
        // Two identical keywords (`auto` -> `auto`) keep the keyword directly.
        if from_kw && to_kw && from.trim().eq_ignore_ascii_case(to.trim()) {
            return Some(from.trim().to_ascii_lowercase());
        }
    }
    let a = to_flat_calc_size(property, from, true)?;
    let b = to_flat_calc_size(property, to, true)?;
    let basis = compatible_basis(a.basis, b.basis)?;
    let t = f64::from(t);
    let mixed =
        SizeExpr::Add(vec![scale_expr(a.expr, 1.0 - t), scale_expr(b.expr, t)]).simplified();
    let out = CalcSize {
        basis: flat_basis_to_basis(basis),
        expr: mixed,
    };
    Some(out.format_computed())
}

/// Composites `value` onto `underlying` (`add` / `accumulate`) for sizing properties when
/// `calc-size()` or `interpolate-size: allow-keywords` is involved.
pub(crate) fn composite(
    property: &str,
    underlying: &str,
    value: &str,
    op: Composite,
    allow_keywords: bool,
) -> Option<String> {
    if op == Composite::Replace || !is_calc_size_property(property) {
        return None;
    }
    let either_calc_size = has_calc_size(underlying) || has_calc_size(value);
    let under_kw = BasisKeyword::parse(property, underlying).is_some();
    let val_kw = BasisKeyword::parse(property, value).is_some();
    if !either_calc_size && (!allow_keywords || (!under_kw && !val_kw)) {
        return None;
    }
    let a = to_flat_calc_size(property, underlying, true)?;
    let b = to_flat_calc_size(property, value, true)?;
    let basis = compatible_basis(a.basis, b.basis)?;
    let summed = SizeExpr::Add(vec![a.expr, b.expr]).simplified();
    let out = CalcSize {
        basis: flat_basis_to_basis(basis),
        expr: summed,
    };
    Some(out.format_computed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_serializes_calc_size_spec_cases() {
        assert_eq!(
            serialize_specified("width", "calc-size(auto, size)").as_deref(),
            Some("calc-size(auto, size)")
        );
        assert!(serialize_specified("max-width", "calc-size(auto, size)").is_none());
        assert!(serialize_specified("width", "calc-size(none, size)").is_none());
        assert!(serialize_specified("width", "calc-size(any, size)").is_none());
        assert!(serialize_specified("width", "calc-size(0, 0px)").is_none());
        assert!(serialize_specified("width", "calc-size(0px, 0)").is_none());
        assert!(serialize_specified("width", "calc-size(30px)").is_none());
        assert!(serialize_specified("flex-basis", "calc-size(content, size)").is_some());
        assert!(serialize_specified("width", "calc-size(content, size)").is_none());
        assert_eq!(
            serialize_specified("height", "calc-size(min-content, size * 2)").as_deref(),
            Some("calc-size(min-content, 2 * size)")
        );
        assert_eq!(
            serialize_specified("max-width", "calc-size(max-content, size / 2)").as_deref(),
            Some("calc-size(max-content, 0.5 * size)")
        );
        assert_eq!(
            serialize_specified("max-height", "calc-size(fit-content, 30px + size / 2)").as_deref(),
            Some("calc-size(fit-content, 30px + (0.5 * size))")
        );
        assert_eq!(
            serialize_specified("width", "calc-size(any, 50px + 30%)").as_deref(),
            Some("calc-size(any, 30% + 50px)")
        );
        assert_eq!(
            serialize_specified("width", "calc-size(calc-size(2in, 30px), 25em)").as_deref(),
            Some("calc-size(calc-size(192px, 30px), 25em)")
        );
    }

    #[test]
    fn interpolates_keywords_and_calc_size_consistently() {
        assert_eq!(
            interpolate("min-width", "auto", "20px", 0.3, true).as_deref(),
            Some("calc-size(auto, 6px + (0.7 * size))")
        );
        assert_eq!(
            serialize_specified("min-width", "calc-size(auto, 6px + size * 0.7)").as_deref(),
            Some("calc-size(auto, 6px + (0.7 * size))")
        );
        assert!(interpolate("width", "auto", "fit-content", 0.5, true).is_none());
        assert!(
            interpolate(
                "height",
                "calc-size(50%, size)",
                "calc-size(min-content, size)",
                0.5,
                false
            )
            .is_none()
        );
    }
}
