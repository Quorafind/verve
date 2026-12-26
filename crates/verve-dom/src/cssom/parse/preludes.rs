//! Rule preludes read and written back: selectors with their `&` and namespaces, `@page`
//! selectors, keyframe keys, `@supports` conditions, layer names, `@import`'s URL and
//! request modifiers, `@namespace` and `@scope`.

use super::declarations::space_separated;
use super::{Namespaces, Place, Reader, block_contents};
use crate::cssom::media_text::parse_media_list;
use crate::cssom::selector_text::{serialize_identifier, serialize_selectors};
use crate::cssom::{Body, Cssom};

/// Replaces every `&` outside strings and attribute selectors with what the matching engine
/// reads (it stands for the parent rule's subjects, or the scope), and gives a selector that
/// starts with a combinator something to its left.
fn matching_text(piece: &str, nested: bool, namespaces: &Namespaces) -> String {
    let piece = piece.trim();
    let mut out = String::new();
    if nested && piece.starts_with(['>', '+', '~']) {
        out.push_str(":scope ");
    }
    let mut quote = None;
    let mut escaped = false;
    let mut brackets = 0usize;
    let chars: Vec<char> = piece.chars().collect();
    let boundary = |p: char| p.is_whitespace() || "(>+~,[".contains(p);
    for (index, c) in chars.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            out.push(c);
            continue;
        }
        match (quote, c) {
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            (None, '[') => brackets += 1,
            (None, ']') => brackets = brackets.saturating_sub(1),
            (None, '&') => {
                out.push_str(":scope");
                continue;
            }
            // `svg|a`: a prefix the sheet declares names a namespace; the engine reads the
            // type alone. One it does not declare makes the selector no selector.
            (None, '|') if brackets == 0 && chars.get(index + 1) != Some(&'=') => {
                if let Some(start) = trailing_ident(&out)
                    && out[..start].chars().last().is_none_or(boundary)
                {
                    let prefix = crate::cssom::selector_text::unescape_ident(&out[start..]);
                    if prefix.is_some_and(|p| namespaces.uri(&p).is_some()) {
                        out.truncate(start);
                        continue;
                    }
                    out.push(c);
                    continue;
                }
                // `|div`: an element in no namespace.
                if out.chars().last().is_none_or(boundary) {
                    continue;
                }
            }
            // `|div`, `[|lang]`, `[*|lang]`: inside `[…]`, only strip a namespace prefix right
            // after `[` (before the attribute name), never after an operator/value (`[a='b' |i]`).
            (None, '|')
                if chars.get(index + 1) != Some(&'=')
                    && !inside_attr_after_name(&out)
                    && out
                        .chars()
                        .last()
                        .is_none_or(|p| p.is_whitespace() || "(>+~,[".contains(p)) =>
            {
                continue;
            }
            (None, '*')
                if out.ends_with('[')
                    && chars.get(index + 1) == Some(&'|')
                    && chars.get(index + 2) != Some(&'=') =>
            {
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    out
}

fn inside_attr_after_name(out: &str) -> bool {
    let Some(open) = out.rfind('[') else {
        return false;
    };
    if out[open..].contains(']') {
        return false;
    }
    !out[open + 1..].trim().is_empty()
}

/// Where the identifier that ends `text` starts, escapes (`x\*`) and all.
fn trailing_ident(text: &str) -> Option<usize> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut end = chars.len();
    let mut start = None;
    while end > 0 {
        let (at, c) = chars[end - 1];
        if end >= 2 && chars[end - 2].1 == '\\' {
            start = Some(chars[end - 2].0);
            end -= 2;
        } else if c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
            start = Some(at);
            end -= 1;
        } else {
            break;
        }
    }
    start
}

/// A style rule's prelude as `selectorText` writes it, or `None` when it is no selector list.
pub(in crate::cssom) fn style_selector(
    text: &str,
    nested: bool,
    namespaces: &Namespaces,
) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.contains(['{', '}']) {
        return None;
    }
    let pieces = split_commas(text);
    if pieces.iter().any(|p| p.trim().is_empty()) {
        return None;
    }
    let probe = pieces
        .iter()
        .map(|piece| matching_text(piece, nested, namespaces))
        .collect::<Vec<_>>()
        .join(", ");
    let mut branches = Vec::new();
    crate::css::SelectorList::parse_recording(&probe, Some(&mut branches)).ok()?;
    Some(serialize_selectors(text, nested, namespaces, branches))
}

/// `@page`'s selector list as written back (`:first`, `name:left`), or `None` when it is not
/// one.
pub(in crate::cssom) fn page_selector(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return Some(String::new());
    }
    let mut out = Vec::new();
    for piece in split_commas(text) {
        let mut reader = Reader::new(piece.trim());
        let mut written = String::new();
        if let Some(name) = reader.ident() {
            written.push_str(&serialize_identifier(&name));
        }
        while reader.peek() == Some(':') {
            reader.at += 1;
            let pseudo = reader.ident()?.to_ascii_lowercase();
            if !matches!(pseudo.as_str(), "first" | "left" | "right" | "blank") {
                return None;
            }
            written.push(':');
            written.push_str(&pseudo);
        }
        if !reader.done() || written.is_empty() {
            return None;
        }
        out.push(written);
    }
    Some(out.join(", "))
}

