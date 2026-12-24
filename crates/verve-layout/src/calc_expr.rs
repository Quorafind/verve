//! Deferred CSS mathematical expressions (`calc()`, `min()`, `max()`, `clamp()`) that retain a
//! percentage term until layout knows the containing block's basis.

use verve_dom::css::length_calc;

use crate::value::{Units, call_arguments, function_name, number, split_outside};

/// CSS Values 4 rounding strategy for `round()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RoundMode {
    Nearest,
    Up,
    Down,
    ToZero,
}

/// A deferred length expression evaluated against a percentage `basis` during layout.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CalcExpr {
    /// Linear combination `px + share * basis` (`share = 0.5` for `50%`).
    Linear {
        px: f32,
        share: f32,
    },
    Add(Box<CalcExpr>, Box<CalcExpr>),
    Sub(Box<CalcExpr>, Box<CalcExpr>),
    Mul(Box<CalcExpr>, f32),
    Min(Vec<CalcExpr>),
    Max(Vec<CalcExpr>),
    Clamp {
        min: Box<CalcExpr>,
        val: Box<CalcExpr>,
        max: Box<CalcExpr>,
    },
    Abs(Box<CalcExpr>),
    Sign(Box<CalcExpr>),
    Round {
        mode: RoundMode,
        value: Box<CalcExpr>,
        step: Box<CalcExpr>,
    },
    Mod(Box<CalcExpr>, Box<CalcExpr>),
    Rem(Box<CalcExpr>, Box<CalcExpr>),
    Hypot(Vec<CalcExpr>),
    /// Clamps the inner expression's evaluated result to `>= 0.0` (CSS Values 4 range clamping
    /// for properties such as `width`, `height`, `padding`, and `gap`).
    NonNegative(Box<CalcExpr>),
}

impl CalcExpr {
    /// Wraps this expression so its resolved value is clamped at `0.0`.
    pub(crate) fn non_negative(self) -> Self {
        match self {
            CalcExpr::NonNegative(_) => self,
            other => CalcExpr::NonNegative(Box::new(other)),
        }
    }

    /// Evaluates this expression against `basis` (in CSS pixels).
    pub(crate) fn eval(&self, basis: f32) -> f32 {
        match self {
            CalcExpr::Linear { px, share } => {
                if *share == 0. || !basis.is_finite() {
                    *px
                } else {
                    px + share * basis
                }
            }
            CalcExpr::Add(a, b) => a.eval(basis) + b.eval(basis),
            CalcExpr::Sub(a, b) => a.eval(basis) - b.eval(basis),
            CalcExpr::Mul(a, factor) => a.eval(basis) * factor,
            CalcExpr::Min(args) => args
                .iter()
                .map(|arg| arg.eval(basis))
                .fold(f32::INFINITY, f32::min),
            CalcExpr::Max(args) => args
                .iter()
                .map(|arg| arg.eval(basis))
                .fold(f32::NEG_INFINITY, f32::max),
            CalcExpr::Clamp { min, val, max } => {
                // CSS Values 4: clamp(MIN, VAL, MAX) == max(MIN, min(VAL, MAX)).
                val.eval(basis).min(max.eval(basis)).max(min.eval(basis))
            }
            CalcExpr::Abs(inner) => inner.eval(basis).abs(),
            CalcExpr::Sign(inner) => {
                let v = inner.eval(basis);
                if v > 0. {
                    1.
                } else if v < 0. {
                    -1.
                } else {
                    0.
                }
            }
            CalcExpr::Round { mode, value, step } => {
                let a = value.eval(basis);
                let b = step.eval(basis).abs();
                if b == 0. || !a.is_finite() || !b.is_finite() {
                    return 0.;
                }
                let q = a / b;
                let r = match mode {
                    RoundMode::Nearest => (q + 0.5).floor(),
                    RoundMode::Up => q.ceil(),
                    RoundMode::Down => q.floor(),
                    RoundMode::ToZero => q.trunc(),
                };
                r * b
            }
            CalcExpr::Mod(a, b) => {
                let av = a.eval(basis);
                let bv = b.eval(basis);
                if bv == 0. || !av.is_finite() || !bv.is_finite() {
                    0.
                } else {
                    av - (av / bv).floor() * bv
                }
            }
            CalcExpr::Rem(a, b) => {
                let av = a.eval(basis);
                let bv = b.eval(basis);
                if bv == 0. || !av.is_finite() || !bv.is_finite() {
                    0.
                } else {
                    av % bv
                }
            }
            CalcExpr::Hypot(args) => args
                .iter()
                .map(|a| {
                    let v = a.eval(basis);
                    v * v
                })
                .sum::<f32>()
                .sqrt(),
            CalcExpr::NonNegative(inner) => inner.eval(basis).max(0.),
        }
    }

