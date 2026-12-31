//! CSS Values 5 `if()`: the inline conditional substitution function.
//!
//! `if(style(--x: 3): 10px; media(max-width: 600px): 20px; else: 30px)` is the value of the
//! first test that holds. A test is a `style()` query of custom properties, a `media()` query
//! or a `supports()` query, combined with `and`, `or` and `not`. Anything else — a style query
//! about a property that is not a custom one, a malformed test — makes the function invalid at
//! computed-value time, which the caller turns into an invalid declaration.

use super::calc::{Metrics, angle, length_calc, math_number, milliseconds, number};
use super::color::color;
use super::media::{Environment, MediaQuery, split_keyword_top};
use super::sheet::{RegisteredProperty, matches_property_syntax};
use super::style::Style;
use super::supports;
use super::syntax::split_slices;
use super::variables::{Lookup, LookupResult, StyleLookup, SubOutcome, substitute_env_outcome};
use crate::fxhash::FxHashMap;

/// Result of selecting an `if()` branch.
pub(super) enum BranchOutcome {
    Chosen(String),
    None,
    Cycle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EvalOutcome {
    True,
    False,
    Unknown,
    Cycle,
}

/// The value the first holding test of the `if(...)` whose inside is `inner` gives, before
/// `var()` and `if()` inside it are substituted. `Cycle` when a condition triggers a custom
/// property cycle (invalidating the whole declaration instead of falling through to `else`).
pub(super) fn choose_branch<L: Lookup + ?Sized>(
    inner: &str,
    custom: &mut L,
    env: &Environment,
    depth: usize,
) -> BranchOutcome {
    if depth >= 64 {
        return BranchOutcome::None;
    }
    for part in split_slices(inner, |c| c == ';') {
        let Some((test, value)) = split_once_top(part, ':') else {
            return BranchOutcome::None;
        };
        let value = value.trim_start();
        if test.trim().eq_ignore_ascii_case("else") {
            return BranchOutcome::Chosen(value.to_owned());
        }
        match eval_condition(test.trim(), custom, env, depth) {
            EvalOutcome::True => return BranchOutcome::Chosen(value.to_owned()),
            EvalOutcome::Cycle => return BranchOutcome::Cycle,
            EvalOutcome::False | EvalOutcome::Unknown => {}
        }
    }
    BranchOutcome::None
}

/// Evaluates `@container style(<expr>)` using the same typed comparison, range, CSS-wide keyword,
/// and `@property` engine as `if(style(...))`.
pub(super) fn eval_container_style(
    expr: &str,
    container_style: Option<&Style>,
    parent_style: Option<&Style>,
    properties: Option<&FxHashMap<String, RegisteredProperty>>,
    env: &Environment,
) -> bool {
    let mut lookup = StyleLookup {
        style: container_style,
        inherited: parent_style,
        properties,
    };
    eval_style(expr, &mut lookup, env, 0) == EvalOutcome::True
}

/// Evaluates an `if()` test.
fn eval_condition<L: Lookup + ?Sized>(
    text: &str,
    custom: &mut L,
    env: &Environment,
    depth: usize,
) -> EvalOutcome {
    if depth >= 64 {
        return EvalOutcome::Unknown;
    }
    let text = text.trim();
    if text.is_empty() {
        return EvalOutcome::Unknown;
    }
    let or_parts = split_keyword_top(text, "or");
    if or_parts.len() > 1 {
        let mut holds = false;
        let mut unknown = false;
        for part in or_parts {
            match eval_condition(part, custom, env, depth + 1) {
                EvalOutcome::Cycle => return EvalOutcome::Cycle,
                EvalOutcome::True => holds = true,
                EvalOutcome::False => {}
                EvalOutcome::Unknown => unknown = true,
            }
        }
        return if holds {
            EvalOutcome::True
        } else if unknown {
            EvalOutcome::Unknown
        } else {
            EvalOutcome::False
        };
    }
    let and_parts = split_keyword_top(text, "and");
    if and_parts.len() > 1 {
        let mut holds = true;
        let mut unknown = false;
        for part in and_parts {
            match eval_condition(part, custom, env, depth + 1) {
                EvalOutcome::Cycle => return EvalOutcome::Cycle,
                EvalOutcome::False => holds = false,
                EvalOutcome::True => {}
                EvalOutcome::Unknown => unknown = true,
            }
        }
        return if !holds {
            EvalOutcome::False
        } else if unknown {
            EvalOutcome::Unknown
        } else {
            EvalOutcome::True
        };
    }
    if let Some(rest) = not_operand(text) {
        return match eval_condition(rest, custom, env, depth + 1) {
            EvalOutcome::True => EvalOutcome::False,
            EvalOutcome::False => EvalOutcome::True,
            other => other,
        };
    }
    if let Some((name, inner)) = function_call(text) {
        return match name.to_ascii_lowercase().as_str() {
            "style" => eval_style(inner, custom, env, depth + 1),
            "media" => {
                if MediaQuery::new(inner).matches(env) {
                    EvalOutcome::True
                } else {
                    EvalOutcome::False
                }
            }
            "supports" => {
                if supports::evaluate_bare(inner) {
                    EvalOutcome::True
                } else {
                    EvalOutcome::False
                }
            }
            _ => EvalOutcome::Unknown,
        };
    }
    let Some(inner) = strip_outer_parens(text) else {
        return EvalOutcome::Unknown;
    };
    eval_condition(inner, custom, env, depth + 1)
}

/// The argument of a leading `not`, when `text` has one.
fn not_operand(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    let rest = lower.strip_prefix("not")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(text[3..].trim())
}

/// `name(inner)` as its two parts, when `text` is one call of a function as a whole.
fn function_call(text: &str) -> Option<(&str, &str)> {
    let open = text.find('(')?;
    let name = text[..open].trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let close = matching_close(text, open + 1)?;
    (close == text.len() - 1).then_some((name, &text[open + 1..close]))
}

/// `text` without one pair of parentheses that wraps all of it.
fn strip_outer_parens(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('(')?;
    let close = matching_close(text, 1)?;
    (close == text.len() - 1).then_some(rest[..close - 1].trim())
}

/// The index of the `)` that closes the `(` before `from`, skipping quotes and escapes.
pub(super) fn matching_close(text: &str, from: usize) -> Option<usize> {
    let mut depth = 1i32;
    let mut quote = None;
    let mut escaped = false;
    for (offset, c) in text[from..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(from + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// The first `separator` outside parentheses, brackets and quotes: `text` on both sides of it.
/// Unlike [`super::syntax::split_outside`] an empty right side is kept, as a branch value may
/// be empty.
fn split_once_top(text: &str, separator: char) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    let mut quote = None;
    let mut escaped = false;
    for (offset, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ if c == separator && depth <= 0 => {
                return Some((&text[..offset], &text[offset + c.len_utf8()..]));
            }
            _ => {}
        }
    }
    None
}

/// The style queries of `style(...)`: a custom property has a value, or one it holds.
fn eval_style<L: Lookup + ?Sized>(
    text: &str,
    custom: &mut L,
    env: &Environment,
    depth: usize,
) -> EvalOutcome {
    if depth >= 64 {
        return EvalOutcome::Unknown;
    }
    let text = text.trim();
    if text.is_empty() {
        return EvalOutcome::Unknown;
    }
    let or_parts = split_keyword_top(text, "or");
    if or_parts.len() > 1 {
        let mut holds = false;
        let mut unknown = false;
        for part in or_parts {
            match eval_style(part, custom, env, depth + 1) {
                EvalOutcome::Cycle => return EvalOutcome::Cycle,
                EvalOutcome::True => holds = true,
                EvalOutcome::False => {}
                EvalOutcome::Unknown => unknown = true,
            }
        }
        return if holds {
            EvalOutcome::True
        } else if unknown {
            EvalOutcome::Unknown
        } else {
            EvalOutcome::False
        };
    }
    let and_parts = split_keyword_top(text, "and");
    if and_parts.len() > 1 {
        let mut holds = true;
        let mut unknown = false;
        for part in and_parts {
            match eval_style(part, custom, env, depth + 1) {
                EvalOutcome::Cycle => return EvalOutcome::Cycle,
                EvalOutcome::False => holds = false,
                EvalOutcome::True => {}
                EvalOutcome::Unknown => unknown = true,
            }
        }
        return if !holds {
            EvalOutcome::False
        } else if unknown {
            EvalOutcome::Unknown
        } else {
            EvalOutcome::True
        };
    }
    if let Some(rest) = not_operand(text) {
        return match eval_style(rest, custom, env, depth + 1) {
            EvalOutcome::True => EvalOutcome::False,
            EvalOutcome::False => EvalOutcome::True,
            other => other,
        };
    }
    if let Some(inner) = strip_outer_parens(text) {
        return eval_style(inner, custom, env, depth + 1);
    }
    eval_style_feature(text, custom, env, depth)
}

fn eval_style_feature<L: Lookup + ?Sized>(
    text: &str,
    custom: &mut L,
    env: &Environment,
    depth: usize,
) -> EvalOutcome {
    if let Some((name, value)) = split_once_top(text, ':') {
        let name = name.trim();
        if !name.starts_with("--") || name.chars().any(char::is_whitespace) {
            return EvalOutcome::Unknown;
        }
        let want = match substitute_env_outcome(value.trim(), custom, env, depth + 1) {
            SubOutcome::Value(val) => val,
            SubOutcome::Cycle => return EvalOutcome::Cycle,
            SubOutcome::Invalid => return EvalOutcome::False,
        };
        let actual = match custom.lookup_custom(name) {
            LookupResult::Found(val) => Some(val),
            LookupResult::Missing => None,
            LookupResult::Cycle => return EvalOutcome::Cycle,
        };
        let actual_ref = actual.as_deref().map(str::trim);
        let want_trimmed = want.trim();
        let reg = custom.registered(name).cloned();
        let inherited = custom.inherited_custom(name).map(|v| v.trim().to_owned());
        let matched = matches_value_ctx(
            actual_ref,
            want_trimmed,
            inherited.as_deref(),
            reg.as_ref(),
            env,
        );
        return if matched {
            EvalOutcome::True
        } else {
            EvalOutcome::False
        };
    }
    if let Some(range) = range_test(text) {
        return eval_range(range, custom, env, depth);
    }
    let name = text;
    if !name.starts_with("--") || name.chars().any(char::is_whitespace) {
        return EvalOutcome::Unknown;
    }
    match custom.lookup_custom(name) {
        LookupResult::Cycle => EvalOutcome::Cycle,
        LookupResult::Found(value) => {
            if !value.trim().is_empty() {
                EvalOutcome::True
            } else {
                EvalOutcome::False
            }
        }
        LookupResult::Missing => EvalOutcome::False,
    }
}

fn check_pair(
    lhs: &str,
    lhs_reg: Option<&RegisteredProperty>,
    op: &str,
    rhs: &str,
    rhs_reg: Option<&RegisteredProperty>,
    env: &Environment,
) -> bool {
    if let Some(reg) = lhs_reg
        && !matches_registered_syntax(&reg.syntax, rhs, env)
    {
        return false;
    }
    if let Some(reg) = rhs_reg
        && !matches_registered_syntax(&reg.syntax, lhs, env)
    {
        return false;
    }
    compare_values(lhs, op, rhs, env)
}

fn eval_range<L: Lookup + ?Sized>(
    range: Range<'_>,
    custom: &mut L,
    env: &Environment,
    depth: usize,
) -> EvalOutcome {
    let eval_side = |side: &str,
                     custom: &mut L|
     -> Result<Option<(String, Option<RegisteredProperty>)>, EvalOutcome> {
        let side = side.trim();
        if side.starts_with("--") && !side.chars().any(char::is_whitespace) {
            let reg = custom.registered(side).cloned();
            match custom.lookup_custom(side) {
                LookupResult::Cycle => Err(EvalOutcome::Cycle),
                LookupResult::Missing => Ok(None),
                LookupResult::Found(val) => Ok(Some((val.trim().to_owned(), reg))),
            }
        } else {
            match substitute_env_outcome(side, custom, env, depth + 1) {
                SubOutcome::Cycle => Err(EvalOutcome::Cycle),
                SubOutcome::Invalid => Ok(None),
                SubOutcome::Value(val) => Ok(Some((val.trim().to_owned(), None))),
            }
        }
    };
    match range {
        Range::Binary { left, op, right } => {
            let lhs = match eval_side(left, custom) {
                Ok(Some(v)) => v,
                Ok(None) => return EvalOutcome::False,
                Err(e) => return e,
            };
            let rhs = match eval_side(right, custom) {
                Ok(Some(v)) => v,
                Ok(None) => return EvalOutcome::False,
                Err(e) => return e,
            };
            if check_pair(&lhs.0, lhs.1.as_ref(), op, &rhs.0, rhs.1.as_ref(), env) {
                EvalOutcome::True
            } else {
                EvalOutcome::False
            }
        }
        Range::Chained {
            left,
            op1,
            mid,
            op2,
            right,
        } => {
            let lhs = match eval_side(left, custom) {
                Ok(Some(v)) => v,
                Ok(None) => return EvalOutcome::False,
                Err(e) => return e,
            };
            let m = match eval_side(mid, custom) {
                Ok(Some(v)) => v,
                Ok(None) => return EvalOutcome::False,
                Err(e) => return e,
            };
            let rhs = match eval_side(right, custom) {
                Ok(Some(v)) => v,
                Ok(None) => return EvalOutcome::False,
                Err(e) => return e,
            };
            let ok = check_pair(&lhs.0, lhs.1.as_ref(), op1, &m.0, m.1.as_ref(), env)
                && check_pair(&m.0, m.1.as_ref(), op2, &rhs.0, rhs.1.as_ref(), env);
            if ok {
                EvalOutcome::True
            } else {
                EvalOutcome::False
            }
        }
    }
}

/// A binary (`a <op> b`) or chained (`a <op1> b <op2> c`) range test.
enum Range<'a> {
    Binary {
        left: &'a str,
        op: &'static str,
        right: &'a str,
    },
    Chained {
        left: &'a str,
        op1: &'static str,
        mid: &'a str,
        op2: &'static str,
        right: &'a str,
    },
}

/// Parses binary (`--a > 10px`, `10px <= --a`) or chained (`10px < --a < 30px`) range tests.
fn range_test(text: &str) -> Option<Range<'_>> {
    let mut depth = 0i32;
    let mut quote = None;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut start = 0usize;
    let mut parts: Vec<&str> = Vec::new();
    let mut ops: Vec<&'static str> = Vec::new();
    while i < bytes.len() {
        let c = text[i..].chars().next()?;
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            i += c.len_utf8();
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            '<' | '>' if depth <= 0 => {
                let inclusive = bytes.get(i + 1) == Some(&b'=');
                let op = match (c, inclusive) {
                    ('<', true) => "<=",
                    ('<', false) => "<",
                    (_, true) => ">=",
                    (_, false) => ">",
                };
                parts.push(text[start..i].trim());
                ops.push(op);
                i += if inclusive { 2 } else { 1 };
                start = i;
                continue;
            }
            '=' if depth <= 0 => {
                parts.push(text[start..i].trim());
                ops.push("=");
                i += 1;
                start = i;
                continue;
            }
            _ => {}
        }
        i += c.len_utf8();
    }
    if ops.is_empty() {
        return None;
    }
    parts.push(text[start..].trim());
    match (parts.as_slice(), ops.as_slice()) {
        ([left, right], [op]) if !left.is_empty() && !right.is_empty() => {
            Some(Range::Binary { left, op, right })
        }
        ([left, mid, right], [op1, op2])
            if !left.is_empty() && !mid.is_empty() && !right.is_empty() =>
        {
            let same_dir = (matches!(*op1, "<" | "<=") && matches!(*op2, "<" | "<="))
                || (matches!(*op1, ">" | ">=") && matches!(*op2, ">" | ">="));
            same_dir.then_some(Range::Chained {
                left,
                op1,
                mid,
                op2,
                right,
            })
        }
        _ => None,
    }
}

