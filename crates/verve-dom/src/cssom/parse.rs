//! Sheet text read into CSSOM rules, as CSS Syntax reads it (§ 5.4, "consume a stylesheet's
//! contents", "consume a block's contents"): each rule's prelude and block found with strings,
//! escapes and nested blocks kept whole, then the rule checked — a selector that is no selector,
//! an at-rule this engine does not know or one where it may not stand is dropped, as the
//! cascade drops it.

use super::media_text::parse_media_list;
use super::{Body, Cssom, Decl, Id, Refusal};

mod declarations;
mod font_face;
mod preludes;
use declarations::{
    COUNTER_STYLE, PROPERTY, declarations_with, descriptor, feature_values_rule, page_declaration,
    parse_declarations, put, valid_declaration,
};
pub(crate) use declarations::{checker, declarations_checked, family_names, split_declarations};
use font_face::palette_descriptor;
pub(crate) use font_face::{FontSource, font_face_descriptor, font_sources, unicode_ranges};
pub(crate) use preludes::ImportPrelude;
use preludes::{
    balanced, collapse_space, ident_name, import_rule, layer_name, namespace_rule, scope_rule,
    split_commas, supports_condition, unquote,
};
pub(super) use preludes::{keyframe_keys, page_selector, style_selector};

/// The namespaces a sheet declares: its default one (`@namespace url(…)`) and its prefixes
/// (`@namespace svg url(…)`), which its selectors may use.
#[derive(Clone, Debug, Default)]
pub(crate) struct Namespaces {
    pub default: Option<String>,
    /// Each prefix and the namespace it names; a later one of a name wins.
    pub prefixes: Vec<(String, String)>,
}

impl Namespaces {
    /// Notes what a `@namespace` rule declares.
    pub(crate) fn declare(&mut self, prefix: &str, uri: &str) {
        if prefix.is_empty() {
            self.default = Some(uri.to_owned());
        } else {
            self.prefixes.retain(|(p, _)| p != prefix);
            self.prefixes.push((prefix.to_owned(), uri.to_owned()));
        }
    }

    pub(crate) fn uri(&self, prefix: &str) -> Option<&str> {
        self.prefixes
            .iter()
            .find(|(p, _)| p == prefix)
            .map(|(_, uri)| uri.as_str())
    }
}

/// Where a rule stands, which decides what it may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// In a sheet's rules.
    Top,
    /// In a conditional or layer rule of the sheet's (`@media { … }`).
    Group,
    /// In a style rule, or in a conditional rule in one: relative selectors, nested
    /// declarations.
    Nested,
    /// In a `@keyframes`: keyframes only.
    Keyframes,
}

/// A rule as read, before it is checked.
enum Raw {
    At {
        name: String,
        prelude: String,
        block: Option<String>,
    },
    Qualified {
        prelude: String,
        block: String,
    },
}

struct Reader {
    chars: Vec<char>,
    at: usize,
}

/// What [`Reader::component_text`] stopped at.
struct Read {
    text: String,
    /// The stop character met, not consumed; `None` at the end.
    stop: Option<char>,
    /// Whether a `{}` block stood in it at its top level.
    had_block: bool,
}

