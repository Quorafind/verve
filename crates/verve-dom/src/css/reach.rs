//! Incremental restyle reachability: which DOM nodes a set of pending mutations can affect, and
//! whether an ancestor's cached cascaded style is still clean.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::cascade::{Computed, Style};
use super::styler::{AfterReader, Features};
use crate::dom::marks::Touch;
use crate::dom::{Dom, NodeId};
use crate::fxhash::{FxHashMap, FxHashSet};

#[cfg(test)]
mod tests;

/// 在单位折算成像素前记录物理轴。逻辑单位、媒体条件等无法单独判定的依赖保留双轴。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Axes(u8);

impl Axes {
    pub(super) const WIDTH: Self = Self(1);
    pub(super) const HEIGHT: Self = Self(2);
    pub(super) const BOTH: Self = Self(3);
    pub(super) const CQ_WIDTH: Self = Self(4);
    pub(super) const CQ_HEIGHT: Self = Self(8);
    pub(super) const CONTAINER: Self = Self(12);
    pub(super) const ALL: Self = Self(15);

    /// 未实测时沿用视口回退。border-box 容器的内容高度还会扣除
    /// 按宽度计算的百分比内边距，因此 cqh 需保留两个方向。
    pub(super) fn viewport_axes(self) -> Self {
        if self.intersects(Self::CQ_HEIGHT) {
            Self::BOTH
        } else if self.intersects(Self::CQ_WIDTH) {
            Self(self.0 | Self::WIDTH.0)
        } else {
            self
        }
    }

    pub(super) fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl std::ops::BitOrAssign for Axes {
    fn bitor_assign(&mut self, other: Self) {
        self.0 |= other.0;
    }
}

/// 依赖视口或容器的元素（包括伪元素宿主），以及布局需要回传尺寸的容器。
#[derive(Clone, Default)]
pub(super) struct Viewport {
    pub(super) nodes: FxHashMap<NodeId, Axes>,
    pub(super) containers: FxHashSet<NodeId>,
}

/// 布局测量的反馈只影响发生变化的容器内的查询，窗口调整按轴筛选。
#[derive(Clone)]
pub(super) enum ViewportChange {
    /// 合并同一帧内先后翻转的媒体规则，即使最终又回到了旧宽度。
    Resize(FxHashSet<NodeId>, Axes),
    Measured(FxHashMap<NodeId, Axes>),
}

impl ViewportChange {
    fn affects(&self, dom: &Dom, id: NodeId, used: Axes, stable: Option<&Computed>) -> bool {
        let changed = match self {
            Self::Resize(media, axes) => {
                if used.intersects(*axes) {
                    return true;
                }
                if !used.viewport_axes().intersects(*axes) {
                    return false;
                }
                // 仅省去独立的重算根。祖先改字体、容器类型或查询条件时，
                // 仍由原来的子树遍历传播，未实测的轴继续依赖视口。
                let Some(computed) = stable.filter(|_| media.is_empty()) else {
                    return true;
                };
                return [Axes::CQ_WIDTH, Axes::CQ_HEIGHT].into_iter().any(|axis| {
                    used.intersects(axis)
                        && axis.viewport_axes().intersects(*axes)
                        && computed.measured_source(dom, id, axis).is_none()
                });
            }
            Self::Measured(changed) => changed,
        };
        if let Some(computed) = stable
            && matches!(used, Axes::CQ_WIDTH | Axes::CQ_HEIGHT)
            && let Some(source) = computed.measured_source(dom, id, used)
        {
            return changed
                .get(&source)
                .is_some_and(|axes| used.intersects(*axes));
        }
        let mut parent = dom.flat_parent(id);
        while let Some(p) = parent {
            if changed.contains_key(&p) {
                return true;
            }
            parent = dom.flat_parent(p);
        }
        false
    }
}

impl Viewport {
    pub(super) fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.containers.is_empty()
    }