/// Whether a custom property's computed `actual` matches `want`, taking into account CSS-wide
/// keywords (`initial`, `inherit`, `unset`, `revert`, `revert-layer`) and `@property` syntax.
fn matches_value_ctx(
    actual: Option<&str>,
    want: &str,
    inherited: Option<&str>,
    reg: Option<&RegisteredProperty>,
    env: &Environment,
) -> bool {
    let lower = want.trim().to_ascii_lowercase();
    match lower.as_str() {
        "inherit" => return compare_optional(actual, inherited, reg, env),
        "initial" => {
            let initial = reg.and_then(|r| r.initial_value.as_deref()).map(str::trim);
            return compare_optional(actual, initial, reg, env);
        }
        "unset" | "revert" | "revert-layer" => {
            let inherits = reg.is_none_or(|r| r.inherits);
            let target = if inherits {
                inherited
            } else {
                reg.and_then(|r| r.initial_value.as_deref()).map(str::trim)
            };
            return compare_optional(actual, target, reg, env);
        }
        _ => {}
    }
    let Some(actual) = actual else {
        return false;
    };
    if let Some(reg) = reg
        && reg.syntax.trim() != "*"
    {
        if !matches_registered_syntax(&reg.syntax, want, env) {
            return false;
        }
        return values_equal_registered(actual, want, &reg.syntax, env);
    }
    values_equal(actual, want, env)
}

