//! `@media` and `matchMedia`: what the viewport and the window's preferences answer.

use super::calc::length_calc;
use super::syntax::split_outside;
use super::values::ROOT_FONT_SIZE;

/// A media query, as `@media` and `matchMedia` give it.
#[derive(Clone, Debug, PartialEq)]
pub struct MediaQuery(String);

/// What media queries are asked of: the viewport and what the window prefers.
#[derive(Clone, Debug, PartialEq)]
pub struct Environment {
    pub width: f32,
    pub height: f32,
    pub device_pixel_ratio: f32,
    pub dark: bool,
    pub reduced_motion: bool,
    /// `print` rather than `screen`.
    pub print: bool,
}

impl Default for Environment {
    fn default() -> Self {
        Self {
            width: 1280.,
            height: 800.,
            device_pixel_ratio: 1.,
            dark: false,
            reduced_motion: false,
            print: false,
        }
    }
}

impl MediaQuery {
    pub fn new(text: &str) -> Self {
        Self(text.trim().to_owned())
    }

    pub fn text(&self) -> &str {
        &self.0
    }

    /// Whether the query holds in `env`. A list holds when any of its queries does; a feature
    /// this engine does not know holds, as a window that draws what it is given would say.
    pub fn matches(&self, env: &Environment) -> bool {
        if self.0.is_empty() {
            return true;
        }
        split_outside(&self.0, ',')
            .iter()
            .any(|query| query_matches(query.trim(), env))
    }
}

fn query_matches(query: &str, env: &Environment) -> bool {
    let lower = query.to_ascii_lowercase();
    let trimmed = lower.trim();
    if trimmed.is_empty() {
        return true;
    }
    let (negated, rest) = if let Some(rest) = trimmed.strip_prefix("not ") {
        (true, rest.trim())
    } else if trimmed.starts_with("not(") {
        (true, trimmed[3..].trim())
    } else if let Some(rest) = trimmed.strip_prefix("only ") {
        (false, rest.trim())
    } else {
        (false, trimmed)
    };
    eval_media_expr(rest, env) != negated
}

/// Evaluates a media query / media condition expression supporting `and`, `or`, `not`, nested
/// parenthesized groups, and minified forms without spaces around parens (e.g. `)and(`).
fn eval_media_expr(expr: &str, env: &Environment) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return true;
    }
    let or_parts = split_keyword_top(trimmed, "or");
    if or_parts.len() > 1 {
        return or_parts.iter().any(|part| eval_media_expr(part, env));
    }
    let and_parts = split_keyword_top(trimmed, "and");
    if and_parts.len() > 1 {
        return and_parts.iter().all(|part| eval_media_expr(part, env));
    }
    if let Some(rest) = trimmed
        .strip_prefix("not ")
        .or_else(|| trimmed.starts_with("not(").then(|| &trimmed[3..]))
    {
        return !eval_media_expr(rest.trim(), env);
    }
    if let Some(inner) = trimmed.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        let inner = inner.trim();
        if inner.starts_with('(')
            || inner.starts_with("not ")
            || inner.starts_with("not(")
            || split_keyword_top(inner, "and").len() > 1
            || split_keyword_top(inner, "or").len() > 1
        {
            return eval_media_expr(inner, env);
        }
        return feature_matches(inner, env);
    }
    // A bare `<media-feature>` (`media(min-width: 1px)` in `if()`, `height <= 600px`).
    if trimmed.contains(':') || trimmed.contains(['<', '>', '=']) {
        return feature_matches(trimmed, env);
    }
    match trimmed {
        "all" | "" => true,
        "screen" => !env.print,
        "print" => env.print,
        _ => false,
    }
}

