//! Selectors written out as CSSOM writes them (CSSOM § 6.7.2, "serialize a group of
//! selectors"): what `selectorText` answers. The selector is read again from its text, token by
//! token, keeping every simple selector in the order written — what the matching engine's own
//! parse does not keep — and written with the spacing, quoting and escaping CSSOM gives it.
//! Whether a selector is one at all is the matching engine's call
//! ([`crate::css::SelectorList::parse`]); this only writes one that is.

/// A token of the CSS syntax, as far as selectors use them.
#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Ident(String),
    Function(String),
    Hash(String),
    Str(String, char),
    /// A number, a percentage or a dimension, as written (only An+B reads them).
    Numeric(String),
    Space,
    /// `*|` before a type or universal selector, kept as written while the sheet declares a
    /// default namespace (without one it says nothing a bare type does not).
    AnyNamespace,
    Delim(char),
    Colon,
    Comma,
    OpenSquare,
    CloseSquare,
    OpenParen,
    CloseParen,
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn is_name(c: char) -> bool {
    is_name_start(c) || c.is_ascii_digit() || c == '-'
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
}

impl Lexer {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    /// Whether a `\` at `ahead` starts an escape (not one before a newline).
    fn escape_at(&self, ahead: usize) -> bool {
        self.peek(ahead) == Some('\\') && self.peek(ahead + 1).is_some_and(|c| c != '\n')
    }

    fn starts_ident(&self) -> bool {
        match self.peek(0) {
            Some('-') => {
                self.peek(1).is_some_and(|c| is_name_start(c) || c == '-') || self.escape_at(1)
            }
            Some(c) if is_name_start(c) => true,
            Some('\\') => self.escape_at(0),
            _ => false,
        }
    }

    /// The code point an escape stands for, the `\` read.
    fn escaped(&mut self) -> char {
        let mut hex = String::new();
        while hex.len() < 6 && self.peek(0).is_some_and(|c| c.is_ascii_hexdigit()) {
            hex.push(self.peek(0).unwrap_or('0'));
            self.at += 1;
        }
        if hex.is_empty() {
            let c = self.peek(0).unwrap_or('\u{fffd}');
            self.at += 1;
            return c;
        }
        if self.peek(0).is_some_and(|c| matches!(c, ' ' | '\t' | '\n')) {
            self.at += 1;
        }
        match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
            Some('\0') | None => '\u{fffd}',
            Some(c) => c,
        }
    }

    fn name(&mut self) -> String {
        let mut out = String::new();
        loop {
            match self.peek(0) {
                Some(c) if is_name(c) => {
                    out.push(c);
                    self.at += 1;
                }
                Some('\\') if self.escape_at(0) => {
                    self.at += 1;
                    out.push(self.escaped());
                }
                _ => return out,
            }
        }
    }

    fn string(&mut self, quote: char) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek(0) {
            self.at += 1;
            match c {
                c if c == quote => break,
                '\\' => match self.peek(0) {
                    None => {}
                    Some('\n') => self.at += 1,
                    Some(_) => out.push(self.escaped()),
                },
                c => out.push(c),
            }
        }
        out
    }

    fn numeric(&mut self) -> String {
        let start = self.at;
        if matches!(self.peek(0), Some('+' | '-')) {
            self.at += 1;
        }
        while self.peek(0).is_some_and(|c| c.is_ascii_digit() || c == '.') {
            self.at += 1;
        }
        let mut out: String = self.chars[start..self.at].iter().collect();
        if self.peek(0) == Some('%') {
            self.at += 1;
            out.push('%');
        } else if self.starts_ident() {
            out.push_str(&self.name());
        }
        out
    }

    fn tokens(text: &str) -> Vec<Tok> {
        let mut lexer = Self {
            chars: text.chars().collect(),
            at: 0,
        };
        let mut out = Vec::new();
        while let Some(c) = lexer.peek(0) {
            if c == '/' && lexer.peek(1) == Some('*') {
                lexer.at += 2;
                while lexer.peek(0).is_some()
                    && !(lexer.peek(0) == Some('*') && lexer.peek(1) == Some('/'))
                {
                    lexer.at += 1;
                }
                lexer.at = (lexer.at + 2).min(lexer.chars.len());
                continue;
            }
            if c.is_whitespace() {
                while lexer.peek(0).is_some_and(char::is_whitespace) {
                    lexer.at += 1;
                }
                if out.last() != Some(&Tok::Space) {
                    out.push(Tok::Space);
                }
                continue;
            }
            let numeric_start = c.is_ascii_digit()
                || (matches!(c, '+' | '-' | '.')
                    && lexer.peek(1).is_some_and(|d| d.is_ascii_digit()));
            if numeric_start {
                out.push(Tok::Numeric(lexer.numeric()));
                continue;
            }
            if lexer.starts_ident() {
                let name = lexer.name();
                if lexer.peek(0) == Some('(') {
                    lexer.at += 1;
                    out.push(Tok::Function(name));
                } else {
                    out.push(Tok::Ident(name));
                }
                continue;
            }
            lexer.at += 1;
            out.push(match c {
                '#' if lexer.peek(0).is_some_and(is_name) || lexer.escape_at(0) => {
                    Tok::Hash(lexer.name())
                }
                '"' | '\'' => Tok::Str(lexer.string(c), c),
                ':' => Tok::Colon,
                ',' => Tok::Comma,
                '[' => Tok::OpenSquare,
                ']' => Tok::CloseSquare,
                '(' => Tok::OpenParen,
                ')' => Tok::CloseParen,
                other => Tok::Delim(other),
            });
        }
        out
    }
}

