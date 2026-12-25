//! CSS Values 5 `attr()` computed-value substitution (`attr(<name> <type>? [, <fallback>]?)`).

use super::cascade::Style;
use super::color_value;
use super::grammar;
use super::sheet::RegisteredProperty;
use super::values::is_inherited;
use super::variables::substitute;
use crate::dom::Node;
use crate::fxhash::FxHashMap;

const MAX_ATTR_DEPTH: usize = 8;

/// Tracks `attr()`-tainted properties across variable substitution for CSS Values 5
/// `#attr-security` enforcement (URL / `image-set()` / registered `<url>` IACVT).
#[derive(Default)]
pub(super) struct AttrTaint {
    /// Custom properties whose value came from (or depends on) `attr()`.
    custom_names: Vec<String>,
    /// Properties whose resolved value after `var()` expansion must be rejected if it uses a URL.
    url_checked_props: Vec<String>,
}

/// Units accepted as `<attr-unit>` shorthand in `attr(foo px)` / `attr(foo %)`.
const DIMENSION_UNITS: &[&str] = &[
    "px", "pt", "pc", "in", "cm", "mm", "q", "em", "ex", "cap", "ch", "ic", "rem", "rex", "rcap",
    "rch", "ric", "lh", "rlh", "vw", "vh", "vi", "vb", "vmin", "vmax", "svw", "svh", "svi", "svb",
    "svmin", "svmax", "lvw", "lvh", "lvi", "lvb", "lvmin", "lvmax", "dvw", "dvh", "dvi", "dvb",
    "dvmin", "dvmax", "cqw", "cqh", "cqi", "cqb", "cqmin", "cqmax", "deg", "grad", "rad", "turn",
    "s", "ms", "hz", "khz", "dpi", "dpcm", "dppx", "x", "fr", "%",
];

const KNOWN_SYNTAX_TYPES: &[&str] = &[
    "<length>",
    "<number>",
    "<percentage>",
    "<length-percentage>",
    "<color>",
    "<image>",
    "<url>",
    "<integer>",
    "<angle>",
    "<time>",
    "<resolution>",
    "<frequency>",
    "<transform-function>",
    "<custom-ident>",
    "<ident>",
    "<transform-list>",
    "<string>",
];

#[derive(Clone, Debug)]
enum AttrType<'a> {
    RawString,
    Number,
    Unit(&'a str),
    Typed(Vec<SyntaxBranch<'a>>),
    Wildcard,
    UnknownUnit,
}

#[derive(Clone, Debug)]
struct SyntaxBranch<'a> {
    atom: &'a str,
    multiplier: Option<char>,
}

/// Resolves every `attr(...)` expression in `style` against `node`'s DOM attributes.
/// Properties whose `attr()` fails without a valid fallback become IACVT (reverted to their
/// inherited value when inherited, or removed to fall back to initial value).
/// Returns `Some(AttrTaint)` when any custom or `var()`-wrapped property needs post-variable
/// CSS Values 5 `#attr-security` enforcement.
pub(super) fn resolve_attrs(
    style: &mut Style,
    inherited: &Style,
    node: &Node,
) -> Option<AttrTaint> {
    let entries: Vec<(String, String)> = style
        .iter()
        .filter(|(_, v)| find_attr_call(v, 0).is_some())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if entries.is_empty() {
        return None;
    }
    let mut taint = AttrTaint::default();
    // Resolve custom properties first so `type(*)` / `type(<length>)` referencing `var(--x)`
    // sees freshly resolved custom properties on this element.
    for is_custom_pass in [true, false] {
        for (key, raw) in &entries {
            if key.starts_with("--") != is_custom_pass {
                continue;
            }
            let mut in_var_taint = false;
            let resolved =
                substitute_attrs_top(raw, node, style, is_custom_pass, &mut in_var_taint);
            let valid_value = resolved.filter(|val| {
                if key.starts_with("--") {
                    return true;
                }
                if val.trim().is_empty() {
                    return false;
                }
                if val.contains("var(") {
                    return true;
                }
                if matches!(color_value::checked(key, val), Some(None)) {
                    return false;
                }
                grammar::checked(key, val) != Some(false)
            });
            match valid_value {
                Some(val) => {
                    style.insert(key.clone(), val);
                    if is_custom_pass {
                        taint.custom_names.push(key.clone());
                    } else if in_var_taint {
                        push_checked_prop(&mut taint.url_checked_props, key);
                    }
                }
                None => revert_iacvt(style, inherited, key),
            }
        }
    }
    if !taint.custom_names.is_empty() {
        collect_tainted_var_users(style, &mut taint);
    }
    if taint.custom_names.is_empty() && taint.url_checked_props.is_empty() {
        None
    } else {
        Some(taint)
    }
}

