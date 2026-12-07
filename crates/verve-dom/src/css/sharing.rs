//! Sibling style sharing cache for the cascade walk.
//!
//! Two element siblings under the same parent with identical tag, namespace, `ElementData`
//! (attributes, classes, inline style), `:empty` state (when active stylesheets read `:empty`),
//! no active interactive/shadow/form state, and no candidate sibling-sensitive rule matching
//! their parent's ancestor Bloom filter produce the exact same cascaded `Style`, pointer
//! sensitivity, and pseudo-element parts. Sharing reuses the first sibling's result directly,
//! skipping selector matching, sorting, declaration application, and interning.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use super::bloom::Bloom;
use super::pseudo::PseudoElement;
use super::selector::MatchCache;
use super::style::Style;
use super::styler::Styler;
use crate::dom::{Dom, ElementData, Namespace, Node, NodeId, NodeKind};
use crate::fxhash::FxHasher;

/// Maximum distinct sibling shapes cached per parent level.
const MAX_SIBLING_SLOTS: usize = 16;

/// Cached cascade output reused across identical siblings.
#[derive(Clone)]
pub(super) struct SharedSibling {
    pub(super) style: Arc<Style>,
    pub(super) pointer: bool,
    pub(super) parts: Vec<(PseudoElement, Arc<Style>)>,
}

struct SiblingKey {
    hash: u64,
    namespace: Namespace,
    tag: Arc<str>,
    element_data: Option<Arc<ElementData>>,
    is_empty: bool,
}

impl SiblingKey {
    fn matches(
        &self,
        hash: u64,
        namespace: Namespace,
        tag: &str,
        data: Option<&Arc<ElementData>>,
        is_empty: bool,
    ) -> bool {
        self.hash == hash
            && self.namespace == namespace
            && self.is_empty == is_empty
            && self.tag.as_ref() == tag
            && match (&self.element_data, data) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
                _ => false,
            }
    }
}

struct ParentLevel {
    parent: NodeId,
    inherited: Arc<Style>,
    root_font_bits: u32,
    root_lh_bits: u32,
    any_sibling_active: bool,
    entries: Vec<(SiblingKey, SharedSibling)>,
}

/// Result of probing [`SiblingCache`] for an element.
pub(super) enum SiblingProbe {
    /// Element cannot participate in sibling style sharing.
    Ineligible,
    /// Exact match against an already-styled sibling under the same parent.
    Hit(SharedSibling),
    /// Eligible element with no cached sibling yet; caller may insert after computing.
    Miss(PendingSibling),
}

/// Token returned on a cache miss so the computed result can be inserted into the right level.
pub(super) struct PendingSibling {
    level_idx: usize,
    parent: NodeId,
    key: SiblingKey,
}

/// DFS ancestor-stack sibling style sharing cache.
///
/// Keeping one level per active ancestor on the current DFS path ensures that descending into a
/// card's children and returning to the next card preserves the card list's cached siblings
/// without per-parent heap churn.
#[derive(Default)]
pub(super) struct SiblingCache {
    levels: Vec<ParentLevel>,
    free_entries: Vec<Vec<(SiblingKey, SharedSibling)>>,
}

impl SiblingCache {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn probe(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        cache: &mut MatchCache,
        id: NodeId,
        node: &Node,
        inherited: &Arc<Style>,
        root: bool,
        root_metrics_bits: (u32, u32),
    ) -> SiblingProbe {
        if root {
            return SiblingProbe::Ineligible;
        }
        let NodeKind::Element(tag) = &node.kind else {
            return SiblingProbe::Ineligible;
        };
        let Some(parent) = dom.flat_parent(id) else {
            return SiblingProbe::Ineligible;
        };
        if !is_eligible_element(dom, styler, id, node, tag) {
            return SiblingProbe::Ineligible;
        }
        let bloom = styler.uses_ancestors().then(|| cache.ancestors.of(dom, id));
        let level_idx = self.sync_level(dom, styler, parent, inherited, root_metrics_bits, bloom);
        let any_active = self.levels[level_idx].any_sibling_active;
        if styler.may_match_sibling_sensitive(node, bloom, any_active) {
            return SiblingProbe::Ineligible;
        }
        let is_empty = styler.features().empty && is_node_empty(dom, id);
        let data = node.element_data();
        let hash = sibling_hash(node.namespace, tag, data, is_empty);
        if let Some((_, hit)) = self.levels[level_idx]
            .entries
            .iter()
            .find(|(key, _)| key.matches(hash, node.namespace, tag, data, is_empty))
        {
            return SiblingProbe::Hit(hit.clone());
        }
        SiblingProbe::Miss(PendingSibling {
            level_idx,
            parent,
            key: SiblingKey {
                hash,
                namespace: node.namespace,
                tag: Arc::clone(tag),
                element_data: data.cloned(),
                is_empty,
            },
        })
    }

