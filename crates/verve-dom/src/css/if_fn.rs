//! CSS Values 5 `if()`: the inline conditional substitution function.
//!
//! `if(style(--x: 3): 10px; media(max-width: 600px): 20px; else: 30px)` is the value of the
//! first test that holds. A test is a `style()` query of custom properties, a `media()` query
//! or a `supports()` query, combined with `and`, `or` and `not`. Anything else — a style query
//! about a property that is not a custom one, a malformed test — makes the function invalid at
//! computed-value time, which the caller turns into an invalid declaration.

use super::calc::{angle, length_calc, milliseconds, number};
use super::color::color;
use super::media::{Environment, MediaQuery, split_keyword_top};
use super::supports;
use super::syntax::split_slices;
use super::values::{Lookup, substitute_env};

/// The value the first holding test of the `if(...)` whose inside is `inner` gives, before
/// `var()` and `if()` inside it are substituted. `None` when the function is invalid or no
/// test holds and there is no `else`.
pub(super) fn choose_branch<L: Lookup + ?Sized>(
    inner: &str,
    custom: &L,
    env: &Environment,
    depth: usize,
) -> Option<String> {
    if depth >= 64 {
        return None;
    }
    for part in split_slices(inner, |c| c == ';') {
        let (test, value) = split_once_top(part, ':')?;
        let value = value.trim_start();
        if test.trim().eq_ignore_ascii_case("else") {
            return Some(value.to_owned());
        }
        if eval_condition(test.trim(), custom, env, depth) == Some(true) {
            return Some(value.to_owned());
        }
    }
    None
}

/// Evaluates an `if()` test: `Some(true)` or `Some(false)`, and `None` when it is not one the
/// specification has (which makes the whole `if()` invalid).
fn eval_condition<L: Lookup + ?Sized>(
    text: &str,
    custom: &L,
    env: &Environment,
    depth: usize,
) -> Option<bool> {
    if depth >= 64 {
        return None;
    }
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let or_parts = split_keyword_top(text, "or");
    if or_parts.len() > 1 {
        let mut holds = false;
        let mut unknown = false;
        for part in or_parts {
            match eval_condition(part, custom, env, depth + 1) {
                Some(true) => holds = true,
                Some(false) => {}
                None => unknown = true,
            }
        }
        return (!unknown).then_some(holds);
    }
    let and_parts = split_keyword_top(text, "and");
    if and_parts.len() > 1 {
        let mut holds = true;
        let mut unknown = false;
        for part in and_parts {
            match eval_condition(part, custom, env, depth + 1) {
                Some(false) => holds = false,
                Some(true) => {}
                None => unknown = true,
            }
        }
        return (!unknown).then_some(holds);
    }
    if let Some(rest) = not_operand(text) {
        return eval_condition(rest, custom, env, depth + 1).map(|holds| !holds);
    }
    if let Some((name, inner)) = function_call(text) {
        return match name.to_ascii_lowercase().as_str() {
            "style" => eval_style(inner, custom, env, depth + 1),
            "media" => Some(MediaQuery::new(inner).matches(env)),
            "supports" => Some(supports_query(inner)),
            _ => None,
        };
    }
    let inner = strip_outer_parens(text)?;
    eval_condition(inner, custom, env, depth + 1)
}