    /// If this expression evaluates to a constant independent of `basis` (or a pure linear
    /// percentage with zero px offset), simplifies it to `(px, share)`.
    pub(crate) fn as_linear(&self) -> Option<(f32, f32)> {
        match self {
            CalcExpr::Linear { px, share } => Some((*px, *share)),
            _ => None,
        }
    }
}

/// Encodes a 0-based calc pool index into a non-null 8-byte-aligned opaque pointer handle
/// suitable for `taffy::CompactLength::calc`.
#[inline]
pub(crate) fn encode_calc_handle(index: usize) -> *const () {
    ((index + 1) << 3) as *const ()
}

/// Decodes a calc handle previously produced by [`encode_calc_handle`].
#[inline]
pub(crate) fn decode_calc_handle(ptr: *const ()) -> Option<usize> {
    let raw = ptr as usize;
    if raw == 0 || (raw & 0b111) != 0 {
        return None;
    }
    (raw >> 3).checked_sub(1)
}

/// Intermediate value during recursive-descent parsing of CSS math functions.
enum Term {
    Expr(CalcExpr),
    Scalar(f32),
}

impl Term {
    fn into_expr(self) -> Option<CalcExpr> {
        match self {
            Term::Expr(expr) => Some(expr),
            Term::Scalar(0.) => Some(CalcExpr::Linear { px: 0., share: 0. }),
            Term::Scalar(_) => None,
        }
    }

    fn as_scalar(&self) -> Option<f32> {
        match self {
            Term::Scalar(v) => Some(*v),
            Term::Expr(_) => None,
        }
    }
}

/// Parses a deferred CSS math expression (`calc()`, `min()`, `max()`, `clamp()`, `abs()`,
/// `round()`, `mod()`, `rem()`, `hypot()`) that contains percentages alongside lengths.
pub(crate) fn parse_calc_expr(text: &str, units: &Units) -> Option<CalcExpr> {
    let trimmed = text.trim();
    let name = function_name(trimmed)?;
    if !matches!(
        name.as_str(),
        "calc" | "min" | "max" | "clamp" | "abs" | "sign" | "round" | "mod" | "rem" | "hypot"
    ) {
        return None;
    }
    parse_function(trimmed, &name, units)?.into_expr()
}

fn parse_function(text: &str, name: &str, units: &Units) -> Option<Term> {
    let args = call_arguments(text, name)?;
    match name {
        "calc" => parse_sum(args, units),
        "min" | "max" => parse_variadic(args, name == "min", units),
        "clamp" => parse_clamp(args, units),
        "abs" => match parse_sum(args, units)? {
            Term::Scalar(v) => Some(Term::Scalar(v.abs())),
            Term::Expr(e) => Some(Term::Expr(CalcExpr::Abs(Box::new(e)))),
        },
        "sign" => match parse_sum(args, units)? {
            Term::Scalar(v) => Some(Term::Scalar(if v > 0. {
                1.
            } else if v < 0. {
                -1.
            } else {
                0.
            })),
            Term::Expr(e) => Some(Term::Expr(CalcExpr::Sign(Box::new(e)))),
        },
        "round" => parse_round(args, units),
        "mod" | "rem" => parse_mod_rem(args, name == "mod", units),
        "hypot" => parse_hypot(args, units),
        _ => None,
    }
}