/// Enforces CSS Values 5 `#attr-security` after `var()` expansion: any `attr()`-tainted value
/// reaching a `<url>` / `image-set()` / `src()` / `image()` context on a non-custom property
/// (or a registered `<url>` custom property) becomes IACVT.
pub(super) fn enforce_attr_security(
    style: &mut Style,
    inherited: &Style,
    properties: &FxHashMap<String, RegisteredProperty>,
    taint: &AttrTaint,
) {
    for name in &taint.custom_names {
        if let Some(reg) = properties.get(name)
            && reg.syntax.contains("<url>")
        {
            revert_registered(style, inherited, reg);
        }
    }
    for prop in &taint.url_checked_props {
        if prop.starts_with("--") {
            if let Some(reg) = properties.get(prop)
                && reg.syntax.contains("<url>")
            {
                revert_registered(style, inherited, reg);
            }
        } else if style.get(prop).is_some_and(|v| contains_url_fn(v)) {
            revert_iacvt(style, inherited, prop);
        }
    }
}

fn revert_iacvt(style: &mut Style, inherited: &Style, key: &str) {
    style.remove(key);
    if !key.starts_with("--")
        && is_inherited(key)
        && let Some(inh) = inherited.get(key)
    {
        style.insert(key.to_owned(), inh.clone());
    }
}

fn revert_registered(style: &mut Style, inherited: &Style, reg: &RegisteredProperty) {
    let fallback = if reg.inherits {
        inherited
            .get(&reg.name)
            .cloned()
            .or_else(|| reg.initial_value.clone())
    } else {
        reg.initial_value.clone()
    };
    match fallback {
        Some(fb) => {
            style.insert(reg.name.clone(), fb);
        }
        None => {
            style.remove(&reg.name);
        }
    }
}

fn push_checked_prop(list: &mut Vec<String>, key: &str) {
    if !list.iter().any(|k| k == key) {
        list.push(key.to_owned());
    }
    for longhand in super::shorthand::longhands(key) {
        if !list.iter().any(|k| k == &longhand) {
            list.push(longhand);
        }
    }
}

fn collect_tainted_var_users(style: &Style, taint: &mut AttrTaint) {
    let mut extra_customs = Vec::new();
    for (key, value) in style.iter() {
        if key.starts_with('\u{0}') || !value.contains("var(") {
            continue;
        }
        let mut at = 0;
        let mut tainted = false;
        while let Some(rel) = value[at..].find("var(") {
            let pos = at + rel;
            let inner = &value[pos + 4..];
            let var_name = inner.split([',', ')']).next().unwrap_or("").trim();
            if taint.custom_names.iter().any(|c| c == var_name) {
                let (_, in_url_ctx) = enclosing_fn_context(value, pos);
                let custom_has_url = style.get(var_name).is_some_and(|cv| contains_url_fn(cv));
                if in_url_ctx || custom_has_url {
                    tainted = true;
                    break;
                }
            }
            at = pos + 4;
        }
        if tainted {
            if key.starts_with("--") {
                if !taint.custom_names.iter().any(|c| c == key) {
                    extra_customs.push(key.clone());
                }
            } else {
                push_checked_prop(&mut taint.url_checked_props, key);
            }
        }
    }
    taint.custom_names.extend(extra_customs);
}

fn substitute_attrs_top(
    value: &str,
    node: &Node,
    style: &Style,
    is_custom: bool,
    in_var_taint: &mut bool,
) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut at = 0usize;
    while let Some(start) = find_attr_call(value, at) {
        let (in_var, in_url_ctx) = enclosing_fn_context(value, start);
        if !is_custom && in_url_ctx && !in_var {
            return None;
        }
        out.push_str(&value[at..start]);
        let inner_start = start + 5;
        let (inner, after) = scan_call_inner(value, inner_start)?;
        let replacement = eval_attr(inner, node, style, 0)?;
        if in_var {
            *in_var_taint = true;
        } else if !is_custom && contains_url_fn(&replacement) {
            return None;
        }
        out.push_str(&replacement);
        at = after;
    }
    out.push_str(&value[at..]);
    Some(out)
}