fn feature_matches(feature: &str, env: &Environment) -> bool {
    // Ranges: `width >= 600px`, `400px < width < 800px`, `400px <= width < 900px`.
    if !feature.contains(':') && feature.contains(['<', '>', '=']) {
        return range_matches(feature, env);
    }
    let (name, value) = match feature.split_once(':') {
        Some((name, value)) => (name.trim(), Some(value.trim())),
        None => (feature.trim(), None),
    };
    let width = |v: &str| media_length(v, env);
    match (name, value) {
        ("min-width", Some(v)) => width(v).is_some_and(|w| env.width >= w),
        ("max-width", Some(v)) => width(v).is_some_and(|w| env.width <= w),
        ("width", Some(v)) => width(v).is_some_and(|w| (env.width - w).abs() < 0.01),
        ("width", None) => env.width > 0.,
        ("min-height", Some(v)) => width(v).is_some_and(|h| env.height >= h),
        ("max-height", Some(v)) => width(v).is_some_and(|h| env.height <= h),
        ("height", Some(v)) => width(v).is_some_and(|h| (env.height - h).abs() < 0.01),
        ("height", None) => env.height > 0.,
        ("min-width" | "max-width" | "min-height" | "max-height", None) => false,
        ("prefers-color-scheme", Some(v)) => (v == "dark") == env.dark,
        ("prefers-reduced-motion", Some(v)) => (v == "reduce") == env.reduced_motion,
        ("prefers-reduced-motion", None) => env.reduced_motion,
        ("prefers-contrast", Some(v)) => v == "no-preference",
        ("forced-colors", Some(v)) => v == "none",
        ("forced-colors", None) => false,
        ("hover" | "any-hover", Some(v)) => v == "hover",
        ("hover" | "any-hover", None) => true,
        ("pointer" | "any-pointer", Some(v)) => v == "fine",
        ("pointer" | "any-pointer", None) => true,
        ("orientation", Some(v)) => (v == "landscape") == (env.width >= env.height),
        ("min-resolution" | "-webkit-min-device-pixel-ratio", Some(v)) => {
            resolution(v).is_some_and(|r| env.device_pixel_ratio >= r)
        }
        ("max-resolution" | "-webkit-max-device-pixel-ratio", Some(v)) => {
            resolution(v).is_some_and(|r| env.device_pixel_ratio <= r)
        }
        ("display-mode", Some(v)) => v == "browser",
        ("scripting", Some(v)) => v == "enabled",
        _ => true,
    }
}

fn range_matches(feature: &str, env: &Environment) -> bool {
    let (terms, ops) = scan_range(feature);
    let metric = |name: &str| match name {
        "width" => Some(env.width),
        "height" => Some(env.height),
        _ => None,
    };
    match (terms.as_slice(), ops.as_slice()) {
        ([lhs, rhs], [op]) => {
            if let (Some(have), Some(val)) = (metric(lhs), media_length(rhs, env)) {
                compare_range(have, op, val)
            } else if let (Some(val), Some(have)) = (media_length(lhs, env), metric(rhs)) {
                compare_range(val, op, have)
            } else {
                false
            }
        }
        ([lhs, name, rhs], [op1, op2]) => {
            let same_dir = (matches!(*op1, "<" | "<=") && matches!(*op2, "<" | "<="))
                || (matches!(*op1, ">" | ">=") && matches!(*op2, ">" | ">="));
            if !same_dir {
                return false;
            }
            let (Some(a), Some(have), Some(b)) =
                (media_length(lhs, env), metric(name), media_length(rhs, env))
            else {
                return false;
            };
            compare_range(a, op1, have) && compare_range(have, op2, b)
        }
        _ => false,
    }
}

fn scan_range(feature: &str) -> (Vec<&str>, Vec<&'static str>) {
    let mut terms = Vec::new();
    let mut ops = Vec::new();
    let bytes = feature.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let op = match bytes[i] {
            b'<' if bytes.get(i + 1) == Some(&b'=') => Some("<="),
            b'>' if bytes.get(i + 1) == Some(&b'=') => Some(">="),
            b'<' => Some("<"),
            b'>' => Some(">"),
            b'=' => Some("="),
            _ => None,
        };
        if let Some(op) = op {
            terms.push(feature[start..i].trim());
            ops.push(op);
            i += op.len();
            start = i;
        } else {
            i += 1;
        }
    }
    terms.push(feature[start..].trim());
    (terms, ops)
}

fn compare_range(a: f32, op: &str, b: f32) -> bool {
    match op {
        ">=" => a >= b,
        "<=" => a <= b,
        ">" => a > b,
        "<" => a < b,
        "=" => a == b,
        _ => false,
    }
}

/// A length in a media query: font-relative units against the initial font size, viewport
/// units against the viewport `env` describes.
fn media_length(text: &str, env: &Environment) -> Option<f32> {
    let length = length_calc(text, 16., ROOT_FONT_SIZE, env)?;
    (!length.has_percent).then_some(length.px)
}

/// A length in a container query, resolved against the document's viewport environment.
fn container_length(text: &str, env: &Environment) -> Option<f32> {
    media_length(text, env)
}

fn resolution(text: &str) -> Option<f32> {
    let text = text.trim();
    text.strip_suffix("dppx")
        .or_else(|| text.strip_suffix('x'))
        .and_then(|n| n.trim().parse().ok())
        .or_else(|| {
            text.strip_suffix("dpi")
                .and_then(|n| n.trim().parse::<f32>().ok())
                .map(|d| d / 96.)
        })
        .or_else(|| text.parse().ok())
}

/// A CSS `@container` size query (`@container [name] (<condition>)`).
#[derive(Clone, Debug, PartialEq)]
pub struct ContainerQuery {
    pub name: Option<String>,
    pub condition: String,
}

