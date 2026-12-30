//! Selectors: what a rule's prelude says, and which elements match it.

use std::borrow::Cow;
use std::collections::HashMap;

use super::pseudo::PseudoElement;
use super::scope::{Aside, Reach};
use crate::fxhash::{FxHashMap, FxHashSet};

mod form_state;
mod parse;
mod reads;
mod relative;
#[cfg(test)]
mod relative_tests;
mod visit;
use crate::dom::{Dom, Namespace, Node, NodeId, NodeKind};
use form_state::{indeterminate, is_default};
pub(super) use parse::Parser;
pub(super) use reads::TargetedKey;
pub(super) use visit::Visit;

/// A comma-separated list of selectors: what `querySelector` and a rule's prelude are.
#[derive(Clone, Debug, PartialEq)]
pub struct SelectorList(pub Vec<Selector>);

/// One complex selector: compounds joined by combinators, kept right to left — the subject
/// first, then what it must be reached from.
#[derive(Clone, Debug, PartialEq)]
pub struct Selector {
    pub(super) parts: Vec<(Compound, Combinator)>,
    /// A relative selector (`:has(> img)`): where its leftmost part stands from the anchor.
    relative: Option<Combinator>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Combinator {
    /// The leftmost part, which has nothing to its left.
    None,
    Descendant,
    Child,
    /// `a + b`
    Next,
    /// `a ~ b`
    Subsequent,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Compound {
    tag: Option<String>,
    id: Option<String>,
    classes: Vec<String>,
    attrs: Vec<AttrSelector>,
    pub(super) pseudo: Vec<Pseudo>,
    /// `::before` and the rest: the part of the element the compound is about, which it
    /// otherwise matches as it would the element.
    pub(super) element: Option<PseudoElement>,
    /// A pseudo-element this engine has no part for (`::file-selector-button`): matches no
    /// element.
    pub(super) foreign: bool,
    /// How far the subject reaches beyond its own tree, worked out once when it is parsed.
    pub(super) reach: Reach,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AttrNs {
    /// No namespace (`[foo]`, `[|foo]`).
    None,
    /// Any namespace (`[*|foo]`).
    Any,
    /// Unresolved namespace prefix from selector syntax (`[x|foo]`).
    Prefix(String),
    /// Resolved namespace URI from `@namespace x 'uri';`.
    Uri(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AttrCase {
    Default,
    Insensitive,
    Sensitive,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct AttrSelector {
    ns: AttrNs,
    pub(super) name: String,
    test: Option<(AttrOp, String, AttrCase)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttrOp {
    Equals,
    Includes,
    DashMatch,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Pseudo {
    Hover,
    Active,
    Focus,
    FocusVisible,
    FocusWithin,
    Checked,
    Disabled,
    Enabled,
    Required,
    Optional,
    Valid,
    Invalid,
    InRange,
    OutOfRange,
    ReadOnly,
    ReadWrite,
    PlaceholderShown,
    Empty,
    Root,
    Scope,
    Target,
    Modal,
    PopoverOpen,
    Link,
    Defined,
    /// `:default`: a box or option checked by its markup, a form's default button.
    Default,
    /// `:indeterminate`: a checkbox so set, a radio whose group has none checked, a progress
    /// bar without a value.
    Indeterminate,
    /// `:open`: a `<details>` or `<dialog>` open.
    Open,
    /// `:fullscreen`: the element currently in fullscreen mode.
    Fullscreen,
    /// What is never so here: `:visited`…
    Never,
    Nth {
        a: i32,
        b: i32,
        last: bool,
        of_type: bool,
        of: Option<SelectorList>,
    },
    Not(SelectorList),
    Is(SelectorList),
    Where(SelectorList),
    Has(SelectorList),
    /// `:host`, and `:host(sel)`'s argument: the element hosting the sheet's shadow tree.
    Host(Option<SelectorList>),
    /// `:host-context(sel)`: a host with such an ancestor outside the shadow tree.
    HostContext(SelectorList),
    /// `::slotted(sel)`: what a slot shows, when it matches `sel`.
    Slotted(SelectorList),
    /// `::part(name)`: an element of a shadow tree its `part` attribute names.
    Part(Vec<String>),
    Lang(Vec<String>),
    Dir(String),
    /// `:heading` (any level, when empty) and `:heading(1, 2)`: an `h1`–`h6` of those levels.
    Heading(Vec<i32>),
}

/// Why a selector did not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectorError(pub String);

/// What matching needs beyond the tree: the element `:scope` stands for, and a node to treat as
/// though the pointer were on it (to learn whether a `:hover` rule would change something).
#[derive(Clone, Copy, Debug, Default)]
pub struct MatchContext {
    pub scope: Option<NodeId>,
    pub hover_probe: Option<NodeId>,
}

#[derive(Default)]
pub(super) struct MatchMemo {
    // Lives for one query: it is not reused after the nodes, the styles or the scope change.
    states: FxHashMap<(usize, NodeId, usize, u8), bool>,
    relative: FxHashMap<(usize, NodeId), bool>,
    // 只在不含嵌套选择器的单段后代查询中复用，轮末随匹配缓存一起释放。
    relative_pending: Vec<NodeId>,
    // 每个后继选择器只记最近的同结果区间，单次长后缀不再产生逐节点的预填项。
    following: FxHashMap<usize, (NodeId, std::ops::Range<usize>, bool)>,
    #[cfg(test)]
    relative_visits: usize,
    nth: FxHashMap<(usize, NodeId, String), FxHashMap<NodeId, i32>>,
}

#[derive(Default)]
pub(super) struct MatchCache {
    pub(super) memo: MatchMemo,
    /// What the ancestors of the nodes of the pass have, for rules that need some ancestor.
    pub(super) ancestors: super::bloom::Ancestors,
}

impl SelectorList {
    /// `a, b > c` as its two selectors.
    pub fn parse(text: &str) -> Result<Self, SelectorError> {
        Self::parse_recording(text, None)
    }

    pub(crate) fn parse_recording(
        text: &str,
        branches: Option<&mut Vec<bool>>,
    ) -> Result<Self, SelectorError> {
        let mut parser = Parser::new(text);
        parser.branches = branches;
        let list = parser.list(false)?;
        parser.skip_space();
        if !parser.done() {
            return Err(parser.error());
        }
        Ok(list)
    }

    pub(super) fn supported(text: &str) -> bool {
        let mut parser = Parser::new(text);
        parser.strict = true;
        let result = parser.complex(false);
        parser.skip_space();
        result.is_ok() && parser.done()
    }

    pub fn matches(&self, dom: &Dom, id: NodeId) -> bool {
        self.matches_with(dom, id, &MatchContext::default())
    }

    /// Whether it matches `id` for a query asked of `scope`: what `:scope` stands for.
    pub fn matches_in(&self, dom: &Dom, id: NodeId, scope: Option<NodeId>) -> bool {
        self.matches_with(
            dom,
            id,
            &MatchContext {
                scope,
                hover_probe: None,
            },
        )
    }

    pub fn matches_with(&self, dom: &Dom, id: NodeId, matching: &MatchContext) -> bool {
        self.matches_cached(dom, id, matching, &mut MatchMemo::default())
    }

    pub(super) fn matches_cached(
        &self,
        dom: &Dom,
        id: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        // A query asks about elements: `querySelector('p::before')` finds nothing, as in a
        // browser, even though the selector is one to write in a stylesheet.
        self.0
            .iter()
            .any(|s| s.pseudo_element().is_none() && s.matches_cached(dom, id, matching, cache))
    }

    pub(crate) fn select(
        &self,
        dom: &Dom,
        nodes: impl IntoIterator<Item = NodeId>,
        scope: Option<NodeId>,
        first: bool,
    ) -> Vec<NodeId> {
        let matching = MatchContext {
            scope,
            hover_probe: None,
        };
        let mut cache = MatchMemo::default();
        let mut found = Vec::new();
        for id in nodes {
            if self.matches_cached(dom, id, &matching, &mut cache) {
                found.push(id);
                if first {
                    break;
                }
            }
        }
        found
    }

    pub(super) fn says(&self, f: &dyn Fn(&Pseudo) -> bool) -> bool {
        self.0.iter().any(|s| s.says(f))
    }

    /// Resolves any `AttrNs::Prefix(p)` attribute namespace prefixes using `namespaces`.
    /// Returns `false` if any selector references an undeclared namespace prefix.
    pub(super) fn resolve_namespaces(&mut self, namespaces: &HashMap<String, String>) -> bool {
        for sel in &mut self.0 {
            if !sel.resolve_namespaces(namespaces) {
                return false;
            }
        }
        true
    }
}

impl Selector {
    fn resolve_namespaces(&mut self, namespaces: &HashMap<String, String>) -> bool {
        for (compound, _) in &mut self.parts {
            if !compound.resolve_namespaces(namespaces) {
                return false;
            }
        }
        true
    }
    pub fn matches_with(&self, dom: &Dom, id: NodeId, matching: &MatchContext) -> bool {
        self.matches_cached(dom, id, matching, &mut MatchMemo::default())
    }

    pub(super) fn matches_cached(
        &self,
        dom: &Dom,
        id: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        // Nearly every candidate is turned down by its own compound: that needs no memo.
        if !self.parts[0].0.matches(dom, id, matching, cache) {
            return false;
        }
        if self.parts.len() == 1 {
            return true;
        }
        if self.is_simple_chain() {
            return self.match_simple_from(dom, id, 0, matching, cache);
        }
        let (first_next, first_axis) = match self.parts[0].1 {
            Combinator::Child => (self.step_out(dom, id, 0), 0),
            Combinator::Descendant | Combinator::None => (self.step_out(dom, id, 0), 1),
            Combinator::Next => (dom.sibling(id, -1, true), 0),
            Combinator::Subsequent => (dom.sibling(id, -1, true), 2),
        };
        let Some(first_next) = first_next else {
            return false;
        };
        let key = self as *const Self as usize;
        // Axis 1 and 2 look for candidates among the ancestors and the previous siblings; each state
        // is evaluated at most once.
        let mut stack = vec![(first_next, 1, first_axis, false)];
        while let Some((at, part, axis, finish)) = stack.pop() {
            let state = (key, at, part, axis);
            if cache.states.contains_key(&state) {
                continue;
            }
            if axis == 0 && !finish {
                if !self.parts[part].0.matches(dom, at, matching, cache) {
                    cache.states.insert(state, false);
                    continue;
                }
                if part + 1 == self.parts.len() {
                    cache.states.insert(state, true);
                    continue;
                }
            }
            let steps = if axis != 0 {
                let next = if axis == 1 {
                    self.next_ancestor_candidate(dom, at, part)
                } else {
                    dom.sibling(at, -1, true)
                };
                [(Some(at), part, 0), (next, part, axis)]
            } else {
                let (next, axis) = match self.parts[part].1 {
                    Combinator::Child => (self.step_out(dom, at, part), 0),
                    Combinator::Descendant | Combinator::None => (self.step_out(dom, at, part), 1),
                    Combinator::Next => (dom.sibling(at, -1, true), 0),
                    Combinator::Subsequent => (dom.sibling(at, -1, true), 2),
                };
                [(next, part + 1, axis), (None, part, 0)]
            };
            if finish {
                let matched = steps.iter().any(|(node, part, axis)| {
                    node.is_some_and(|node| {
                        cache.states.get(&(key, node, *part, *axis)) == Some(&true)
                    })
                });
                cache.states.insert(state, matched);
            } else {
                stack.push((at, part, axis, true));
                for (node, part, axis) in steps {
                    if let Some(node) = node {
                        stack.push((node, part, axis, false));
                    }
                }
            }
        }
        cache.states.get(&(key, first_next, 1, first_axis)) == Some(&true)
    }

    /// Matches a relative selector rightwards from its anchor: its left end may not borrow an
    /// ancestor from beyond the anchor.
    pub(super) fn matches_relative(
        &self,
        dom: &Dom,
        anchor: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        let key = (self as *const Self as usize, anchor);
        if let Some(found) = cache.relative.get(&key) {
            return *found;
        }
        let result = if let Some(compound) = self.plain_relative_target() {
            self.matches_plain_relative(compound, dom, anchor, matching, cache)
        } else if self.required_state_absent(dom, matching) {
            false
        } else {
            self.matches_relative_general(dom, anchor, matching, cache)
        };
        cache.relative.insert(key, result);
        result
    }

    fn matches_relative_general(
        &self,
        dom: &Dom,
        anchor: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        let mut frontier = vec![anchor];
        for part in (0..self.parts.len()).rev() {
            let hop = if part + 1 == self.parts.len() {
                self.relative.unwrap_or(Combinator::Descendant)
            } else {
                self.parts[part].1
            };
            // 单个起点的子树和后继兄弟均无重复。多个起点的范围才可能重叠。
            let overlapping = frontier.len() > 1;
            let mut pending = Vec::new();
            for at in frontier.drain(..) {
                match hop {
                    Combinator::Next | Combinator::Subsequent => {
                        pending.extend(dom.sibling(at, 1, true))
                    }
                    _ => pending.extend(dom.children(at).iter().copied()),
                }
            }
            let mut seen = FxHashSet::default();
            while let Some(at) = pending.pop() {
                if overlapping && !seen.insert(at) {
                    continue;
                }
                if self.parts[part]
                    .0
                    .matches_candidate(dom, at, matching, cache)
                {
                    // :has() 只询问是否存在。最后一步首次命中时无需收集其余候选。
                    if part == 0 {
                        return true;
                    }
                    frontier.push(at);
                }
                match hop {
                    Combinator::Descendant | Combinator::None => {
                        pending.extend(dom.children(at).iter().copied())
                    }
                    Combinator::Subsequent => pending.extend(dom.sibling(at, 1, true)),
                    _ => {}
                }
            }
            if frontier.is_empty() {
                break;
            }
        }
        false
    }

    /// The compound whose element the selector picks: its first, kept leftmost.
    pub(super) fn subject(&self) -> &Compound {
        &self.parts[0].0
    }

    /// The part of the element it is about: `None` for the element itself.
    pub(super) fn pseudo_element(&self) -> Option<PseudoElement> {
        self.subject().element
    }

    pub(super) fn specificity(&self) -> (u32, u32, u32) {
        self.parts.iter().fold((0, 0, 0), |sum, (compound, _)| {
            let s = compound.specificity();
            (sum.0 + s.0, sum.1 + s.1, sum.2 + s.2)
        })
    }
}

fn is_field(tag: &str) -> bool {
    matches!(
        tag,
        "input" | "textarea" | "select" | "button" | "option" | "optgroup" | "fieldset"
    )
}

impl Compound {
    pub(super) fn is_pseudo_element(&self) -> bool {
        self.element.is_some() || self.foreign || matches!(self.reach, Reach::Part | Reach::Slotted)
    }

    fn resolve_namespaces(&mut self, namespaces: &HashMap<String, String>) -> bool {
        for attr in &mut self.attrs {
            if let AttrNs::Prefix(prefix) = &attr.ns {
                let Some(uri) = namespaces.get(prefix) else {
                    return false;
                };
                attr.ns = AttrNs::Uri(uri.clone());
            }
        }
        for pseudo in &mut self.pseudo {
            let nested = match pseudo {
                Pseudo::Not(list)
                | Pseudo::Is(list)
                | Pseudo::Where(list)
                | Pseudo::Has(list)
                | Pseudo::HostContext(list)
                | Pseudo::Slotted(list) => Some(list),
                Pseudo::Host(Some(list)) | Pseudo::Nth { of: Some(list), .. } => Some(list),
                _ => None,
            };
            if let Some(list) = nested
                && !list.resolve_namespaces(namespaces)
            {
                return false;
            }
        }
        true
    }

    /// What the compound says of the element itself and nothing of its state: every element it
    /// can match, and more.
    pub(super) fn anchor(&self) -> Compound {
        Compound {
            tag: self.tag.clone(),
            id: self.id.clone(),
            classes: self.classes.clone(),
            attrs: self.attrs.clone(),
            ..Compound::default()
        }
    }

    /// 仅保留直接要求的 :root，由正常匹配逻辑识别各文档根，不把影子根当作文档。
    pub(super) fn has_subject_shape(&self) -> Compound {
        let mut shape = self.anchor();
        if self.reach == Reach::Own && self.pseudo.iter().any(|p| matches!(p, Pseudo::Root)) {
            shape.pseudo.push(Pseudo::Root);
        }
        shape
    }

    /// 只取不依赖作用域或伪类状态的单个正向条件。后代、直接子元素以外的
    /// 关系，以及否定、并集和跨树选择器仍走原有传播。
    pub(super) fn required_descendant(&self) -> Option<&Selector> {
        let list = match self.pseudo.as_slice() {
            [Pseudo::Has(list)]
            | [Pseudo::Root, Pseudo::Has(list)]
            | [Pseudo::Has(list), Pseudo::Root] => list,
            _ => return None,
        };
        let [selector] = list.0.as_slice() else {
            return None;
        };
        (self.reach == Reach::Own
            && selector.plain_relative_target().is_some()
            && !matches!(
                selector.relative,
                Some(Combinator::Next | Combinator::Subsequent)
            ))
        .then_some(selector)
    }

    /// Whether the element has what the compound says of it, and no more is asked.
    pub(super) fn is_on(&self, dom: &Dom, id: NodeId) -> bool {
        let matching = MatchContext::default();
        self.matches_own(dom, id, &matching, &mut MatchMemo::default(), Aside::None)
    }

    pub(super) fn matches(
        &self,
        dom: &Dom,
        id: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        match self.matches_scoped(dom, id, matching, cache) {
            Some(answer) => answer,
            None => self.matches_own(dom, id, matching, cache, Aside::None),
        }
    }

    /// The compound's own conditions on `id`, the pseudo that sent it here set aside.
    pub(super) fn matches_own(
        &self,
        dom: &Dom,
        id: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
        aside: Aside,
    ) -> bool {
        if self.foreign {
            return false;
        }
        let Some(node) = dom.get(id) else {
            return false;
        };
        let NodeKind::Element(tag) = &node.kind else {
            return false;
        };
        if let Some(want) = &self.tag {
            let same = if node.namespace == Namespace::Html {
                want.eq_ignore_ascii_case(tag)
            } else {
                want.as_str() == tag.as_ref() || want.eq_ignore_ascii_case(tag)
            };
            if !same {
                return false;
            }
        }
        if let Some(want) = &self.id
            && node.attr("id") != Some(want.as_str())
        {
            return false;
        }
        if !self.classes.iter().all(|class| node.has_class(class)) {
            return false;
        }
        for attr in &self.attrs {
            if !match_attr(dom, id, node, attr) {
                return false;
            }
        }
        let mut subject = Subject {
            id,
            node,
            tag,
            reach: self.reach,
        };
        for pseudo in &self.pseudo {
            if let (Pseudo::Part(_), Aside::Part(part)) = (pseudo, aside) {
                let Some(node) = dom.get(part) else {
                    return false;
                };
                let Some(tag) = node.tag() else {
                    return false;
                };
                subject = Subject {
                    id: part,
                    node,
                    tag,
                    reach: Reach::Own,
                };
            } else if !pseudo.matches_element(dom, &subject, aside, matching, cache) {
                return false;
            }
        }
        true
    }

    pub(super) fn specificity(&self) -> (u32, u32, u32) {
        let mut out = (
            self.id.is_some() as u32,
            (self.classes.len() + self.attrs.len()) as u32,
            (self.tag.is_some() || self.element.is_some() || self.foreign) as u32,
        );
        for pseudo in &self.pseudo {
            // What the pseudo adds itself, and the selector list it takes, if it counts.
            let (own, list) = match pseudo {
                Pseudo::Where(_) => continue,
                Pseudo::Not(list) | Pseudo::Is(list) | Pseudo::Has(list) => ((0, 0, 0), Some(list)),
                Pseudo::Nth { of, .. } => ((0, 1, 0), of.as_ref()),
                Pseudo::Host(list) => ((0, 1, 0), list.as_ref()),
                Pseudo::Slotted(list) => ((0, 0, 1), Some(list)),
                Pseudo::Part(_) => ((0, 0, 1), None),
                _ => ((0, 1, 0), None),
            };
            let best = list.map(best_specificity).unwrap_or_default();
            out = (
                out.0 + own.0 + best.0,
                out.1 + own.1 + best.1,
                out.2 + own.2 + best.2,
            );
        }
        out
    }
}

fn attr_value<'a>(dom: &Dom, id: NodeId, node: &'a Node, name: &str) -> Option<Cow<'a, str>> {
    match name {
        "style" => dom.get_attr(id, "style").map(Cow::Owned),
        other => node.attr(other).map(Cow::Borrowed),
    }
}

/// HTML §4.16.3 attributes whose values match ASCII case-insensitively by default on HTML elements
/// in HTML documents when no `s`/`i` flag is given.
fn is_html_ci_attr(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "accept-charset"
            | "align"
            | "alink"
            | "axis"
            | "bgcolor"
            | "charset"
            | "checked"
            | "clear"
            | "codetype"
            | "color"
            | "compact"
            | "declare"
            | "defer"
            | "dir"
            | "direction"
            | "disabled"
            | "enctype"
            | "face"
            | "frame"
            | "hreflang"
            | "http-equiv"
            | "lang"
            | "language"
            | "link"
            | "media"
            | "method"
            | "multiple"
            | "nohref"
            | "noresize"
            | "noshade"
            | "nowrap"
            | "readonly"
            | "rel"
            | "rev"
            | "rules"
            | "scope"
            | "scrolling"
            | "selected"
            | "shape"
            | "target"
            | "text"
            | "type"
            | "valign"
            | "valuetype"
            | "vlink"
    )
}

pub(super) fn match_attr(dom: &Dom, id: NodeId, node: &Node, attr: &AttrSelector) -> bool {
    let is_html = dom.in_html_document(id) && node.namespace == Namespace::Html;
    let check_value = |have: &str, has_ns: bool| -> bool {
        let Some((op, want, case)) = &attr.test else {
            return true;
        };
        let ascii_ci = match case {
            AttrCase::Insensitive => true,
            AttrCase::Sensitive => false,
            AttrCase::Default => is_html && !has_ns && is_html_ci_attr(&attr.name),
        };
        if ascii_ci {
            match_attr_op(*op, &have.to_ascii_lowercase(), &want.to_ascii_lowercase())
        } else {
            match_attr_op(*op, have, want)
        }
    };
    let lookup_name: Cow<'_, str> = if is_html {
        Cow::Owned(attr.name.to_ascii_lowercase())
    } else {
        Cow::Borrowed(&attr.name)
    };
    match &attr.ns {
        AttrNs::None => {
            if let Some(have) = attr_value(dom, id, node, &lookup_name)
                && check_value(&have, false)
            {
                return true;
            }
            for (ns, local, val) in dom.ns_attrs(id) {
                if ns.is_empty() && local == lookup_name.as_ref() && check_value(val, false) {
                    return true;
                }
            }
            false
        }
        AttrNs::Any => {
            if let Some(have) = attr_value(dom, id, node, &lookup_name)
                && check_value(&have, false)
            {
                return true;
            }
            for (ns, local, val) in dom.ns_attrs(id) {
                let name_matches = if is_html && ns.is_empty() {
                    local == lookup_name.as_ref()
                } else {
                    local == &attr.name || (is_html && local == lookup_name.as_ref())
                };
                if name_matches && check_value(val, !ns.is_empty()) {
                    return true;
                }
            }
            false
        }
        AttrNs::Uri(want_ns) => {
            for (ns, local, val) in dom.ns_attrs(id) {
                if ns == want_ns && local == &attr.name && check_value(val, !ns.is_empty()) {
                    return true;
                }
            }
            false
        }
        AttrNs::Prefix(_) => false,
    }
}

fn match_attr_op(op: AttrOp, have: &str, want: &str) -> bool {
    match op {
        AttrOp::Equals => have == want,
        AttrOp::Includes => !want.is_empty() && have.split_whitespace().any(|w| w == want),
        AttrOp::DashMatch => {
            have == want
                || (have.starts_with(want) && have.as_bytes().get(want.len()) == Some(&b'-'))
        }
        AttrOp::Prefix => !want.is_empty() && have.starts_with(want),
        AttrOp::Suffix => !want.is_empty() && have.ends_with(want),
        AttrOp::Substring => !want.is_empty() && have.contains(want),
    }
}

/// The parts of an `:nth-*` pseudo-class, taken out of [`Pseudo::Nth`] to be matched.
struct Nth<'a> {
    a: i32,
    b: i32,
    last: bool,
    of_type: bool,
    of: Option<&'a SelectorList>,
}

/// The element a pseudo-class is asked about: its id, its node and its tag.
struct Subject<'a> {
    id: NodeId,
    node: &'a Node,
    tag: &'a str,
    reach: Reach,
}

impl Pseudo {
    /// Whether the pseudo-class holds for the element `subject`, `aside` being the pseudo that
    /// sent the match here.
    #[allow(clippy::too_many_lines)]
    fn matches_element(
        &self,
        dom: &Dom,
        subject: &Subject,
        aside: Aside,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        let Subject {
            id,
            node,
            tag,
            reach,
        } = *subject;
        match self {
            Pseudo::Slotted(_) | Pseudo::Part(_) | Pseudo::Host(_) | Pseudo::HostContext(_) => {
                self.matches_scoped(dom, id, aside, matching, cache)
            }
            Pseudo::Hover => {
                dom.is_hovered(id) || matching.hover_probe.is_some_and(|p| dom.contains(id, p))
            }
            Pseudo::Active => {
                dom.active.is_some_and(|a| dom.contains(id, a))
                    || matching.hover_probe.is_some_and(|p| dom.contains(id, p))
            }
            Pseudo::Focus => dom.has_focus(id),
            Pseudo::FocusVisible => dom.focus_visible && dom.has_focus(id),
            Pseudo::FocusWithin => dom.focus_within(id),
            Pseudo::Checked => checked(dom, id, node, tag),
            Pseudo::Disabled | Pseudo::Enabled => {
                node.namespace == Namespace::Html
                    && is_field(tag)
                    && disabled(dom, id) == matches!(self, Pseudo::Disabled)
            }
            Pseudo::Required => node.attr("required").is_some(),
            Pseudo::Optional => is_field(tag) && node.attr("required").is_none(),
            Pseudo::Valid => {
                super::validity::is_validatable_subject(dom, id, node, tag)
                    && super::validity::is_subject_valid(dom, id, node, tag)
            }
            Pseudo::Invalid => {
                super::validity::is_validatable_subject(dom, id, node, tag)
                    && !super::validity::is_subject_valid(dom, id, node, tag)
            }
            Pseudo::InRange => super::validity::range_status(dom, id, node, tag) == Some(true),
            Pseudo::OutOfRange => super::validity::range_status(dom, id, node, tag) == Some(false),
            Pseudo::ReadOnly => !editable(dom, id),
            Pseudo::ReadWrite => editable(dom, id),
            Pseudo::PlaceholderShown => {
                node.attr("placeholder").is_some() && node.draft().is_some_and(|d| d.is_empty())
            }
            Pseudo::Empty => is_empty(dom, id),
            Pseudo::Root => dom
                .parent(id)
                .is_some_and(|p| matches!(dom.get(p).map(|n| &n.kind), Some(NodeKind::Document))),
            Pseudo::Scope => match matching.scope {
                Some(scope) => scope == id,
                None => dom.parent(id).is_some_and(|p| {
                    matches!(dom.get(p).map(|n| &n.kind), Some(NodeKind::Document))
                }),
            },
            Pseudo::Target => dom.is_target(id),
            Pseudo::Modal => dom.is_modal(id),
            Pseudo::PopoverOpen => dom.is_popover_open(id),
            Pseudo::Fullscreen => dom.is_fullscreen(id),
            Pseudo::Link => matches!(tag, "a" | "area") && node.attr("href").is_some(),
            Pseudo::Defined => node.is_defined(),
            Pseudo::Never => false,
            Pseudo::Default => is_default(dom, id, node, tag),
            Pseudo::Indeterminate => indeterminate(dom, id, node, tag),
            Pseudo::Open => matches!(tag, "details" | "dialog") && node.attr("open").is_some(),
            Pseudo::Nth {
                a,
                b,
                last,
                of_type,
                of,
            } => {
                let spec = Nth {
                    a: *a,
                    b: *b,
                    last: *last,
                    of_type: *of_type,
                    of: of.as_ref(),
                };
                self.matches_nth(dom, id, tag, matching, cache, spec)
            }
            Pseudo::Not(list) => !list.matches_cached(dom, id, matching, cache),
            Pseudo::Is(list) | Pseudo::Where(list) => list.matches_cached(dom, id, matching, cache),
            Pseudo::Has(list) => {
                // :host:has() 查询影子树；:host(:has()) 的参数仍在宿主所在树中匹配。
                let anchor = if reach == Reach::Host {
                    let Some(root) = dom.shadow_root(id) else {
                        return false;
                    };
                    root
                } else {
                    id
                };
                list.0
                    .iter()
                    .any(|selector| selector.matches_relative(dom, anchor, matching, cache))
            }
            Pseudo::Lang(want) => lang_matches(dom, id, want),
            Pseudo::Dir(want) => dir_matches(dom, id, want),
            Pseudo::Heading(levels) => {
                let level = match tag {
                    "h1" => 1,
                    "h2" => 2,
                    "h3" => 3,
                    "h4" => 4,
                    "h5" => 5,
                    "h6" => 6,
                    _ => return false,
                };
                node.namespace == Namespace::Html && (levels.is_empty() || levels.contains(&level))
            }
        }
    }

    /// Whether the `:nth-child` family holds: the element's place among its siblings, counted
    /// once per parent and kept in `cache` under the address of this pseudo-class.
    fn matches_nth(
        &self,
        dom: &Dom,
        id: NodeId,
        tag: &str,
        matching: &MatchContext,
        cache: &mut MatchMemo,
        spec: Nth,
    ) -> bool {
        let Nth {
            a,
            b,
            last,
            of_type,
            of,
        } = spec;
        let Some(parent) = dom.parent(id) else {
            return false;
        };
        let key = (
            self as *const Pseudo as usize,
            parent,
            if of_type {
                tag.to_owned()
            } else {
                String::new()
            },
        );
        if !cache.nth.contains_key(&key) {
            let siblings: Vec<NodeId> = dom
                .children(parent)
                .iter()
                .copied()
                .filter(|c| {
                    dom.get(*c)
                        .is_some_and(|n| n.is_element() && (!of_type || n.tag() == Some(tag)))
                        && of.is_none_or(|of| of.matches_cached(dom, *c, matching, cache))
                })
                .collect();
            let indices = siblings
                .iter()
                .enumerate()
                .map(|(i, node)| {
                    let index = if last {
                        (siblings.len() - i) as i32
                    } else {
                        i as i32 + 1
                    };
                    (*node, index)
                })
                .collect();
            cache.nth.insert(key.clone(), indices);
        }
        cache.nth[&key]
            .get(&id)
            .is_some_and(|index| nth(a, b, *index))
    }
}

/// Whether `:checked` holds: a ticked box or radio, a chosen option.
fn checked(dom: &Dom, id: NodeId, node: &Node, tag: &str) -> bool {
    match tag {
        "input" => node.checked(),
        "option" => dom
            .parent(id)
            .and_then(|p| {
                let select = if dom.get(p).and_then(|n| n.tag()) == Some("optgroup") {
                    dom.parent(p)?
                } else {
                    p
                };
                dom.selected_option(select)
            })
            .is_some_and(|o| o == id),
        _ => false,
    }
}

/// Whether `:empty` holds: no children but comments and empty text.
fn is_empty(dom: &Dom, id: NodeId) -> bool {
    dom.children(id).iter().all(|c| {
        dom.get(*c).is_some_and(|n| match &n.kind {
            NodeKind::Comment(_) | NodeKind::ProcessingInstruction { .. } => true,
            NodeKind::Text(text) => text.is_empty(),
            _ => false,
        })
    })
}

fn lang_matches(dom: &Dom, id: NodeId, ranges: &[String]) -> bool {
    let mut at = Some(id);
    let mut language = "";
    while let Some(node) = at {
        if let Some(lang) = dom.get(node).and_then(|n| n.attr("lang")) {
            language = lang;
            break;
        }
        at = dom.parent(node).or_else(|| dom.shadow_host(node));
    }
    if language.is_empty() {
        return ranges.iter().any(String::is_empty);
    }
    if !language.split('-').all(|part| {
        (1..=8).contains(&part.len()) && part.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }) {
        return false;
    }
    ranges.iter().any(|range| {
        let mut parts = language.split('-');
        let mut wanted = range.split('-');
        let first = wanted.next().unwrap_or_default();
        let primary = parts.next().unwrap_or_default();
        if first != "*" && !primary.eq_ignore_ascii_case(first) {
            return false;
        }
        // RFC 4647 §3.3.2：可以跳过脚本等子标签，但不能跳过单字符扩展边界。
        for target in wanted.filter(|part| *part != "*") {
            loop {
                let Some(part) = parts.next() else {
                    return false;
                };
                if part.eq_ignore_ascii_case(target) {
                    break;
                }
                if part.len() == 1 {
                    return false;
                }
            }
        }
        true
    })
}

/// Whether `:dir(want)` holds: the element's directionality is `want`.
fn dir_matches(dom: &Dom, id: NodeId, want: &str) -> bool {
    let has = match dom.directionality(id) {
        crate::dom::TextDirection::Ltr => "ltr",
        crate::dom::TextDirection::Rtl => "rtl",
    };
    want.eq_ignore_ascii_case(has)
}

/// The specificity of the most specific selector of `list`.
fn best_specificity(list: &SelectorList) -> (u32, u32, u32) {
    list.0
        .iter()
        .map(Selector::specificity)
        .max()
        .unwrap_or_default()
}

fn nth(a: i32, b: i32, index: i32) -> bool {
    if a == 0 {
        return index == b;
    }
    let (n, a) = (i64::from(index) - i64::from(b), i64::from(a));
    n % a == 0 && n / a >= 0
}

/// `:disabled` 也反映选项所属的 select 是否实际禁用。
pub(super) fn disabled(dom: &Dom, id: NodeId) -> bool {
    match dom.get(id).and_then(|n| n.tag()) {
        Some("option" | "optgroup") => dom.css_option_or_optgroup_disabled(id),
        _ => dom.is_disabled(id),
    }
}

fn editable(dom: &Dom, id: NodeId) -> bool {
    let Some(node) = dom.get(id) else {
        return false;
    };
    match node.tag() {
        Some("input" | "textarea") => node.attr("readonly").is_none() && !disabled(dom, id),
        _ => dom.is_editable(id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_selectors_short_circuit_only_at_the_last_step() {
        let mut dom = Dom::new();
        let anchor = dom.create_element("section");
        let blank = dom.create_text(" ");
        let after = dom.create_element("aside");
        let last = dom.create_element("footer");
        let branch = dom.create_element("div");
        let nested = dom.create_element("div");
        let leaf = dom.create_element("em");
        let other = dom.create_element("div");
        for child in [anchor, blank, after, last] {
            dom.append(dom.body, child);
        }
        dom.append(anchor, branch);
        dom.append(branch, nested);
        dom.append(nested, leaf);
        dom.append(anchor, other);
        for (query, expected) in [
            (":has(em)", true),
            (":has(> em)", false),
            (":has(> div em)", true),
            (":has(div div > em)", true),
            (":has(div :is(i, em))", true),
            (":has(div strong)", false),
            (":has(+ aside)", true),
            (":has(+ footer)", false),
            (":has(+ aside + footer)", true),
            (":has(~ footer)", true),
            (":has(footer)", false),
            (":has(+ aside em)", false),
        ] {
            let list = SelectorList::parse(query).expect("valid relative selector");
            let mut cache = MatchMemo::default();
            for _ in 0..2 {
                assert_eq!(
                    list.matches_cached(&dom, anchor, &MatchContext::default(), &mut cache),
                    expected,
                    "{query}"
                );
            }
        }
    }
}