    pub(super) fn record(target: &mut Arc<Self>, id: NodeId, used: Axes, container: bool) {
        if container == target.containers.contains(&id)
            && used == target.nodes.get(&id).copied().unwrap_or_default()
        {
            return;
        }
        let deps = Arc::make_mut(target);
        if used == Axes::default() {
            deps.nodes.remove(&id);
        } else {
            deps.nodes.insert(id, used);
        }
        if container {
            deps.containers.insert(id);
        } else {
            deps.containers.remove(&id);
        }
    }
}

/// How a restyle root should traverse its descendants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RootMode {
    /// Recompute the root and everything below it without pruning.
    Whole,
    /// Recompute the root, descending into children only when its own style changed.
    Prune,
    /// Local style input changed: recompute the root, descending into children only when an
    /// inherited, custom, or explicitly-`inherit`ed property changed.
    StyleOnly,
}

/// What a change reaches: the roots to work out again.
#[derive(Default)]
struct Reached {
    previous_misses: [Option<NodeId>; 2],
    misses: [Option<NodeId>; 2],
    /// Worked out with everything below.
    whole: Vec<NodeId>,
    /// Worked out alone, and below only if the style came out different.
    own: Vec<NodeId>,
    /// Worked out alone, and below only if inheritable/custom properties came out different.
    style_only: Vec<NodeId>,
    seen_whole: HashSet<NodeId>,
    seen_own: HashSet<NodeId>,
    seen_style: HashSet<NodeId>,
    /// Parents whose child list changed structurally (`Touch::Children`), mapped to the lowest
    /// raw child index that moved: resolved once per parent instead of once per inserted child.
    children_from: HashMap<NodeId, usize>,
    /// Parents whose element children had attribute/class/state mutations that can reach siblings
    /// through `+`, `~`, or `:nth-*(of S)`.
    attr_siblings: HashMap<NodeId, Vec<NodeId>>,
    /// The elements whose siblings before them were taken, with `:has(+ x)`.
    before: HashSet<NodeId>,
}

impl Reached {
    fn viewport(
        &mut self,
        dom: &Dom,
        computed: &Computed,
        change: &ViewportChange,
        clean_dom: bool,
    ) {
        let viewport = &computed.viewport;
        let stable = (clean_dom && computed.has_measurements()).then_some(computed);
        // 视口计算值改变没有写入 DOM。与真实变更一起按树深度排序。
        let frame = |&id: &NodeId| {
            // iframe 会引入独立的文档根和坐标系，保留整棵子文档的重算。
            if dom.exists(id) && dom.iframe_document(id).is_some() && dom.is_connected(id) {
                self.whole(id);
            }
        };
        match change {
            ViewportChange::Resize(media, _) => {
                viewport.containers.iter().for_each(frame);
                for &id in media {
                    if dom.exists(id) && dom.is_connected(id) {
                        if id == dom.html {
                            self.whole(id);
                        } else {
                            self.style_only(id);
                        }
                    }
                }
            }
            ViewportChange::Measured(changed) => changed.keys().for_each(frame),
        }
        for (&id, &used) in &viewport.nodes {
            if dom.exists(id) && change.affects(dom, id, used, stable) && dom.is_connected(id) {
                self.style_only(id);
            }
        }
    }

    fn whole(&mut self, id: NodeId) {
        if self.seen_whole.insert(id) {
            self.whole.push(id);
        }
    }

    fn own(&mut self, id: NodeId) {
        if self.seen_own.insert(id) {
            self.own.push(id);
        }
    }

    fn style_only(&mut self, id: NodeId) {
        if self.seen_style.insert(id) {
            self.style_only.push(id);
        }
    }

    /// Defers sibling reachability for an attribute/class/state change on `id` so that all
    /// changed children of a parent are resolved in a single O(N) pass.
    fn note_attr_sibling(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        if !features.has_attr_sibling_reach() {
            return;
        }
        if let Some(parent) = dom.parent(id) {
            self.attr_siblings.entry(parent).or_default().push(id);
        }
    }