fn parse_round(args: &str, units: &Units) -> Option<Term> {
    let parts = split_outside(args, ',');
    let (mode, a_str, b_str) = match parts.as_slice() {
        [a, b] => (RoundMode::Nearest, a.trim(), b.trim()),
        [m, a, b] => {
            let mode = match m.trim().to_ascii_lowercase().as_str() {
                "nearest" => RoundMode::Nearest,
                "up" => RoundMode::Up,
                "down" => RoundMode::Down,
                "to-zero" => RoundMode::ToZero,
                _ => return None,
            };
            (mode, a.trim(), b.trim())
        }
        _ => return None,
    };
    let a = parse_sum(a_str, units)?;
    let b = parse_sum(b_str, units)?;
    match (a, b) {
        (Term::Scalar(av), Term::Scalar(bv)) => {
            let step = bv.abs();
            if step == 0. {
                return Some(Term::Scalar(0.));
            }
            let q = av / step;
            let r = match mode {
                RoundMode::Nearest => (q + 0.5).floor(),
                RoundMode::Up => q.ceil(),
                RoundMode::Down => q.floor(),
                RoundMode::ToZero => q.trunc(),
            };
            Some(Term::Scalar(r * step))
        }
        (a, b) => Some(Term::Expr(CalcExpr::Round {
            mode,
            value: Box::new(a.into_expr()?),
            step: Box::new(b.into_expr()?),
        })),
    }
}

fn parse_mod_rem(args: &str, is_mod: bool, units: &Units) -> Option<Term> {
    let parts = split_outside(args, ',');
    let [a_str, b_str] = parts.as_slice() else {
        return None;
    };
    let a = parse_sum(a_str, units)?;
    let b = parse_sum(b_str, units)?;
    match (a, b) {
        (Term::Scalar(av), Term::Scalar(bv)) => {
            if bv == 0. {
                return Some(Term::Scalar(0.));
            }
            let res = if is_mod {
                av - (av / bv).floor() * bv
            } else {
                av % bv
            };
            Some(Term::Scalar(res))
        }
        (a, b) => {
            let ae = Box::new(a.into_expr()?);
            let be = Box::new(b.into_expr()?);
            Some(Term::Expr(if is_mod {
                CalcExpr::Mod(ae, be)
            } else {
                CalcExpr::Rem(ae, be)
            }))
        }
    }
}

fn parse_hypot(args: &str, units: &Units) -> Option<Term> {
    let parts = split_outside(args, ',');
    if parts.is_empty() {
        return None;
    }
    let mut exprs = Vec::with_capacity(parts.len());
    let mut scalars = Vec::with_capacity(parts.len());
    let mut all_scalar = true;
    for part in parts {
        match parse_sum(&part, units)? {
            Term::Scalar(v) => {
                scalars.push(v);
                if !all_scalar {
                    exprs.push(CalcExpr::Linear { px: v, share: 0. });
                }
            }
            Term::Expr(e) => {
                if all_scalar {
                    for s in scalars.drain(..) {
                        exprs.push(CalcExpr::Linear { px: s, share: 0. });
                    }
                    all_scalar = false;
                }
                exprs.push(e);
            }
        }
    }
    if all_scalar {
        Some(Term::Scalar(
            scalars.iter().map(|v| v * v).sum::<f32>().sqrt(),
        ))
    } else {
        Some(Term::Expr(CalcExpr::Hypot(exprs)))
    }
}

fn parse_variadic(args: &str, is_min: bool, units: &Units) -> Option<Term> {
    let parts = split_outside(args, ',');
    if parts.is_empty() {
        return None;
    }
    let mut exprs = Vec::with_capacity(parts.len());
    let mut all_const_px = true;
    for part in parts {
        let expr = parse_sum(part, units)?.into_expr()?;
        if !matches!(expr, CalcExpr::Linear { share, .. } if share == 0.) {
            all_const_px = false;
        }
        exprs.push(expr);
    }
    if all_const_px {
        let folded =
            exprs
                .iter()
                .map(|e| e.eval(0.))
                .reduce(if is_min { f32::min } else { f32::max })?;
        return Some(Term::Expr(CalcExpr::Linear {
            px: folded,
            share: 0.,
        }));
    }
    Some(Term::Expr(if is_min {
        CalcExpr::Min(exprs)
    } else {
        CalcExpr::Max(exprs)
    }))
}