    pub(super) fn insert(&mut self, pending: PendingSibling, result: SharedSibling) {
        let Some(level) = self.levels.get_mut(pending.level_idx) else {
            return;
        };
        if level.parent != pending.parent {
            return;
        }
        if level.entries.len() < MAX_SIBLING_SLOTS {
            level.entries.push((pending.key, result));
        }
    }

    fn sync_level(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        parent: NodeId,
        inherited: &Arc<Style>,
        (root_font_bits, root_lh_bits): (u32, u32),
        bloom: Option<&Bloom>,
    ) -> usize {
        let matches_level = |level: &ParentLevel| {
            level.parent == parent
                && Arc::ptr_eq(&level.inherited, inherited)
                && level.root_font_bits == root_font_bits
                && level.root_lh_bits == root_lh_bits
        };
        if self.levels.last().is_some_and(matches_level) {
            return self.levels.len() - 1;
        }
        if let Some(pos) = self.levels.iter().rposition(|l| l.parent == parent) {
            self.pop_to(pos + 1);
            if matches_level(&self.levels[pos]) {
                return pos;
            }
            self.pop_to(pos);
        } else if let Some(grand) = dom.flat_parent(parent)
            && let Some(pos) = self.levels.iter().rposition(|l| l.parent == grand)
        {
            self.pop_to(pos + 1);
        } else {
            self.pop_to(0);
        }
        let entries = self.free_entries.pop().unwrap_or_default();
        let any_sibling_active = styler.any_sibling_sensitive_active(bloom);
        self.levels.push(ParentLevel {
            parent,
            inherited: Arc::clone(inherited),
            root_font_bits,
            root_lh_bits,
            any_sibling_active,
            entries,
        });
        self.levels.len() - 1
    }

    fn pop_to(&mut self, len: usize) {
        while self.levels.len() > len {
            if let Some(mut level) = self.levels.pop() {
                level.entries.clear();
                self.free_entries.push(level.entries);
            }
        }
    }
}

fn is_eligible_element(dom: &Dom, styler: &Styler, id: NodeId, node: &Node, tag: &str) -> bool {
    if node.control().is_some()
        || is_form_or_special_tag(tag)
        || node.attr("contenteditable").is_some()
        || node.attr("dir").is_some()
    {
        return false;
    }
    if dom.shadow_root(id).is_some()
        || dom.assigned_slot(id).is_some()
        || dom.shadow_host(dom.root_of(id)).is_some()
    {
        return false;
    }
    if dom.is_hovered(id)
        || dom.has_focus(id)
        || dom.focus_within(id)
        || dom.active.is_some_and(|a| dom.contains(id, a))
        || dom.is_target(id)
        || dom.is_in_top_layer(id)
    {
        return false;
    }
    if styler.features().has && styler.features().is_has_subject(dom, id) {
        return false;
    }
    true
}

fn is_form_or_special_tag(tag: &str) -> bool {
    matches!(
        tag,
        "input"
            | "textarea"
            | "select"
            | "option"
            | "optgroup"
            | "button"
            | "fieldset"
            | "progress"
            | "meter"
            | "form"
            | "details"
            | "dialog"
            | "bdi"
    )
}