/// A keyframe selector's keys as `keyText` writes them: `from` as `0%`, `to` as `100%`; `None`
/// when one is no key.
pub(in crate::cssom) fn keyframe_keys(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for piece in text.split(',') {
        let piece = piece.trim().to_ascii_lowercase();
        let key = match piece.as_str() {
            "from" => "0%".to_owned(),
            "to" => "100%".to_owned(),
            other => {
                let number: f64 = other.strip_suffix('%')?.parse().ok()?;
                if !(0.0..=100.0).contains(&number) || other.starts_with('+') {
                    return None;
                }
                format!("{number}%")
            }
        };
        out.push(key);
    }
    Some(out)
}

pub(super) fn split_commas(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0;
    for (index, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(' | '[') => depth += 1,
            (None, ')' | ']') => depth = depth.saturating_sub(1),
            (None, ',') if depth == 0 => {
                out.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    out.push(&text[start..]);
    out
}

/// White space runs made one space, outside strings.
pub(super) fn collapse_space(text: &str) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut space = false;
    for c in text.trim().chars() {
        if quote.is_none() && c.is_whitespace() {
            space = true;
            continue;
        }
        if space {
            out.push(' ');
            space = false;
        }
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(c),
            _ => {}
        }
        out.push(c);
    }
    out
}

pub(super) fn balanced(text: &str) -> bool {
    let mut depth = 0i32;
    for c in text.chars() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

/// `@supports`'s condition, as `conditionText` gives it back; `None` when it is no condition.
pub(super) fn supports_condition(prelude: &str) -> Option<String> {
    let text = collapse_space(prelude);
    let lower = text.to_ascii_lowercase();
    let starts_well = text.starts_with('(')
        || lower.starts_with("not ")
        || lower.starts_with("not(")
        || lower.starts_with("selector(")
        || lower.starts_with("font-tech(")
        || lower.starts_with("font-format(");
    (starts_well && balanced(&text)).then_some(text)
}

/// A layer name (`a.b`), or `None` when it is not one.
pub(super) fn layer_name(text: &str) -> Option<String> {
    let text = text.trim();
    let parts: Vec<&str> = text.split('.').collect();
    let valid = parts.iter().all(|part| {
        let mut reader = Reader::new(part);
        reader.ident().is_some() && reader.done()
    });
    if !valid
        || parts.len() == 1
            && matches!(
                text.to_ascii_lowercase().as_str(),
                "initial" | "inherit" | "unset" | "revert" | "revert-layer" | "default"
            )
    {
        return None;
    }
    Some(
        parts
            .iter()
            .map(|part| serialize_identifier(part))
            .collect::<Vec<_>>()
            .join("."),
    )
}

/// What `url(…)` or a string at the start of `text` says, and what follows it.
fn url_at(text: &str) -> Option<(String, &str)> {
    let (href, modifiers, rest) = url_with_modifiers(text)?;
    modifiers.is_empty().then_some((href, rest))
}

/// A URL at the start of `text` (`url(x)`, `url("x" cross-origin(anonymous))`, `"x"`), the
/// request modifiers a quoted one in `url()` has, and what follows it.
fn url_with_modifiers(text: &str) -> Option<(String, Vec<String>, &str)> {
    let text = text.trim_start();
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("url(") {
        let (inner, rest) = parenthesized(&text[3..])?;
        let inner = inner.trim();
        if !inner.starts_with(['"', '\'']) {
            // An unquoted URL is one token: nothing may follow it.
            return (!inner.contains(char::is_whitespace))
                .then(|| (inner.to_owned(), Vec::new(), rest));
        }
        let (href, after) = quoted_at(inner)?;
        return Some((href, request_modifiers(after)?, rest));
    }
    let (href, rest) = quoted_at(text)?;
    Some((href, Vec::new(), rest))
}

/// `cross-origin(…)`, `integrity("…")` and `referrer-policy(…)`, each at most once, in the
/// order CSS writes them; `None` for anything else.
fn request_modifiers(text: &str) -> Option<Vec<String>> {
    const ORDER: [&str; 3] = ["cross-origin", "integrity", "referrer-policy"];
    let mut found: [Option<String>; 3] = [None, None, None];
    for part in space_separated(text) {
        let (name, _) = part.split_once('(')?;
        let at = ORDER
            .iter()
            .position(|known| known.eq_ignore_ascii_case(name))?;
        if found[at].is_some() {
            return None;
        }
        let (argument, after) = parenthesized(&part[name.len()..])?;
        let argument = argument.trim();
        if !after.trim().is_empty() || argument.is_empty() {
            return None;
        }
        let argument = match ORDER[at] {
            "cross-origin" => {
                let value = argument.to_ascii_lowercase();
                matches!(value.as_str(), "anonymous" | "use-credentials").then_some(value)?
            }
            "integrity" => crate::cssom::selector_text::serialize_string(&unquote(argument)?),
            _ => argument.to_ascii_lowercase(),
        };
        found[at] = Some(format!("{}({argument})", ORDER[at]));
    }
    Some(found.into_iter().flatten().collect())
}

/// A quoted string at the start of `text`, its escapes read, and what follows it.
pub(super) fn quoted_at(text: &str) -> Option<(String, &str)> {
    let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let mut out = String::new();
    let mut escaped = false;
    for (index, c) in text.char_indices().skip(1) {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return Some((out, &text[index + 1..]));
        } else {
            out.push(c);
        }
    }
    None
}

pub(super) fn unquote(text: &str) -> Option<String> {
    let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
    Some(inner.replace(&format!("\\{quote}"), &quote.to_string()))
}

/// The text inside the parentheses that open `text` (`(a) to (b)`), and what follows.
fn parenthesized(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    if !text.starts_with('(') {
        return None;
    }
    let mut depth = 0;
    for (index, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&text[1..index], &text[index + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

/// What an `@import` says after its name.
pub(crate) struct ImportPrelude {
    pub href: String,
    /// The request modifiers in its `url()`.
    pub modifiers: Vec<String>,
    /// `layer` (`Some("")`) or `layer(name)`.
    pub layer: Option<String>,
    pub supports: Option<String>,
    pub scope: Option<String>,
    pub media: Vec<String>,
}

pub(super) fn import_rule(prelude: &str) -> Option<Body> {
    let import = ImportPrelude::parse(prelude)?;
    Some(Body::Import {
        href: import.href,
        modifiers: import.modifiers,
        layer: import.layer,
        supports: import.supports,
        scope: import.scope,
        media: import.media,
    })
}

impl ImportPrelude {
    pub(crate) fn parse(prelude: &str) -> Option<Self> {
        let (href, modifiers, mut rest) = url_with_modifiers(prelude)?;
        let mut layer = None;
        let mut supports = None;
        let mut scope = None;
        loop {
            let trimmed = rest.trim_start();
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("layer(") {
                if layer.is_some() {
                    return None;
                }
                let (name, after) = parenthesized(&trimmed[5..])?;
                layer = Some(layer_name(name)?);
                rest = after;
            } else if lower == "layer" || lower.starts_with("layer ") {
                if layer.is_some() {
                    return None;
                }
                layer = Some(String::new());
                rest = &trimmed[5..];
            } else if lower.starts_with("supports(") {
                if supports.is_some() {
                    return None;
                }
                let (condition, after) = parenthesized(&trimmed[8..])?;
                supports = Some(collapse_space(condition.trim()));
                rest = after;
            } else if lower.starts_with("scope(") {
                if scope.is_some() {
                    return None;
                }
                let (condition, after) = parenthesized(&trimmed[5..])?;
                let parsed = condition.trim().to_owned();
                if !crate::css::valid_import_scope(&parsed) {
                    return None;
                }
                scope = Some(parsed);
                rest = after;
            } else {
                rest = trimmed;
                break;
            }
        }
        Some(Self {
            href,
            modifiers,
            layer,
            supports,
            scope,
            media: parse_media_list(rest),
        })
    }
}

pub(super) fn namespace_rule(prelude: &str) -> Option<Body> {
    let mut reader = Reader::new(prelude.trim());
    let start = reader.at;
    let prefix = match reader.ident() {
        Some(word) if !word.eq_ignore_ascii_case("url") || reader.peek() != Some('(') => {
            reader.skip_space();
            word
        }
        _ => {
            reader.at = start;
            String::new()
        }
    };
    let rest: String = reader.chars[reader.at..].iter().collect();
    let (uri, after) = url_at(&rest)?;
    after
        .trim()
        .is_empty()
        .then_some(Body::Namespace { prefix, uri })
}

pub(super) fn scope_rule(
    store: &mut Cssom,
    prelude: &str,
    block: &str,
    children: Place,
) -> Option<Body> {
    let mut rest = prelude.trim();
    let mut start = None;
    let mut end = None;
    if rest.starts_with('(') {
        let (inner, after) = parenthesized(rest)?;
        crate::css::scope_selector(inner, ":scope", children == Place::Nested)?;
        start = Some(inner.trim().to_owned());
        rest = after.trim_start();
    }
    if rest.to_ascii_lowercase().starts_with("to") {
        let (inner, after) = parenthesized(&rest[2..])?;
        crate::css::scope_selector(inner, ":scope", true)?;
        end = Some(inner.trim().to_owned());
        rest = after;
    }
    if !rest.trim().is_empty() {
        return None;
    }
    let (_, rules) = block_contents(store, block, false, children);
    Some(Body::Scope { start, end, rules })
}

/// A name that is an identifier, as written back; `None` when it is not one.
pub(super) fn ident_name(text: &str) -> Option<String> {
    let text = text.trim();
    let mut reader = Reader::new(text);
    let name = reader.ident()?;
    reader.done().then_some(name)
}