    /// Resolves all deferred per-parent structural and attribute sibling expansions once per
    /// parent, eliminating O(N*M) rescans when many children change in the same parent.
    fn resolve_siblings(&mut self, dom: &Dom, features: &Features, uses_sibling_fn: bool) {
        let mut parents: Vec<NodeId> = self.children_from.keys().copied().collect();
        for &parent in self.attr_siblings.keys() {
            if !self.children_from.contains_key(&parent) {
                parents.push(parent);
            }
        }
        for parent in parents {
            if self.seen_whole.contains(&parent) {
                continue;
            }
            let raw_children = dom.children(parent);
            let mut elements: Vec<NodeId> = Vec::with_capacity(raw_children.len());
            let raw_from = self.children_from.get(&parent).copied();
            let mut struct_split: Option<usize> = None;
            for (raw_idx, &child) in raw_children.iter().enumerate() {
                if raw_from == Some(raw_idx) {
                    struct_split = Some(elements.len());
                }
                if dom.get(child).is_some_and(|node| node.is_element()) {
                    elements.push(child);
                }
            }
            if raw_from.is_some() && struct_split.is_none() {
                struct_split = Some(elements.len());
            }
            let split_limit = if let Some(split) = struct_split {
                if features.sibling_count || uses_sibling_fn {
                    elements[..split]
                        .iter()
                        .for_each(|child| self.whole(*child));
                } else {
                    self.earlier(dom, features, &elements[..split]);
                    if features.has_before {
                        for &sib in &elements[..split] {
                            self.has_before_subject(dom, features, sib);
                        }
                    }
                }
                if features.sibling || uses_sibling_fn {
                    elements[split..]
                        .iter()
                        .for_each(|child| self.whole(*child));
                }
                split
            } else {
                elements.len()
            };
            self.resolve_attribute_siblings(dom, features, parent, &elements[..split_limit]);
        }
    }

    fn resolve_attribute_siblings(
        &mut self,
        dom: &Dom,
        features: &Features,
        parent: NodeId,
        elements: &[NodeId],
    ) {
        let split_limit = elements.len();
        let Some(changed_kids) = self.attr_siblings.remove(&parent) else {
            return;
        };
        if split_limit == 0 {
            return;
        }
        let changed_set: HashSet<NodeId> = changed_kids.into_iter().collect();
        let mut indices: Vec<usize> = Vec::new();
        for (idx, &el) in elements.iter().enumerate() {
            if changed_set.contains(&el) {
                indices.push(idx);
            }
        }
        let Some(&min_idx) = indices.first() else {
            return;
        };
        if features.sibling_nth_of {
            self.earlier(dom, features, &elements[..min_idx]);
            elements[min_idx..]
                .iter()
                .for_each(|child| self.whole(*child));
            return;
        }
        if features.has_subsequent_targets() {
            for &sib in &elements[min_idx + 1..] {
                if !self.seen_whole.contains(&sib)
                    && features.is_subsequent_target(dom, parent, sib)
                {
                    self.whole(sib);
                }
            }
        }
        if features.has_next_targets() {
            for at in indices {
                if at + 1 < split_limit {
                    let sib = elements[at + 1];
                    if !self.seen_whole.contains(&sib) && features.is_next_target(dom, parent, sib)
                    {
                        self.whole(sib);
                    }
                }
            }
        }
    }

    /// Of the elements `before` (the siblings in front of a change, in order), those that a
    /// selector reading what comes after its subject could be about: any it counts from the end
    /// for, and the last one for `:last-child` and `:only-child`.
    fn earlier(&mut self, dom: &Dom, features: &Features, before: &[NodeId]) {
        if !features.sibling_back.is_empty() {
            for sibling in before {
                self.earlier_subject(dom, *sibling, &features.sibling_back);
            }
        }
        if let Some(&last) = before.last() {
            self.earlier_subject(dom, last, &features.sibling_edge);
        }
    }