impl Reader {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            at: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn peek_at(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    fn done(&self) -> bool {
        self.at >= self.chars.len()
    }

    fn starts_with(&self, text: &str) -> bool {
        text.chars()
            .enumerate()
            .all(|(k, c)| self.peek_at(k) == Some(c))
    }

    fn skip_comment(&mut self) -> bool {
        if self.peek() != Some('/') || self.peek_at(1) != Some('*') {
            return false;
        }
        self.at += 2;
        loop {
            if self.done() || (self.peek() == Some('*') && self.peek_at(1) == Some('/')) {
                break;
            }
            self.at += 1;
        }
        self.at = (self.at + 2).min(self.chars.len());
        true
    }

    /// Skips white space and comments.
    fn skip_space(&mut self) {
        loop {
            while self.peek().is_some_and(char::is_whitespace) {
                self.at += 1;
            }
            if !self.skip_comment() {
                return;
            }
        }
    }

    /// Reads a string's text whole, quotes and escapes kept, the opening quote at the reader.
    fn string_into(&mut self, out: &mut String) {
        let Some(quote) = self.peek() else { return };
        out.push(quote);
        self.at += 1;
        while let Some(c) = self.peek() {
            self.at += 1;
            out.push(c);
            if c == '\\' {
                if let Some(next) = self.peek() {
                    out.push(next);
                    self.at += 1;
                }
            } else if c == quote || c == '\n' {
                if c == '\n' {
                    // A newline ends a string badly: what was read stands for nothing more.
                    out.pop();
                    out.push(quote);
                }
                return;
            }
        }
        out.push(quote);
    }

    /// Reads to a top-level character of `stops`, keeping what nests whole. A `}` at the top
    /// level ends the text when `nested` (it closes the block the text is in).
    fn component_text(&mut self, stops: &[char], nested: bool) -> Read {
        let mut text = String::new();
        let mut closers: Vec<char> = Vec::new();
        let mut had_block = false;
        while let Some(c) = self.peek() {
            if self.skip_comment() {
                let is_tok = |c: char| c.is_alphanumeric() || c == '-' || c == '_' || c == '\\';
                if text.chars().last().is_some_and(is_tok) && self.peek().is_some_and(is_tok) {
                    text.push(' ');
                }
                continue;
            }
            if closers.is_empty() && (stops.contains(&c) || (c == '}' && nested)) {
                return Read {
                    text,
                    stop: Some(c),
                    had_block,
                };
            }
            match c {
                '"' | '\'' => {
                    self.string_into(&mut text);
                    continue;
                }
                '\\' => {
                    text.push(c);
                    self.at += 1;
                    if let Some(next) = self.peek() {
                        text.push(next);
                        self.at += 1;
                    }
                    continue;
                }
                '{' => {
                    if closers.is_empty() {
                        had_block = true;
                    }
                    closers.push('}');
                }
                '(' => closers.push(')'),
                '[' => closers.push(']'),
                ')' | ']' | '}' if closers.last() == Some(&c) => {
                    closers.pop();
                }
                _ => {}
            }
            text.push(c);
            self.at += 1;
        }
        Read {
            text,
            stop: None,
            had_block,
        }
    }

    /// The inside of the `{}` block at the reader, which it reads past.
    fn block(&mut self) -> String {
        self.at += 1;
        let read = self.component_text(&['}'], false);
        if read.stop == Some('}') {
            self.at += 1;
        }
        read.text
    }

    fn ident(&mut self) -> Option<String> {
        let start = self.at;
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
                out.push(c);
                self.at += 1;
            } else if c == '\\' && self.peek_at(1).is_some_and(|n| n != '\n') {
                out.push(self.peek_at(1).unwrap_or_default());
                self.at += 2;
            } else {
                break;
            }
        }
        if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
            self.at = start;
            return None;
        }
        Some(out)
    }

    /// The next rule: `None` at the end, `Some(None)` for one read but no rule (a qualified
    /// rule without a block).
    fn next_rule(&mut self, nested: bool) -> Option<Option<Raw>> {
        self.skip_space();
        let c = self.peek()?;
        if c == '@' {
            self.at += 1;
            let name = self.ident().unwrap_or_default();
            let read = self.component_text(&[';', '{'], nested);
            let block = match read.stop {
                Some('{') => Some(self.block()),
                Some(';') => {
                    self.at += 1;
                    None
                }
                _ => None,
            };
            return Some(Some(Raw::At {
                name,
                prelude: read.text,
                block,
            }));
        }
        let stops: &[char] = if nested { &['{', ';'] } else { &['{'] };
        let read = self.component_text(stops, nested);
        match read.stop {
            Some('{') => Some(Some(Raw::Qualified {
                prelude: read.text,
                block: self.block(),
            })),
            Some(';') => {
                self.at += 1;
                Some(None)
            }
            Some(_) => {
                // A `}` closing the block around: nothing more is read here.
                if nested {
                    self.at += 1;
                }
                Some(None)
            }
            None => Some(None),
        }
    }

    /// A declaration at the reader: `None` when what is there is no declaration (and may be a
    /// rule), `Some(None)` for one that is but whose value its property does not take.
    fn declaration(
        &mut self,
        check: &dyn Fn(&str, &str) -> Option<String>,
    ) -> Option<Option<Decl>> {
        let name = self.ident()?;
        self.skip_space();
        if self.peek() != Some(':') {
            return None;
        }
        self.at += 1;
        let read = self.component_text(&[';'], true);
        let custom = name.starts_with("--");
        if read.had_block && !custom {
            return None;
        }
        let Some((value, important)) = crate::css::split_important(&read.text) else {
            return Some(None);
        };
        let name = if custom {
            name
        } else {
            name.to_ascii_lowercase()
        };
        Some(check(&name, value).map(|value| Decl {
            name,
            value,
            important,
        }))
    }
}