fn compare_optional(
    actual: Option<&str>,
    target: Option<&str>,
    reg: Option<&RegisteredProperty>,
    env: &Environment,
) -> bool {
    match (actual, target) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            if let Some(reg) = reg
                && reg.syntax.trim() != "*"
            {
                values_equal_registered(a, b, &reg.syntax, env)
            } else {
                values_equal(a, b, env)
            }
        }
        _ => false,
    }
}

fn matches_registered_syntax(syntax: &str, value: &str, env: &Environment) -> bool {
    let syntax = syntax.trim();
    if syntax == "*" || matches_property_syntax(syntax, value) {
        return true;
    }
    let metrics = Metrics::from_fonts(16., 16.);
    for alt in syntax.split('|') {
        let tok = alt.trim().trim_end_matches(['+', '#']);
        let ok = match tok {
            "<length>" => length_of(value, env).is_some_and(|l| !l.has_percent),
            "<percentage>" => length_of(value, env).is_some_and(|l| l.has_percent && l.px == 0.),
            "<length-percentage>" => length_of(value, env).is_some(),
            "<number>" | "<integer>" => {
                number(value).is_some() || math_number(value, metrics, env).is_some()
            }
            "<angle>" => angle(value).is_some(),
            "<time>" => milliseconds(value).is_some(),
            "<resolution>" => resolution(value).is_some(),
            "<color>" => color(value).is_some(),
            _ => false,
        };
        if ok {
            return true;
        }
    }
    false
}

