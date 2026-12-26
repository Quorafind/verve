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

/// 标识符和无引号 URL 共用转义规则；十六进制转义后的一个空白属于转义。
fn escaped_char(chars: &[char], at: &mut usize) -> char {
    *at += 1;
    let start = *at;
    let mut code = 0;
    while *at - start < 6
        && let Some(digit) = chars.get(*at).and_then(|ch| ch.to_digit(16))
    {
        code = code * 16 + digit;
        *at += 1;
    }
    if *at == start {
        *at += 1;
        return chars[start];
    }
    if chars.get(*at).is_some_and(char::is_ascii_whitespace) {
        *at += 1;
        if chars[*at - 1] == '\r' && chars.get(*at) == Some(&'\n') {
            *at += 1;
        }
    }
    char::from_u32(code)
        .filter(|ch| *ch != '\0')
        .unwrap_or('\u{fffd}')
}

fn name(chars: &[char], at: &mut usize) -> String {
    let mut out = String::new();
    while let Some(&c) = chars.get(*at) {
        if c == '\\' && chars.get(*at + 1).is_some() {
            out.push(escaped_char(chars, at));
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
                    .find(|d| !d.is_ascii_whitespace())
                    .is_some_and(|d| *d == '"' || *d == '\'');
                if lower == "url" && quoted {
                    // `url("…" cross-origin(anonymous))`: a string, and request modifiers.
                    let inner = token_list(chars, at, Some(')'))?;
                    let [Token::String(_), modifiers @ ..] = inner.as_slice() else {
                        return None;
                    };
                    if !modifiers
                        .iter()
                        .all(|token| matches!(token, Token::Ident(_) | Token::Function(..)))
                    {
                        return None;
                    }
                    out.push(Token::Url);
                    continue;
                }
                if lower == "url" {
                    // `url(` without quotes: its argument is not tokenized.
                    while chars.get(*at).is_some_and(char::is_ascii_whitespace) {
                        *at += 1;
                    }
                    while *at < chars.len() && chars[*at] != ')' {
                        if chars[*at] == '\\' {
                            if matches!(chars.get(*at + 1), None | Some('\n' | '\r' | '\u{c}')) {
                                return None;
                            }
                            escaped_char(chars, at);
                            continue;
                        } else if chars[*at].is_ascii_whitespace() {
                            while chars.get(*at).is_some_and(char::is_ascii_whitespace) {
                                *at += 1;
                            }
                            if chars.get(*at) != Some(&')') {
                                return None;
                            }
                            break;
                        } else if matches!(chars[*at], '"' | '\'' | '(')
                            || chars[*at].is_ascii_control()
                        {
                            return None;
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