/// A `supports(...)` test: a condition as `@supports` takes it, or a bare declaration, which
/// `if()` also allows.
fn supports_query(inner: &str) -> bool {
    let inner = inner.trim();
    supports::evaluate(inner) || supports::evaluate(&format!("({inner})"))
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
    custom: &L,
    env: &Environment,
    depth: usize,
) -> Option<bool> {
    if depth >= 64 {
        return None;
    }
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let or_parts = split_keyword_top(text, "or");
    if or_parts.len() > 1 {
        let mut holds = false;
        let mut unknown = false;
        for part in or_parts {
            match eval_style(part, custom, env, depth + 1) {
                Some(true) => holds = true,
                Some(false) => {}
                None => unknown = true,
            }
        }
        return (!unknown).then_some(holds);
    }
    let and_parts = split_keyword_top(text, "and");
    if and_parts.len() > 1 {
        let mut holds = true;
        let mut unknown = false;
        for part in and_parts {
            match eval_style(part, custom, env, depth + 1) {
                Some(false) => holds = false,
                Some(true) => {}
                None => unknown = true,
            }
        }
        return (!unknown).then_some(holds);
    }
    if let Some(rest) = not_operand(text) {
        return eval_style(rest, custom, env, depth + 1).map(|holds| !holds);
    }
    if let Some(inner) = strip_outer_parens(text) {
        return eval_style(inner, custom, env, depth + 1);
    }
    if let Some((name, value)) = split_once_top(text, ':') {
        let name = name.trim();
        if !name.starts_with("--") || name.chars().any(char::is_whitespace) {
            return None;
        }
        let want = substitute_env(value.trim(), custom, env, depth + 1)?;
        let actual = custom.custom(name).map(|v| v.trim());
        if actual.is_none() && !is_css_wide(want.trim()) {
            // Nothing to compare: a property with no value is not a value that differs.
            return None;
        }
        return Some(matches_value(actual, want.trim(), env));
    }
    if let Some(range) = range_test(text) {
        return Some(match range {
            Range::Custom { name, op, operand } => {
                let want = substitute_env(operand.trim(), custom, env, depth + 1)?;
                let actual = custom.custom(name).map(|v| v.trim())?;
                compare_values(actual, op, want.trim(), env)
            }
            Range::Values { left, op, right } => {
                let left = substitute_env(left.trim(), custom, env, depth + 1)?;
                let right = substitute_env(right.trim(), custom, env, depth + 1)?;
                compare_values(left.trim(), op, right.trim(), env)
            }
        });
    }
    let name = text;
    if !name.starts_with("--") || name.chars().any(char::is_whitespace) {
        return None;
    }
    Some(
        custom
            .custom(name)
            .is_some_and(|value| !value.trim().is_empty()),
    )
}

/// A range test: `--name <op> value`, `value <op> --name`, or two values compared.
enum Range<'a> {
    Custom {
        name: &'a str,
        op: &'static str,
        operand: &'a str,
    },
    Values {
        left: &'a str,
        op: &'static str,
        right: &'a str,
    },
}

/// `--name <op> value`, `value <op> --name` or `left <op> right`.
fn range_test(text: &str) -> Option<Range<'_>> {
    let mut depth = 0i32;
    let mut quote = None;
    let bytes = text.as_bytes();
    let mut i = 0usize;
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
                let end = i + if inclusive { 2 } else { 1 };
                return range_operands(&text[..i], op, &text[end..]);
            }
            '=' if depth <= 0 => return range_operands(&text[..i], "=", &text[i + 1..]),
            _ => {}
        }
        i += c.len_utf8();
    }
    None
}

fn range_operands<'a>(left: &'a str, op: &'static str, right: &'a str) -> Option<Range<'a>> {
    let left = left.trim();
    let right = right.trim();
    let is_custom = |side: &str| side.starts_with("--") && !side.chars().any(char::is_whitespace);
    match (is_custom(left), is_custom(right)) {
        (true, false) => Some(Range::Custom {
            name: left,
            op,
            operand: right,
        }),
        (false, true) => Some(Range::Custom {
            name: right,
            op: flip_op(op),
            operand: left,
        }),
        _ if !left.is_empty() && !right.is_empty() => Some(Range::Values { left, op, right }),
        _ => None,
    }
}

fn flip_op(op: &'static str) -> &'static str {
    match op {
        "<" => ">",
        "<=" => ">=",
        ">" => "<",
        ">=" => "<=",
        _ => "=",
    }
}

/// Whether a custom property's computed `actual` is `want`, as `style(--x: value)` asks it.
fn matches_value(actual: Option<&str>, want: &str, env: &Environment) -> bool {
    if is_css_wide(want) {
        return match actual {
            None => true,
            Some(value) => value.eq_ignore_ascii_case(want),
        };
    }
    let Some(actual) = actual else {
        return false;
    };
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
/// against `3`.
fn number_against_math(actual: &str, want: &str, env: &Environment) -> Option<(f32, f32)> {
    let math_of = |text: &str| {
        text.contains('(')
            .then(|| length_of(text, env))
            .flatten()
            .filter(|l| !l.has_percent)
            .map(|l| l.px)
    };
    match (number(actual), number(want)) {
        (Some(a), None) => math_of(want).map(|b| (a, b)),
        (None, Some(b)) => math_of(actual).map(|a| (a, b)),
        _ => None,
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

fn is_css_wide(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "initial" | "inherit" | "unset" | "revert" | "revert-layer"
    )
}