fn values_equal_registered(actual: &str, want: &str, syntax: &str, env: &Environment) -> bool {
    let metrics = Metrics::from_fonts(16., 16.);
    let as_num = |s: &str| number(s).or_else(|| math_number(s, metrics, env));
    for alt in syntax.split('|') {
        let tok = alt.trim().trim_end_matches(['+', '#']);
        match tok {
            "<integer>" => {
                if let (Some(a), Some(b)) = (as_num(actual), as_num(want)) {
                    return a.round() == b.round();
                }
            }
            "<number>" => {
                if let (Some(a), Some(b)) = (as_num(actual), as_num(want)) {
                    return (a - b).abs() < 1e-4;
                }
            }
            "<length>" | "<percentage>" | "<length-percentage>" => {
                if let (Some(a), Some(b)) = (length_of(actual, env), length_of(want, env)) {
                    return (a.px - b.px).abs() < 0.01 && (a.percent - b.percent).abs() < 0.01;
                }
            }
            "<color>" => {
                if let (Some(a), Some(b)) = (color(actual), color(want)) {
                    return a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.005);
                }
            }
            "<angle>" => {
                if let (Some(a), Some(b)) = (angle(actual), angle(want)) {
                    return (a - b).abs() < 1e-4;
                }
            }
            "<time>" => {
                if let (Some(a), Some(b)) = (milliseconds(actual), milliseconds(want)) {
                    return (a - b).abs() < 1e-3;
                }
            }
            "<resolution>" => {
                if let (Some(a), Some(b)) = (resolution(actual), resolution(want)) {
                    return (a - b).abs() < 0.01;
                }
            }
            _ => {}
        }
    }
    values_equal(actual, want, env)
}