    fn earlier_subject(&mut self, dom: &Dom, id: NodeId, readers: &[AfterReader]) {
        if self.seen_whole.contains(&id) {
            return;
        }
        // 只命中目标自身时仍需重算伪元素、容器及继承。任何间接依赖都优先走整树。
        let mut own = false;
        for reader in readers {
            if (own && reader.subject_only) || !reader.shape.is_on(dom, id) {
                continue;
            }
            if !reader.subject_only
                || dom.shadow_root(id).is_some()
                || dom.flat_parent(id) != dom.parent(id)
            {
                self.whole(id);
                return;
            }
            own = true;
        }
        if own {
            self.own(id);
        }
    }

    fn has_subject(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        if !self.seen_whole.contains(&id) && features.is_has_subject(dom, id) {
            self.reach_has(dom, features, id);
        }
    }

    fn has_before_subject(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        if !self.seen_whole.contains(&id) && features.is_has_before_subject(dom, id) {
            self.reach_has(dom, features, id);
        }
    }

    fn reach_has(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        if self.misses.contains(&Some(id)) {
            return;
        }
        let mut anchor = features.is_has_anchor(dom, id);
        if anchor && (id == dom.html || id == dom.body) && dom.shadow_root(id).is_none() {
            let slot = usize::from(id == dom.body);
            if features.has_anchor_misses(dom, id) {
                self.misses[slot] = Some(id);
                // 连续两轮均未命中才可剪枝。最后一次移除仍需让原本命中的后代
                // 恢复样式。只缩小本次 :has() 传播，不覆盖同批其他变更。
                anchor = self.previous_misses[slot] != Some(id);
            }
        }
        self.reach_subject(dom, features, id, anchor);
    }

    fn subject(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        self.reach_subject(dom, features, id, features.is_anchor(dom, id));
    }

    fn reach_subject(&mut self, dom: &Dom, features: &Features, id: NodeId, anchor: bool) {
        // 同一轮中先被 :has() 命中自身，随后仍可能因其他状态改变而升级为整棵子树。
        if self.seen_whole.contains(&id) || (!anchor && self.seen_own.contains(&id)) {
            return;
        }
        if anchor {
            self.whole(id);
        } else {
            self.own(id);
        }
        if anchor || features.sibling_nth_of {
            self.note_attr_sibling(dom, features, id);
        }
    }

    /// What `:has()` can make `id` change for: every element it is in, and with `:has(+ x)` the
    /// siblings before it and before each of them. Also steps across ShadowRoot -> host so shadow
    /// mutations invalidate `:host:has(...)`.
    fn above(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        if !features.has {
            return;
        }
        let mut chain = vec![id];
        // Matching reads the tree a node is in, and styles pass down the flat tree: both ways
        // up reach the host of a shadow tree, and each may reach a node the other does not.
        for up in [Dom::parent, Dom::flat_parent] {
            let mut at = up(dom, id).or_else(|| dom.shadow_host(id));
            while let Some(ancestor) = at {
                if !chain.contains(&ancestor) {
                    chain.push(ancestor);
                }
                at = up(dom, ancestor).or_else(|| dom.shadow_host(ancestor));
            }
        }
        for (n, &node) in chain.iter().enumerate() {
            if n > 0 {
                self.has_subject(dom, features, node);
            }
            if features.has_before && self.before.insert(node) {
                for before in siblings(dom, node).take_while(|sibling| *sibling != node) {
                    self.has_before_subject(dom, features, before);
                }
            }
        }
    }
}

/// The elements `id` is among, itself included: what `+`, `~` and `:nth-child` read.
fn siblings(dom: &Dom, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
    dom.parent(id)
        .into_iter()
        .flat_map(move |parent| dom.children(parent).iter().copied())
        .filter(move |sibling| dom.get(*sibling).is_some_and(|node| node.is_element()))
}

/// The `<select>` whose chosen option a change to `id` can move: `id` is it, an `<optgroup>` or
/// an `<option>` of it, or the parent of one that came or went.
fn select_of(dom: &Dom, id: NodeId) -> Option<NodeId> {
    let tag = |id: NodeId| dom.get(id).and_then(|node| node.tag());
    let mut at = Some(id);
    for _ in 0..3 {
        let node = at?;
        match tag(node) {
            Some("select") => return Some(node),
            Some("option" | "optgroup") => at = dom.parent(node),
            _ => return None,
        }
    }
    None
}

