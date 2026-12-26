//! The CSS Object Model's view of style sheets: each sheet a script asks for read into rules
//! (CSSOM § 6), which scripts walk, change and add to. A sheet a script changed is what the
//! cascade reads in place of the text it came from: its rules written out again
//! ([`Cssom::effective_text`]), so the `<style>` element's text stays as the page wrote it.
//!
//! Rules live in one store by number: a rule list (`cssRules`) is the numbers of a sheet's or
//! a rule's children, so a rule keeps its number, and with it its script object, wherever its
//! list changes around it.

mod media_text;
mod parse;
mod selector_text;
pub(crate) mod shorthand;
mod write;

use std::collections::{HashMap, HashSet};

use crate::dom::NodeId;

pub(crate) use media_text::{media_text, parse_media_list, parse_medium};
pub(crate) use parse::{
    FontSource, ImportPrelude, font_face_descriptor, font_sources, split_declarations,
    unicode_ranges,
};
pub(crate) use write::declarations_text;

/// A sheet's or a rule's number in the store.
pub(crate) type Id = u32;

/// One declaration of a block: `color: red !important`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Decl {
    pub name: String,
    /// The value as written, trimmed, its `!important` taken off.
    pub value: String,
    pub important: bool,
}

/// What a rule is, and what it holds.
#[derive(Clone, Debug)]
pub(crate) enum Body {
    /// `a > b { color: red; & c { … } }`: the selector as `selectorText` writes it.
    Style {
        selector: String,
        decls: Vec<Decl>,
        rules: Vec<Id>,
    },
    Import {
        href: String,
        /// The request modifiers in its `url()` (`cross-origin(anonymous)`), in the order
        /// CSS writes them.
        modifiers: Vec<String>,
        /// `layer` (`Some("")`) or `layer(name)`.
        layer: Option<String>,
        supports: Option<String>,
        scope: Option<String>,
        media: Vec<String>,
    },
    Namespace {
        prefix: String,
        uri: String,
    },
    Media {
        media: Vec<String>,
        rules: Vec<Id>,
    },
    Supports {
        condition: String,
        rules: Vec<Id>,
    },
    Container {
        condition: String,
        rules: Vec<Id>,
    },
    LayerBlock {
        name: String,
        rules: Vec<Id>,
    },
    LayerStatement {
        names: Vec<String>,
    },
    Scope {
        start: Option<String>,
        end: Option<String>,
        rules: Vec<Id>,
    },
    StartingStyle {
        rules: Vec<Id>,
    },
    FontFace {
        decls: Vec<Decl>,
    },
    Page {
        selector: String,
        decls: Vec<Decl>,
    },
    Keyframes {
        name: String,
        rules: Vec<Id>,
    },
    /// One keyframe: its keys as `keyText` writes them (`0%`, `100%`).
    Keyframe {
        keys: Vec<String>,
        decls: Vec<Decl>,
    },
    CounterStyle {
        name: String,
        decls: Vec<Decl>,
    },
    Property {
        name: String,
        decls: Vec<Decl>,
    },
    FontPaletteValues {
        name: String,
        decls: Vec<Decl>,
    },
    /// Declarations after a nested rule in a style rule (`a { & b {} color: red }`).
    NestedDeclarations {
        decls: Vec<Decl>,
    },
    /// `@font-feature-values`: the families it names, its `font-display`, and the names each
    /// kind of feature block gives numbers to, by the kinds' place in [`FEATURE_KINDS`].
    FontFeatureValues {
        families: Vec<String>,
        font_display: Option<String>,
        values: Vec<FeatureValues>,
    },
}

impl Body {
    /// The rules it holds, for one that holds rules.
    pub(crate) fn rules(&self) -> Option<&Vec<Id>> {
        match self {
            Body::Style { rules, .. }
            | Body::Media { rules, .. }
            | Body::Supports { rules, .. }
            | Body::Container { rules, .. }
            | Body::LayerBlock { rules, .. }
            | Body::Scope { rules, .. }
            | Body::StartingStyle { rules }
            | Body::Keyframes { rules, .. } => Some(rules),
            _ => None,
        }
    }

    fn rules_mut(&mut self) -> Option<&mut Vec<Id>> {
        match self {
            Body::Style { rules, .. }
            | Body::Media { rules, .. }
            | Body::Supports { rules, .. }
            | Body::Container { rules, .. }
            | Body::LayerBlock { rules, .. }
            | Body::Scope { rules, .. }
            | Body::StartingStyle { rules }
            | Body::Keyframes { rules, .. } => Some(rules),
            _ => None,
        }
    }

    /// Its declarations, for one that has a block of them.
    pub(crate) fn decls(&self) -> Option<&Vec<Decl>> {
        match self {
            Body::Style { decls, .. }
            | Body::FontFace { decls }
            | Body::Page { decls, .. }
            | Body::Keyframe { decls, .. }
            | Body::CounterStyle { decls, .. }
            | Body::Property { decls, .. }
            | Body::FontPaletteValues { decls, .. }
            | Body::NestedDeclarations { decls } => Some(decls),
            _ => None,
        }
    }

    fn decls_mut(&mut self) -> Option<&mut Vec<Decl>> {
        match self {
            Body::Style { decls, .. }
            | Body::FontFace { decls }
            | Body::Page { decls, .. }
            | Body::Keyframe { decls, .. }
            | Body::CounterStyle { decls, .. }
            | Body::Property { decls, .. }
            | Body::FontPaletteValues { decls, .. }
            | Body::NestedDeclarations { decls } => Some(decls),
            _ => None,
        }
    }