/// Whether two computed values are the same: the same text, the same number, length, angle or
/// time, or the same colour written another way.
fn values_equal(actual: &str, want: &str, env: &Environment) -> bool {
    if actual == want {
        return true;
    }
    if let (Some(a), Some(b)) = (number(actual), number(want)) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (angle(actual), angle(want)) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (milliseconds(actual), milliseconds(want)) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (resolution(actual), resolution(want)) {
        return (a - b).abs() < 0.01;
    }
    if let Some((a, b)) = number_against_math(actual, want, env) {
        return (a - b).abs() < 0.01;
    }
    if let (Some(a), Some(b)) = (length_of(actual, env), length_of(want, env)) {
        return (a.px - b.px).abs() < 0.01 && (a.percent - b.percent).abs() < 0.01;
    }
    if let (Some(a), Some(b)) = (color(actual), color(want)) {
        return a.iter().zip(b).all(|(x, y)| (x - y).abs() < 0.005);
    }
    false
}

/// A length or a percentage, and `None` for a bare number: a style query compares a number
/// with a number, and a length with a length, never one with the other.
fn length_of(text: &str, env: &Environment) -> Option<super::calc::LengthCalc> {
    let text = text.trim();
    let has_unit = text.contains('(')
        || text.ends_with('%')
        || text.ends_with(|c: char| c.is_ascii_alphabetic());
    has_unit.then(|| length_calc(text, 16., 16., env)).flatten()
}