/// Inspects the open function calls enclosing byte offset `pos` in `text`:
/// returns `(inside_var_call, inside_url_or_image_set_context)`.
fn enclosing_fn_context(text: &str, pos: usize) -> (bool, bool) {
    let bytes = text.as_bytes();
    let limit = pos.min(bytes.len());
    let mut stack: Vec<&str> = Vec::new();
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < limit {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < limit {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => {
                let mut start = i;
                while start > 0
                    && (bytes[start - 1].is_ascii_alphanumeric()
                        || bytes[start - 1] == b'-'
                        || bytes[start - 1] == b'_')
                {
                    start -= 1;
                }
                stack.push(&text[start..i]);
            }
            b')' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }
    let in_var = stack.iter().any(|name| name.eq_ignore_ascii_case("var"));
    let mut in_url_ctx = false;
    for name in stack.iter().rev() {
        if name.eq_ignore_ascii_case("linear-gradient")
            || name.eq_ignore_ascii_case("radial-gradient")
            || name.eq_ignore_ascii_case("conic-gradient")
            || name.eq_ignore_ascii_case("repeating-linear-gradient")
            || name.eq_ignore_ascii_case("repeating-radial-gradient")
            || name.eq_ignore_ascii_case("repeating-conic-gradient")
        {
            break;
        }
        if name.eq_ignore_ascii_case("url")
            || name.eq_ignore_ascii_case("src")
            || name.eq_ignore_ascii_case("image")
            || name.eq_ignore_ascii_case("image-set")
            || name.eq_ignore_ascii_case("-webkit-image-set")
        {
            in_url_ctx = true;
            break;
        }
    }
    (in_var, in_url_ctx)
}

/// Whether `text` contains an unquoted URL/image-fetching CSS function (`url()`, `src()`,
/// `image()`, `image-set()`, `-webkit-image-set()`).
fn contains_url_fn(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'-');
        if prev_ok {
            let rest = &text[i..];
            if rest.len() >= 4
                && (rest[..4].eq_ignore_ascii_case("url(")
                    || rest[..4].eq_ignore_ascii_case("src("))
                || (rest.len() >= 6 && rest[..6].eq_ignore_ascii_case("image("))
                || (rest.len() >= 10 && rest[..10].eq_ignore_ascii_case("image-set("))
                || (rest.len() >= 18 && rest[..18].eq_ignore_ascii_case("-webkit-image-set("))
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn substitute_attrs(value: &str, node: &Node, style: &Style, depth: usize) -> Option<String> {
    if depth >= MAX_ATTR_DEPTH {
        return None;
    }
    let mut out = String::with_capacity(value.len());
    let mut at = 0usize;
    while let Some(start) = find_attr_call(value, at) {
        out.push_str(&value[at..start]);
        let inner_start = start + 5;
        let (inner, after) = scan_call_inner(value, inner_start)?;
        let replacement = eval_attr(inner, node, style, depth)?;
        out.push_str(&replacement);
        at = after;
    }
    out.push_str(&value[at..]);
    Some(out)
}

fn find_attr_call(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = from;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            i += 1;
            continue;
        }
        if i + 5 <= bytes.len()
            && text[i..i + 5].eq_ignore_ascii_case("attr(")
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'-'))
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Scans the argument interior of `attr(...)` starting right after `(`; supports CSS Syntax 3
/// EOF auto-closing of unclosed parentheses (e.g. `attr(data-foo type(<color>)`).
fn scan_call_inner(text: &str, inner_start: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    let mut i = inner_start;
    let mut depth = 1i32;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&text[inner_start..i], i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    // EOF auto-closes any open parens only when no unterminated string is open.
    if quote.is_some() {
        return None;
    }
    Some((&text[inner_start..], bytes.len()))
}

fn split_top_comma(s: &str) -> (&str, Option<&str>) {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => depth += 1,
            b')' => depth = (depth - 1).max(0),
            b',' if depth == 0 => return (&s[..i], Some(&s[i + 1..])),
            _ => {}
        }
        i += 1;
    }
    (s, None)
}

fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_' || first == '-' || !first.is_ascii()) {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || !c.is_ascii())
}