/// What a change to `changed` can reach, ordered ancestors-first as `(root, mode)`:
/// a root that is inside another worked out whole is omitted, and each root can rely on its
/// parent already having been updated.
pub(super) fn roots(
    dom: &Dom,
    features: &Features,
    computed: &Computed,
    changed: &[NodeId],
    touched: &HashMap<NodeId, Touch>,
    child_from: &HashMap<NodeId, usize>,
    viewport: Option<&ViewportChange>,
) -> (Vec<(NodeId, RootMode)>, [Option<NodeId>; 2]) {
    let uses_sibling_fn = computed.uses_sibling_fn;
    let mut out = Reached::default();
    if let Some(change) = viewport {
        out.viewport(dom, computed, change, changed.is_empty());
    } else {
        out.previous_misses = computed.has_misses;
    }
    for &id in changed {
        if !dom.exists(id) || !dom.is_connected(id) {
            continue;
        }
        let element = dom.get(id).is_some_and(|node| node.is_element());
        let touch = touched.get(&id).copied();
        if reached_locally(&mut out, dom, features, id, touch, touched) {
            continue;
        }
        reach_containers(&mut out, dom, id, touch);
        match touch {
            None
            | Some(
                Touch::Style
                | Touch::ClassAndStyle(_)
                | Touch::ClassToken(_)
                | Touch::ClassCreated(_)
                | Touch::DataOrAria(_)
                | Touch::TextReplacement
                | Touch::TextData,
            ) => {
                out.whole(id);
                if element {
                    out.note_attr_sibling(dom, features, id);
                    // 保留自身、后代和普通兄弟传播；只排除无关的 :has() 反向传播。
                    if touch.is_some_and(|change| !features.may_affect_has(change)) {
                        continue;
                    }
                }
            }
            Some(Touch::Subject) => out.subject(dom, features, id),
            Some(Touch::Children) => {
                // The new child, if there is one, is a changed node of its own; the ones that
                // were there are counted differently, and the element may be empty or not.
                if features.sibling || features.has_before || uses_sibling_fn {
                    let from = child_from.get(&id).copied().unwrap_or(0);
                    out.children_from
                        .entry(id)
                        .and_modify(|prev| *prev = (*prev).min(from))
                        .or_insert(from);
                }
                if features.empty && features.is_empty_subject(dom, id) {
                    out.subject(dom, features, id);
                }
                if features.has {
                    out.has_subject(dom, features, id);
                }
            }
        }
        // A text that gains or loses its data makes its parent empty or not.
        if !element
            && features.empty
            && let Some(parent) = dom.parent(id)
            && features.is_empty_subject(dom, parent)
        {
            out.subject(dom, features, parent);
        }
        if element
            || features.empty
            || touch == Some(Touch::Children)
            || dom.shadow_host(id).is_some()
        {
            out.above(dom, features, id);
        }
    }

    out.resolve_siblings(dom, features, uses_sibling_fn);
    let misses = out.misses;
    (order(dom, out), misses)
}

fn reach_containers(out: &mut Reached, dom: &Dom, id: NodeId, touch: Option<Touch>) {
    // What a host's light children are slotted into, and what its slots show when they have
    // none, follows them coming, going and changing their `slot`: the host is worked out
    // whole, the shadow tree with it.
    let host = if touch == Some(Touch::Children) {
        Some(id)
    } else {
        dom.parent(id)
    };
    if let Some(host) = host.filter(|host| dom.shadow_root(*host).is_some()) {
        out.whole(host);
    }
    // Options come, go and move in their select: which of them is chosen follows, and
    // `option:checked` is on another one. The select is worked out whole.
    if let Some(select) = select_of(dom, id) {
        out.whole(select);
    }
}