    /// `CSSRule.type`: the number CSSOM gave its kind, 0 for the kinds that came later.
    pub(crate) fn type_code(&self) -> u16 {
        match self {
            Body::Style { .. } => 1,
            Body::Import { .. } => 3,
            Body::Media { .. } => 4,
            Body::FontFace { .. } => 5,
            Body::Page { .. } => 6,
            Body::Keyframes { .. } => 7,
            Body::Keyframe { .. } => 8,
            Body::Namespace { .. } => 10,
            Body::CounterStyle { .. } => 11,
            Body::Supports { .. } => 12,
            Body::FontFeatureValues { .. } => 14,
            _ => 0,
        }
    }

    /// The interface its script object has.
    pub(crate) fn class(&self) -> &'static str {
        match self {
            Body::Style { .. } => "CSSStyleRule",
            Body::Import { .. } => "CSSImportRule",
            Body::Namespace { .. } => "CSSNamespaceRule",
            Body::Media { .. } => "CSSMediaRule",
            Body::Supports { .. } => "CSSSupportsRule",
            Body::Container { .. } => "CSSContainerRule",
            Body::LayerBlock { .. } => "CSSLayerBlockRule",
            Body::LayerStatement { .. } => "CSSLayerStatementRule",
            Body::Scope { .. } => "CSSScopeRule",
            Body::StartingStyle { .. } => "CSSStartingStyleRule",
            Body::FontFace { .. } => "CSSFontFaceRule",
            Body::Page { .. } => "CSSPageRule",
            Body::Keyframes { .. } => "CSSKeyframesRule",
            Body::Keyframe { .. } => "CSSKeyframeRule",
            Body::CounterStyle { .. } => "CSSCounterStyleRule",
            Body::Property { .. } => "CSSPropertyRule",
            Body::FontPaletteValues { .. } => "CSSFontPaletteValuesRule",
            Body::NestedDeclarations { .. } => "CSSNestedDeclarations",
            Body::FontFeatureValues { .. } => "CSSFontFeatureValuesRule",
        }
    }

    /// Whether rules in it are read as nested in a style rule: relative selectors, and
    /// declarations kept as `CSSNestedDeclarations`.
    fn nests(&self) -> bool {
        matches!(self, Body::Style { .. })
    }
}

/// The kinds of `@font-feature-values` block, in the order they are written back.
pub(crate) const FEATURE_KINDS: [&str; 7] = [
    "swash",
    "stylistic",
    "ornaments",
    "annotation",
    "character-variant",
    "styleset",
    "historical-forms",
];

/// The names one kind of feature block gives numbers to, each at its first place.
pub(crate) type FeatureValues = Vec<(String, Vec<u32>)>;

/// What holds a rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Parent {
    /// Nothing any more: it was deleted, or its sheet replaced.
    None,
    Sheet(Id),
    Rule(Id),
}

#[derive(Clone, Debug)]
pub(crate) struct Rule {
    pub parent: Parent,
    pub body: Body,
}

/// What a sheet belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// A `<style>` element's, while its text is what the sheet was read from.
    Element(NodeId),
    /// 构造式样式表始终属于构造器所在的文档，与读取它的窗口无关。
    Constructed(NodeId),
    /// The sheet an `@import` rule brought, by the rule's number.
    Import(Id),
    /// Nothing any more: its element's text changed, or the element went.
    None,
}

#[derive(Clone, Debug)]
pub(crate) struct SheetData {
    pub owner: Owner,
    /// 构造时冻结的地址不作为 `href` 暴露，也不受之后 `<base>` 修改影响。
    pub constructed_base: Option<Box<url::Url>>,
    pub rules: Vec<Id>,
    /// The text the sheet was read from: an element's sheet stands while its text is this.
    pub source: String,
    /// Whether a script changed its rules: the cascade then reads them, not the source.
    pub changed: bool,
    pub disabled: bool,
    /// A made sheet's `media` (an element's comes from its `media` attribute).
    pub media: Vec<String>,
    /// Set while `replace()` is pending: changes are refused.
    pub replacing: bool,
    /// The address a `<link>`'s sheet came from.
    pub href: Option<String>,
    /// Whether CSSOM rule access is allowed by the same-origin policy.
    pub origin_clean: bool,
    text: Option<String>,
}

/// Why a change of the rules was refused: the `DOMException` it throws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Syntax,
    IndexSize,
    HierarchyRequest,
    InvalidState,
}

impl Refusal {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Refusal::Syntax => "SyntaxError",
            Refusal::IndexSize => "IndexSizeError",
            Refusal::HierarchyRequest => "HierarchyRequestError",
            Refusal::InvalidState => "InvalidStateError",
        }
    }
}

/// Every sheet scripts have asked for, and their rules.
#[derive(Default)]
pub(crate) struct Cssom {
    next: Id,
    rules: HashMap<Id, Rule>,
    sheets: HashMap<Id, SheetData>,
    /// The sheet of each `<style>` element a script asked for.
    element_sheets: HashMap<NodeId, Id>,
    /// The sheet each `@import` rule brought, once a script asked for it.
    import_sheets: HashMap<Id, Id>,
    /// Rules removed via `deleteRule()` or `replaceSync()` awaiting GC of any live JS wrappers.
    detached_rules: Vec<Id>,
    /// Counts the changes that the cascade sees.
    revision: u64,
    /// The namespace prefixes of the sheet being read, while it is read.
    namespaces: parse::Namespaces,
}

impl Cssom {
    fn allocate(&mut self) -> Id {
        self.next += 1;
        self.next
    }

    /// Puts `body` in the store, held by nothing yet; its rules are its from now on.
    fn add(&mut self, body: Body) -> Id {
        let id = self.allocate();
        if let Some(children) = body.rules() {
            for child in children.clone() {
                if let Some(rule) = self.rules.get_mut(&child) {
                    rule.parent = Parent::Rule(id);
                }
            }
        }
        self.rules.insert(
            id,
            Rule {
                parent: Parent::None,
                body,
            },
        );
        id
    }