fn parse_attr_header(head: &str) -> Option<(&str, AttrType<'_>)> {
    let head = head.trim();
    if head.is_empty() {
        return None;
    }
    let name_end = head
        .find(|c: char| c.is_ascii_whitespace() || c == '(' || c == ')')
        .unwrap_or(head.len());
    let attr_name = &head[..name_end];
    if !is_valid_ident(attr_name) {
        return None;
    }
    let rest = head[name_end..].trim();
    if rest.is_empty() {
        return Some((attr_name, AttrType::RawString));
    }
    if rest.eq_ignore_ascii_case("raw-string") {
        return Some((attr_name, AttrType::RawString));
    }
    // Reject legacy CSS Values 3 `string` keyword per CSS Values 5 tests.
    if rest.eq_ignore_ascii_case("string") {
        return None;
    }
    if rest.eq_ignore_ascii_case("number") {
        return Some((attr_name, AttrType::Number));
    }
    if rest == "%" {
        return Some((attr_name, AttrType::Unit("%")));
    }
    if rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("type(") {
        let (inner, after) = scan_call_inner(rest, 5)?;
        if !rest[after..].trim().is_empty() {
            return None;
        }
        let inner = inner.trim();
        if inner == "*" {
            return Some((attr_name, AttrType::Wildcard));
        }
        let branches = parse_syntax_branches(inner)?;
        return Some((attr_name, AttrType::Typed(branches)));
    }
    // Reject angle brackets, spaces, punctuation, etc. outside `type(...)`.
    if !is_valid_ident(rest) {
        return None;
    }
    let lower = rest.to_ascii_lowercase();
    if let Some(&unit) = DIMENSION_UNITS.iter().find(|&&u| u == lower) {
        Some((attr_name, AttrType::Unit(unit)))
    } else {
        Some((attr_name, AttrType::UnknownUnit))
    }
}

fn parse_syntax_branches(syntax: &str) -> Option<Vec<SyntaxBranch<'_>>> {
    if syntax.is_empty() {
        return None;
    }
    let mut branches = Vec::new();
    for raw_part in syntax.split('|') {
        let part = raw_part.trim();
        if part.is_empty() {
            return None;
        }
        // Reject internal whitespace (`< string>`, `<number> +`, `<custom-ident> <ident>`).
        if part.chars().any(char::is_whitespace) {
            return None;
        }
        let (atom, multiplier) = if let Some(base) = part.strip_suffix('+') {
            (base, Some('+'))
        } else if let Some(base) = part.strip_suffix('#') {
            (base, Some('#'))
        } else {
            (part, None)
        };
        if atom.starts_with('<') || atom.ends_with('>') {
            let lower = atom.to_ascii_lowercase();
            if !KNOWN_SYNTAX_TYPES.contains(&lower.as_str()) {
                return None;
            }
        } else if !is_valid_ident(atom) || atom.eq_ignore_ascii_case("string") {
            // Note: bare `type(string)` is rejected in WPT `attr-all-types.html` L214,
            // while bare custom keywords like `type(lighter | bold)` or `type(invalid)` are valid.
            return None;
        }
        branches.push(SyntaxBranch { atom, multiplier });
    }
    (!branches.is_empty()).then_some(branches)
}

fn eval_attr(inner: &str, node: &Node, style: &Style, depth: usize) -> Option<String> {
    let (head, fallback) = split_top_comma(inner);
    let (attr_name, attr_type) = parse_attr_header(head)?;
    let raw_attr = node.attr(&attr_name.to_ascii_lowercase());
    let use_fallback = |fb: Option<&str>| -> Option<String> {
        let fb = fb?.trim();
        if fb.is_empty() {
            return None;
        }
        let expanded = substitute_attrs(fb, node, style, depth + 1)?;
        Some(expanded)
    };
    match attr_type {
        AttrType::RawString => match raw_attr {
            Some(val) => Some(quote_css_string(val)),
            None => match fallback {
                Some(fb) if !fb.trim().is_empty() => {
                    substitute_attrs(fb.trim(), node, style, depth + 1)
                }
                _ => Some("\"\"".to_owned()),
            },
        },
        AttrType::UnknownUnit => use_fallback(fallback),
        AttrType::Number => {
            if let Some(val) = raw_attr
                && let Some(n) = parse_strict_number(val)
            {
                return Some(format_clean_num(n));
            }
            use_fallback(fallback)
        }
        AttrType::Unit(unit) => {
            if let Some(val) = raw_attr
                && let Some(n) = parse_strict_number(val)
            {
                return Some(format!("{}{unit}", format_clean_num(n)));
            }
            use_fallback(fallback)
        }
        AttrType::Wildcard => {
            if let Some(val) = raw_attr
                && let Some(expanded) = expand_typed_attr_value(val, node, style, depth)
            {
                return Some(expanded);
            }
            use_fallback(fallback)
        }
        AttrType::Typed(branches) => {
            if let Some(val) = raw_attr
                && let Some(expanded) = expand_typed_attr_value(val, node, style, depth)
                && matches_syntax_branches(&branches, &expanded)
            {
                return Some(expanded);
            }
            use_fallback(fallback)
        }
    }
}

fn expand_typed_attr_value(raw: &str, node: &Node, style: &Style, depth: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !balanced_delimiters(trimmed) {
        return None;
    }
    let mut val = trimmed.to_owned();
    if val.to_ascii_lowercase().contains("attr(") {
        val = substitute_attrs(&val, node, style, depth + 1)?;
    }
    if val.contains("var(") {
        val = substitute(&val, style, 0)?;
    }
    let trimmed = val.trim();
    if trimmed.is_empty() || !balanced_delimiters(trimmed) {
        return None;
    }
    Some(trimmed.to_owned())
}

