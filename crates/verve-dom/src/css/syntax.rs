//! The text-level readings every part of the CSS engine shares: where a list is split, where
//! a block closes, what a comment hides.

/// `text` cut at each character `is_separator` accepts that is not inside parentheses, brackets
/// or quotes, or after a backslash; a last piece of only whitespace is dropped. The pieces are as
/// written, untrimmed, and an empty one between two separators is kept.
pub fn split_slices(text: &str, is_separator: impl Fn(char) -> bool) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0;
    for (at, c) in text.char_indices() {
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
            (None, ')' | ']') => depth -= 1,
            (None, c) if is_separator(c) && depth <= 0 => {
                out.push(&text[start..at]);
                start = at + c.len_utf8();
            }
            _ => {}
        }
    }
    if !text[start..].trim().is_empty() {
        out.push(&text[start..]);
    }
    out
}

/// `text` cut at every `separator` outside parentheses, brackets and quotes, each piece trimmed,
/// without the empty ones.
pub fn split_trimmed(text: &str, separator: char) -> Vec<&str> {
    pieces(text, |c| c == separator)
}

/// The whitespace-separated words of `text`, with a word's parentheses kept whole.
pub fn words(text: &str) -> Vec<&str> {
    pieces(text, char::is_whitespace)
}

fn pieces(text: &str, is_separator: impl Fn(char) -> bool) -> Vec<&str> {
    split_slices(text, is_separator)
        .into_iter()
        .map(str::trim)
        .filter(|piece| !piece.is_empty())
        .collect()
}

/// The words of `text` as CSS whitespace separates them: space, tab, newline, carriage return and
/// form feed (CSS Syntax 3 section 4.2), not the wider `char::is_whitespace`.
pub(super) fn css_words(text: &str) -> Vec<&str> {
    pieces(text, |c| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c'))
}

fn priority_marker(text: &str) -> Option<usize> {
    let first = text.find('!')?;
    if !text[..first].contains(['\\', '"', '\'', '(', '[', '{', '/', '<']) {
        return Some(first);
    }
    let mut chars = text.char_indices().peekable();
    let mut quote = None;
    let mut depth = 0usize;
    while let Some((offset, ch)) = chars.next() {
        match (quote, ch) {
            (_, '\\') => {
                chars.next();
            }
            (Some(end), ch) if ch == end => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(ch),
            // CSS 的 CDO 是一个完整词法单元，其中的感叹号不是分隔符。
            (None, '<') if text[offset..].starts_with("<!--") => {
                chars.nth(2);
            }
            (None, '/') if chars.next_if(|&(_, next)| next == '*').is_some() => {
                while let Some((_, next)) = chars.next() {
                    if next == '*' && chars.next_if(|&(_, end)| end == '/').is_some() {
                        break;
                    }
                }
            }
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth = depth.saturating_sub(1),
            (None, '!') if depth == 0 => return Some(offset),
            _ => {}
        }
    }
    None
}

/// 顶层的 `!` 只能引出声明末尾的优先级；出现在值中间则整条声明无效。
pub(crate) fn split_important(text: &str) -> Option<(&str, bool)> {
    let text = text.trim_ascii();
    let Some(marker) = priority_marker(text) else {
        return Some((text, false));
    };
    let suffix = &text[marker + 1..];
    let priority = if suffix.contains("/*") {
        strip_comments(suffix)
            .trim_ascii()
            .eq_ignore_ascii_case("important")
    } else {
        suffix.trim_ascii().eq_ignore_ascii_case("important")
    };
    priority.then(|| (text[..marker].trim_ascii_end(), true))
}

/// The arguments of `name(…)` when `text` is one call of it.
pub fn call_arguments<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let (called, arguments) = function_parts(text.trim())?;
    called.eq_ignore_ascii_case(name).then_some(arguments)
}

/// A `font-family` list read into names: split at commas outside quotes, quotes taken off, the
/// empty names dropped.
pub fn font_families(text: &str) -> Vec<String> {
    split_trimmed(text, ',')
        .into_iter()
        .map(|name| unquote(name).unwrap_or_else(|| name.to_owned()))
        .filter(|name| !name.is_empty())
        .collect()
}

