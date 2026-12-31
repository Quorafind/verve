//! Selectors read from their text: a recursive-descent reader of selector lists, complex
//! and compound selectors, attribute selectors and pseudo-classes.

use super::{
    AttrCase, AttrNs, AttrOp, AttrSelector, Combinator, Compound, Pseudo, Selector, SelectorError,
    SelectorList,
};
use crate::css::pseudo::PseudoElement;
use crate::css::scope::Reach;

/// `:nth-child(an+b)` and its kin, without an `of` list.
fn structural(a: i32, b: i32, last: bool, of_type: bool) -> Pseudo {
    Pseudo::Nth {
        a,
        b,
        last,
        of_type,
        of: None,
    }
}

/// `:only-child` (or, with `of_type`, `:only-of-type`): the first and the last.
fn only(of_type: bool) -> Pseudo {
    Pseudo::Is(SelectorList(vec![Selector {
        parts: vec![(
            Compound {
                pseudo: vec![
                    structural(0, 1, false, of_type),
                    structural(0, 1, true, of_type),
                ],
                ..Compound::default()
            },
            Combinator::None,
        )],
        relative: None,
    }]))
}

/// A recursive-descent reader of selectors, character by character.
pub(in crate::css) struct Parser<'a> {
    chars: Vec<char>,
    pub(in crate::css) at: usize,
    text: &'a str,
    depth: usize,
    pub(super) strict: bool,
    pub(super) branches: Option<&'a mut Vec<bool>>,
    in_has: bool,
    argument: Argument,
}

#[derive(Clone, Copy, PartialEq)]
enum Argument {
    Complex,
    Compound,
    State,
}