    pub(crate) fn rule(&self, id: Id) -> Option<&Rule> {
        self.rules.get(&id)
    }

    pub(crate) fn sheet(&self, id: Id) -> Option<&SheetData> {
        self.sheets.get(&id)
    }

    pub(crate) fn sheet_mut(&mut self, id: Id) -> Option<&mut SheetData> {
        self.sheets.get_mut(&id)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    #[cfg(test)]
    pub(crate) fn rule_count(&self) -> usize {
        self.rules.len()
    }

    #[cfg(test)]
    pub(crate) fn sheet_count(&self) -> usize {
        self.sheets.len()
    }

    fn new_sheet(&mut self, owner: Owner, text: &str) -> Id {
        let id = self.allocate();
        let constructed = matches!(owner, Owner::Constructed(_));
        let rules = parse::parse_sheet(self, text, constructed);
        for rule in &rules {
            if let Some(rule) = self.rules.get_mut(rule) {
                rule.parent = Parent::Sheet(id);
            }
        }
        self.sheets.insert(
            id,
            SheetData {
                owner,
                constructed_base: None,
                rules,
                source: text.to_owned(),
                changed: false,
                disabled: false,
                media: Vec::new(),
                replacing: false,
                href: None,
                origin_clean: true,
                text: None,
            },
        );
        id
    }

    /// The rules the cascade reads for `element`'s sheet, when a script changed them or turned
    /// the sheet off; `None` while the element's own text stands.
    pub(crate) fn changed_text(&mut self, element: NodeId) -> Option<String> {
        let id = *self.element_sheets.get(&element)?;
        let sheet = self.sheets.get(&id)?;
        if sheet.owner != Owner::Element(element) || !(sheet.changed || sheet.disabled) {
            return None;
        }
        Some(self.sheet_text(id))
    }

    /// The sheet the `@import` rule `rule` brought, read from `text` fetched from `href`: the
    /// same while the text is.
    pub(crate) fn import_sheet(&mut self, rule: Id, text: &str, href: &str) -> Id {
        if let Some(id) = self.import_sheets.get(&rule).copied()
            && self
                .sheets
                .get(&id)
                .is_some_and(|sheet| sheet.source == text)
        {
            return id;
        }
        let id = self.new_sheet(Owner::Import(rule), text);
        if let Some(sheet) = self.sheets.get_mut(&id) {
            sheet.href = Some(href.to_owned());
        }
        self.import_sheets.insert(rule, id);
        id
    }

    /// Where the sheet an `@import` rule brings is among its element's: the element, and the
    /// rule's place among the `@import`s of each sheet down to it (`[2]` for the second of
    /// the element's own sheet). `None` for a rule no element's sheet imports.
    pub(crate) fn import_path(&self, rule: Id) -> Option<(NodeId, Vec<usize>)> {
        let Parent::Sheet(sheet) = self.rules.get(&rule)?.parent else {
            return None;
        };
        let data = self.sheets.get(&sheet)?;
        let rank = 1 + data
            .rules
            .iter()
            .take_while(|id| **id != rule)
            .filter(|id| {
                matches!(
                    self.rules.get(id).map(|r| &r.body),
                    Some(Body::Import { .. })
                )
            })
            .count();
        match data.owner {
            Owner::Element(element) => Some((element, vec![rank])),
            Owner::Import(above) => {
                let (element, mut path) = self.import_path(above)?;
                path.push(rank);
                Some((element, path))
            }
            Owner::Constructed(_) | Owner::None => None,
        }
    }

    /// A declaration for the rule `rule`'s block as it keeps it, or `None` when the rule's
    /// kind does not take it (a style rule takes properties; `@font-face`, `@page` and the
    /// like their descriptors).
    pub(crate) fn check_declaration(&self, rule: Id, name: &str, value: &str) -> Option<String> {
        let body = &self.rules.get(&rule)?.body;
        parse::checker(body)(name, value)
    }

    /// `style.cssText = text` for the rule `rule`: the declarations its kind takes.
    pub(crate) fn rule_declarations(&self, rule: Id, text: &str) -> Vec<Decl> {
        match self.rules.get(&rule) {
            Some(found) => parse::declarations_checked(text, &*parse::checker(&found.body)),
            None => Vec::new(),
        }
    }

    pub(crate) fn element_disabled(&self, element: NodeId) -> bool {
        self.element_sheets
            .get(&element)
            .and_then(|id| self.sheets.get(id))
            .is_some_and(|sheet| sheet.disabled)
    }

    /// `element` has a new sheet (its `<link>` fetched another): the old one is no longer its.
    pub(crate) fn release_element(&mut self, element: NodeId) {
        if let Some(old) = self.element_sheets.remove(&element) {
            self.orphan_sheet(old);
        }
    }

    /// The sheet of the `<style>` element `element`, whose text is `text`: the same one while
    /// the text is the one it was read from, a new one once it changed.
    pub(crate) fn element_sheet(&mut self, element: NodeId, text: &str) -> Id {
        if let Some(id) = self.element_sheets.get(&element).copied()
            && self
                .sheets
                .get(&id)
                .is_some_and(|sheet| sheet.source == text && sheet.owner == Owner::Element(element))
        {
            return id;
        }
        if let Some(old) = self.element_sheets.remove(&element) {
            self.orphan_sheet(old);
        }
        let id = self.new_sheet(Owner::Element(element), text);
        self.element_sheets.insert(element, id);
        id
    }

    fn orphan_sheet(&mut self, id: Id) {
        let changed = if let Some(sheet) = self.sheets.get_mut(&id) {
            sheet.owner = Owner::None;
            sheet.changed
        } else {
            false
        };
        if changed {
            self.revision += 1;
        }
    }

    /// A `new CSSStyleSheet()`.
    pub(crate) fn constructed_sheet(
        &mut self,
        media: Vec<String>,
        disabled: bool,
        document: NodeId,
        base: url::Url,
    ) -> Id {
        let id = self.new_sheet(Owner::Constructed(document), "");
        if let Some(sheet) = self.sheets.get_mut(&id) {
            sheet.media = media;
            sheet.disabled = disabled;
            sheet.constructed_base = Some(Box::new(base));
        }
        id
    }

    pub(crate) fn can_adopt(&self, id: Id, document: NodeId) -> bool {
        self.sheet(id)
            .is_some_and(|sheet| sheet.owner == Owner::Constructed(document))
    }

    pub(crate) fn sheet_origin_clean(&self, sheet: Id) -> bool {
        self.sheets.get(&sheet).is_none_or(|data| data.origin_clean)
    }

    pub(crate) fn set_origin_clean(&mut self, sheet: Id, clean: bool) {
        if let Some(data) = self.sheets.get_mut(&sheet) {
            data.origin_clean = clean;
        }
    }

    /// `replaceSync()` and `replace()`: the sheet's rules are those of `text` now; the old
    /// ones are no sheet's any more.
    pub(crate) fn replace_rules(&mut self, sheet: Id, text: &str) {
        let constructed = self
            .sheets
            .get(&sheet)
            .is_some_and(|data| matches!(data.owner, Owner::Constructed(_)));
        let rules = parse::parse_sheet(self, text, constructed);
        for rule in &rules {
            if let Some(rule) = self.rules.get_mut(rule) {
                rule.parent = Parent::Sheet(sheet);
            }
        }
        let old = match self.sheets.get_mut(&sheet) {
            Some(data) => std::mem::replace(&mut data.rules, rules),
            None => return,
        };
        for rule in old {
            if let Some(entry) = self.rules.get_mut(&rule) {
                entry.parent = Parent::None;
                self.detached_rules.push(rule);
            }
        }
        self.sheet_changed(sheet);
    }

    /// The rules of a sheet or of a rule that holds rules.
    pub(crate) fn children(&self, container: Id) -> Option<&Vec<Id>> {
        match self.sheets.get(&container) {
            Some(sheet) => Some(&sheet.rules),
            None => self.rules.get(&container)?.body.rules(),
        }
    }

    fn children_mut(&mut self, container: Id) -> Option<&mut Vec<Id>> {
        match self.sheets.get_mut(&container) {
            Some(sheet) => Some(&mut sheet.rules),
            None => self.rules.get_mut(&container)?.body.rules_mut(),
        }
    }

    /// The sheet `id` is in: itself for a sheet.
    pub(crate) fn sheet_of(&self, id: Id) -> Option<Id> {
        let mut at = id;
        for _ in 0..256 {
            if self.sheets.contains_key(&at) {
                return Some(at);
            }
            match self.rules.get(&at)?.parent {
                Parent::None => return None,
                Parent::Sheet(sheet) => return Some(sheet),
                Parent::Rule(rule) => at = rule,
            }
        }
        None
    }

    /// The rule that holds `id`, if a rule does.
    pub(crate) fn parent_rule(&self, id: Id) -> Option<Id> {
        match self.rules.get(&id)?.parent {
            Parent::Rule(rule) => Some(rule),
            _ => None,
        }
    }

    /// Whether rules put in `container` are nested in a style rule.
    fn nested_in(&self, container: Id) -> bool {
        let mut at = container;
        for _ in 0..256 {
            let Some(rule) = self.rules.get(&at) else {
                return false;
            };
            if rule.body.nests() {
                return true;
            }
            match rule.parent {
                Parent::Rule(parent) => at = parent,
                _ => return false,
            }
        }
        false
    }

    /// A rule of `id`'s, or a sheet's, changed: the cascade reads its sheet again.
    pub(crate) fn touch(&mut self, id: Id) {
        if let Some(sheet) = self.sheet_of(id) {
            self.sheet_changed(sheet);
        }
    }

    fn sheet_changed(&mut self, sheet: Id) {
        if let Some(data) = self.sheets.get_mut(&sheet) {
            data.changed = true;
            data.text = None;
        }
        self.revision += 1;
    }

    /// "Insert a CSS rule": `text` read as one rule and put in `container`'s rules at `index`.
    pub(crate) fn insert_rule(
        &mut self,
        container: Id,
        text: &str,
        index: usize,
    ) -> Result<usize, Refusal> {
        let length = self.children(container).map_or(0, Vec::len);
        if index > length {
            return Err(Refusal::IndexSize);
        }
        let in_sheet = self.sheets.get(&container);
        let constructed =
            in_sheet.is_some_and(|sheet| matches!(sheet.owner, Owner::Constructed(_)));
        let keyframes = matches!(
            self.rules.get(&container).map(|r| &r.body),
            Some(Body::Keyframes { .. })
        );
        let place = if in_sheet.is_some() {
            parse::Place::Top
        } else if keyframes {
            parse::Place::Keyframes
        } else if self.nested_in(container) {
            parse::Place::Nested
        } else {
            parse::Place::Group
        };
        self.namespaces = self.namespaces_of(container);
        let id = parse::parse_rule(self, text, place)?;
        let body = &self.rules[&id].body;
        let refusal = match body {
            Body::Import { .. } if constructed => Some(Refusal::Syntax),
            Body::Import { .. } | Body::Namespace { .. } if place != parse::Place::Top => {
                Some(Refusal::HierarchyRequest)
            }
            _ if place == parse::Place::Top => self.order_refusal(container, index, body),
            _ => None,
        };
        if let Some(refusal) = refusal {
            self.forget(id);
            return Err(refusal);
        }
        let parent = if self.sheets.contains_key(&container) {
            Parent::Sheet(container)
        } else {
            Parent::Rule(container)
        };
        if let Some(rule) = self.rules.get_mut(&id) {
            rule.parent = parent;
        }
        if let Some(children) = self.children_mut(container) {
            children.insert(index, id);
        }
        self.touch(container);
        Ok(index)
    }

    /// Whether `body` may not go at `index` in a sheet's rules: `@import`s come first, then
    /// `@namespace`s, then the rest (`@layer a;` statements may stand among the `@import`s).
    fn order_refusal(&self, sheet: Id, index: usize, body: &Body) -> Option<Refusal> {
        #[derive(Clone, Copy, PartialEq)]
        enum Kind {
            Import,
            Namespace,
            LayerStatement,
            Other,
        }
        let kinds: Vec<Kind> = self
            .children(sheet)?
            .iter()
            .map(|id| match self.rules.get(id).map(|r| &r.body) {
                Some(Body::Import { .. }) => Kind::Import,
                Some(Body::Namespace { .. }) => Kind::Namespace,
                Some(Body::LayerStatement { .. }) => Kind::LayerStatement,
                _ => Kind::Other,
            })
            .collect();
        let (before, after) = kinds.split_at(index);
        let refuse = |bad: bool| bad.then_some(Refusal::HierarchyRequest);
        match body {
            Body::Import { .. } => refuse(
                before
                    .iter()
                    .any(|k| matches!(k, Kind::Namespace | Kind::Other)),
            ),
            Body::Namespace { .. } => refuse(
                before.contains(&Kind::Other) || after.contains(&Kind::Import),
            )
            .or_else(|| {
                kinds
                    .iter()
                    .any(|k| matches!(k, Kind::Other | Kind::LayerStatement))
                    .then_some(Refusal::InvalidState)
            }),
            Body::LayerStatement { .. } => None,
            _ => refuse(
                after
                    .iter()
                    .any(|k| matches!(k, Kind::Import | Kind::Namespace)),
            ),
        }
    }

    /// "Remove a CSS rule": the rule at `index` of `container`'s rules is no sheet's any more.
    pub(crate) fn delete_rule(&mut self, container: Id, index: usize) -> Result<(), Refusal> {
        let Some(children) = self.children(container) else {
            return Err(Refusal::IndexSize);
        };
        let Some(id) = children.get(index).copied() else {
            return Err(Refusal::IndexSize);
        };
        if matches!(
            self.rules.get(&id).map(|r| &r.body),
            Some(Body::Namespace { .. })
        ) && children.iter().any(|other| {
            !matches!(
                self.rules.get(other).map(|r| &r.body),
                Some(Body::Import { .. } | Body::Namespace { .. })
            )
        }) {
            return Err(Refusal::InvalidState);
        }
        if let Some(children) = self.children_mut(container) {
            children.remove(index);
        }
        if let Some(rule) = self.rules.get_mut(&id) {
            rule.parent = Parent::None;
            self.detached_rules.push(id);
        }
        self.touch(container);
        Ok(())
    }

    /// A rule never put in a list: gone with what it holds.
    fn forget(&mut self, id: Id) {
        if let Some(import_sheet) = self.import_sheets.remove(&id) {
            self.orphan_sheet(import_sheet);
        }
        if let Some(rule) = self.rules.remove(&id)
            && let Some(children) = rule.body.rules()
        {
            for child in children {
                self.forget(*child);
            }
        }
    }

    /// Reclaims detached rules and unowned/unadopted sheets that no live JS wrapper references.
    pub(crate) fn prune_dead(&mut self, alive: &HashSet<Id>, adopted: &HashSet<Id>) {
        let mut remaining_rules = Vec::new();
        for id in std::mem::take(&mut self.detached_rules) {
            let Some(rule) = self.rules.get(&id) else {
                continue;
            };
            if rule.parent != Parent::None {
                continue;
            }
            if self.rule_subtree_alive(id, alive) {
                remaining_rules.push(id);
            } else {
                self.forget(id);
            }
        }
        self.detached_rules = remaining_rules;

        // Reclaim orphaned element/import sheets and unadopted constructed sheets once neither the
        // sheet nor any descendant rule has a live JS wrapper. Loop to handle nested `@import`
        // sheets orphaned when their parent sheet is forgotten.
        loop {
            let dead_sheets: Vec<Id> = self
                .sheets
                .iter()
                .filter(|(id, sheet)| {
                    let unowned = match sheet.owner {
                        Owner::None => true,
                        Owner::Constructed(_) => !adopted.contains(id),
                        Owner::Element(_) | Owner::Import(_) => false,
                    };
                    unowned && !self.sheet_subtree_alive(**id, alive)
                })
                .map(|(id, _)| *id)
                .collect();
            if dead_sheets.is_empty() {
                break;
            }
            for sheet_id in dead_sheets {
                if let Some(sheet) = self.sheets.remove(&sheet_id) {
                    for rule in sheet.rules {
                        self.forget(rule);
                    }
                }
            }
        }
    }

    fn rule_subtree_alive(&self, id: Id, alive: &HashSet<Id>) -> bool {
        if alive.contains(&id) {
            return true;
        }
        if let Some(&import_sheet) = self.import_sheets.get(&id)
            && self.sheet_subtree_alive(import_sheet, alive)
        {
            return true;
        }
        let Some(rule) = self.rules.get(&id) else {
            return false;
        };
        rule.body
            .rules()
            .is_some_and(|children| children.iter().any(|c| self.rule_subtree_alive(*c, alive)))
    }

    fn sheet_subtree_alive(&self, sheet_id: Id, alive: &HashSet<Id>) -> bool {
        if alive.contains(&sheet_id) {
            return true;
        }
        let Some(sheet) = self.sheets.get(&sheet_id) else {
            return false;
        };
        sheet
            .rules
            .iter()
            .any(|rule| self.rule_subtree_alive(*rule, alive))
    }

    /// `cssText` of a rule.
    pub(crate) fn css_text(&self, id: Id) -> String {
        write::rule_text(self, id)
    }

    /// The text the cascade reads for a sheet: its rules written out, or nothing while it is
    /// disabled.
    pub(crate) fn sheet_text(&mut self, sheet: Id) -> String {
        let Some(data) = self.sheets.get(&sheet) else {
            return String::new();
        };
        if data.disabled {
            return String::new();
        }
        if let Some(text) = &data.text {
            return text.clone();
        }
        let text = data
            .rules
            .iter()
            .map(|rule| write::rule_text(self, *rule))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(data) = self.sheets.get_mut(&sheet) {
            data.text = Some(text.clone());
        }
        text
    }

    /// What the cascade reads for the `<style>` element `element` whose text is `text`: its
    /// sheet's rules, when a script changed them since they were read from that text.
    pub(crate) fn effective_text(&mut self, element: NodeId, text: &str) -> Option<String> {
        let id = *self.element_sheets.get(&element)?;
        let sheet = self.sheets.get(&id)?;
        if sheet.source != text || !(sheet.changed || sheet.disabled) {
            return None;
        }
        Some(self.sheet_text(id))
    }

    /// The declarations of rule `id`, for one that has them.
    pub(crate) fn decls(&self, id: Id) -> Option<&Vec<Decl>> {
        self.rules.get(&id)?.body.decls()
    }

    /// Changes the declarations of rule `id` with `f`; the cascade reads its sheet again.
    pub(crate) fn change_decls<T>(
        &mut self,
        id: Id,
        f: impl FnOnce(&mut Vec<Decl>) -> T,
    ) -> Option<T> {
        let decls = self.rules.get_mut(&id)?.body.decls_mut()?;
        let out = f(decls);
        self.touch(id);
        Some(out)
    }

    /// The namespace prefixes the sheet `id` is in declares.
    fn namespaces_of(&self, id: Id) -> parse::Namespaces {
        let mut out = parse::Namespaces::default();
        let rules = self.sheet_of(id).and_then(|sheet| self.children(sheet));
        for rule in rules.into_iter().flatten() {
            if let Some(Body::Namespace { prefix, uri }) = self.rules.get(rule).map(|r| &r.body) {
                out.declare(prefix, uri);
            }
        }
        out
    }

    /// `selectorText = text`: kept when it is a selector list, as `selectorText` writes it.
    pub(crate) fn set_selector(&mut self, id: Id, text: &str) {
        let nested = self.parent_rule(id).is_some_and(|p| self.nested_in(p));
        let namespaces = self.namespaces_of(id);
        let Some(rule) = self.rules.get_mut(&id) else {
            return;
        };
        match &mut rule.body {
            Body::Style { selector, .. } => {
                if let Some(valid) = parse::style_selector(text, nested, &namespaces) {
                    *selector = valid;
                } else {
                    return;
                }
            }
            Body::Page { selector, .. } => {
                if let Some(valid) = parse::page_selector(text) {
                    *selector = valid;
                } else {
                    return;
                }
            }
            _ => return,
        }
        self.touch(id);
    }

    /// `keyText = text`, refused (`SyntaxError`) when it is no keyframe selector.
    pub(crate) fn set_key_text(&mut self, id: Id, text: &str) -> Result<(), Refusal> {
        let keys = parse::keyframe_keys(text).ok_or(Refusal::Syntax)?;
        if let Some(Rule {
            body: Body::Keyframe { keys: own, .. },
            ..
        }) = self.rules.get_mut(&id)
        {
            *own = keys;
        }
        self.touch(id);
        Ok(())
    }

    /// `appendRule(text)` of a `@keyframes`: a keyframe added last, when `text` is one.
    pub(crate) fn append_keyframe(&mut self, keyframes: Id, text: &str) {
        let Ok(id) = parse::parse_rule(self, text, parse::Place::Keyframes) else {
            return;
        };
        if let Some(rule) = self.rules.get_mut(&id) {
            rule.parent = Parent::Rule(keyframes);
        }
        if let Some(children) = self.children_mut(keyframes) {
            children.push(id);
        }
        self.touch(keyframes);
    }

    /// The last keyframe of `keyframes` whose keys are `key`'s, for `findRule` and
    /// `deleteRule`.
    pub(crate) fn find_keyframe(&self, keyframes: Id, key: &str) -> Option<Id> {
        let keys = parse::keyframe_keys(key)?;
        self.children(keyframes)?.iter().rev().copied().find(|id| {
            matches!(self.rules.get(id).map(|r| &r.body), Some(Body::Keyframe { keys: own, .. }) if *own == keys)
        })
    }

    /// `deleteRule(key)` of a `@keyframes`.
    pub(crate) fn delete_keyframe(&mut self, keyframes: Id, key: &str) {
        let Some(found) = self.find_keyframe(keyframes, key) else {
            return;
        };
        if let Some(children) = self.children_mut(keyframes) {
            children.retain(|id| *id != found);
        }
        if let Some(rule) = self.rules.get_mut(&found) {
            rule.parent = Parent::None;
        }
        self.touch(keyframes);
    }

    /// `name = text` of a `@keyframes`.
    pub(crate) fn set_keyframes_name(&mut self, id: Id, text: &str) {
        if let Some(Rule {
            body: Body::Keyframes { name, .. },
            ..
        }) = self.rules.get_mut(&id)
        {
            *name = text.to_owned();
        }
        self.touch(id);
    }

    /// The names and numbers of the `kind`-th block of the `@font-feature-values` rule `id`.
    pub(crate) fn feature_values(&self, id: Id, kind: usize) -> FeatureValues {
        match self.rules.get(&id).map(|r| &r.body) {
            Some(Body::FontFeatureValues { values, .. }) => {
                values.get(kind).cloned().unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// Changes the `kind`-th block of the `@font-feature-values` rule `id` with `f`.
    pub(crate) fn change_feature_values<R>(
        &mut self,
        id: Id,
        kind: usize,
        f: impl FnOnce(&mut FeatureValues) -> R,
    ) -> Option<R> {
        let Some(Rule {
            body: Body::FontFeatureValues { values, .. },
            ..
        }) = self.rules.get_mut(&id)
        else {
            return None;
        };
        let out = f(values.get_mut(kind)?);
        self.touch(id);
        Some(out)
    }

    /// `fontFamily = text`: kept when it is a list of family names.
    pub(crate) fn set_feature_families(&mut self, id: Id, text: &str) {
        let Some(names) = parse::family_names(text) else {
            return;
        };
        if let Some(Rule {
            body: Body::FontFeatureValues { families, .. },
            ..
        }) = self.rules.get_mut(&id)
        {
            *families = names;
        }
        self.touch(id);
    }

    /// The media list of a sheet, an `@media` or an `@import`.
    pub(crate) fn media(&self, id: Id) -> Option<&Vec<String>> {
        if let Some(sheet) = self.sheets.get(&id) {
            return Some(&sheet.media);
        }
        match &self.rules.get(&id)?.body {
            Body::Media { media, .. } | Body::Import { media, .. } => Some(media),
            _ => None,
        }
    }

    /// Changes the media list of `id` with `f`.
    pub(crate) fn change_media(&mut self, id: Id, f: impl FnOnce(&mut Vec<String>)) {
        if let Some(sheet) = self.sheets.get_mut(&id) {
            f(&mut sheet.media);
            self.sheet_changed(id);
            return;
        }
        match self.rules.get_mut(&id).map(|r| &mut r.body) {
            Some(Body::Media { media, .. } | Body::Import { media, .. }) => f(media),
            _ => return,
        }
        self.touch(id);
    }

    /// Sets a sheet's `disabled`.
    pub(crate) fn set_disabled(&mut self, sheet: Id, disabled: bool) {
        if let Some(data) = self.sheets.get_mut(&sheet)
            && data.disabled != disabled
        {
            data.disabled = disabled;
            data.text = None;
            self.revision += 1;
        }
    }
}

/// A declaration's value as `style` reads it back: a colour as CSS Color writes its specified
/// value, the properties CSSOM serializes in a canonical form in that form, anything else with
/// CSSOM generic token normalization (`url(...)` double-quoted, leading-dot/negative-zero
/// numbers canonicalized, default `counter(..., decimal)` omitted).
pub(crate) fn shown_value(property: &str, value: &str) -> String {
    if property.starts_with("--") {
        return value.to_owned();
    }
    if let Some(color) = crate::css::checked_color(property, value).flatten() {
        return color;
    }
    if let Some(spec) = crate::css::specified_text(property, value) {
        if matches!(property, "font-family" | "font") {
            return spec;
        }
        return canonicalize_cssom_tokens(property, &spec);
    }
    if matches!(property, "font-family" | "font") {
        return value.to_owned();
    }
    canonicalize_cssom_tokens(property, value)
}

/// Applies safe CSSOM §6.7.2 token-level serialization rules (`url(...)` double-quoting,
/// single-quoted string normalization on string-taking properties, `.5%`/`-0px`/`-0` numeric
/// canonicalization, and `counter(name, decimal)` -> `counter(name)`).
fn canonicalize_cssom_tokens(property: &str, value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.contains("var(") || trimmed.contains("env(") {
        return value.to_owned();
    }
    let needs_work = trimmed.contains("url(")
        || trimmed.contains("URL(")
        || trimmed.contains("counter(")
        || trimmed.contains('.')
        || trimmed.contains("-0")
        || trimmed.contains('\'');
    if !needs_work {
        return value.to_owned();
    }
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(trimmed.len() + 8);
    let mut i = 0usize;
    let quote_single = !matches!(property, "font-family" | "font");
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&trimmed[start..i]);
            continue;
        }
        if bytes[i] == b'\'' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            if quote_single && i > start + 1 && bytes[i - 1] == b'\'' {
                let inner = &trimmed[start + 1..i - 1];
                out.push('"');
                for ch in inner.chars() {
                    if ch == '"' {
                        out.push_str("\\\"");
                    } else {
                        out.push(ch);
                    }
                }
                out.push('"');
            } else {
                out.push_str(&trimmed[start..i]);
            }
            continue;
        }
        if crate::css::stands_at(trimmed, i, "url(")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && let Some(end) = find_matching_paren(trimmed, i + 4)
        {
            let inner = trimmed[i + 4..end].trim();
            // Leave `url("..." <url-modifier>...)` intact; only re-quote plain single-token
            // URLs or single-quoted URLs without trailing modifiers.
            let plain_quoted = inner.len() >= 2
                && ((inner.starts_with('"')
                    && inner.ends_with('"')
                    && !inner[1..inner.len() - 1].contains('"'))
                    || (inner.starts_with('\'')
                        && inner.ends_with('\'')
                        && !inner[1..inner.len() - 1].contains('\'')));
            let plain_unquoted =
                !inner.starts_with(['"', '\'']) && !inner.contains([' ', '\t', '(', ')']);
            if plain_quoted || plain_unquoted {
                let unquoted = if plain_quoted {
                    &inner[1..inner.len() - 1]
                } else {
                    inner
                };
                out.push_str("url(\"");
                for ch in unquoted.chars() {
                    if ch == '"' {
                        out.push_str("\\\"");
                    } else {
                        out.push(ch);
                    }
                }
                out.push_str("\")");
                i = end + 1;
                continue;
            }
        }
        if crate::css::stands_at(trimmed, i, "counter(")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && let Some(end) = find_matching_paren(trimmed, i + 8)
        {
            let inner = &trimmed[i + 8..end];
            if let Some((name, style)) = inner.split_once(',')
                && style.trim().eq_ignore_ascii_case("decimal")
            {
                out.push_str("counter(");
                out.push_str(name.trim());
                out.push(')');
                i = end + 1;
                continue;
            }
        }
        // Leading-dot number (`.5%` -> `0.5%`, `-.5%` -> `-0.5%`) or negative zero (`-0px` -> `0px`, `-0` -> `0`).
        let at_token_start = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b',' | b'(' | b'/' | b'\n' | b'\r'
            );
        if at_token_start {
            if bytes[i] == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
                out.push('0');
                out.push('.');
                i += 1;
                continue;
            }
            if bytes[i] == b'-'
                && i + 2 < bytes.len()
                && bytes[i + 1] == b'.'
                && bytes[i + 2].is_ascii_digit()
            {
                out.push_str("-0.");
                i += 2;
                continue;
            }
            if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'0' {
                let after_zero = i + 2;
                let followed_by_dot_or_digit = after_zero < bytes.len()
                    && (bytes[after_zero].is_ascii_digit() || bytes[after_zero] == b'.');
                if !followed_by_dot_or_digit {
                    out.push('0');
                    i += 2;
                    continue;
                }
            }
        }
        let ch = trimmed[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_matching_paren(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 1i32;
    let mut quote: Option<u8> = None;
    let mut i = from;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Validates a CSS declaration value and returns the trimmed slice on success without allocating.
pub(crate) fn checked_value_str<'a>(property: &str, value: &'a str) -> Option<&'a str> {
    if property.starts_with("--") {
        let valid = property.len() > 2 && crate::css::substitutions_parse(value);
        return valid.then(|| crate::css::custom_value(value));
    }
    let value = value.trim();
    if !crate::css::substitutions_parse(value) {
        return None;
    }
    let property = crate::css::grammar_name(property);
    if fast_valid_declaration(property, value) {
        return Some(value);
    }
    match crate::css::checked_color(property, value) {
        Some(None) => None,
        Some(Some(_)) => Some(value),
        None => match crate::css::checked_grammar(property, value) {
            Some(false) => None,
            _ => Some(value),
        },
    }
}