/// What a block of a style rule, or of a conditional rule, holds: its own declarations
/// (`own`: those before its first rule, for a style rule) and its rules. Declarations after a
/// rule, and any in a conditional rule nested in a style rule, are `CSSNestedDeclarations`;
/// in a conditional rule of the sheet's they are dropped.
fn block_contents(
    store: &mut Cssom,
    text: &str,
    own: bool,
    children: Place,
) -> (Vec<Decl>, Vec<Id>) {
    let mut reader = Reader::new(text);
    let mut decls = Vec::new();
    let mut rules = Vec::new();
    let mut pending: Vec<Decl> = Vec::new();
    let flush = |store: &mut Cssom, pending: &mut Vec<Decl>, rules: &mut Vec<Id>| {
        if pending.is_empty() {
            return;
        }
        let decls = std::mem::take(pending);
        if children == Place::Nested {
            rules.push(store.add(Body::NestedDeclarations { decls }));
        }
    };
    loop {
        reader.skip_space();
        match reader.peek() {
            None => break,
            Some(';') => {
                reader.at += 1;
                continue;
            }
            Some('@') => {
                if let Some(Some(raw)) = reader.next_rule(true) {
                    flush(store, &mut pending, &mut rules);
                    if let Some(id) = build(store, raw, children) {
                        rules.push(id);
                    }
                }
                continue;
            }
            _ => {}
        }
        let start = reader.at;
        match reader.declaration(&valid_declaration) {
            Some(Some(decl)) => {
                if own && rules.is_empty() {
                    put(&mut decls, decl);
                } else {
                    put(&mut pending, decl);
                }
            }
            Some(None) => {}
            None => {
                reader.at = start;
                if let Some(Some(raw)) = reader.next_rule(true) {
                    flush(store, &mut pending, &mut rules);
                    if let Some(id) = build(store, raw, children) {
                        rules.push(id);
                    }
                }
            }
        }
    }
    flush(store, &mut pending, &mut rules);
    (decls, rules)
}

/// Rules one after another (a `@keyframes` block).
fn rule_list(store: &mut Cssom, text: &str, place: Place) -> Vec<Id> {
    let mut reader = Reader::new(text);
    let mut out = Vec::new();
    while let Some(raw) = reader.next_rule(false) {
        if let Some(raw) = raw
            && let Some(id) = build(store, raw, place)
        {
            out.push(id);
        }
    }
    out
}