impl ContainerQuery {
    /// Parses the prelude of `@container` into an optional container name and condition expression.
    pub fn parse(prelude: &str) -> Self {
        let trimmed = prelude.trim();
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.is_empty()
            || trimmed.starts_with('(')
            || lower.starts_with("not ")
            || lower.starts_with("not(")
            || lower.starts_with("style(")
        {
            return Self {
                name: None,
                condition: trimmed.to_owned(),
            };
        }
        let split_at = trimmed
            .find(|c: char| c.is_ascii_whitespace() || c == '(')
            .unwrap_or(trimmed.len());
        let head = trimmed[..split_at].trim();
        let rest = trimmed[split_at..].trim();
        if head.is_empty() || head.eq_ignore_ascii_case("and") || head.eq_ignore_ascii_case("or") {
            Self {
                name: None,
                condition: trimmed.to_owned(),
            }
        } else {
            Self {
                name: Some(head.to_owned()),
                condition: rest.to_owned(),
            }
        }
    }

    /// Evaluates size and `style(--*)` queries against a container's optional size metrics and
    /// custom property lookup function.
    pub fn matches<'a>(
        &self,
        width: Option<f32>,
        height: Option<f32>,
        env: &Environment,
        style_lookup: &dyn Fn(&str) -> Option<&'a str>,
    ) -> bool {
        let cond = self.condition.trim();
        if cond.is_empty() {
            return true;
        }
        eval_container_expr(cond, width, height, env, style_lookup)
    }

    /// Whether this query contains any `style(...)` function predicate.
    pub fn has_style_query(&self) -> bool {
        self.condition.to_ascii_lowercase().contains("style(")
    }
}

fn eval_container_expr<'a>(
    expr: &str,
    width: Option<f32>,
    height: Option<f32>,
    env: &Environment,
    style_lookup: &dyn Fn(&str) -> Option<&'a str>,
) -> bool {
    let trimmed = expr.trim();
    // Handle top-level `or` disjunctions first.
    let or_parts = split_keyword_top(trimmed, "or");
    if or_parts.len() > 1 {
        return or_parts
            .iter()
            .any(|part| eval_container_expr(part, width, height, env, style_lookup));
    }
    // Handle top-level `and` conjunctions.
    let and_parts = split_keyword_top(trimmed, "and");
    if and_parts.len() > 1 {
        return and_parts
            .iter()
            .all(|part| eval_container_expr(part, width, height, env, style_lookup));
    }
    // Handle leading `not`.
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("not ")
        .or_else(|| lower.strip_prefix("not(").map(|_| &lower[3..]))
    {
        let start = trimmed.len() - rest.len();
        return !eval_container_expr(trimmed[start..].trim(), width, height, env, style_lookup);
    }
    // Handle `style(...)` container style queries (CSS Containment 3).
    if lower.starts_with("style(") && trimmed.ends_with(')') {
        let inner = trimmed[6..trimmed.len() - 1].trim();
        return eval_style_query(inner, style_lookup);
    }
    // Strip outer parens.
    let inner = match trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        Some(inner) => inner.trim(),
        None => return false,
    };
    // Nested compound condition inside parens, e.g. `((min-width: 200px) and (max-width: 500px))`.
    let inner_lower = inner.to_ascii_lowercase();
    if inner.starts_with('(')
        || inner_lower.starts_with("not ")
        || inner_lower.starts_with("not(")
        || inner_lower.starts_with("style(")
        || split_keyword_top(inner, "and").len() > 1
        || split_keyword_top(inner, "or").len() > 1
    {
        return eval_container_expr(inner, width, height, env, style_lookup);
    }
    let Some(width) = width else {
        return false;
    };
    container_feature_matches(inner, width, height, env)
}

fn eval_style_query<'a>(expr: &str, style_lookup: &dyn Fn(&str) -> Option<&'a str>) -> bool {
    let trimmed = expr.trim();
    let or_parts = split_keyword_top(trimmed, "or");
    if or_parts.len() > 1 {
        return or_parts
            .iter()
            .any(|part| eval_style_query(part, style_lookup));
    }
    let and_parts = split_keyword_top(trimmed, "and");
    if and_parts.len() > 1 {
        return and_parts
            .iter()
            .all(|part| eval_style_query(part, style_lookup));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("not ")
        .or_else(|| lower.strip_prefix("not(").map(|_| &lower[3..]))
    {
        let start = trimmed.len() - rest.len();
        return !eval_style_query(trimmed[start..].trim(), style_lookup);
    }
    if let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        return eval_style_query(inner, style_lookup);
    }
    if let Some((prop, want)) = trimmed.split_once(':') {
        let prop = prop.trim();
        let want = want.trim();
        if !prop.starts_with("--") {
            return false;
        }
        match style_lookup(prop) {
            Some(actual) => {
                if want.eq_ignore_ascii_case("initial") {
                    false
                } else {
                    actual.trim() == want
                }
            }
            None => want.eq_ignore_ascii_case("initial"),
        }
    } else {
        let prop = trimmed;
        prop.starts_with("--")
            && style_lookup(prop)
                .is_some_and(|v| !v.is_empty() && !v.eq_ignore_ascii_case("initial"))
    }
}

