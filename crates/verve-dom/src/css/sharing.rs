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
use crate::fxhash::{FxHashMap, FxHasher};

/// Maximum distinct sibling shapes cached per direct `NodeId` parent level.
const MAX_SIBLING_SLOTS: usize = 16;
/// Maximum cross-parent cousin groups tracked in one cascade pass.
const MAX_COUSIN_GROUPS: usize = 256;
/// Maximum distinct child shapes cached across all cousin groups combined.
const MAX_TOTAL_COUSIN_ENTRIES: usize = 2048;
/// Maximum hash collision chain entries kept per hash bucket in a cousin group.
const MAX_COUSIN_BUCKET_LEN: usize = 4;

/// Cached cascade output reused across identical siblings or cousins.
#[derive(Clone)]
pub(super) struct SharedSibling {
    pub(super) style: Arc<Style>,
    pub(super) pointer: bool,
    pub(super) parts: Vec<(PseudoElement, Arc<Style>)>,
    /// 主体和匹配的伪元素的合并依赖，兄弟与跨父级复用都需要恢复。
    pub(super) used_viewport: super::reach::Axes,
}

struct StoredSibling {
    key: SiblingKey,
    result: SharedSibling,
    /// Non-zero prototype group id identifying elements with identical ancestor chain and data,
    /// enabling their children to share styles across sibling parents (cousin style sharing).
    group: u32,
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
    entries: Vec<StoredSibling>,
}

struct CousinGroupLevel {
    inherited: Arc<Style>,
    root_font_bits: u32,
    root_lh_bits: u32,
    any_sibling_active: bool,
    any_cousin_active: bool,
    entries: FxHashMap<u64, Vec<StoredSibling>>,
}

/// Where a [`PendingSibling`] will be stored after its cascade completes.
enum PendingTarget {
    Direct { level_idx: usize, parent: NodeId },
    Cousin { group: u32 },
}

/// Result of probing [`SiblingCache`] for an element.
pub(super) enum SiblingProbe {
    /// Element cannot participate in sibling style sharing.
    Ineligible,
    /// Exact match against an already-styled sibling or cousin.
    Hit(SharedSibling),
    /// Eligible element with no cached sibling yet; caller may insert after computing.
    Miss(PendingSibling),
}

/// Token returned on a cache miss so the computed result can be inserted into the right level.
pub(super) struct PendingSibling {
    node: NodeId,
    has_children: bool,
    target: PendingTarget,
    key: SiblingKey,
}