/// A sheet's text read into its rules (`constructed`: a `new CSSStyleSheet()`'s, which takes
/// no `@import`). `@import`s stand before all else but `@layer` statements, `@namespace`s
/// before all else but those: one out of place is dropped.
pub(super) fn parse_sheet(store: &mut Cssom, text: &str, constructed: bool) -> Vec<Id> {
    let mut reader = Reader::new(text);
    let mut out = Vec::new();
    store.namespaces = Namespaces::default();
    // 0: `@import` may come; 1: `@namespace` may; 2: neither.
    let mut stage = 0;
    loop {
        reader.skip_space();
        if reader.starts_with("<!--") {
            reader.at += 4;
            continue;
        }
        if reader.starts_with("-->") {
            reader.at += 3;
            continue;
        }
        let Some(raw) = reader.next_rule(false) else {
            break;
        };
        let Some(raw) = raw else { continue };
        let Some(id) = build(store, raw, Place::Top) else {
            continue;
        };
        let keep = match store.rules.get(&id).map(|r| &r.body) {
            Some(Body::Import { .. }) => stage == 0 && !constructed,
            Some(Body::LayerStatement { .. }) => true,
            Some(Body::Namespace { .. }) => {
                let keep = stage <= 1;
                stage = stage.max(1);
                keep
            }
            _ => {
                stage = 2;
                true
            }
        };
        if keep {
            if let Some(Body::Namespace { prefix, uri }) = store.rules.get(&id).map(|r| &r.body) {
                let (prefix, uri) = (prefix.clone(), uri.clone());
                store.namespaces.declare(&prefix, &uri);
            }
            out.push(id);
        } else {
            store.forget(id);
        }
    }
    out
}

/// One rule's text, for `insertRule`: anything but one rule is a `SyntaxError`. In a style
/// rule, declarations are one `CSSNestedDeclarations`.
pub(super) fn parse_rule(store: &mut Cssom, text: &str, place: Place) -> Result<Id, Refusal> {
    let mut reader = Reader::new(text);
    let raw = reader.next_rule(false);
    reader.skip_space();
    let rule = match raw {
        // `@import` and `@namespace` stand only in a sheet's own rules.
        Some(Some(Raw::At { name, .. }))
            if place != Place::Top
                && (name.eq_ignore_ascii_case("import")
                    || name.eq_ignore_ascii_case("namespace")) =>
        {
            return Err(Refusal::HierarchyRequest);
        }
        Some(Some(raw)) if reader.done() => build(store, raw, place),
        _ => None,
    };
    if let Some(rule) = rule {
        return Ok(rule);
    }
    if place == Place::Nested {
        let decls = parse_declarations(text);
        if !decls.is_empty() {
            return Ok(store.add(Body::NestedDeclarations { decls }));
        }
    }
    Err(Refusal::Syntax)
}