fn reached_locally(
    out: &mut Reached,
    dom: &Dom,
    features: &Features,
    id: NodeId,
    touch: Option<Touch>,
    touched: &HashMap<NodeId, Touch>,
) -> bool {
    // 文字替换未改变选择器能看到的树形。后续清空或改向会撤销子节点上的标记。
    if touch == Some(Touch::TextData)
        || (touch == Some(Touch::TextReplacement)
            && matches!(dom.children(id), [child] if touched.get(child) == Some(&Touch::TextData)))
    {
        out.whole(id);
        return true;
    }
    // 只有当前节点的选择器可能受影响时，仍重算伪元素、attr() 和必要的继承值。
    if touch.is_some_and(|change| features.local_attribute_change(dom, id, change))
        && (id != dom.html || !matches!(touch, Some(Touch::Style | Touch::ClassAndStyle(_))))
        && !dom.is_iframe_document_root(id)
        && dom.shadow_root(id).is_none()
        && select_of(dom, id).is_none()
    {
        if id == dom.html {
            out.own(id);
        } else {
            out.style_only(id);
        }
        return true;
    }
    false
}

fn order(dom: &Dom, reached: Reached) -> Vec<(NodeId, RootMode)> {
    let Reached {
        whole,
        own,
        style_only,
        seen_whole,
        seen_own,
        ..
    } = reached;
    let inside = |id: NodeId| {
        let mut at = dom.flat_parent(id);
        while let Some(up) = at {
            if seen_whole.contains(&up) {
                return true;
            }
            at = dom.flat_parent(up);
        }
        false
    };
    let depth = |id: NodeId| {
        let mut depth = 0;
        let mut at = dom.flat_parent(id);
        while let Some(up) = at {
            depth += 1;
            at = dom.flat_parent(up);
        }
        depth
    };
    let mut roots: Vec<(usize, NodeId, RootMode)> = Vec::new();
    for id in whole {
        if !inside(id) {
            roots.push((depth(id), id, RootMode::Whole));
        }
    }
    for id in own {
        if !seen_whole.contains(&id) && !inside(id) {
            roots.push((depth(id), id, RootMode::Prune));
        }
    }
    for id in style_only {
        if !seen_whole.contains(&id) && !seen_own.contains(&id) && !inside(id) {
            roots.push((depth(id), id, RootMode::StyleOnly));
        }
    }
    roots.sort_by_key(|(depth, ..)| *depth);
    roots.into_iter().map(|(_, id, mode)| (id, mode)).collect()
}

/// Returns `node`'s cached cascaded style if pending DOM changes cannot have invalidated `node`
/// itself (given its parent is already clean).
pub(super) fn clean_cached_ancestor(
    dom: &Dom,
    features: &Features,
    computed: &Computed,
    node: NodeId,
) -> Option<Arc<Style>> {
    let style = computed.cascaded(node)?;
    if dom.shadow_root(node).is_some() || select_of(dom, node).is_some() {
        return None;
    }
    if (features.has && features.is_has_subject(dom, node))
        || (features.empty && features.is_empty_subject(dom, node))
    {
        return None;
    }
    if dom.is_node_changed(node) && dom.touch_of(node) != Some(Touch::Children) {
        return None;
    }
    if (features.sibling || features.has_before)
        && let Some(parent) = dom.parent(node)
    {
        if dom.is_node_changed(parent) {
            return None;
        }
        let siblings = dom.children(parent);
        if siblings.len() > 32
            || siblings
                .iter()
                .any(|&sib| sib != node && dom.is_node_changed(sib))
        {
            return None;
        }
    }
    Some(style)
}

#[cfg(test)]
mod nested_position_tests {
    use super::*;
    use crate::css::{Environment, Origin, Sheet, Styler};

    fn fixture(css: &str) -> (Dom, NodeId, NodeId, Styler, Computed) {
        let mut dom = Dom::new();
        let anchor = dom.create_element("div");
        let span = dom.create_element("span");
        let next = dom.create_element("i");
        dom.set_attr(anchor, "class", "a x");
        dom.append(dom.body, anchor);
        dom.append(anchor, span);
        dom.append(dom.body, next);
        let styler = Styler::new(
            &[(Origin::Author, &Sheet::parse(css), dom.document)],
            &Environment::default(),
        );
        let mut computed = Computed::default();
        computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
        (dom, anchor, next, styler, computed)
    }