impl<'a> Parser<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        Self {
            chars: text.chars().collect(),
            at: 0,
            text,
            depth: 0,
            strict: false,
            branches: None,
            in_has: false,
            argument: Argument::Complex,
        }
    }

    pub(in crate::css) fn error(&self) -> SelectorError {
        SelectorError(format!("'{}' is not a valid selector", self.text))
    }

    pub(in crate::css) fn compound_argument(&mut self) -> Result<Selector, SelectorError> {
        if self.depth >= 64 {
            return Err(self.error());
        }
        self.depth += 1;
        let outer = std::mem::replace(&mut self.argument, Argument::Compound);
        let selector = self.complex(false)?;
        self.argument = outer;
        self.depth -= 1;
        Ok(selector)
    }

    pub(in crate::css) fn part_name(&mut self) -> Result<String, SelectorError> {
        let first = if self.peek() == Some('-') {
            self.peek_at(1)
        } else {
            self.peek()
        };
        if !first.is_some_and(|ch| {
            ch.is_ascii_alphabetic() || matches!(ch, '-' | '_' | '\\') || !ch.is_ascii()
        }) {
            return Err(self.error());
        }
        self.ident().ok_or_else(|| self.error())
    }

    pub(super) fn done(&self) -> bool {
        self.at >= self.chars.len()
    }

    pub(in crate::css) fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn peek_at(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    pub(in crate::css) fn skip_space(&mut self) -> bool {
        let start = self.at;
        loop {
            while self.peek().is_some_and(char::is_whitespace) {
                self.at += 1;
            }
            // Comments count as space.
            if self.peek() != Some('/') || self.peek_at(1) != Some('*') {
                break;
            }
            self.at += 2;
            while !self.done() && (self.peek() != Some('*') || self.peek_at(1) != Some('/')) {
                self.at += 1;
            }
            self.at = (self.at + 2).min(self.chars.len());
        }
        self.at > start
    }

    pub(in crate::css) fn list(&mut self, relative: bool) -> Result<SelectorList, SelectorError> {
        if self.depth >= 64 {
            return Err(self.error());
        }
        self.depth += 1;
        let mut out = Vec::new();
        loop {
            self.skip_space();
            out.push(self.complex(relative)?);
            self.skip_space();
            if self.peek() == Some(',') {
                self.at += 1;
                continue;
            }
            break;
        }
        self.depth -= 1;
        Ok(SelectorList(out))
    }

    /// Forgiving selector list for `:is()` / `:where()` (Selectors Level 4 §5.2): invalid
    /// individual complex selectors are dropped instead of invalidating the whole list.
    fn forgiving_list(&mut self) -> Result<SelectorList, SelectorError> {
        if self.depth >= 64 {
            return Err(self.error());
        }
        let pieces = self.selector_pieces();

        let mut out = Vec::new();
        for piece in pieces {
            let trimmed = piece.trim();
            let mut sub = Parser::new(trimmed);
            sub.depth = self.depth + 1;
            sub.argument = self.argument;
            sub.in_has = self.in_has;
            sub.strict = self.strict;
            // CSSOM 按先序读回分支，失效的外层分支整段保留，不再展开其内部。
            let branch = self.branches.as_deref_mut().map(|branches| {
                branches.push(true);
                branches.len() - 1
            });
            sub.branches = self.branches.as_deref_mut();
            if let Ok(sel) = sub.complex(false) {
                sub.skip_space();
                if sub.done() && !sel.subject().is_pseudo_element() {
                    out.push(sel);
                    continue;
                }
            }
            if self.strict {
                return Err(self.error());
            }
            if let (Some(branches), Some(index)) = (&mut self.branches, branch) {
                branches.truncate(index + 1);
                branches[index] = false;
            }
        }
        Ok(SelectorList(out))
    }

    fn selector_pieces(&mut self) -> Vec<String> {
        let mut pieces = Vec::new();
        let mut current = String::new();
        let mut paren = 0usize;
        let mut bracket = 0usize;
        let mut quote: Option<char> = None;
        while let Some(c) = self.peek() {
            if let Some(q) = quote {
                current.push(c);
                self.at += 1;
                if c == '\\' {
                    if let Some(escaped) = self.peek() {
                        current.push(escaped);
                        self.at += 1;
                    }
                } else if c == q {
                    quote = None;
                }
                continue;
            }
            if c == '/' && self.peek_at(1) == Some('*') {
                self.skip_space();
                current.push(' ');
                continue;
            }
            if c == ')' && paren == 0 && bracket == 0 {
                break;
            }
            match c {
                '"' | '\'' => quote = Some(c),
                '\\' => {
                    current.push(c);
                    self.at += 1;
                    if let Some(escaped) = self.peek() {
                        current.push(escaped);
                        self.at += 1;
                    }
                    continue;
                }
                '(' => paren += 1,
                ')' => paren = paren.saturating_sub(1),
                '[' => bracket += 1,
                ']' => bracket = bracket.saturating_sub(1),
                ',' if paren == 0 && bracket == 0 => {
                    pieces.push(std::mem::take(&mut current));
                    self.at += 1;
                    continue;
                }
                _ => {}
            }
            current.push(c);
            self.at += 1;
        }
        pieces.push(current);
        pieces
    }

    fn combinator(&mut self) -> Option<Combinator> {
        match self.peek() {
            Some('>') => {
                self.at += 1;
                Some(Combinator::Child)
            }
            Some('+') => {
                self.at += 1;
                Some(Combinator::Next)
            }
            Some('~') if self.peek_at(1) != Some('=') => {
                self.at += 1;
                Some(Combinator::Subsequent)
            }
            _ => None,
        }
    }

    pub(in crate::css) fn complex(&mut self, relative: bool) -> Result<Selector, SelectorError> {
        let mut left_to_right: Vec<(Compound, Combinator)> = Vec::new();
        let mut leading = None;
        if relative {
            self.skip_space();
            leading = self.combinator();
        }
        let mut pending = Combinator::None;
        loop {
            self.skip_space();
            let compound = self.compound()?;
            if (relative || self.argument != Argument::Complex) && compound.is_pseudo_element() {
                return Err(self.error());
            }
            left_to_right.push((compound, pending));
            let spaced = self.skip_space();
            match self.peek() {
                None | Some(',') | Some(')') => break,
                _ => {}
            }
            if self.argument != Argument::Complex {
                return Err(self.error());
            }
            pending = match self.combinator() {
                Some(c) => c,
                None if spaced => Combinator::Descendant,
                None => return Err(self.error()),
            };
        }
        // A pseudo-element ends a selector: `p::before span` is no selector.
        if left_to_right[..left_to_right.len() - 1]
            .iter()
            .any(|(compound, _)| compound.is_pseudo_element())
        {
            return Err(self.error());
        }
        // Right to left: each part carries how the part to its left is reached from it.
        let len = left_to_right.len();
        let parts = (0..len)
            .map(|k| {
                let (compound, _) = &left_to_right[len - 1 - k];
                let hop = if k + 1 < len {
                    left_to_right[len - 1 - k].1
                } else {
                    Combinator::None
                };
                (compound.clone(), hop)
            })
            .collect();
        Ok(Selector {
            parts,
            relative: leading.or(relative.then_some(Combinator::Descendant)),
        })
    }

    /// The pseudo-element of CSS 2 that follows a single colon — `:before`, `:after`,
    /// `:first-line`, `:first-letter` — and is read as the two-colon one.
    fn legacy_pseudo_element(&mut self) -> Option<PseudoElement> {
        let start = self.at;
        let name = self.ident()?.to_ascii_lowercase();
        let part = match name.as_str() {
            "before" | "after" | "first-line" | "first-letter" => PseudoElement::from_name(&name),
            _ => None,
        };
        if part.is_none() {
            self.at = start;
        }
        part
    }

    /// Whether what is left of the text starts with `prefix`.
    fn rest_starts(&self, prefix: &str) -> bool {
        prefix
            .chars()
            .enumerate()
            .all(|(k, c)| self.chars.get(self.at + k) == Some(&c))
    }

    pub(in crate::css) fn ident(&mut self) -> Option<String> {
        let mut out = String::new();
        // A leading `-` (or `--`) is part of an identifier.
        while let Some(c) = self.peek() {
            if c == '\\' {
                self.at += 1;
                out.extend(self.escaped());
            } else if c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
                out.push(c);
                self.at += 1;
            } else {
                break;
            }
        }
        (!out.is_empty()).then_some(out)
    }

    /// What follows a backslash in an identifier, the `\` read already: up to six hex digits (and
    /// the space after them) make a code point, anything else stands for itself.
    fn escaped(&mut self) -> Option<char> {
        let mut hex = String::new();
        while hex.len() < 6 && self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
            hex.push(self.peek().expect("peeked"));
            self.at += 1;
        }
        if hex.is_empty() {
            let c = self.peek()?;
            self.at += 1;
            return Some(c);
        }
        if self.peek().is_some_and(char::is_whitespace) {
            self.at += 1;
        }
        Some(
            u32::from_str_radix(&hex, 16)
                .ok()
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}'),
        )
    }

    fn string_or_ident(&mut self) -> Result<String, SelectorError> {
        match self.peek() {
            Some(q @ ('"' | '\'')) => {
                self.at += 1;
                let mut out = String::new();
                while let Some(c) = self.peek() {
                    self.at += 1;
                    if c == q {
                        return Ok(out);
                    }
                    if c == '\\' {
                        if let Some(next) = self.peek() {
                            out.push(next);
                            self.at += 1;
                        }
                        continue;
                    }
                    out.push(c);
                }
                Err(self.error())
            }
            _ => self.ident().ok_or_else(|| self.error()),
        }
    }

    fn compound(&mut self) -> Result<Compound, SelectorError> {
        let mut out = Compound::default();
        let start = self.at;
        if self.argument == Argument::State && self.peek() != Some(':') {
            return Err(self.error());
        }
        let mut exposed = Reach::Own;
        self.type_selector(&mut out)?;
        loop {
            // Nothing but pseudo-classes may follow a pseudo-element: `p::before.foo` and
            // `p::before::after` are no selectors.
            let ended = out.element.is_some() || out.foreign;
            if (ended || exposed != Reach::Own || self.argument == Argument::State)
                && matches!(self.peek(), Some('#' | '.' | '['))
                || ended && self.rest_starts("::")
            {
                return Err(self.error());
            }
            match self.peek() {
                Some('#') => {
                    self.at += 1;
                    out.id = Some(self.ident().ok_or_else(|| self.error())?);
                }
                Some('.') => {
                    self.at += 1;
                    out.classes.push(self.ident().ok_or_else(|| self.error())?);
                }
                Some('[') => {
                    self.at += 1;
                    out.attrs.push(self.attribute()?);
                }
                Some(':') => {
                    self.at += 1;
                    if self.peek() == Some(':') {
                        self.at += 1;
                        let before = out.pseudo.len();
                        self.pseudo_element(&mut out)?;
                        if out.pseudo.len() != before {
                            if exposed != Reach::Own {
                                return Err(self.error());
                            }
                            exposed = Reach::of(&out.pseudo[before..]);
                        }
                    } else if let Some(part) = self.legacy_pseudo_element() {
                        out.element = Some(part);
                    } else {
                        let outer = self.argument;
                        if exposed == Reach::Slotted {
                            return Err(self.error());
                        }
                        if exposed == Reach::Part {
                            self.argument = Argument::State;
                        }
                        let pseudo = self.pseudo()?;
                        self.argument = outer;
                        out.pseudo.push(pseudo);
                    }
                }
                _ => break,
            }
        }
        if self.at == start {
            return Err(self.error());
        }
        out.reach = Reach::of(&out.pseudo);
        Ok(out)
    }

    fn type_selector(&mut self, out: &mut Compound) -> Result<(), SelectorError> {
        if self.peek() == Some('*') {
            self.at += 1;
            if self.peek() == Some('|') {
                self.at += 1;
                if self.peek() == Some('*') {
                    self.at += 1;
                } else {
                    out.tag = Some(
                        self.ident()
                            .ok_or_else(|| self.error())?
                            .to_ascii_lowercase(),
                    );
                }
            }
        } else if self.peek() == Some('|') && self.peek_at(1) != Some('|') {
            self.at += 1;
            if self.peek() == Some('*') {
                self.at += 1;
            } else {
                out.tag = Some(
                    self.ident()
                        .ok_or_else(|| self.error())?
                        .to_ascii_lowercase(),
                );
            }
        } else if self
            .peek()
            .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '\\' || !c.is_ascii())
        {
            out.tag = Some(
                self.ident()
                    .ok_or_else(|| self.error())?
                    .to_ascii_lowercase(),
            );
        }
        Ok(())
    }

    fn attribute(&mut self) -> Result<AttrSelector, SelectorError> {
        self.skip_space();
        let (ns, name) = if self.peek() == Some('*') && self.peek_at(1) == Some('|') {
            self.at += 2;
            (AttrNs::Any, self.ident().ok_or_else(|| self.error())?)
        } else if self.peek() == Some('|') && self.peek_at(1) != Some('|') {
            self.at += 1;
            (AttrNs::None, self.ident().ok_or_else(|| self.error())?)
        } else {
            let ident = self.ident().ok_or_else(|| self.error())?;
            if self.peek() == Some('|') && self.peek_at(1) != Some('=') {
                self.at += 1;
                (
                    AttrNs::Prefix(ident),
                    self.ident().ok_or_else(|| self.error())?,
                )
            } else {
                (AttrNs::None, ident)
            }
        };
        self.skip_space();
        let op = match (self.peek(), self.peek_at(1)) {
            (Some(']'), _) => {
                self.at += 1;
                return Ok(AttrSelector {
                    ns,
                    name,
                    test: None,
                });
            }
            (Some('='), _) => {
                self.at += 1;
                AttrOp::Equals
            }
            (Some(c), Some('=')) => {
                self.at += 2;
                match c {
                    '~' => AttrOp::Includes,
                    '|' => AttrOp::DashMatch,
                    '^' => AttrOp::Prefix,
                    '$' => AttrOp::Suffix,
                    '*' => AttrOp::Substring,
                    _ => return Err(self.error()),
                }
            }
            _ => return Err(self.error()),
        };
        self.skip_space();
        let value = self.string_or_ident()?;
        self.skip_space();
        let mut case = AttrCase::Default;
        if self.peek() != Some(']') {
            let flag = self.ident().ok_or_else(|| self.error())?;
            case = match flag.as_str() {
                "i" | "I" => AttrCase::Insensitive,
                "s" | "S" => AttrCase::Sensitive,
                _ => return Err(self.error()),
            };
            self.skip_space();
        }
        if self.peek() != Some(']') {
            return Err(self.error());
        }
        self.at += 1;
        Ok(AttrSelector {
            ns,
            name,
            test: Some((op, value, case)),
        })
    }

    pub(in crate::css) fn skip_arguments(&mut self) -> Result<(), SelectorError> {
        let mut depth = 0;
        while let Some(c) = self.peek() {
            self.at += 1;
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        Err(self.error())
    }

    pub(in crate::css) fn close(&mut self) -> Result<(), SelectorError> {
        self.skip_space();
        if self.peek() != Some(')') {
            return Err(self.error());
        }
        self.at += 1;
        Ok(())
    }

    fn pseudo(&mut self) -> Result<Pseudo, SelectorError> {
        let name = self
            .ident()
            .ok_or_else(|| self.error())?
            .to_ascii_lowercase();
        if self.peek() == Some('(') {
            self.at += 1;
            self.skip_space();
            return self.functional_pseudo(&name);
        }
        self.plain_pseudo(&name)
    }

    fn real_list(&mut self) -> Result<SelectorList, SelectorError> {
        let list = self.list(false)?;
        if list.0.iter().any(|item| item.subject().is_pseudo_element()) {
            return Err(self.error());
        }
        Ok(list)
    }

    /// A pseudo-class with arguments, after its `(`: `:not(…)`, `:nth-child(2n+1)`, `:lang(en)`.
    fn functional_pseudo(&mut self, name: &str) -> Result<Pseudo, SelectorError> {
        let pseudo = match name {
            "not" => Pseudo::Not(self.real_list()?),
            "is" | "matches" | "-webkit-any" | "any" => Pseudo::Is(self.forgiving_list()?),
            "where" => Pseudo::Where(self.forgiving_list()?),
            "has" => {
                if self.in_has || self.argument == Argument::State {
                    return Err(self.error());
                }
                self.in_has = true;
                let outer = std::mem::replace(&mut self.argument, Argument::Complex);
                let list = self.list(true)?;
                self.argument = outer;
                self.in_has = false;
                Pseudo::Has(list)
            }
            "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
                self.nth_pseudo(name)?
            }
            "lang" => {
                let mut ranges = vec![self.string_or_ident()?];
                self.skip_space();
                while self.peek() == Some(',') {
                    self.at += 1;
                    self.skip_space();
                    ranges.push(self.string_or_ident()?);
                    self.skip_space();
                }
                Pseudo::Lang(ranges)
            }
            "dir" => Pseudo::Dir(
                self.ident()
                    .ok_or_else(|| self.error())?
                    .to_ascii_lowercase(),
            ),
            "host" | "host-context" => self.host_pseudo(name)?,
            "heading" => Pseudo::Heading(self.integers()?),
            "state" => {
                self.at -= 1;
                self.skip_arguments()?;
                return Ok(Pseudo::Never);
            }
            _ => return Err(self.error()),
        };
        self.close()?;
        Ok(pseudo)
    }

    /// One or more integers between commas: `:heading(1, 2)`'s argument, after the `(`.
    fn integers(&mut self) -> Result<Vec<i32>, SelectorError> {
        let mut out = Vec::new();
        loop {
            self.skip_space();
            let start = self.at;
            if matches!(self.peek(), Some('+' | '-')) {
                self.at += 1;
            }
            while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.at += 1;
            }
            let text: String = self.chars[start..self.at].iter().collect();
            out.push(text.parse().map_err(|_| self.error())?);
            self.skip_space();
            if self.peek() != Some(',') {
                return Ok(out);
            }
            self.at += 1;
        }
    }

    /// `:nth-child(an+b of S)` and its kin, after the `(`.
    fn nth_pseudo(&mut self, name: &str) -> Result<Pseudo, SelectorError> {
        let (a, b) = self.an_plus_b()?;
        self.skip_space();
        let of = if !name.ends_with("of-type") && self.peek().is_some_and(|c| c == 'o' || c == 'O')
        {
            let word = self.ident().ok_or_else(|| self.error())?;
            if !word.eq_ignore_ascii_case("of") {
                return Err(self.error());
            }
            Some(self.real_list()?)
        } else {
            None
        };
        Ok(Pseudo::Nth {
            a,
            b,
            last: name.contains("last"),
            of_type: name.ends_with("of-type"),
            of,
        })
    }

    /// A pseudo-class with no arguments.
    fn plain_pseudo(&mut self, name: &str) -> Result<Pseudo, SelectorError> {
        Ok(match name {
            "hover" => Pseudo::Hover,
            "active" => Pseudo::Active,
            "focus" => Pseudo::Focus,
            "focus-visible" => Pseudo::FocusVisible,
            "focus-within" => Pseudo::FocusWithin,
            "checked" => Pseudo::Checked,
            "disabled" => Pseudo::Disabled,
            "enabled" => Pseudo::Enabled,
            "required" => Pseudo::Required,
            "optional" => Pseudo::Optional,
            "read-only" => Pseudo::ReadOnly,
            "read-write" => Pseudo::ReadWrite,
            "placeholder-shown" => Pseudo::PlaceholderShown,
            "empty" => Pseudo::Empty,
            "root" => Pseudo::Root,
            "host" => Pseudo::Host(None),
            "scope" => Pseudo::Scope,
            "target" => Pseudo::Target,
            "modal" => Pseudo::Modal,
            "fullscreen" | "-webkit-full-screen" | "-moz-full-screen" | "-ms-fullscreen" => {
                Pseudo::Fullscreen
            }
            "link" | "any-link" => Pseudo::Link,
            "defined" => Pseudo::Defined,
            "heading" => Pseudo::Heading(Vec::new()),
            "first-child" => structural(0, 1, false, false),
            "last-child" => structural(0, 1, true, false),
            "first-of-type" => structural(0, 1, false, true),
            "last-of-type" => structural(0, 1, true, true),
            "only-child" => only(false),
            "only-of-type" => only(true),
            "popover-open" => Pseudo::PopoverOpen,
            "visited" | "target-within" | "autofill" | "-webkit-autofill" | "playing"
            | "paused" | "picture-in-picture" | "local-link" => Pseudo::Never,
            "indeterminate" => Pseudo::Indeterminate,
            "open" => Pseudo::Open,
            "invalid" | "user-invalid" => Pseudo::Invalid,
            "valid" | "user-valid" => Pseudo::Valid,
            "in-range" => Pseudo::InRange,
            "out-of-range" => Pseudo::OutOfRange,
            "default" => Pseudo::Default,
            other
                if other.starts_with("-webkit-")
                    || other.starts_with("-moz-")
                    || other.starts_with("-ms-") =>
            {
                Pseudo::Never
            }
            _ => return Err(self.error()),
        })
    }

    /// `2n+1`, `odd`, `-n + 3`, `5`.
    fn an_plus_b(&mut self) -> Result<(i32, i32), SelectorError> {
        let mut text = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '+' || c == '-' || c.is_whitespace() {
                // `of` begins the selector list.
                if (c == 'o' || c == 'O') && !text.trim().is_empty() {
                    break;
                }
                text.push(c);
                self.at += 1;
            } else {
                break;
            }
        }
        an_plus_b(&text).ok_or_else(|| self.error())
    }
}

/// `text` as the step and offset of an `An+B` (CSS Syntax 3 §6.2). White space may stand only
/// around the sign between the two: `2 n` and `+ 2n` are none.
fn an_plus_b(text: &str) -> Option<(i32, i32)> {
    let text = text.trim().to_ascii_lowercase();
    let integer = |text: &str| {
        let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
        let is_one = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
        // One too large to keep is as far as an index can be from any element's.
        let bound = if text.starts_with('-') {
            -i32::MAX
        } else {
            i32::MAX
        };
        is_one.then(|| text.parse().unwrap_or(bound))
    };
    match text.as_str() {
        "odd" => return Some((2, 1)),
        "even" => return Some((2, 0)),
        _ => {}
    }
    let Some((step, offset)) = text.split_once('n') else {
        return Some((0, integer(&text)?));
    };
    let step = match step {
        "" | "+" => 1,
        "-" => -1,
        step => integer(step)?,
    };
    let offset = offset.trim_start();
    if offset.is_empty() {
        return Some((step, 0));
    }
    let digits = offset.strip_prefix(['+', '-'])?.trim_start();
    if digits.starts_with(['+', '-']) {
        return None;
    }
    Some((step, integer(&format!("{}{digits}", &offset[..1]))?))
}