fn balanced_delimiters(s: &str) -> bool {
    let mut stack: Vec<u8> = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b')' | b']' | b'}' if stack.pop() != Some(b) => return false,
            _ => {}
        }
        i += 1;
    }
    quote.is_none() && stack.is_empty()
}

fn matches_syntax_branches(branches: &[SyntaxBranch<'_>], val: &str) -> bool {
    branches.iter().any(|b| match b.multiplier {
        None => matches_syntax_atom(b.atom, val),
        Some('+') => {
            let items = super::syntax::css_words(val);
            !items.is_empty() && items.iter().all(|item| matches_syntax_atom(b.atom, item))
        }
        Some('#') => {
            let items = super::syntax::split_outside(val, ',');
            !items.is_empty()
                && items
                    .iter()
                    .all(|item| matches_syntax_atom(b.atom, item.trim()))
        }
        Some(_) => false,
    })
}

fn matches_syntax_atom(atom: &str, val: &str) -> bool {
    let val = val.trim();
    if val.is_empty() {
        return false;
    }
    let lower_atom = atom.to_ascii_lowercase();
    match lower_atom.as_str() {
        "<string>" => {
            let bytes = val.as_bytes();
            bytes.len() >= 2
                && matches!(bytes[0], b'"' | b'\'')
                && bytes[bytes.len() - 1] == bytes[0]
                && single_quoted_token(val)
        }
        "<custom-ident>" => {
            is_valid_ident(val)
                && !matches!(
                    val.to_ascii_lowercase().as_str(),
                    "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
                )
        }
        "<ident>" => is_valid_ident(val),
        "<color>" => matches!(color_value::checked("color", val), Some(Some(_))),
        "<number>" => {
            parse_strict_number(val).is_some()
                || super::calc::math_text(
                    val,
                    super::ROOT_FONT_SIZE,
                    super::ROOT_FONT_SIZE,
                    &super::media::Environment::default(),
                )
                .is_some_and(|s| parse_strict_number(&s).is_some())
        }
        "<integer>" => val.parse::<i64>().is_ok(),
        "<percentage>" => {
            val.strip_suffix('%')
                .is_some_and(|n| parse_strict_number(n).is_some())
                || super::calc::math_text(
                    val,
                    super::ROOT_FONT_SIZE,
                    super::ROOT_FONT_SIZE,
                    &super::media::Environment::default(),
                )
                .is_some_and(|s| s.ends_with('%'))
        }
        "<length>" => {
            grammar::checked("margin-left", val) == Some(true)
                && !val.ends_with('%')
                && !val.eq_ignore_ascii_case("auto")
        }
        "<length-percentage>" => {
            grammar::checked("margin-left", val) == Some(true) && !val.eq_ignore_ascii_case("auto")
        }
        "<angle>" => {
            super::calc::angle(val).is_some()
                || super::calc::math_text(
                    val,
                    super::ROOT_FONT_SIZE,
                    super::ROOT_FONT_SIZE,
                    &super::media::Environment::default(),
                )
                .is_some_and(|s| s.ends_with("deg"))
        }
        "<time>" => grammar::checked("transition-delay", val) == Some(true),
        "<frequency>" => {
            let lower = val.to_ascii_lowercase();
            lower
                .strip_suffix("khz")
                .or_else(|| lower.strip_suffix("hz"))
                .is_some_and(|n| parse_strict_number(n).is_some())
        }
        "<resolution>" => {
            let lower = val.to_ascii_lowercase();
            lower
                .strip_suffix("dppx")
                .or_else(|| lower.strip_suffix("dpcm"))
                .or_else(|| lower.strip_suffix("dpi"))
                .or_else(|| lower.strip_suffix('x'))
                .is_some_and(|n| parse_strict_number(n).is_some())
        }
        _ if !atom.starts_with('<') => val.eq_ignore_ascii_case(atom),
        _ => false,
    }
}

fn single_quoted_token(val: &str) -> bool {
    let bytes = val.as_bytes();
    let q = bytes[0];
    let mut i = 1;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == q {
            return false;
        }
        i += 1;
    }
    true
}

fn parse_strict_number(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() || s.chars().any(char::is_whitespace) {
        return None;
    }
    let n = s.parse::<f64>().ok()?;
    n.is_finite().then_some(n)
}

fn format_clean_num(n: f64) -> String {
    color_value::number_text(n)
}

fn quote_css_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\a "),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}