/// `actual <op> want` on numbers, lengths, angles, times and percentages; `false` for values
/// of kinds that cannot be ordered against each other.
fn compare_values(actual: &str, op: &str, want: &str, env: &Environment) -> bool {
    let ordering = if let (Some(a), Some(b)) = (number(actual), number(want)) {
        a.partial_cmp(&b)
    } else if let (Some(a), Some(b)) = (angle(actual), angle(want)) {
        a.partial_cmp(&b)
    } else if let (Some(a), Some(b)) = (milliseconds(actual), milliseconds(want)) {
        a.partial_cmp(&b)
    } else if let (Some(a), Some(b)) = (resolution(actual), resolution(want)) {
        a.partial_cmp(&b)
    } else if let Some((a, b)) = number_against_math(actual, want, env) {
        a.partial_cmp(&b)
    } else if let (Some(a), Some(b)) = (length_of(actual, env), length_of(want, env)) {
        let (a, b) = if a.has_percent || b.has_percent {
            if a.px != 0. || b.px != 0. {
                return false;
            }
            (a.percent, b.percent)
        } else {
            (a.px, b.px)
        };
        a.partial_cmp(&b)
    } else {
        return false;
    };
    let Some(ordering) = ordering else {
        // `0 = 0px` holds: a zero number and a zero length are the same nothing.
        return op == "="
            && ((number(actual) == Some(0.) && zero_length(want, env))
                || (number(want) == Some(0.) && zero_length(actual, env)));
    };
    match op {
        "<" => ordering.is_lt(),
        "<=" => ordering.is_le(),
        ">" => ordering.is_gt(),
        ">=" => ordering.is_ge(),
        _ => ordering.is_eq(),
    }
}

/// A zero length: `0px`, `0em`, or a `calc()` that comes to none of anything.
fn zero_length(text: &str, env: &Environment) -> bool {
    length_of(text, env).is_some_and(|l| l.px == 0. && !l.has_percent)
}

/// A bare number against a `calc()` of numbers, which has no unit of its own: `calc(5 + 1)`
/// against `3`, or two math-number expressions such as `calc(10px / 2px)` against `5`.
fn number_against_math(actual: &str, want: &str, env: &Environment) -> Option<(f32, f32)> {
    let metrics = Metrics::from_fonts(16., 16.);
    let num_or_math = |text: &str| number(text).or_else(|| math_number(text, metrics, env));
    match (number(actual), number(want)) {
        (Some(a), None) => math_number(want, metrics, env).map(|b| (a, b)),
        (None, Some(b)) => math_number(actual, metrics, env).map(|a| (a, b)),
        (None, None) => num_or_math(actual).zip(num_or_math(want)),
        (Some(_), Some(_)) => None,
    }
}

/// A resolution in dots per pixel: `2x`, `192dpi`, `3dppx`.
fn resolution(text: &str) -> Option<f32> {
    let lower = text.trim().to_ascii_lowercase();
    if let Some(n) = lower
        .strip_suffix("dppx")
        .or_else(|| lower.strip_suffix('x'))
    {
        return n.trim().parse().ok();
    }
    if let Some(n) = lower.strip_suffix("dpi") {
        return n.trim().parse::<f32>().ok().map(|dpi| dpi / 96.);
    }
    lower
        .strip_suffix("dpcm")
        .and_then(|n| n.trim().parse::<f32>().ok())
        .map(|dpcm| dpcm * 2.54 / 96.)
}