/// Checks a rule read, and puts it in the store when it is one that may stand at `place`.
#[allow(clippy::too_many_lines)]
fn build(store: &mut Cssom, raw: Raw, place: Place) -> Option<Id> {
    let children = if place == Place::Nested {
        Place::Nested
    } else {
        Place::Group
    };
    let body = match raw {
        Raw::Qualified { prelude, block } => {
            if place == Place::Keyframes {
                let keys = keyframe_keys(&prelude)?;
                let decls = declarations_with(&block, &valid_declaration, put)
                    .into_iter()
                    .filter(|d| !d.important)
                    .collect();
                Body::Keyframe { keys, decls }
            } else {
                let selector = style_selector(&prelude, place == Place::Nested, &store.namespaces)?;
                let (decls, rules) = block_contents(store, &block, true, Place::Nested);
                Body::Style {
                    selector,
                    decls,
                    rules,
                }
            }
        }
        Raw::At {
            name,
            prelude,
            block,
        } => {
            if place == Place::Keyframes {
                return None;
            }
            let name = name.to_ascii_lowercase();
            let conditional = matches!(
                name.as_str(),
                "media" | "supports" | "container" | "layer" | "scope" | "starting-style"
            );
            if place == Place::Nested && !conditional {
                return None;
            }
            match (name.as_str(), block) {
                ("media", Some(block)) => {
                    let media = parse_media_list(&prelude);
                    let (_, rules) = block_contents(store, &block, false, children);
                    Body::Media { media, rules }
                }
                ("supports", Some(block)) => {
                    let condition = supports_condition(&prelude)?;
                    let (_, rules) = block_contents(store, &block, false, children);
                    Body::Supports { condition, rules }
                }
                ("container", Some(block)) => {
                    let condition = collapse_space(&prelude);
                    if condition.is_empty() || !balanced(&condition) {
                        return None;
                    }
                    let (_, rules) = block_contents(store, &block, false, children);
                    Body::Container { condition, rules }
                }
                ("layer", Some(block)) => {
                    let name = if prelude.trim().is_empty() {
                        String::new()
                    } else {
                        layer_name(&prelude)?
                    };
                    let (_, rules) = block_contents(store, &block, false, children);
                    Body::LayerBlock { name, rules }
                }
                ("layer", None) => {
                    let names = split_commas(&prelude)
                        .into_iter()
                        .map(layer_name)
                        .collect::<Option<Vec<_>>>()?;
                    Body::LayerStatement { names }
                }
                ("scope", Some(block)) => scope_rule(store, &prelude, &block, children)?,
                ("starting-style", Some(block)) => {
                    if !prelude.trim().is_empty() {
                        return None;
                    }
                    let (_, rules) = block_contents(store, &block, false, children);
                    Body::StartingStyle { rules }
                }
                ("font-feature-values", Some(block)) if place != Place::Keyframes => {
                    feature_values_rule(&prelude, &block)?
                }
                ("font-face", Some(block)) if prelude.trim().is_empty() => Body::FontFace {
                    decls: declarations_with(&block, &font_face_descriptor, put),
                },
                ("page", Some(block)) => Body::Page {
                    selector: page_selector(&prelude)?,
                    decls: declarations_with(&block, &page_declaration, put),
                },
                ("keyframes" | "-webkit-keyframes", Some(block)) => {
                    let prelude = prelude.trim();
                    let name = match unquote(prelude) {
                        Some(name) => name,
                        None => {
                            let name = ident_name(prelude)?;
                            if matches!(
                                name.to_ascii_lowercase().as_str(),
                                "none" | "initial" | "inherit" | "unset" | "default"
                            ) {
                                return None;
                            }
                            name
                        }
                    };
                    let rules = rule_list(store, &block, Place::Keyframes);
                    Body::Keyframes { name, rules }
                }
                ("counter-style", Some(block)) => {
                    let name = ident_name(&prelude)?;
                    if matches!(
                        name.to_ascii_lowercase().as_str(),
                        "none"
                            | "decimal"
                            | "disc"
                            | "square"
                            | "circle"
                            | "inherit"
                            | "initial"
                            | "unset"
                            | "default"
                    ) {
                        return None;
                    }
                    Body::CounterStyle {
                        name,
                        decls: declarations_with(&block, &descriptor(COUNTER_STYLE), put),
                    }
                }
                ("property", Some(block)) => {
                    let name =
                        ident_name(&prelude).filter(|n| n.starts_with("--") && n.len() > 2)?;
                    let decls = declarations_with(&block, &descriptor(PROPERTY), put);
                    let has = |key: &str| decls.iter().any(|d| d.name == key);
                    if !has("syntax") || !has("inherits") {
                        return None;
                    }
                    Body::Property { name, decls }
                }
                ("font-palette-values", Some(block)) => Body::FontPaletteValues {
                    name: ident_name(&prelude).filter(|n| n.starts_with("--"))?,
                    decls: declarations_with(&block, &palette_descriptor, put),
                },
                ("import", None) if place == Place::Top => import_rule(&prelude)?,
                ("namespace", None) if place == Place::Top => namespace_rule(&prelude)?,
                _ => return None,
            }
        }
    };
    Some(store.add(body))
}