pub(super) fn split_keyword_top<'a>(text: &'a str, kw: &str) -> Vec<&'a str> {
    let bytes = text.as_bytes();
    let kw_len = kw.len();
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if depth == 0
                && i + kw_len <= bytes.len()
                && text[i..i + kw_len].eq_ignore_ascii_case(kw) =>
            {
                let prev_ok =
                    i > start && (bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b')');
                let next_ok = i + kw_len < bytes.len()
                    && (bytes[i + kw_len].is_ascii_whitespace() || bytes[i + kw_len] == b'(');
                if prev_ok && next_ok {
                    parts.push(text[start..i].trim());
                    i += kw_len;
                    start = i;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(text[start..].trim());
    parts
}

fn container_feature_matches(
    feature: &str,
    width: f32,
    height: Option<f32>,
    env: &Environment,
) -> bool {
    let lower = feature.to_ascii_lowercase();
    if !lower.contains(':') && lower.contains(['<', '>', '=']) {
        return container_range_matches(&lower, width, height, env);
    }
    let (name, value) = match lower.split_once(':') {
        Some((name, value)) => (name.trim(), Some(value.trim())),
        None => (lower.trim(), None),
    };
    match (name, value) {
        ("min-width" | "min-inline-size", Some(v)) => {
            container_length(v, env).is_some_and(|w| width >= w)
        }
        ("max-width" | "max-inline-size", Some(v)) => {
            container_length(v, env).is_some_and(|w| width <= w)
        }
        ("width" | "inline-size", Some(v)) => {
            container_length(v, env).is_some_and(|w| (width - w).abs() < 0.01)
        }
        ("width" | "inline-size", None) => width > 0.,
        ("min-height" | "min-block-size", Some(v)) => height
            .zip(container_length(v, env))
            .is_some_and(|(h, target)| h >= target),
        ("max-height" | "max-block-size", Some(v)) => height
            .zip(container_length(v, env))
            .is_some_and(|(h, target)| h <= target),
        ("height" | "block-size", Some(v)) => height
            .zip(container_length(v, env))
            .is_some_and(|(h, target)| (h - target).abs() < 0.01),
        ("height" | "block-size", None) => height.is_some_and(|h| h > 0.),
        ("orientation", Some(v)) => height.is_some_and(|h| (v == "landscape") == (width >= h)),
        ("min-aspect-ratio", Some(v)) => height
            .zip(parse_ratio(v))
            .is_some_and(|(h, r)| h > 0. && width / h >= r),
        ("max-aspect-ratio", Some(v)) => height
            .zip(parse_ratio(v))
            .is_some_and(|(h, r)| h > 0. && width / h <= r),
        ("aspect-ratio", Some(v)) => height
            .zip(parse_ratio(v))
            .is_some_and(|(h, r)| h > 0. && (width / h - r).abs() < 0.001),
        _ => false,
    }
}

fn container_range_matches(
    feature: &str,
    width: f32,
    height: Option<f32>,
    env: &Environment,
) -> bool {
    let (terms, ops) = scan_range(feature);
    let metric = |name: &str| match name {
        "width" | "inline-size" => Some(width),
        "height" | "block-size" => height,
        _ => None,
    };
    match (terms.as_slice(), ops.as_slice()) {
        ([lhs, rhs], [op]) => {
            if let (Some(have), Some(val)) = (metric(lhs), container_length(rhs, env)) {
                compare_range(have, op, val)
            } else if let (Some(val), Some(have)) = (container_length(lhs, env), metric(rhs)) {
                compare_range(val, op, have)
            } else {
                false
            }
        }
        ([lhs, name, rhs], [op1, op2]) => {
            let same_dir = (matches!(*op1, "<" | "<=") && matches!(*op2, "<" | "<="))
                || (matches!(*op1, ">" | ">=") && matches!(*op2, ">" | ">="));
            if !same_dir {
                return false;
            }
            let (Some(a), Some(have), Some(b)) = (
                container_length(lhs, env),
                metric(name),
                container_length(rhs, env),
            ) else {
                return false;
            };
            compare_range(a, op1, have) && compare_range(have, op2, b)
        }
        _ => false,
    }
}

fn parse_ratio(text: &str) -> Option<f32> {
    if let Some((a, b)) = text.split_once('/') {
        let num = a.trim().parse::<f32>().ok()?;
        let den = b.trim().parse::<f32>().ok()?;
        (den > 0.).then_some(num / den)
    } else {
        text.trim().parse::<f32>().ok().filter(|v| *v > 0.)
    }
}