    #[test]
    fn forward_has_first_child_after_prepend() {
        let (mut dom, anchor, _, styler, mut computed) =
            fixture(".a:has(> :is(.a:first-child > span)) { width: 17px }");
        assert_eq!(computed.get(anchor, "width"), Some("17px"));
        let _ = dom.take_changes();
        let prev = dom.create_element("i");
        assert!(dom.insert_before(dom.body, prev, Some(anchor)));
        check_forward_change(&mut dom, anchor, &styler, &mut computed);
    }

    #[test]
    fn forward_has_nth_child_of_after_class_add() {
        let (mut dom, anchor, prev, styler, _) =
            fixture(".a:has(> :is(.a:nth-child(1 of .x) > span)) { width: 17px }");
        assert!(dom.insert_before(dom.body, prev, Some(anchor)));
        let _ = dom.take_changes();
        let mut computed = Computed::default();
        computed.refresh(&dom, &styler, 1, &[], &HashMap::new(), &HashMap::new());
        assert_eq!(computed.get(anchor, "width"), Some("17px"));
        dom.add_class_token(prev, "x");
        check_forward_change(&mut dom, anchor, &styler, &mut computed);
    }

    fn check_forward_change(
        dom: &mut Dom,
        anchor: NodeId,
        styler: &Styler,
        computed: &mut Computed,
    ) {
        let changes = dom.take_changes();
        computed.refresh(
            dom,
            styler,
            1,
            &changes.nodes,
            &changes.touched,
            &changes.child_from,
        );
        let full = Computed::cascade(dom, styler);
        assert_eq!(full.get(anchor, "width"), None);
        assert_eq!(computed.get(anchor, "width"), full.get(anchor, "width"));
        assert!(computed.disagreements(&full).is_empty());
    }

    #[test]
    fn has_reads_ancestor_last_child_after_removal() {
        let (mut dom, anchor, next, styler, mut computed) = fixture(
            ".a:has(> :is(.a:last-child > span)) { width: 17px }
             .other:has(+ i) { height: 3px }",
        );
        assert_eq!(computed.get(anchor, "width"), None);
        dom.detach(next);
        computed.refresh(
            &dom,
            &styler,
            1,
            &[dom.body],
            &HashMap::from([(dom.body, Touch::Children)]),
            &HashMap::from([(dom.body, 1)]),
        );
        assert_eq!(computed.get(anchor, "width"), Some("17px"));
        assert!(
            computed
                .disagreements(&Computed::cascade(&dom, &styler))
                .is_empty()
        );
    }

    #[test]
    fn has_reads_ancestor_nth_last_of_after_class_change() {
        let (mut dom, anchor, next, styler, mut computed) =
            fixture(".a:has(> :is(.a:nth-last-child(1 of .x) > span)) { width: 17px }");
        assert_eq!(computed.get(anchor, "width"), Some("17px"));
        dom.set_attr(next, "class", "x");
        computed.refresh(&dom, &styler, 1, &[next], &HashMap::new(), &HashMap::new());
        assert_eq!(computed.get(anchor, "width"), None);
        assert!(
            computed
                .disagreements(&Computed::cascade(&dom, &styler))
                .is_empty()
        );
    }

    #[test]
    fn forward_has_local_positions_do_not_expand_sibling_reach() {
        for selector in [
            ".a:has(.x)",
            ".a:has(> span:first-child)",
            ".a:has(> :is(.a > span:nth-child(1 of .x)))",
        ] {
            let (_, _, _, styler, _) = fixture(&format!("{selector} {{ width: 17px }}"));
            assert!(!styler.features().sibling, "{selector}");
            assert!(!styler.features().sibling_nth_of, "{selector}");
        }
    }

    #[test]
    fn has_position_on_child_only_does_not_reach_previous_siblings() {
        let (_, _, _, styler, _) = fixture(".a:has(> :is(.a > span:last-child)) { width: 17px }");
        assert!(!styler.features().has_before);
    }
}