/// The names of a well-formed `font-family` list, as CSS reads it: cut at commas outside quotes
/// and after no backslash, a quoted name read as a string (escapes decoded, spaces inside kept),
/// any other piece trimmed. The empty pieces are kept. `None` for a list with an open quote or a
/// piece that is not one string or bare text, which a caller reads its own way. (It is not
/// `split_slices`: that also keeps parentheses whole, which a family list does not.)
pub(crate) fn family_names(text: &str) -> Option<Vec<String>> {
    let mut pieces = Vec::new();
    let (mut quote, mut escaped, mut start) = (None, false, 0);
    for (at, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, ',') => {
                pieces.push(&text[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() || escaped {
        return None;
    }
    pieces.push(&text[start..]);
    pieces.into_iter().map(family_name).collect()
}

/// One piece of a family list: exactly one string, or exactly bare text. Anything else (`Foo "x"`,
/// `""Foo""`, an escape in bare text, a backslash-newline in a string) is no name.
fn family_name(piece: &str) -> Option<String> {
    let piece = piece.trim();
    let Some(quote) = piece.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return (!piece.contains(['"', '\'', '\\'])).then(|| piece.to_owned());
    };
    let (mut escaped, mut closed) = (false, None);
    for (at, c) in piece.char_indices().skip(1) {
        match (escaped, c) {
            (true, '\n') => return None,
            (true, _) => escaped = false,
            (false, '\\') => escaped = true,
            (false, c) if c == quote => {
                closed = Some(at);
                break;
            }
            _ => {}
        }
    }
    (closed == Some(piece.len() - 1))
        .then(|| unquote(piece))
        .flatten()
}

/// The name of the function `text` starts with, lower-cased: `linear-gradient` for
/// `linear-gradient(…)`.
pub fn function_name(text: &str) -> Option<String> {
    let (name, _) = function_parts(text.trim())?;
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        .then(|| name.to_ascii_lowercase())
}

/// [`split_slices`] at one character, as owned strings.
pub(crate) fn split_outside(text: &str, separator: char) -> Vec<String> {
    split_slices(text, |c| c == separator)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

/// `text` without its `/* … */` comments.
pub(super) fn strip_comments(text: &str) -> String {
    if !text.contains("/*") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let is_token_char =
        |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'\\' || !b.is_ascii();
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            let ch = text[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            if b == b'\\' && i + 1 < bytes.len() {
                i += 1;
                let esc = text[i..].chars().next().unwrap_or(' ');
                out.push(esc);
                i += esc.len_utf8();
                continue;
            }
            if b == q {
                quote = None;
            }
            i += ch.len_utf8();
            continue;
        }
        if b == b'"' || b == b'\'' {
            quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let prev = out.as_bytes().last().copied();
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            let next = bytes.get(i).copied();
            // CSS Syntax 3 §4.3.2: a comment separates adjacent identifier/number tokens.
            if prev.is_some_and(is_token_char) && next.is_some_and(is_token_char) {
                out.push(' ');
            }
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Where the `}` closing the `{` at `open` is, braces inside quotes left alone.
pub(super) fn matching_brace(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (offset, c) in text[open..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '{') => depth += 1,
            (None, '}') => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// A function as a value is written it: its name and what is inside its parentheses.
pub fn function_parts(text: &str) -> Option<(&str, &str)> {
    let open = text.find('(')?;
    let args = text[open + 1..].strip_suffix(')')?;
    Some((text[..open].trim(), args.trim()))
}

/// A number as CSS writes it: `0.5`, not `0.500000`, and `3`, not `3.0`.
pub(super) fn decimal(value: f32) -> String {
    let rounded = (f64::from(value) * 1000.).round() / 1000.;
    if rounded.fract() == 0. {
        format!("{}", rounded as i64)
    } else {
        format!("{rounded}")
    }
}

/// Whether `prefix`, in any case, stands in `text` at the byte `at`. `at` may be anywhere, inside
/// a character of more than one byte too, where a slice of `text` would panic.
pub(crate) fn stands_at(text: &str, at: usize, prefix: &str) -> bool {
    text.as_bytes()
        .get(at..at + prefix.len())
        .is_some_and(|bytes| bytes.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Where the `)` closing the `(` at `open` is.
pub(super) fn matching_parenthesis(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0;
    for (at, c) in text[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + at);
                }
            }
            _ => {}
        }
    }
    None
}

/// A quoted string with its escapes read: `"\f101"` is the character of that code point, and
/// `"\n"` is an `n`. `None` for text that is not quoted.
pub fn unquote(text: &str) -> Option<String> {
    let text = text.trim();
    let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let inner = text.strip_prefix(quote)?.strip_suffix(quote)?;
    let mut out = String::new();
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 {
            match chars.next_if(char::is_ascii_hexdigit) {
                Some(digit) => hex.push(digit),
                None => break,
            }
        }
        if hex.is_empty() {
            out.extend(chars.next());
            continue;
        }
        // One white space ends a hex escape.
        chars.next_if(|c| c.is_whitespace());
        out.push(
            u32::from_str_radix(&hex, 16)
                .ok()
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}'),
        );
    }
    Some(out)
}