/// An identifier as CSSOM serializes one: escaped where it would not read back as itself.
pub fn serialize_identifier(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (index, c) in chars.iter().copied().enumerate() {
        match c {
            '\0' => out.push('\u{fffd}'),
            '\u{1}'..='\u{1f}' | '\u{7f}' => out.push_str(&format!("\\{:x} ", c as u32)),
            c if c.is_ascii_digit() && (index == 0 || (index == 1 && chars[0] == '-')) => {
                out.push_str(&format!("\\{:x} ", c as u32));
            }
            '-' if index == 0 && chars.len() == 1 => out.push_str("\\-"),
            c if !c.is_ascii() || c == '-' || c == '_' || c.is_ascii_alphanumeric() => out.push(c),
            c => {
                out.push('\\');
                out.push(c);
            }
        }
    }
    out
}

/// A string as CSSOM serializes one: in double quotes.
pub fn serialize_string(text: &str) -> String {
    quoted_string(text, '"')
}

fn quoted_string(text: &str, quote: char) -> String {
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\0' => out.push('\u{fffd}'),
            '\u{1}'..='\u{1f}' | '\u{7f}' => out.push_str(&format!("\\{:x} ", c as u32)),
            c if c == quote || c == '\\' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// An+B written as css-syntax writes it: `2n+1`, `-n+3`, `5`, `n`.
fn serialize_an_plus_b(a: i32, b: i32) -> String {
    let mut out = match a {
        0 => return b.to_string(),
        1 => "n".to_owned(),
        -1 => "-n".to_owned(),
        a => format!("{a}n"),
    };
    if b > 0 {
        out.push_str(&format!("+{b}"));
    } else if b < 0 {
        out.push_str(&b.to_string());
    }
    out
}

/// `2n+1`, `odd`, `-n + 3`, `5` read into A and B.
fn parse_an_plus_b(text: &str) -> Option<(i32, i32)> {
    let text: String = text
        .split_whitespace()
        .collect::<String>()
        .to_ascii_lowercase();
    match text.as_str() {
        "odd" => return Some((2, 1)),
        "even" => return Some((2, 0)),
        _ => {}
    }
    let number = |t: &str| -> Option<i32> {
        match t {
            "" | "+" => Some(1),
            "-" => Some(-1),
            t => t.parse().ok(),
        }
    };
    match text.split_once('n') {
        Some((a, b)) => Some((number(a)?, if b.is_empty() { 0 } else { b.parse().ok()? })),
        None => Some((0, text.parse().ok()?)),
    }
}

/// The tokens' text again, for what is written as it was read (An+B).
fn raw(tokens: &[Tok]) -> String {
    let mut out = String::new();
    for token in tokens {
        match token {
            Tok::Ident(s) | Tok::Numeric(s) => out.push_str(s),
            Tok::Delim(c) => out.push(*c),
            Tok::Space => out.push(' '),
            _ => {}
        }
    }
    out
}

/// The tokens split at the top-level commas.
fn split_commas(tokens: &[Tok]) -> Vec<&[Tok]> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Tok::OpenParen | Tok::Function(_) | Tok::OpenSquare => depth += 1,
            Tok::CloseParen | Tok::CloseSquare => depth = depth.saturating_sub(1),
            Tok::Comma if depth == 0 => {
                out.push(&tokens[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    out.push(&tokens[start..]);
    out
}

fn trim(mut tokens: &[Tok]) -> &[Tok] {
    while tokens.first() == Some(&Tok::Space) {
        tokens = &tokens[1..];
    }
    while tokens.last() == Some(&Tok::Space) {
        tokens = &tokens[..tokens.len() - 1];
    }
    tokens
}

/// The arguments of the function token at `start`: the tokens up to its `)`, and where after
/// it the reading goes on.
fn arguments(tokens: &[Tok], start: usize) -> (&[Tok], usize) {
    let mut depth = 0usize;
    for (index, token) in tokens.iter().enumerate().skip(start + 1) {
        match token {
            Tok::OpenParen | Tok::Function(_) => depth += 1,
            Tok::CloseParen if depth == 0 => return (&tokens[start + 1..index], index + 1),
            Tok::CloseParen => depth -= 1,
            _ => {}
        }
    }
    (&tokens[start + 1..], tokens.len())
}

type Branches = std::vec::IntoIter<bool>;

/// A selector list written out; `relative` for `:has()`'s, whose selectors may start with a
/// combinator.
fn selector_list(tokens: &[Tok], relative: bool, branches: &mut Branches) -> String {
    split_commas(tokens)
        .into_iter()
        .map(trim)
        .filter(|part| !part.is_empty())
        .map(|part| complex(part, relative, branches))
        .collect::<Vec<_>>()
        .join(", ")
}

fn combinator(token: &Tok) -> Option<&'static str> {
    match token {
        Tok::Delim('>') => Some(">"),
        Tok::Delim('+') => Some("+"),
        Tok::Delim('~') => Some("~"),
        _ => None,
    }
}

fn complex(tokens: &[Tok], relative: bool, branches: &mut Branches) -> String {
    let mut out = String::new();
    let mut at = 0;
    if relative && let Some(first) = tokens.first().and_then(combinator) {
        out.push_str(first);
        out.push(' ');
        at = 1;
        while tokens.get(at) == Some(&Tok::Space) {
            at += 1;
        }
    }
    loop {
        let (text, next) = compound(tokens, at, branches);
        // What is no selector, which `:is()` forgives, is kept the way it was written.
        if next == at && tokens.get(at).is_some_and(|t| combinator(t).is_none()) {
            return as_written(tokens);
        }
        out.push_str(&text);
        at = next;
        let mut spaced = false;
        while tokens.get(at) == Some(&Tok::Space) {
            spaced = true;
            at += 1;
        }
        let Some(token) = tokens.get(at) else {
            break;
        };
        match combinator(token) {
            Some(c) => {
                out.push(' ');
                out.push_str(c);
                out.push(' ');
                at += 1;
                while tokens.get(at) == Some(&Tok::Space) {
                    at += 1;
                }
            }
            None if spaced => out.push(' '),
            None => {}
        }
        if at >= tokens.len() {
            break;
        }
    }
    out
}

/// A type or universal selector at `at`, with its namespace prefix: what it writes as, whether
/// it is the plain universal selector, and where the compound goes on.
fn type_selector(tokens: &[Tok], at: usize) -> Option<(String, bool, usize)> {
    let name = |token: Option<&Tok>| match token {
        Some(Tok::Ident(name)) => Some(serialize_identifier(name)),
        Some(Tok::Delim('*')) => Some("*".to_owned()),
        _ => None,
    };
    let bar = tokens.get(at + 1) == Some(&Tok::Delim('|'));
    match tokens.get(at) {
        Some(Tok::Delim('|')) => {
            let local = name(tokens.get(at + 1))?;
            Some((format!("|{local}"), false, at + 2))
        }
        Some(Tok::AnyNamespace) => {
            let local = name(tokens.get(at + 1))?;
            Some((format!("*|{local}"), false, at + 2))
        }
        // `*|div` is any namespace's `div`, which is what `div` says while the sheet declares
        // no default namespace.
        Some(Tok::Delim('*')) if bar && name(tokens.get(at + 2)).is_some() => {
            let local = name(tokens.get(at + 2))?;
            let universal = local == "*";
            Some((local, universal, at + 3))
        }
        Some(Tok::Ident(_)) if bar && name(tokens.get(at + 2)).is_some() => {
            let prefix = name(tokens.get(at))?;
            let local = name(tokens.get(at + 2))?;
            Some((format!("{prefix}|{local}"), false, at + 3))
        }
        Some(Tok::Ident(local)) => Some((serialize_identifier(local), false, at + 1)),
        Some(Tok::Delim('*')) => Some(("*".to_owned(), true, at + 1)),
        _ => None,
    }
}

#[allow(clippy::too_many_lines)]
fn compound(tokens: &[Tok], mut at: usize, branches: &mut Branches) -> (String, usize) {
    let mut kind = String::new();
    let mut universal = false;
    if let Some((text, plain, next)) = type_selector(tokens, at) {
        kind = text;
        universal = plain;
        at = next;
    } else if tokens.get(at) == Some(&Tok::Delim('&')) {
        kind = "&".to_owned();
        at += 1;
    }
    let mut simple = String::new();
    let mut element = String::new();
    loop {
        match tokens.get(at) {
            Some(Tok::Hash(id)) => {
                simple.push('#');
                simple.push_str(&serialize_identifier(id));
                at += 1;
            }
            Some(Tok::Delim('.')) => {
                if let Some(Tok::Ident(class)) = tokens.get(at + 1) {
                    simple.push('.');
                    simple.push_str(&serialize_identifier(class));
                }
                at += 2;
            }
            Some(Tok::Delim('&')) => {
                simple.push('&');
                at += 1;
            }
            Some(Tok::OpenSquare) => {
                let end = tokens[at..]
                    .iter()
                    .position(|t| *t == Tok::CloseSquare)
                    .map_or(tokens.len(), |end| at + end);
                simple.push_str(&attribute(&tokens[at + 1..end]));
                at = end + 1;
            }
            Some(Tok::Colon) => {
                let double = tokens.get(at + 1) == Some(&Tok::Colon);
                let name_at = if double { at + 2 } else { at + 1 };
                match tokens.get(name_at) {
                    Some(Tok::Ident(name)) => {
                        let name = name.to_ascii_lowercase();
                        let legacy = matches!(
                            name.as_str(),
                            "before" | "after" | "first-line" | "first-letter"
                        );
                        if double || legacy {
                            element.push_str("::");
                            element.push_str(&serialize_identifier(&name));
                        } else if !element.is_empty() {
                            element.push(':');
                            element.push_str(&serialize_identifier(&name));
                        } else {
                            simple.push(':');
                            simple.push_str(&serialize_identifier(&name));
                        }
                        at = name_at + 1;
                    }
                    Some(Tok::Function(name)) => {
                        let name = name.to_ascii_lowercase();
                        let (args, next) = arguments(tokens, name_at);
                        let text = format!(
                            "{}({})",
                            serialize_identifier(&name),
                            pseudo_arguments(&name, args, branches)
                        );
                        if double {
                            element.push_str("::");
                            element.push_str(&text);
                        } else if !element.is_empty() {
                            element.push(':');
                            element.push_str(&text);
                        } else {
                            simple.push(':');
                            simple.push_str(&text);
                        }
                        at = next;
                    }
                    _ => at = name_at,
                }
            }
            _ => break,
        }
    }
    // The universal selector goes unwritten beside anything else the compound says.
    let mut out = if universal && !(simple.is_empty() && element.is_empty()) {
        String::new()
    } else {
        kind
    };
    out.push_str(&simple);
    out.push_str(&element);
    (out, at)
}

fn attribute(tokens: &[Tok]) -> String {
    let tokens = trim(tokens);
    let mut at = 0;
    let mut out = String::from("[");
    // `[ns|attr]`, `[*|attr]`, `[|attr]` (no namespace: written as plain `[attr]`).
    match (tokens.first(), tokens.get(1), tokens.get(2)) {
        (Some(Tok::Delim('|')), Some(Tok::Ident(_)), _) => at = 1,
        (Some(Tok::AnyNamespace), Some(Tok::Ident(_)), _) => {
            out.push_str("*|");
            at = 1;
        }
        (Some(Tok::Delim('*')), Some(Tok::Delim('|')), Some(Tok::Ident(_))) => {
            out.push_str("*|");
            at = 2;
        }
        (Some(Tok::Ident(prefix)), Some(Tok::Delim('|')), Some(Tok::Ident(_))) => {
            out.push_str(&serialize_identifier(prefix));
            out.push('|');
            at = 2;
        }
        _ => {}
    }
    if let Some(Tok::Ident(name)) = tokens.get(at) {
        out.push_str(&serialize_identifier(name));
        at += 1;
    }
    while tokens.get(at) == Some(&Tok::Space) {
        at += 1;
    }
    let operator = match (tokens.get(at), tokens.get(at + 1)) {
        (Some(Tok::Delim('=')), _) => Some(("=", 1)),
        (Some(Tok::Delim(c @ ('~' | '|' | '^' | '$' | '*'))), Some(Tok::Delim('='))) => Some((
            match c {
                '~' => "~=",
                '|' => "|=",
                '^' => "^=",
                '$' => "$=",
                _ => "*=",
            },
            2,
        )),
        _ => None,
    };
    if let Some((operator, width)) = operator {
        at += width;
        while tokens.get(at) == Some(&Tok::Space) {
            at += 1;
        }
        let value = match tokens.get(at) {
            Some(Tok::Ident(value) | Tok::Str(value, _)) => value.clone(),
            _ => String::new(),
        };
        at += 1;
        out.push_str(operator);
        out.push_str(&serialize_string(&value));
        while tokens.get(at) == Some(&Tok::Space) {
            at += 1;
        }
        if let Some(Tok::Ident(modifier)) = tokens.get(at) {
            out.push(' ');
            out.push_str(&modifier.to_ascii_lowercase());
        }
    }
    out.push(']');
    out
}

/// The tokens one after the other, the text they were read from.
fn as_written(tokens: &[Tok]) -> String {
    token_text(tokens, false)
}

fn token_text(tokens: &[Tok], preserve_quotes: bool) -> String {
    tokens
        .iter()
        .map(|token| match token {
            Tok::Ident(word) => serialize_identifier(word),
            Tok::Function(name) => format!("{}(", serialize_identifier(name)),
            Tok::Str(text, quote) if preserve_quotes => quoted_string(text, *quote),
            Tok::Str(text, _) => serialize_string(text),
            Tok::Numeric(number) => number.clone(),
            Tok::Hash(name) => format!("#{}", serialize_identifier(name)),
            Tok::AnyNamespace => "*|".to_owned(),
            Tok::Delim(c) => c.to_string(),
            Tok::Space => " ".to_owned(),
            Tok::Colon => ":".to_owned(),
            Tok::Comma => ",".to_owned(),
            Tok::OpenSquare => "[".to_owned(),
            Tok::CloseSquare => "]".to_owned(),
            Tok::OpenParen => "(".to_owned(),
            Tok::CloseParen => ")".to_owned(),
        })
        .collect()
}

/// A functional pseudo-class's or pseudo-element's arguments written out.
fn pseudo_arguments(name: &str, args: &[Tok], branches: &mut Branches) -> String {
    let args = trim(args);
    match name {
        "is" | "where" | "matches" | "any" | "-webkit-any" => split_commas(args)
            .into_iter()
            .map(|item| {
                let item = trim(item);
                if branches.next().unwrap_or(false) {
                    complex(item, false, branches)
                } else {
                    token_text(item, true)
                }
            })
            .collect::<Vec<_>>()
            .join(", "),
        "not" | "host" | "host-context" | "slotted" | "cue" => selector_list(args, false, branches),
        "has" => selector_list(args, true, branches),
        "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
            let of = args
                .iter()
                .position(|t| matches!(t, Tok::Ident(word) if word.eq_ignore_ascii_case("of")));
            let (formula, selectors) = match of {
                Some(of) => (&args[..of], Some(&args[of + 1..])),
                None => (args, None),
            };
            let mut out = parse_an_plus_b(&raw(formula))
                .map_or_else(|| raw(formula), |(a, b)| serialize_an_plus_b(a, b));
            if let Some(selectors) = selectors {
                out.push_str(" of ");
                out.push_str(&selector_list(trim(selectors), false, branches));
            }
            out
        }
        _ => split_commas(args)
            .into_iter()
            .map(|part| as_written(trim(part)))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// A group of selectors (`selectorText`) written as CSSOM writes it. `relative` lets each
/// selector start with a combinator, as a nested rule's may.
pub(crate) fn serialize_selectors(
    text: &str,
    relative: bool,
    namespaces: &super::parse::Namespaces,
    branches: Vec<bool>,
) -> String {
    let mut tokens = Lexer::tokens(text);
    let default = namespaces.default.as_deref();
    let mut at = 0;
    let mut brackets = 0usize;
    while at + 1 < tokens.len() {
        match &tokens[at] {
            Tok::OpenSquare => brackets += 1,
            Tok::CloseSquare => brackets = brackets.saturating_sub(1),
            _ => {}
        }
        let bar = tokens[at + 1] == Tok::Delim('|')
            && matches!(tokens.get(at + 2), Some(Tok::Ident(_) | Tok::Delim('*')));
        match &tokens[at] {
            // `*|e` says more than `e` only while the sheet has a default namespace.
            Tok::Delim('*') if bar && default.is_some() => {
                tokens.splice(at..at + 2, [Tok::AnyNamespace]);
            }
            // A prefix for the default namespace says what no prefix says, in a type selector
            // (an attribute's name takes no default namespace).
            Tok::Ident(prefix)
                if bar
                    && brackets == 0
                    && default.is_some()
                    && namespaces.uri(prefix) == default
                    && (at == 0 || !matches!(tokens[at - 1], Tok::Delim('|'))) =>
            {
                tokens.drain(at..at + 2);
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    selector_list(trim(&tokens), relative, &mut branches.into_iter())
}

/// The name an identifier's text gives once its escapes are read (`x\*` is `x*`).
pub(super) fn unescape_ident(text: &str) -> Option<String> {
    match Lexer::tokens(text).as_slice() {
        [Tok::Ident(name)] => Some(name.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selectors_are_written_as_cssom_writes_them() {
        let cases = [
            ("a>b", "a > b"),
            ("a   b+c~d", "a b + c ~ d"),
            ("*.x", ".x"),
            ("*", "*"),
            ("[att=val]", "[att=\"val\"]"),
            ("[ att ~= 'v w' i ]", "[att~=\"v w\" i]"),
            ("[*|att]", "[*|att]"),
            ("[|att]", "[att]"),
            (":NTH-CHILD(odd)", ":nth-child(2n+1)"),
            (":nth-child(+5)", ":nth-child(5)"),
            (":nth-last-of-type(-n + 3)", ":nth-last-of-type(-n+3)"),
            (":nth-child(2n of .a,.b)", ":nth-child(2n of .a, .b)"),
            ("p:before", "p::before"),
            (":not(#a,.b)", ":not(#a, .b)"),
            (":has(> img)", ":has(> img)"),
            (".\\31 a", ".\\31 a"),
            ("#\\-", "#\\-"),
            (":lang(\"en\", fr)", ":lang(\"en\", fr)"),
            ("a /* c */ b", "a b"),
            // What `:is()` forgives is no selector, and stays as it was written.
            (":is(a || b, #d)", ":is(a || b, #d)"),
            (":is(3, .a)", ":is(3, .a)"),
            (":where(a>b, x(y [z]) | 2)", ":where(a > b, x(y [z]) | 2)"),
            (":host(:is(.a,.b+.c,.d))", ":host(:is(.a, .b+.c, .d))"),
            (":has(:is(:has(.a+.b)))", ":has(:is(:has(.a+.b)))"),
            ("::part(foo):where([a='x'])", "::part(foo):where([a='x'])"),
            (
                ":is(::before:HOVER  , [a='x'])",
                ":is(::before:HOVER, [a=\"x\"])",
            ),
            (
                ":is(:is(.a):bad, .b>.c, :is(.d+.e))",
                ":is(:is(.a):bad, .b > .c, :is(.d + .e))",
            ),
        ];
        for (text, want) in cases {
            let none = crate::cssom::parse::Namespaces::default();
            let mut branches = Vec::new();
            crate::css::SelectorList::parse_recording(text, Some(&mut branches)).unwrap();
            assert_eq!(
                serialize_selectors(text, false, &none, branches),
                want,
                "{text}"
            );
        }
    }
}
