//! Strings and addresses: read out of a value, written back as CSSOM §2.1 has them, and the
//! addresses of a value resolved.

/// What a quoted string says, its escapes read (CSS Syntax 3 §4.3.5); `None` for what is no
/// string.
pub(super) fn string_value(part: &str) -> Option<String> {
    let quote = part.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let inner = part.strip_prefix(quote)?.strip_suffix(quote)?;
    unescaped(inner)
}

/// `text` with its escapes read.
fn unescaped(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 && chars.peek().is_some_and(char::is_ascii_hexdigit) {
            hex.push(chars.next()?);
        }
        if hex.is_empty() {
            // An escaped line break continues the string and is no part of it.
            out.extend(chars.next().filter(|c| *c != '\n'));
        } else {
            if chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            let code = u32::from_str_radix(&hex, 16).ok()?;
            out.push(
                char::from_u32(code)
                    .filter(|c| *c != '\0')
                    .unwrap_or('\u{fffd}'),
            );
        }
    }
    Some(out)
}

/// `text` as a string is written: in double quotes, what cannot be said in it escaped.
pub(super) fn string_text(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => out.push_str(&format!("\\{:x} ", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `value` with every address in it — in a `url()`, or a string `image-set()` takes for one —
/// written as `url("…")` of what `resolve` makes of it; `None` when there is no address.
pub(crate) fn with_urls(value: &str, resolve: &dyn Fn(String) -> String) -> Option<String> {
    let bytes = value.as_bytes();
    let has = |name: &[u8]| {
        bytes
            .windows(name.len())
            .any(|w| w.eq_ignore_ascii_case(name))
    };
    if !has(b"url(") && !has(b"image-set(") {
        return None;
    }
    let mut out = String::with_capacity(value.len() + 16);
    // For each parenthesis open, whether it is `image-set()`'s.
    let mut open: Vec<bool> = Vec::new();
    let mut found = false;
    let mut at = 0;
    while at < value.len() {
        let rest = &value[at..];
        let quoted = rest.starts_with(['"', '\'']).then(|| string_end(rest));
        if let Some(end) = quoted {
            let text = &rest[..end];
            match string_value(text) {
                Some(address) if open.last() == Some(&true) => {
                    found = true;
                    out.push_str(&format!("url({})", string_text(&resolve(address))));
                }
                _ => out.push_str(text),
            }
            at += end;
        } else if rest
            .get(..4)
            .is_some_and(|head| head.eq_ignore_ascii_case("url("))
            && !value[..at].ends_with(name_character)
            && let Some((address, end)) = url_address(&rest[4..])
        {
            found = true;
            out.push_str("url(");
            out.push_str(&string_text(&resolve(address)));
            at += 4 + end;
        } else {
            let c = rest.chars().next().unwrap_or(' ');
            match c {
                '(' => open.push(ends_with_name(&value[..at], "image-set")),
                ')' => {
                    open.pop();
                }
                _ => {}
            }
            out.push(c);
            at += c.len_utf8();
        }
    }
    found.then_some(out)
}

fn name_character(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_') || !c.is_ascii()
}

fn ends_with_name(text: &str, name: &str) -> bool {
    text.len() >= name.len()
        && text
            .get(text.len() - name.len()..)
            .is_some_and(|end| end.eq_ignore_ascii_case(name))
}

/// Where the string `text` begins with ends, its closing quote included.
fn string_end(text: &str) -> usize {
    let quote = text.as_bytes()[0];
    let mut escaped = false;
    for (at, byte) in text.bytes().enumerate().skip(1) {
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == quote {
            return at + 1;
        }
    }
    text.len()
}

/// The address at the start of `text`, the inside of a `url(`, and where it ends: before the
/// closing parenthesis, or the modifiers that follow a string.
fn url_address(text: &str) -> Option<(String, usize)> {
    let start = text.len() - text.trim_start().len();
    let inner = &text[start..];
    if inner.starts_with(['"', '\'']) {
        let end = string_end(inner);
        let after = &inner[end..];
        let gap = after.len() - after.trim_start().len();
        let end = if after.trim_start().starts_with(')') {
            end + gap
        } else {
            end
        };
        let quoted = inner[..end].trim_end();
        return Some((string_value(quoted)?, start + end));
    }
    let mut escaped = false;
    let end = inner.bytes().position(|byte| {
        let ends = byte == b')' && !escaped;
        escaped = byte == b'\\' && !escaped;
        ends
    })?;
    Some((unescaped(inner[..end].trim_end())?, start + end))
}

/// `address` as a sheet or document at `base` means it: a fragment is the document's own
/// wherever it is written (CSS Values 4 §4.5.1), and what is whole or no address stays.
pub(crate) fn resolved_address(base: &url::Url, address: String) -> String {
    if is_local_or_whole(&address) {
        return address;
    }
    base.join(&address)
        .map(|url| url.to_string())
        .unwrap_or(address)
}

/// Whether nothing resolves `address`: it is empty, a fragment, or a `data:` address.
pub(crate) fn is_local_or_whole(address: &str) -> bool {
    address.is_empty()
        || address.starts_with('#')
        || address
            .get(..5)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
}