/// DFS ancestor-stack sibling & cousin style sharing cache.
///
/// Keeping one level per active ancestor on the current DFS path handles identical siblings under
/// the same parent. Assigning a shared `group` id to each cached prototype additionally lets
/// descendants of identical sibling parents (e.g. `.row > .name` across 2000 rows) reuse child
/// styles in O(1) across parents whenever no ancestor-sibling-sensitive rule applies.
#[derive(Default)]
pub(super) struct SiblingCache {
    levels: Vec<ParentLevel>,
    free_entries: Vec<Vec<StoredSibling>>,
    /// Active DFS ancestor chain `(node_id, group_id)` where `group_id == 0` marks an ancestor
    /// that did not participate in sharing (e.g. hovered, container, or ineligible).
    active_groups: Vec<(NodeId, u32)>,
    /// Persistent cross-parent child caches keyed by parent's non-zero prototype `group_id`.
    cousin_groups: FxHashMap<u32, CousinGroupLevel>,
    next_group_id: u32,
    total_cousin_entries: usize,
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
            self.active_groups.clear();
            self.active_groups.push((id, 0));
            return SiblingProbe::Ineligible;
        }
        let NodeKind::Element(tag) = &node.kind else {
            return SiblingProbe::Ineligible;
        };
        let Some(parent) = dom.flat_parent(id) else {
            return SiblingProbe::Ineligible;
        };
        let parent_group = self.sync_active_parent(dom, parent);
        if !is_eligible_element(dom, styler, id, node, tag) {
            self.active_groups.push((id, 0));
            return SiblingProbe::Ineligible;
        }
        let need_bloom = styler.uses_ancestors() && styler.has_sibling_or_cousin_buckets();
        let bloom = need_bloom.then(|| cache.ancestors.of(dom, id));
        let is_empty = styler.features().empty && is_node_empty(dom, id);
        let data = node.element_data();

        // Cross-parent cousin sharing path when our parent belongs to a shared sibling group.
        if parent_group != 0 {
            let group_ready =
                self.ensure_cousin_group(styler, parent_group, inherited, root_metrics_bits, bloom);
            if group_ready {
                let level = &self.cousin_groups[&parent_group];
                let sensitive =
                    styler.may_match_sibling_sensitive(node, bloom, level.any_sibling_active)
                        || styler.may_match_cousin_sensitive(node, bloom, level.any_cousin_active);
                if sensitive {
                    self.active_groups.push((id, 0));
                    return SiblingProbe::Ineligible;
                }
                let hash = sibling_hash(node.namespace, tag, data, is_empty);
                if let Some(bucket) = level.entries.get(&hash)
                    && let Some(hit) = bucket
                        .iter()
                        .find(|entry| entry.key.matches(hash, node.namespace, tag, data, is_empty))
                {
                    let result = hit.result.clone();
                    let group = hit.group;
                    self.active_groups.push((id, group));
                    return SiblingProbe::Hit(result);
                }
                self.active_groups.push((id, 0));
                return SiblingProbe::Miss(PendingSibling {
                    node: id,
                    has_children: !node.children().is_empty(),
                    target: PendingTarget::Cousin {
                        group: parent_group,
                    },
                    key: SiblingKey {
                        hash,
                        namespace: node.namespace,
                        tag: Arc::clone(tag),
                        element_data: data.cloned(),
                        is_empty,
                    },
                });
            }
        }

        // Direct per-parent sibling sharing path.
        let level_idx = self.sync_level(dom, styler, parent, inherited, root_metrics_bits, bloom);
        let any_active = self.levels[level_idx].any_sibling_active;
        if styler.may_match_sibling_sensitive(node, bloom, any_active) {
            self.active_groups.push((id, 0));
            return SiblingProbe::Ineligible;
        }
        let hash = sibling_hash(node.namespace, tag, data, is_empty);
        if let Some(hit) = self.levels[level_idx]
            .entries
            .iter()
            .find(|entry| entry.key.matches(hash, node.namespace, tag, data, is_empty))
        {
            let result = hit.result.clone();
            let group = hit.group;
            self.active_groups.push((id, group));
            return SiblingProbe::Hit(result);
        }
        self.active_groups.push((id, 0));
        SiblingProbe::Miss(PendingSibling {
            node: id,
            has_children: !node.children().is_empty(),
            target: PendingTarget::Direct { level_idx, parent },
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
        let group = if pending.has_children {
            self.alloc_group_id()
        } else {
            0
        };
        let stored = StoredSibling {
            key: pending.key,
            result,
            group,
        };
        let inserted = match pending.target {
            PendingTarget::Direct { level_idx, parent } => {
                if let Some(level) = self.levels.get_mut(level_idx)
                    && level.parent == parent
                    && level.entries.len() < MAX_SIBLING_SLOTS
                {
                    level.entries.push(stored);
                    true
                } else {
                    false
                }
            }
            PendingTarget::Cousin {
                group: parent_group,
            } => {
                if self.total_cousin_entries < MAX_TOTAL_COUSIN_ENTRIES
                    && let Some(level) = self.cousin_groups.get_mut(&parent_group)
                {
                    let bucket = level.entries.entry(stored.key.hash).or_default();
                    if bucket.len() < MAX_COUSIN_BUCKET_LEN {
                        bucket.push(stored);
                        self.total_cousin_entries += 1;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        if inserted
            && group != 0
            && let Some((last_node, last_group)) = self.active_groups.last_mut()
            && *last_node == pending.node
        {
            *last_group = group;
        }
    }

    fn alloc_group_id(&mut self) -> u32 {
        if (self.next_group_id as usize) >= MAX_COUSIN_GROUPS {
            return 0;
        }
        self.next_group_id += 1;
        self.next_group_id
    }

    fn sync_active_parent(&mut self, dom: &Dom, parent: NodeId) -> u32 {
        if let Some(&(top, group)) = self.active_groups.last()
            && top == parent
        {
            return group;
        }
        if let Some(pos) = self.active_groups.iter().rposition(|&(n, _)| n == parent) {
            self.active_groups.truncate(pos + 1);
            return self.active_groups[pos].1;
        }
        if let Some(grand) = dom.flat_parent(parent)
            && let Some(pos) = self.active_groups.iter().rposition(|&(n, _)| n == grand)
        {
            self.active_groups.truncate(pos + 1);
            self.active_groups.push((parent, 0));
            return 0;
        }
        self.active_groups.clear();
        self.active_groups.push((parent, 0));
        0
    }

    fn ensure_cousin_group(
        &mut self,
        styler: &Styler,
        group: u32,
        inherited: &Arc<Style>,
        (root_font_bits, root_lh_bits): (u32, u32),
        bloom: Option<&Bloom>,
    ) -> bool {
        if let Some(existing) = self.cousin_groups.get(&group) {
            return Arc::ptr_eq(&existing.inherited, inherited)
                && existing.root_font_bits == root_font_bits
                && existing.root_lh_bits == root_lh_bits;
        }
        if self.cousin_groups.len() >= MAX_COUSIN_GROUPS {
            return false;
        }
        self.cousin_groups.insert(
            group,
            CousinGroupLevel {
                inherited: Arc::clone(inherited),
                root_font_bits,
                root_lh_bits,
                any_sibling_active: styler.any_sibling_sensitive_active(bloom),
                any_cousin_active: styler.any_cousin_sensitive_active(bloom),
                entries: FxHashMap::default(),
            },
        );
        true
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
        || (styler.features().defined
            && node.namespace == Namespace::Html
            && crate::dom::is_custom_element_name(tag))
        || is_form_or_special_tag(tag)
        || node.attr("contenteditable").is_some()
        || node.attr("dir").is_some()
    {
        return false;
    }
    // A picture is as big as its `<source>` says, which another of the same attributes may not be.
    let in_picture =
        |id| dom.parent(id).and_then(|parent| dom.get(parent)?.tag()) == Some("picture");
    if tag == "img" && in_picture(id) {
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
        let ua = Sheet::of_user_agent(USER_AGENT_SHEET);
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

    #[test]
    fn cousin_sharing_handles_nested_rows_and_respects_ancestor_nth_sibling_and_hover() {
        let mut dom = Dom::new();
        let list = dom.create_element("div");
        dom.set_attr(list, "class", "list");
        dom.append(dom.body, list);
        let mut labels = Vec::new();
        let mut badges = Vec::new();
        let mut rows = Vec::new();
        for _ in 0..4 {
            let row = dom.create_element("div");
            dom.set_attr(row, "class", "row");
            let label = dom.create_element("span");
            dom.set_attr(label, "class", "label");
            let inner = dom.create_element("b");
            dom.set_attr(inner, "class", "b");
            dom.append(label, inner);
            let badge = dom.create_element("span");
            dom.set_attr(badge, "class", "badge");
            dom.append(row, label);
            dom.append(row, badge);
            dom.append(list, row);
            rows.push(row);
            labels.push(label);
            badges.push(badge);
        }
        // Hover row[2] to verify hovered parent never shares child styles with unhovered rows.
        dom.set_hovered(vec![labels[2], rows[2], list, dom.body, dom.html]);

        let css = "\
            .row { color: rgb(1, 2, 3); }\n\
            .row .label { font-weight: 600; }\n\
            .row:nth-child(even) .badge { color: rgb(200, 0, 0); }\n\
            .row:hover .label { color: rgb(0, 0, 200); }\n\
            .row + .row .label .b { letter-spacing: 2px; }\n";
        let ua = Sheet::of_user_agent(USER_AGENT_SHEET);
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
        // Ancestor :nth-child(even) on .badge must distinguish odd vs even rows.
        assert_eq!(computed.get(badges[0], "color"), Some("rgb(1, 2, 3)"));
        assert_eq!(computed.get(badges[1], "color"), Some("rgb(200, 0, 0)"));
        assert_eq!(computed.get(badges[2], "color"), Some("rgb(1, 2, 3)"));
        assert_eq!(computed.get(badges[3], "color"), Some("rgb(200, 0, 0)"));
        // Hovered row[2] must style its label blue without contaminating row[0]/row[1]/row[3].
        assert_eq!(computed.get(labels[0], "color"), Some("rgb(1, 2, 3)"));
        assert_eq!(computed.get(labels[1], "color"), Some("rgb(1, 2, 3)"));
        assert_eq!(computed.get(labels[2], "color"), Some("rgb(0, 0, 200)"));
        assert_eq!(computed.get(labels[3], "color"), Some("rgb(1, 2, 3)"));
        // Ancestor `.row + .row` must apply to nested `.b` in rows 1..3 but not row 0.
        let b0 = dom.children(labels[0])[0];
        let b1 = dom.children(labels[1])[0];
        assert_eq!(computed.get(b0, "letter-spacing"), None);
        assert_eq!(computed.get(b1, "letter-spacing"), Some("2px"));
    }
}