fn is_node_empty(dom: &Dom, id: NodeId) -> bool {
    dom.children(id).iter().all(|c| {
        dom.get(*c).is_some_and(|n| match &n.kind {
            NodeKind::Comment(_) | NodeKind::ProcessingInstruction { .. } => true,
            NodeKind::Text(text) => text.is_empty(),
            _ => false,
        })
    })
}

fn sibling_hash(
    namespace: Namespace,
    tag: &str,
    data: Option<&Arc<ElementData>>,
    is_empty: bool,
) -> u64 {
    let mut hasher = FxHasher::default();
    namespace.hash(&mut hasher);
    tag.hash(&mut hasher);
    is_empty.hash(&mut hasher);
    if let Some(data) = data {
        data.attrs.len().hash(&mut hasher);
        for (k, v) in &data.attrs {
            k.as_ref().hash(&mut hasher);
            if k.as_ref() != "style" || !data.style_attr_dirty {
                v.as_ref().hash(&mut hasher);
            }
        }
        data.classes.len().hash(&mut hasher);
        for c in &data.classes {
            c.as_ref().hash(&mut hasher);
        }
        data.style.len().hash(&mut hasher);
        for (k, v) in &data.style {
            k.as_ref().hash(&mut hasher);
            v.as_ref().hash(&mut hasher);
        }
        data.important.len().hash(&mut hasher);
        for k in &data.important {
            k.as_ref().hash(&mut hasher);
        }
    }
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::super::{Computed, Environment, Origin, Sheet, Styler, USER_AGENT_SHEET};
    use crate::dom::Dom;

    #[test]
    fn sibling_sharing_respects_sibling_combinators_empty_has_and_revert() {
        let mut dom = Dom::new();
        let list = dom.create_element("div");
        dom.set_attr(list, "class", "list");
        dom.append(dom.body, list);
        let mut items = Vec::new();
        for i in 0..4 {
            let card = dom.create_element("div");
            dom.set_attr(card, "class", "card");
            if i == 2 {
                let badge = dom.create_element("span");
                dom.set_attr(badge, "class", "badge");
                dom.append(card, badge);
            } else if i == 3 {
                let txt = dom.create_text("non-empty");
                dom.append(card, txt);
            }
            dom.append(list, card);
            items.push(card);
        }
        let spaced = dom.create_element("div");
        dom.set_attr(spaced, "class", "space-y-4");
        dom.append(dom.body, spaced);
        let s0 = dom.create_element("div");
        let s1 = dom.create_element("div");
        dom.append(spaced, s0);
        dom.append(spaced, s1);

        let css = "@layer a, b;\n\
            @layer a { .rev { color: rgb(1, 2, 3); padding-left: 4px; } }\n\
            @layer b { .rev { color: revert-layer; } }\n\
            .space-y-4 > :not([hidden]) ~ :not([hidden]) { margin-top: 16px; }\n\
            .card { color: rgb(10, 10, 10); }\n\
            .card:empty { padding-top: 2px; }\n\
            .card:has(.badge) { border-top-width: 3px; }\n";
        let ua = Sheet::parse(USER_AGENT_SHEET);
        let author = Sheet::parse(css);
        let env = Environment::default();
        let styler = Styler::new(
            &[
                (Origin::UserAgent, &ua, dom.document),
                (Origin::Author, &author, dom.document),
            ],
            &env,
        );
        let computed = Computed::cascade(&dom, &styler);
        assert_eq!(computed.get(items[0], "padding-top"), Some("2px"));
        assert_eq!(computed.get(items[1], "padding-top"), Some("2px"));
        assert_eq!(computed.get(items[2], "padding-top"), None);
        assert_eq!(computed.get(items[2], "border-top-width"), Some("3px"));
        assert_eq!(computed.get(items[0], "border-top-width"), None);
        assert_eq!(computed.get(items[3], "padding-top"), None);
        assert_eq!(computed.get(s0, "margin-top"), None);
        assert_eq!(computed.get(s1, "margin-top"), Some("16px"));
    }
}