/// The value a declaration keeps, or `None` when the property does not take it (and setting it
/// changes nothing). It keeps the text as written, which the cascade works out in full; reading
/// it back writes it as the property's grammar has it ([`shown_value`]).
pub(crate) fn checked_value(property: &str, value: &str) -> Option<String> {
    checked_value_str(property, value).map(str::to_owned)
}

/// Zero-allocation fast-path validation for common simple CSS declaration values that are
/// unconditionally valid under CSS Color 4 / Values 4 grammars. Any non-trivial value returns
/// `false` and falls back to the full color + grammar validators.
#[inline]
fn fast_valid_declaration(property: &str, value: &str) -> bool {
    match property {
        "left" | "right" | "top" | "bottom" | "margin-top" | "margin-right" | "margin-bottom"
        | "margin-left" => value == "auto" || is_simple_px_or_percent(value, true),
        "width" | "height" | "min-width" | "min-height" => {
            value == "auto" || is_simple_px_or_percent(value, false)
        }
        "max-width" | "max-height" => value == "none" || is_simple_px_or_percent(value, false),
        "padding-top" | "padding-right" | "padding-bottom" | "padding-left" | "font-size"
        | "gap" | "row-gap" | "column-gap" | "border-radius" => {
            is_simple_px_or_percent(value, false)
        }
        "opacity" | "fill-opacity" | "stroke-opacity" | "flood-opacity" | "stop-opacity" => {
            is_simple_number(value, true)
        }
        "z-index" => value == "auto" || is_simple_integer(value),
        "display" => matches!(
            value,
            "none"
                | "block"
                | "inline"
                | "inline-block"
                | "flex"
                | "inline-flex"
                | "grid"
                | "inline-grid"
                | "contents"
                | "flow-root"
                | "table"
                | "list-item"
        ),
        "position" => matches!(
            value,
            "static" | "relative" | "absolute" | "fixed" | "sticky"
        ),
        "visibility" => matches!(value, "visible" | "hidden" | "collapse"),
        "pointer-events" => matches!(value, "auto" | "none"),
        _ => false,
    }
}

#[inline]
fn is_simple_px_or_percent(s: &str, allow_neg: bool) -> bool {
    if s == "0" {
        return true;
    }
    if let Some(num) = s.strip_suffix("px").or_else(|| s.strip_suffix('%')) {
        return is_simple_number(num, allow_neg);
    }
    false
}

#[inline]
fn is_simple_number(s: &str, allow_neg: bool) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut i = 0;
    if bytes[0] == b'-' {
        if !allow_neg {
            return false;
        }
        i = 1;
    } else if bytes[0] == b'+' {
        i = 1;
    }
    if i >= bytes.len() {
        return false;
    }
    let mut digits = false;
    let mut dot = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_digit() {
            digits = true;
        } else if b == b'.' && !dot {
            dot = true;
            if i + 1 >= bytes.len() || !bytes[i + 1].is_ascii_digit() {
                return false;
            }
        } else {
            return false;
        }
        i += 1;
    }
    digits
}

#[inline]
fn is_simple_integer(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let start = usize::from(matches!(bytes[0], b'+' | b'-'));
    start < bytes.len() && bytes[start..].iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests;
