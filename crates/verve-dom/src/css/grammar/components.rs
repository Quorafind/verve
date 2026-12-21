//! Component values: a property's value split into the tokens and blocks a grammar is
//! matched against.

/// One component value of a property's value.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Token {
    /// An identifier, lower-cased (`--custom` names keep their case).
    Ident(String),
    /// A number, and whether it was written as an integer.
    Number(f64, bool),
    Percent(f64),
    /// A number with a unit, the unit lower-cased.
    Dimension(f64, String),
    String(String),
    Hash(String),
    /// `url(…)`, with or without quotes.
    Url,
    /// A function: its lower-cased name, its arguments, and its text as written.
    Function(String, Vec<Token>, String),
    /// A `[ … ]` or `( … )` block.
    Block(char, Vec<Token>),
    Comma,
    Delim(char),
}

/// The component values of `text`, or `None` for text that is none (an unclosed block or
/// string, a `{}` block).
pub(super) fn tokens(text: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    let out = token_list(&chars, &mut at, None)?;
    (at >= chars.len()).then_some(out)
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn is_name(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '-'
}

/// Whether an identifier starts at `at`: a name start, `-` and a name start or another `-`, or
/// an escape.
fn starts_ident(chars: &[char], at: usize) -> bool {
    let c = |i: usize| chars.get(at + i).copied();
    match c(0) {
        Some('-') => matches!(c(1), Some(n) if is_name_start(n) || n == '-' || n == '\\'),
        Some('\\') => c(1).is_some_and(|n| n != '\n'),
        Some(n) => is_name_start(n),
        None => false,
    }
}

fn starts_number(chars: &[char], at: usize) -> bool {
    let c = |i: usize| chars.get(at + i).copied();
    let digit = |o: Option<char>| o.is_some_and(|c| c.is_ascii_digit());
    match c(0) {
        Some('+' | '-') => digit(c(1)) || (c(1) == Some('.') && digit(c(2))),
        Some('.') => digit(c(1)),
        other => digit(other),
    }
}

fn name(chars: &[char], at: &mut usize) -> String {
    let mut out = String::new();
    while let Some(&c) = chars.get(*at) {
        if c == '\\' && chars.get(*at + 1).is_some() {
            // An escape: up to six hex digits and one white space after them (`\31 st` is
            // `1st`), or the character itself.
            let digits: String = chars[*at + 1..]
                .iter()
                .take(6)
                .take_while(|d| d.is_ascii_hexdigit())
                .collect();
            if digits.is_empty() {
                out.push(chars[*at + 1]);
                *at += 2;
            } else {
                *at += 1 + digits.len();
                if chars.get(*at).is_some_and(|w| w.is_whitespace()) {
                    *at += 1;
                }
                let code = u32::from_str_radix(&digits, 16).unwrap_or(0xfffd);
                out.push(
                    char::from_u32(code)
                        .filter(|c| *c != '\0')
                        .unwrap_or('\u{fffd}'),
                );
            }
        } else if is_name(c) {
            out.push(c);
            *at += 1;
        } else {
            break;
        }
    }
    out
}

#[allow(clippy::too_many_lines)]
fn token_list(chars: &[char], at: &mut usize, close: Option<char>) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    while *at < chars.len() {
        let c = chars[*at];
        if Some(c) == close {
            *at += 1;
            return Some(out);
        }
        if c.is_whitespace() {
            *at += 1;
            continue;
        }
        if c == '/' && chars.get(*at + 1) == Some(&'*') {
            let mut end = *at + 2;
            while end + 1 < chars.len() && !(chars[end] == '*' && chars[end + 1] == '/') {
                end += 1;
            }
            if end + 1 >= chars.len() {
                return None;
            }
            *at = end + 2;
            continue;
        }
        if starts_number(chars, *at) {
            let start = *at;
            *at += 1;
            let mut integer = !matches!(c, '.');
            while let Some(&d) = chars.get(*at) {
                if d.is_ascii_digit() {
                    *at += 1;
                } else if d == '.'
                    && chars.get(*at + 1).is_some_and(char::is_ascii_digit)
                    && integer
                {
                    integer = false;
                    *at += 1;
                } else {
                    break;
                }
            }
            if matches!(chars.get(*at), Some('e' | 'E')) {
                let digit_at = if matches!(chars.get(*at + 1), Some('+' | '-')) {
                    *at + 2
                } else {
                    *at + 1
                };
                if chars.get(digit_at).is_some_and(char::is_ascii_digit) {
                    integer = false;
                    *at = digit_at;
                    while chars.get(*at).is_some_and(char::is_ascii_digit) {
                        *at += 1;
                    }
                }
            }
            let text: String = chars[start..*at].iter().collect();
            let value: f64 = text.parse().ok()?;
            if chars.get(*at) == Some(&'%') {
                *at += 1;
                out.push(Token::Percent(value));
            } else if starts_ident(chars, *at) {
                let unit = name(chars, at).to_ascii_lowercase();
                out.push(Token::Dimension(value, unit));
            } else {
                out.push(Token::Number(value, integer));
            }
            continue;
        }
        if starts_ident(chars, *at) {
            let start = *at;
            let word = name(chars, at);
            if chars.get(*at) == Some(&'(') {
                *at += 1;
                let lower = word.to_ascii_lowercase();
                let quoted = chars[*at..]
                    .iter()
                    .find(|d| !d.is_whitespace())
                    .is_some_and(|d| *d == '"' || *d == '\'');
                if lower == "url" && quoted {
                    // `url("…" cross-origin(anonymous))`: a string, and request modifiers.
                    let inner = token_list(chars, at, Some(')'))?;
                    if !matches!(inner.first(), Some(Token::String(_))) {
                        return None;
                    }
                    out.push(Token::Url);
                    continue;
                }
                if lower == "url" {
                    // `url(` without quotes: its argument is not tokenized.
                    while *at < chars.len() && chars[*at] != ')' {
                        if chars[*at] == '\\' {
                            *at += 1;
                        }
                        *at += 1;
                    }
                    if *at >= chars.len() {
                        return None;
                    }
                    *at += 1;
                    out.push(Token::Url);
                    continue;
                }
                let inner = token_list(chars, at, Some(')'))?;
                let text: String = chars[start..*at].iter().collect();
                out.push(Token::Function(lower, inner, text));
            } else if word.starts_with("--") {
                out.push(Token::Ident(word));
            } else {
                out.push(Token::Ident(word.to_ascii_lowercase()));
            }
            continue;
        }
        *at += 1;
        match c {
            '"' | '\'' => {
                let mut text = String::new();
                loop {
                    let d = *chars.get(*at)?;
                    *at += 1;
                    if d == c {
                        break;
                    }
                    if d == '\n' {
                        return None;
                    }
                    if d == '\\' {
                        if let Some(&e) = chars.get(*at) {
                            text.push(e);
                            *at += 1;
                        }
                        continue;
                    }
                    text.push(d);
                }
                out.push(Token::String(text));
            }
            '#' => {
                let word = name(chars, at);
                if word.is_empty() {
                    out.push(Token::Delim('#'));
                } else {
                    out.push(Token::Hash(word));
                }
            }
            '(' => out.push(Token::Block('(', token_list(chars, at, Some(')'))?)),
            '[' => out.push(Token::Block('[', token_list(chars, at, Some(']'))?)),
            ')' | ']' | '{' | '}' | ';' => return None,
            ',' => out.push(Token::Comma),
            other => out.push(Token::Delim(other)),
        }
    }
    close.is_none().then_some(out)
}