fn parse_clamp(args: &str, units: &Units) -> Option<Term> {
    let parts = split_outside(args, ',');
    if parts.len() != 3 {
        return None;
    }
    let min = parse_sum(parts[0], units)?.into_expr()?;
    let val = parse_sum(parts[1], units)?.into_expr()?;
    let max = parse_sum(parts[2], units)?.into_expr()?;
    if matches!(
        (&min, &val, &max),
        (
            CalcExpr::Linear { share: 0., .. },
            CalcExpr::Linear { share: 0., .. },
            CalcExpr::Linear { share: 0., .. },
        )
    ) {
        let folded = val.eval(0.).min(max.eval(0.)).max(min.eval(0.));
        return Some(Term::Expr(CalcExpr::Linear {
            px: folded,
            share: 0.,
        }));
    }
    Some(Term::Expr(CalcExpr::Clamp {
        min: Box::new(min),
        val: Box::new(val),
        max: Box::new(max),
    }))
}

/// Parses an additive expression (`a + b - c`), respecting parentheses.
fn parse_sum(text: &str, units: &Units) -> Option<Term> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts = split_top_level_sum(trimmed);
    let mut iter = parts.into_iter();
    let (_, first_slice) = iter.next()?;
    let mut acc = parse_product(first_slice, units)?;
    for (op, rhs_slice) in iter {
        let rhs = parse_product(rhs_slice, units)?;
        acc = combine_sum(acc, rhs, op == '+')?;
    }
    Some(acc)
}

fn combine_sum(lhs: Term, rhs: Term, is_add: bool) -> Option<Term> {
    match (lhs, rhs) {
        (Term::Scalar(a), Term::Scalar(b)) => {
            Some(Term::Scalar(if is_add { a + b } else { a - b }))
        }
        (Term::Expr(a), Term::Expr(b)) => Some(Term::Expr(match (a, b) {
            (CalcExpr::Linear { px: ap, share: as_ }, CalcExpr::Linear { px: bp, share: bs }) => {
                CalcExpr::Linear {
                    px: if is_add { ap + bp } else { ap - bp },
                    share: if is_add { as_ + bs } else { as_ - bs },
                }
            }
            (a, b) if is_add => CalcExpr::Add(Box::new(a), Box::new(b)),
            (a, b) => CalcExpr::Sub(Box::new(a), Box::new(b)),
        })),
        _ => None,
    }
}

/// Parses a multiplicative expression (`a * b / c`), respecting parentheses.
fn parse_product(text: &str, units: &Units) -> Option<Term> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parts = split_top_level_product(trimmed);
    let mut iter = parts.into_iter();
    let (_, first_slice) = iter.next()?;
    let mut acc = parse_atom(first_slice, units)?;
    for (op, rhs_slice) in iter {
        let rhs = parse_atom(rhs_slice, units)?;
        acc = combine_product(acc, rhs, op == '*')?;
    }
    Some(acc)
}

fn combine_product(lhs: Term, rhs: Term, is_mul: bool) -> Option<Term> {
    if is_mul {
        match (lhs, rhs) {
            (Term::Scalar(a), Term::Scalar(b)) => Some(Term::Scalar(a * b)),
            (Term::Expr(e), Term::Scalar(s)) | (Term::Scalar(s), Term::Expr(e)) => {
                Some(Term::Expr(scale_expr(e, s)))
            }
            (Term::Expr(_), Term::Expr(_)) => None,
        }
    } else {
        let divisor = rhs.as_scalar()?;
        if divisor == 0. || !divisor.is_finite() {
            return None;
        }
        let factor = 1. / divisor;
        match lhs {
            Term::Scalar(a) => Some(Term::Scalar(a * factor)),
            Term::Expr(e) => Some(Term::Expr(scale_expr(e, factor))),
        }
    }
}

fn scale_expr(expr: CalcExpr, factor: f32) -> CalcExpr {
    match expr {
        CalcExpr::Linear { px, share } => CalcExpr::Linear {
            px: if px == 0. { 0. } else { px * factor },
            share: if share == 0. { 0. } else { share * factor },
        },
        other => CalcExpr::Mul(Box::new(other), factor),
    }
}

/// Parses a single operand: parenthesized group, nested math function, signed atom, length,
/// percentage, or bare number.
fn parse_atom(text: &str, units: &Units) -> Option<Term> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('+') {
        return parse_atom(rest, units);
    }
    if let Some(rest) = trimmed.strip_prefix('-')
        && (rest.starts_with('(') || rest.starts_with(|c: char| c.is_ascii_alphabetic()))
    {
        return match parse_atom(rest, units)? {
            Term::Scalar(v) => Some(Term::Scalar(-v)),
            Term::Expr(e) => Some(Term::Expr(scale_expr(e, -1.))),
        };
    }
    if trimmed.starts_with('(') && trimmed.ends_with(')') && outer_parens_match(trimmed) {
        return parse_sum(&trimmed[1..trimmed.len() - 1], units);
    }
    if let Some(name) = function_name(trimmed)
        && matches!(name.as_str(), "calc" | "min" | "max" | "clamp")
    {
        return parse_function(trimmed, &name, units);
    }
    if let Some(n) = number(trimmed) {
        return Some(Term::Scalar(n));
    }
    let amount = length_calc(trimmed, units.font_size, units.root_font_size, &units.env)?;
    Some(Term::Expr(CalcExpr::Linear {
        px: amount.px,
        share: amount.percent / 100.,
    }))
}

/// Returns whether the leading `'('` matches the trailing `')'` of `text`.
fn outer_parens_match(text: &str) -> bool {
    let mut depth = 0usize;
    for (i, ch) in text.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i == text.len() - 1;
                }
            }
            _ => {}
        }
    }
    false
}

/// Splits `text` on top-level binary `+` and `-` operators (which CSS requires to be surrounded
/// by whitespace so `-20px` and `1e-3` remain intact).
fn split_top_level_sum(text: &str) -> Vec<(char, &str)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut pending = '+';
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'+' | b'-' if depth == 0 && is_binary_sum_op(bytes, i) => {
                out.push((pending, text[start..i].trim()));
                pending = bytes[i] as char;
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push((pending, text[start..].trim()));
    out
}

fn is_binary_sum_op(bytes: &[u8], i: usize) -> bool {
    i > 0
        && i + 1 < bytes.len()
        && bytes[i - 1].is_ascii_whitespace()
        && bytes[i + 1].is_ascii_whitespace()
}

/// Splits `text` on top-level `*` and `/` operators.
fn split_top_level_product(text: &str) -> Vec<(char, &str)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut pending = '*';
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'*' | b'/' if depth == 0 => {
                out.push((pending, text[start..i].trim()));
                pending = b as char;
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push((pending, text[start..].trim()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units() -> Units {
        Units::new(16., 16., (800., 600.))
    }

    #[test]
    fn encodes_and_decodes_handles_aligned() {
        for idx in [0, 1, 7, 42, 1024] {
            let ptr = encode_calc_handle(idx);
            assert_ne!(ptr as usize, 0);
            assert_eq!(ptr as usize & 0b111, 0);
            assert_eq!(decode_calc_handle(ptr), Some(idx));
        }
        assert_eq!(decode_calc_handle(std::ptr::null()), None);
        assert_eq!(decode_calc_handle(std::ptr::dangling::<()>()), None);
    }

    #[test]
    fn evaluates_min_max_clamp_and_nested_calc() {
        let u = units();
        let min_expr = parse_calc_expr("min(50%, 180px)", &u).expect("min parses");
        assert!((min_expr.eval(500.) - 180.).abs() < 0.01);
        assert!((min_expr.eval(300.) - 150.).abs() < 0.01);

        let max_expr = parse_calc_expr("max(20%, 100px)", &u).expect("max parses");
        assert!((max_expr.eval(400.) - 100.).abs() < 0.01);
        assert!((max_expr.eval(800.) - 160.).abs() < 0.01);

        let clamp_expr = parse_calc_expr("clamp(50px, 50%, 180px)", &u).expect("clamp parses");
        assert!((clamp_expr.eval(60.) - 50.).abs() < 0.01);
        assert!((clamp_expr.eval(200.) - 100.).abs() < 0.01);
        assert!((clamp_expr.eval(500.) - 180.).abs() < 0.01);

        let nested = parse_calc_expr("calc(min(50%, 200px) - 2rem)", &u).expect("nested parses");
        assert!((nested.eval(500.) - 168.).abs() < 0.01);
        assert!((nested.eval(300.) - 118.).abs() < 0.01);
    }

    #[test]
    fn non_negative_clamps_below_zero() {
        let expr = CalcExpr::Linear {
            px: -200.,
            share: 0.5,
        }
        .non_negative();
        assert_eq!(expr.eval(300.), 0.);
        assert_eq!(expr.eval(500.), 50.);
    }
}
