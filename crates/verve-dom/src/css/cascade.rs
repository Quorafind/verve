//! The cascade: which declaration wins where, and the computed styles it leaves.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod media;
mod walk;
pub(super) use walk::Inputs;

use walk::{Parts, Styled, Walk, inheritable, is_size_container, seed_ancestor_containers};

use super::ROOT_FONT_SIZE;
use super::boxes::Boxes;
use super::calc::length;
use super::layer::Place;
use super::post::{Memo, resolved_line_height};
use super::profile::{self, Phase};
use super::pseudo::{PseudoBox, PseudoElement};
use super::reach::{self, Axes, RootMode};
use super::style_table::StyleTable;
use super::styler::Styler;
use crate::dom::marks::Touch;
use crate::dom::{Dom, NodeId};
use crate::fxhash::{FxHashMap, FxHashSet};

/// Where a sheet comes from, which decides first between two declarations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Origin {
    /// The browser's defaults: `div { display: block }`.
    UserAgent,
    /// The user's own sheet: `webFrame.insertCSS(css, { cssOrigin: 'user' })`. Between the
    /// browser's and the page's, and its `!important` declarations over the page's.
    User,
    /// The embedder's and the document's.
    Author,
}

/// Where a declaration ranks in the cascade, lowest first: normal declarations from the user
/// agent up to the inline style, then the `!important` ones the other way round. Between
/// trees, the outer one wins a normal declaration and the inner one an important one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Precedence {
    /// The user agent's normal declarations.
    UserAgent,
    /// The user's normal declarations.
    User,
    /// HTML presentational attribute hints (CSS Cascading 4 §6.4.4).
    Presentational,
    /// Normal author declarations of an inner tree reaching out (`:host`, `::slotted`).
    InnerAuthor,
    /// Normal author declarations.
    Author,
    /// The `style` attribute.
    Inline,
    /// `!important` author declarations.
    ImportantAuthor,
    /// `!important` in the `style` attribute.
    ImportantInline,
    /// `!important` declarations of an inner tree reaching out.
    ImportantInnerAuthor,
    /// The user's `!important` declarations.
    ImportantUser,
    /// The user agent's `!important` declarations.
    ImportantUserAgent,
}

impl Precedence {
    /// The precedence of a rule's declaration; `inner` when it comes from a shadow tree and reaches
    /// out of it.
    pub(super) fn of(important: bool, origin: Origin, inner: bool) -> Self {
        match (important, origin, inner) {
            (false, Origin::UserAgent, _) => Self::UserAgent,
            (false, Origin::User, _) => Self::User,
            (false, Origin::Author, true) => Self::InnerAuthor,
            (false, Origin::Author, false) => Self::Author,
            (true, Origin::Author, true) => Self::ImportantInnerAuthor,
            (true, Origin::Author, false) => Self::ImportantAuthor,
            (true, Origin::User, _) => Self::ImportantUser,
            (true, Origin::UserAgent, _) => Self::ImportantUserAgent,
        }
    }

    pub(super) fn origin(self) -> Origin {
        match self {
            Self::UserAgent | Self::ImportantUserAgent => Origin::UserAgent,
            Self::User | Self::ImportantUser => Origin::User,
            _ => Origin::Author,
        }
    }
}

pub use super::style::Style;

/// Scratch wrapper around [`Memo`] so cloning [`Computed`] for a snapshot starts empty in O(1)
/// while repeated refreshes on the live document reuse computed color and math parses.
#[derive(Default)]
struct ScratchMemo(Memo);

impl Clone for ScratchMemo {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// Every node's properties, kept from one change to the next.
///
/// Worked out whole when the stylesheets change, and otherwise only for what a change can
/// reach — a class added, a child put in — each subtree from its parent, since a selector can
/// read a node's place among its siblings and everything it is in. A cache that is not what a
/// cascade from nothing gives is a bug: `tests/restyle_oracle.rs` holds it to that.
///
/// Each node's properties are held by an `Arc`, so a copy — the snapshot a drawer reads —
/// shares them, and a node worked out again gets a map of its own.
#[derive(Clone, Default)]
pub struct Computed {
    pub(super) styles: StyleTable,
    key: Option<u64>,
    /// The nodes a `:hover` or `:active` rule would change: the ones a drawer follows the
    /// pointer on. Shared copy-on-write across snapshots.
    pointer: Arc<FxHashSet<NodeId>>,
    /// The boxes of the pseudo-elements.
    boxes: Boxes,
    /// What an animation makes of the nodes it drives, over what the cascade made of them.
    overlay: HashMap<NodeId, Arc<Style>>,
    /// What an animation makes of the pseudo-elements (`::before` / `::after`) it drives.
    pseudo_overlay: HashMap<(NodeId, PseudoElement), Arc<Style>>,
    /// Materialized pseudo-element map with `pseudo_overlay` applied; `None` when no pseudo
    /// element is animated so [`Computed::pseudo`] stays zero-copy.
    pseudo_shown: Option<Arc<HashMap<(NodeId, PseudoElement), PseudoBox>>>,
    /// 只记录计算时读过视口的元素，伪元素的依赖记在宿主上。快照共享集合。
    pub(super) viewport: Arc<reach::Viewport>,
    viewport_pending: Option<reach::ViewportChange>,
    /// 曾有直接子节点显式继承普通非继承属性的父节点。删除覆盖后最多多查直接子节点。
    explicit_parents: Arc<FxHashSet<NodeId>>,
    /// Whether any cascaded color used `light-dark()`.
    uses_color_scheme: bool,
    /// Whether any cascaded declaration used `sibling-index()` or `sibling-count()`.
    pub(super) uses_sibling_fn: bool,
    /// 上一轮在文档根和主体上确认不可能向外传播的 :has()。
    pub(super) has_misses: [Option<NodeId>; 2],
    /// Post-layout content-box sizes `[w, h]` measured for size containers (shared copy-on-write).
    measured_containers: Arc<FxHashMap<NodeId, [f32; 2]>>,
    /// Reusable color and math parse cache kept across refreshes on the live document.
    memo: ScratchMemo,
}

#[cfg(test)]
mod overlay_tests;

/// 新旧叠加层都由本次更新独占。取出已有键后，剩下的就是动画消失的键。
/// 相等时移交旧 Arc，保留下游快照的指针身份，不重复深比较或创建删除列表。
fn replace_overlay<K: Copy + Eq + std::hash::Hash>(
    current: &mut HashMap<K, Arc<Style>>,
    mut next: HashMap<K, Arc<Style>>,
    mut changed_node: impl FnMut(K, Option<&Arc<Style>>) -> NodeId,
) -> Vec<NodeId> {
    let mut changed = Vec::new();
    for (&key, style) in &mut next {
        if let Some(old) = current.remove(&key)
            && (Arc::ptr_eq(&old, style) || *old == **style)
        {
            *style = old;
        } else {
            changed.push(changed_node(key, Some(style)));
        }
    }
    for &key in current.keys() {
        changed.push(changed_node(key, None));
    }
    *current = next;
    changed.sort_unstable();
    changed.dedup();
    changed
}

impl Computed {
    /// 仅丢弃可重建的解析和级联缓存，保留当前样式、动画和视口依赖。
    pub(crate) fn release_scratch_memo(&mut self) {
        self.memo = ScratchMemo::default();
    }

    /// Whether any element in this cascade is one the layout has to say the size of: a CSS size
    /// container (`container-type`), or an iframe with a document.
    pub fn has_containers(&self) -> bool {
        !self.viewport.containers.is_empty()
            || self.overlay.values().any(|style| is_size_container(style))
    }

    /// 布局只需回传建立尺寸容器的元素。动画层可以临时增加或撤销
    /// container-type，但不会取消子文档对 iframe 视口的依赖。
    pub fn size_containers<'a>(&'a self, dom: &'a Dom) -> impl Iterator<Item = NodeId> + 'a {
        let declared = &self.viewport.containers;
        let current = declared.iter().copied().filter(|id| {
            self.overlay
                .get(id)
                .is_none_or(|style| is_size_container(style))
                || dom.iframe_document(*id).is_some()
        });
        let added = self.overlay.iter().filter_map(|(&id, style)| {
            (is_size_container(style) && !declared.contains(&id)).then_some(id)
        });
        current.chain(added)
    }

    /// The viewport of the frame `id` is in the document of, as it was last laid out; `None` in
    /// the window's own document.
    pub(crate) fn frame_viewport(&self, dom: &Dom, id: NodeId) -> Option<[f32; 2]> {
        if !self.has_containers() {
            return None;
        }
        let host = dom.iframe_host(dom.node_document(id))?;
        self.measured_containers.get(&host).copied()
    }

    /// 返回 true 保证两份快照继承了同一轮实测输入。false 也可能只是
    /// 不同来源的新表，并不意味着某个容器的尺寸一定变化。
    pub fn shares_container_measurements(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.measured_containers, &other.measured_containers)
    }

    pub(super) fn has_measurements(&self) -> bool {
        !self.measured_containers.is_empty()
    }

    /// 对照 scope::query_container_sizes 分轴找最近来源。未实测的 size
    /// 容器可能提供推算值，也可能退回外层，遇到它就保留原有重算范围。
    pub(super) fn measured_source(&self, dom: &Dom, id: NodeId, axis: Axes) -> Option<NodeId> {
        let mut parent = dom.flat_parent(id);
        while let Some(p) = parent {
            if self.viewport.containers.contains(&p) {
                let kind = self.styles.get(p)?.get("container-type")?.trim();
                if kind.eq_ignore_ascii_case("size")
                    || (axis == Axes::CQ_WIDTH && kind.eq_ignore_ascii_case("inline-size"))
                {
                    return self.measured_containers.contains_key(&p).then_some(p);
                }
            }
            if dom.is_iframe_document_root(p) {
                break;
            }
            parent = dom.flat_parent(p);
        }
        None
    }

    /// 记录布局反馈的内容框尺寸。分数像素也能跨断点，写入与标脏必须成对。
    pub(crate) fn update_measured_containers(&mut self, sizes: &[(NodeId, [f32; 2])]) -> bool {
        let mut changed = false;
        for &(id, sz) in sizes {
            let mut delta = Axes::CONTAINER;
            if let Some(old) = self.measured_containers.get(&id) {
                delta = match (old[0] != sz[0], old[1] != sz[1]) {
                    (true, true) => Axes::CONTAINER,
                    (true, false) => Axes::CQ_WIDTH,
                    (false, true) => Axes::CQ_HEIGHT,
                    (false, false) => continue,
                };
            }
            Arc::make_mut(&mut self.measured_containers).insert(id, sz);
            let pending = self
                .viewport_pending
                .get_or_insert_with(|| reach::ViewportChange::Measured(FxHashMap::default()));
            match pending {
                reach::ViewportChange::Measured(dirty) => {
                    *dirty.entry(id).or_default() |= delta;
                }
                reach::ViewportChange::Resize(_, axes) => *axes = Axes::ALL,
            }
            changed = true;
        }
        changed
    }

    /// The value of `property` on `node`, after the cascade and `var()` — and the animation
    /// that drives it, if one does.
    pub fn get(&self, node: NodeId, property: &str) -> Option<&str> {
        self.style(node)
            .and_then(|style| style.get(property))
            .map(String::as_str)
    }

    /// The node's style as it shows now, if it has been worked out: an animation's values over
    /// the cascade's.
    pub fn style(&self, node: NodeId) -> Option<&Style> {
        self.style_arc(node).map(|style| &**style)
    }

    /// The shared `Arc<Style>` currently shown for `node`, animations included.
    pub fn style_arc(&self, node: NodeId) -> Option<&Arc<Style>> {
        self.overlay.get(&node).or_else(|| self.styles.get(node))
    }

    /// Whether no cascaded node styles are stored yet.
    pub(crate) fn is_empty(&self) -> bool {
        self.styles.is_empty()
    }

    /// Borrows the node's cascaded style without cloning the `Arc`.
    pub(crate) fn cascaded_ref(&self, node: NodeId) -> Option<&Arc<Style>> {
        self.styles.get(node)
    }

    /// The node's style as the cascade made it, animations aside, shared: what a restyle is
    /// compared with and an animation starts from.
    pub(crate) fn cascaded(&self, node: NodeId) -> Option<Arc<Style>> {
        self.styles.get(node).cloned()
    }

    /// Iterates every cascaded node style entry (covering main document, shadow trees, and iframes).
    pub(crate) fn cascaded_entries(&self) -> impl Iterator<Item = (NodeId, &Arc<Style>)> + '_ {
        self.styles.iter()
    }

    /// Puts the values animations give the nodes they drive over the cascade's. Answers the
    /// nodes whose shown style changed by it.
    pub(crate) fn set_overlay(&mut self, overlay: HashMap<NodeId, Arc<Style>>) -> Vec<NodeId> {
        replace_overlay(&mut self.overlay, overlay, |node, _| node)
    }

    /// Merges per-node style overrides (e.g. scroll-driven animations evaluated by layout) into the
    /// overlay layer so subsequent style reads see the overridden values.
    pub fn apply_overrides(&mut self, overrides: &HashMap<NodeId, Style>) {
        for (&node, extra) in overrides {
            let mut merged = self.style(node).cloned().unwrap_or_default();
            for (k, v) in extra.iter() {
                merged.insert(k.clone(), v.clone());
            }
            self.overlay.insert(node, Arc::new(merged));
        }
    }

    /// Whether a `:hover` or `:active` rule would change how `node` looks.
    pub fn hover_sensitive(&self, node: NodeId) -> bool {
        self.pointer.contains(&node)
    }

    /// The generated boxes (an element's `::before`, `::after`) and the styles of the parts
    /// that are no boxes of their own, by the element and the part, with active pseudo-element
    /// animations applied.
    pub(crate) fn pseudo(&self) -> &Arc<HashMap<(NodeId, PseudoElement), PseudoBox>> {
        self.pseudo_shown
            .as_ref()
            .unwrap_or_else(|| self.boxes.all())
    }

    /// The cascaded pseudo-element map without animation overlays.
    pub(crate) fn cascaded_pseudo_map(&self) -> &Arc<HashMap<(NodeId, PseudoElement), PseudoBox>> {
        self.boxes.all()
    }

    /// The cascaded style of `part` on `node`, animations aside.
    pub(crate) fn cascaded_pseudo(&self, node: NodeId, part: PseudoElement) -> Option<Arc<Style>> {
        self.boxes
            .all()
            .get(&(node, part))
            .map(|entry| Arc::clone(&entry.style))
    }

    /// Puts the values animations give the pseudo-elements they drive over the cascade's.
    /// Answers the host nodes whose pseudo-element shown style changed.
    pub(crate) fn set_pseudo_overlay(
        &mut self,
        overlay: HashMap<(NodeId, PseudoElement), Arc<Style>>,
    ) -> Vec<NodeId> {
        // 级联变化由刷新路径重建底图。两次刷新之间，只替换变化的样式，
        // 保留计数器等生成内容。已有快照共享底图时，延迟到确实变化才复制。
        let base = self.boxes.all();
        let mut shown = if overlay.is_empty() {
            None
        } else {
            self.pseudo_shown.as_mut().and_then(Arc::get_mut)
        };
        let changed = replace_overlay(&mut self.pseudo_overlay, overlay, |key, style| {
            if let Some(map) = &mut shown
                && let Some(entry) = map.get_mut(&key)
            {
                entry.style = match style {
                    Some(value) => Arc::clone(value),
                    None => Arc::clone(&base[&key].style),
                };
            }
            key.0
        });
        if self.pseudo_overlay.is_empty() {
            self.pseudo_shown = None;
        } else if shown.is_none() && !changed.is_empty() {
            self.rebuild_pseudo_shown();
        }
        changed
    }

    fn rebuild_pseudo_shown(&mut self) {
        if self.pseudo_overlay.is_empty() {
            self.pseudo_shown = None;
            return;
        }
        let mut merged = (**self.boxes.all()).clone();
        for (key, style) in &self.pseudo_overlay {
            if let Some(entry) = merged.get_mut(key) {
                entry.style = Arc::clone(style);
            }
        }
        self.pseudo_shown = Some(Arc::new(merged));
    }

    /// The nodes whose pseudo-element boxes changed since this was last asked, which look
    /// different though their own style may not.
    pub(crate) fn take_pseudo_changes(&mut self) -> Vec<NodeId> {
        self.boxes.take_changed()
    }

    /// Cascades `styler` onto every node in the document.
    pub fn cascade(dom: &Dom, styler: &Styler) -> Self {
        Self::cascade_measured(dom, styler, Arc::default())
    }

    fn cascade_measured(
        dom: &Dom,
        styler: &Styler,
        measured_containers: Arc<FxHashMap<NodeId, [f32; 2]>>,
    ) -> Self {
        let mut out = Self {
            measured_containers,
            ..Self::default()
        };
        out.cascade_all(dom, styler, Memo::default());
        out
    }

    /// 对照级联只复用布局测量值，避免将实际尺寸与 CSS 猜测值比较。
    pub(crate) fn compare_fresh(&self, dom: &Dom, styler: &Styler) -> Vec<NodeId> {
        let fresh = Self::cascade_measured(dom, styler, Arc::clone(&self.measured_containers));
        self.disagreements(&fresh)
    }

    /// 从根节点重算。首次计算和样式表刷新必须记录同一批视口依赖。
    fn cascade_all(&mut self, dom: &Dom, styler: &Styler, memo: Memo) -> Compared {
        let mut pass = Pass::new(
            dom,
            styler,
            self.root_metrics(dom),
            memo,
            Arc::clone(&self.measured_containers),
        );
        self.subtree(
            &mut pass,
            dom,
            styler,
            dom.document,
            Arc::new(Style::new()),
            RootMode::Whole,
            None,
        );
        self.boxes.count(dom, &self.styles);
        // 即使动画采样值没变，全量重算也可能改变生成内容或移除伪元素。
        self.rebuild_pseudo_shown();
        self.uses_color_scheme = pass.walk.used_color_scheme;
        self.uses_sibling_fn = pass.walk.used_sibling_fn;
        self.memo.0 = pass.walk.memo;
        pass.compared
    }

    /// Brings every style up to date with `changed`: everything again when the sheets are not
    /// the ones (`key`, a number that moves when they change) the styles were worked out from,
    /// otherwise only what a change can reach, as `touched` says each node of `changed` was
    /// reached.
    ///
    /// A changed node is worked out again with everything below it, from its parent's style (a
    /// selector can read any ancestor, so nothing below it is left out because a style came
    /// out as it was). Its siblings are too when a selector reads them or counts them. An
    /// ancestor, for the `:has()` it may be the subject of, is worked out alone and its subtree
    /// only if its style changed, unless the rule goes on from it to what is beside or below it
    /// (`.a:has(.x) > .b`). What is not reached is what it was.
    pub fn refresh(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        key: u64,
        changed: &[NodeId],
        touched: &HashMap<NodeId, Touch>,
        child_from: &HashMap<NodeId, usize>,
    ) -> Refreshed {
        let mut refreshed = Refreshed::default();
        let mut memo = std::mem::take(&mut self.memo.0);
        memo.sync_env(styler.environment());
        let pending = self.viewport_pending.take();
        memo.inputs.enabled = pending.is_some() && changed.is_empty();
        if self.key != Some(key) {
            memo.inputs = Inputs::default();
            memo.root_theme = None;
            self.reset_styles(key);
            refreshed.compared = self.cascade_all(dom, styler, memo);
            return refreshed;
        }
        if touched.values().any(|touch| *touch == Touch::Children)
            || changed
                .iter()
                .any(|id| dom.get(*id).and_then(|n| n.tag()) == Some("details"))
        {
            self.boxes.mark_dirty();
        }
        let (roots, misses) = reach::roots(
            dom,
            styler.features(),
            self,
            changed,
            touched,
            child_from,
            pending.as_ref(),
        );
        self.has_misses = misses;
        if !roots.is_empty() {
            let empty = Arc::new(Style::new());
            let mut pass = Pass::new(
                dom,
                styler,
                self.root_metrics(dom),
                memo,
                Arc::clone(&self.measured_containers),
            );
            if pending.is_none() {
                pass.inline_root = inline_change(dom, styler, changed, touched, &roots);
            }
            if changed.is_empty()
                && let Some(reach::ViewportChange::Resize(dirty, _)) = pending
                && !dirty.is_empty()
            {
                pass.media = media::MediaRestyle::begin(dirty, dom, styler, self);
            }
            pass.walk.root_style = self.styles.get(dom.html).cloned();
            pass.walk.sync_root_viewport();
            for (root, mode) in roots {
                // 视口更新按祖先优先排序。继承值变化可能已带着后代一起重算，
                // 但祖先也可能剪枝，因此只跳过本轮确实访问过的样式根。
                if changed.is_empty()
                    && mode == RootMode::StyleOnly
                    && refreshed.before.contains_key(&root)
                {
                    continue;
                }
                if styler.has_container_queries || self.has_containers() {
                    seed_ancestor_containers(&mut pass.walk, root, &self.styles);
                }
                let inherited = self.inherited_at_root(dom, root, &empty);
                self.subtree(
                    &mut pass,
                    dom,
                    styler,
                    root,
                    inherited,
                    mode,
                    Some(&mut refreshed.before),
                );
            }
            self.uses_color_scheme |= pass.walk.used_color_scheme;
            self.uses_sibling_fn |= pass.walk.used_sibling_fn;
            self.memo.0 = pass.walk.memo;
            refreshed.compared = pass.compared;
        } else {
            self.memo.0 = memo;
        }
        self.boxes.count(dom, &self.styles);
        self.rebuild_pseudo_shown();
        refreshed
    }

    fn reset_styles(&mut self, key: u64) {
        self.styles.clear();
        self.has_misses = [None; 2];
        if !self.explicit_parents.is_empty() {
            self.explicit_parents = Arc::default();
        }
        if !self.pointer.is_empty() {
            self.pointer = Arc::default();
        }
        self.boxes.clear();
        if !self.viewport.is_empty() {
            self.viewport = Arc::default();
        }
        self.key = Some(key);
    }

    fn root_metrics(&self, dom: &Dom) -> (f32, f32) {
        let Some(style) = self.style(dom.html) else {
            return (ROOT_FONT_SIZE, ROOT_FONT_SIZE * 1.2);
        };
        let font = style
            .get("font-size")
            .and_then(|size| length(size, ROOT_FONT_SIZE))
            .unwrap_or(ROOT_FONT_SIZE);
        let lh = resolved_line_height(style, font);
        (font, lh)
    }

    /// The nodes whose style is not the one `fresh`, a cascade from nothing, gives them: what an
    /// incremental restyle that missed something leaves, for the tests to find. Nodes that
    /// are in no tree are not looked at.
    pub fn disagreements(&self, fresh: &Computed) -> Vec<NodeId> {
        let mut out: Vec<NodeId> = fresh
            .styles
            .iter()
            .filter(|(id, style)| self.styles.get(*id) != Some(*style))
            .map(|(id, _)| id)
            .collect();
        let (mine, theirs) = (self.boxes.all(), fresh.boxes.all());
        out.extend(
            theirs
                .iter()
                .filter(|(key, made)| mine.get(key) != Some(made))
                .map(|(key, _)| key.0),
        );
        out.extend(
            mine.keys()
                .filter(|key| !theirs.contains_key(key) && fresh.styles.contains_key(key.0))
                .map(|key| key.0),
        );
        out.sort_unstable();
        out.dedup();
        out
    }

    /// 版本必须连续，不能将待处理的视口目标映射到新的规则编号。
    pub(crate) fn accept_link_append(&mut self, previous: u64, key: u64) {
        if self.key == Some(previous) && !self.viewport_pending() && !self.is_empty() {
            // 新表命中重排父节点时，整树标记会覆盖 Children，计数器仍依赖新的树序。
            self.boxes.mark_dirty();
            self.memo.0.inputs = Inputs::default();
            self.memo.0.root_theme = None;
            self.has_misses = [None; 2];
            self.key = Some(key);
        }
    }

    /// Whether these styles were worked out from the sheets `key` stands for.
    pub fn is_fresh(&self, key: u64) -> bool {
        self.key == Some(key)
    }

    /// 在触发 resize 之前标脏。根字号会影响任意深度的 rem，
    /// 根元素本身需要重算时保留完整级联。
    pub(crate) fn viewport_changed(
        &mut self,
        root: NodeId,
        next: &super::media::Environment,
    ) -> bool {
        if self.viewport.is_empty() {
            return false;
        }
        let mut changed = self.memo.0.resize_axes(next);
        match &mut self.viewport_pending {
            Some(reach::ViewportChange::Resize(_, axes)) => {
                changed |= *axes;
                *axes = changed;
            }
            pending => {
                if pending.is_some() {
                    changed = Axes::ALL;
                }
                *pending = Some(reach::ViewportChange::Resize(FxHashSet::default(), changed));
            }
        }
        self.viewport
            .nodes
            .get(&root)
            .is_some_and(|used| used.viewport_axes().intersects(changed))
            || self.viewport.containers.contains(&root)
    }

    /// 媒体变更并未修改 style 属性，不触发属性选择器与兄弟范围扩展。
    pub(crate) fn media_changed(&mut self, nodes: FxHashSet<NodeId>) {
        if nodes.is_empty() {
            return;
        }
        if let Some(reach::ViewportChange::Resize(current, axes)) = &mut self.viewport_pending {
            *axes = Axes::ALL;
            current.extend(nodes);
        } else {
            self.viewport_pending = Some(reach::ViewportChange::Resize(nodes, Axes::ALL));
        }
    }

    pub(crate) fn viewport_pending(&self) -> bool {
        self.viewport_pending.is_some()
    }

    /// Whether any cascaded color used `light-dark()`.
    pub(crate) fn uses_color_scheme(&self) -> bool {
        self.uses_color_scheme
    }

    /// Forgets the styles of nodes that are gone.
    pub fn forget(&mut self, ids: &[NodeId]) {
        for &id in ids {
            self.styles.remove(id);
            if self.explicit_parents.contains(&id) {
                Arc::make_mut(&mut self.explicit_parents).remove(&id);
            }
            reach::Viewport::record(&mut self.viewport, id, Axes::default(), false);
            if self.measured_containers.contains_key(&id) {
                Arc::make_mut(&mut self.measured_containers).remove(&id);
            }
            if self.pointer.contains(&id) {
                Arc::make_mut(&mut self.pointer).remove(&id);
            }
            self.overlay.remove(&id);
        }
        if !self.pseudo_overlay.is_empty() {
            let gone: HashSet<NodeId> = ids.iter().copied().collect();
            self.pseudo_overlay.retain(|(id, _), _| !gone.contains(id));
        }
        self.boxes.forget(ids);
        self.rebuild_pseudo_shown();
    }

    /// 复用时仍需登记所在文档和容器，后面的子孙可能依赖它们。
    fn style_element(
        &mut self,
        pass: &mut Pass<'_>,
        dom: &Dom,
        id: NodeId,
        inherited: &Arc<Style>,
        old: Option<&Arc<Style>>,
        before: Option<&PreviousStyles>,
    ) -> (Styled, bool) {
        if let (Some(media), Some(old)) = (&mut pass.media, old)
            && let Some(parent) = dom.flat_parent(id)
            && let Some(Some(previous)) = before.and_then(|styles| styles.get(&parent))
            && let Some(style) = media.inherit(dom, id, old, previous, inherited)
            && (Arc::ptr_eq(old, &style) || media.inherit_parts(&mut self.boxes, id, old, &style))
        {
            pass.walk.enter_document_of(id);
            pass.walk
                .record_container_state(id, &style, Some(inherited));
            return (
                Styled {
                    style,
                    pointer: self.pointer.contains(&id),
                    parts: Vec::new(),
                },
                false,
            );
        }
        pass.walk.used_viewport = Axes::default();
        let styled = pass.walk.styled(id, inherited, Parts::Matching);
        if styled.style.has_explicit_inherits()
            && let Some(parent) = dom.flat_parent(id)
            && !self.explicit_parents.contains(&parent)
        {
            Arc::make_mut(&mut self.explicit_parents).insert(parent);
        }
        (styled, true)
    }

    fn prepare_variables(
        &self,
        pass: &mut Pass<'_>,
        dom: &Dom,
        styler: &Styler,
        id: NodeId,
        old: Option<&Style>,
        style: &Style,
    ) {
        if pass.inline_root == Some(id)
            && let Some(previous) = old
        {
            pass.media = media::MediaRestyle::inline(dom, id, styler, self, previous, style);
        } else if id == dom.html
            && let Some(media) = &mut pass.media
            && old.is_none_or(|old| !media.prepare(dom, styler, self, old, style))
        {
            pass.media = None;
        }
    }

    fn inherited_at_root(&self, dom: &Dom, root: NodeId, empty: &Arc<Style>) -> Arc<Style> {
        if dom.is_iframe_document_root(root) {
            Arc::clone(empty)
        } else {
            dom.flat_parent(root)
                .and_then(|parent| self.styles.get(parent).cloned())
                .unwrap_or_else(|| Arc::clone(empty))
        }
    }

    fn style_text(pass: &mut Pass<'_>, inherited: &Arc<Style>) -> Styled {
        let (_, shared) = pass
            .texts
            .entry(Arc::as_ptr(inherited))
            .or_insert_with(|| (Arc::clone(inherited), Arc::new(inheritable(inherited))));
        Styled {
            style: Arc::clone(shared),
            pointer: false,
            parts: Vec::new(),
        }
    }

    /// Works out `root` and what is below it from `inherited`, sharing `pass` caches across roots.
    /// `mode` controls whether descendants can be pruned when `root`'s style (or only its
    /// inheritable subset for inline-style-only mutations) did not change.
    /// `before` gets the style each node had, the first time the pass reaches it.
    #[allow(clippy::too_many_arguments)]
    fn subtree(
        &mut self,
        pass: &mut Pass<'_>,
        dom: &Dom,
        styler: &Styler,
        root: NodeId,
        inherited: Arc<Style>,
        mode: RootMode,
        mut before: Option<&mut PreviousStyles>,
    ) {
        // A node's style is shared with the children that inherit from it, not copied for each.
        let mut stack = vec![(root, inherited, mode)];
        while let Some((id, inherited, mode)) = stack.pop() {
            let is_element = dom.get(id).is_some_and(|node| node.is_element());
            let old = self.styles.get(id).cloned();
            let (
                Styled {
                    style,
                    pointer,
                    parts,
                },
                updated,
            ) = if is_element {
                self.style_element(pass, dom, id, &inherited, old.as_ref(), before.as_deref())
            } else {
                (Self::style_text(pass, &inherited), false)
            };
            if updated && (id == dom.html || pass.inline_root == Some(id)) {
                self.prepare_variables(pass, dom, styler, id, old.as_deref(), &style);
            }
            let _time = profile::time(Phase::Bookkeeping);
            let same = old
                .as_ref()
                .is_some_and(|old| is_same_style(&mut pass.compared, old, &style));
            // 仅重挂变量表时普通属性、列表属性和指针依赖均未动。仍保留差分、
            // 容器查询判定和子树传播，以便后代读到新值。
            if updated {
                self.boxes.note_node(dom, id, old.as_deref(), &style);
            }
            let container =
                is_element && (is_size_container(&style) || dom.iframe_document(id).is_some());
            let whole = mode == RootMode::Whole
                // 根字号等可能直接影响深层的 rem，即使中间节点的继承样式没有变化。
                || (id == dom.html && !same)
                || (!same && (container || old.as_deref().is_some_and(is_size_container)))
                || (is_element
                    && pass.walk.query_changed(
                        id,
                        old.as_deref(),
                        &style,
                        &inherited,
                        before.as_deref(),
                        container,
                    ));
            if whole || !same {
                let local = old.as_deref().filter(|old| {
                    !whole
                        && mode == RootMode::StyleOnly
                        && old.same_customs(&style)
                        && old.same_inherited(&style)
                });
                let descend = if whole { RootMode::Whole } else { mode };
                self.push_children(dom, id, local, &style, descend, &mut stack);
            }
            // A style that came out as it was stays the one the snapshots already share.
            let style = old.as_ref().filter(|_| same).cloned().unwrap_or(style);
            if let Some(before) = before.as_deref_mut() {
                before.entry(id).or_insert(old);
            }
            if updated {
                self.update_parts(pass, dom, styler, id, &style, parts);
                // 即便计算值未变，50vw 改成等值 px 后也应解除依赖。
                reach::Viewport::record(&mut self.viewport, id, pass.walk.used_viewport, container);
            }
            self.styles.insert(id, style);
            if is_element && !updated {
                continue;
            }
            if pointer {
                if !self.pointer.contains(&id) {
                    Arc::make_mut(&mut self.pointer).insert(id);
                }
            } else if self.pointer.contains(&id) {
                Arc::make_mut(&mut self.pointer).remove(&id);
            }
        }
    }

    /// 位置等非继承属性改变时，只沿显式读取该属性的子节点继续传播。
    fn push_children(
        &self,
        dom: &Dom,
        id: NodeId,
        only_explicit: Option<&Style>,
        style: &Arc<Style>,
        mode: RootMode,
        stack: &mut Vec<(NodeId, Arc<Style>, RootMode)>,
    ) {
        if only_explicit.is_some() && !self.explicit_parents.contains(&id) {
            return;
        }
        for child in dom.style_children(id) {
            if let Some(previous) = only_explicit
                && self
                    .styles
                    .get(child)
                    .is_some_and(|s| !s.reads_changed_own(previous, style))
            {
                continue;
            }
            let next = if dom.is_iframe_document_root(child) {
                Arc::new(Style::new())
            } else {
                Arc::clone(style)
            };
            stack.push((child, next, mode));
        }
    }

    fn update_parts(
        &mut self,
        pass: &mut Pass<'_>,
        dom: &Dom,
        styler: &Styler,
        id: NodeId,
        style: &Arc<Style>,
        mut parts: Vec<(PseudoElement, Arc<Style>)>,
    ) {
        // What is not rendered has no boxes.
        let rendered = style.get("display").is_none_or(|display| display != "none");
        // Every list item has a marker, as the user agent's sheet says, unless its type is
        // `none`; a rule for `::marker` only styles it.
        let item = rendered
            && style
                .get("display")
                .is_some_and(|display| display == "list-item")
            // `list-style-type: none` has nothing to show, and a box would make every
            // change to what its item inherits (a hover colour) a new box to lay out.
            && style
                .get("list-style-type")
                .is_none_or(|kind| !kind.trim().eq_ignore_ascii_case("none"))
            && !parts.iter().any(|(part, _)| *part == PseudoElement::Marker);
        for part in &styler.parts {
            let found = parts.iter().position(|(found, _)| found == part);
            let made = found.filter(|_| rendered).map(|at| parts.swap_remove(at).1);
            if *part == PseudoElement::Marker && made.is_none() && item {
                continue;
            }
            self.boxes.set(dom, id, *part, made);
        }
        if item {
            let previous = std::mem::take(&mut pass.walk.used_viewport);
            let (_, made, used_viewport) =
                pass.markers.entry(Arc::as_ptr(style)).or_insert_with(|| {
                    let marker = pass
                        .walk
                        .part_style_shared(None, None, &[], style, (None, None));
                    (Arc::clone(style), marker, pass.walk.used_viewport)
                });
            pass.walk.used_viewport = previous;
            pass.walk.used_viewport |= *used_viewport;
            self.boxes
                .set(dom, id, PseudoElement::Marker, Some(Arc::clone(made)));
        } else if !styler.parts.contains(&PseudoElement::Marker) {
            // It may have been a list item.
            self.boxes.set(dom, id, PseudoElement::Marker, None);
        }
    }
}

/// 节点在本次刷新前的样式，首次出现在树中的节点记为 None。
type PreviousStyles = HashMap<NodeId, Option<Arc<Style>>>;

/// Shared caches for one cascade/refresh pass across all roots.
struct Pass<'a> {
    walk: Walk<'a>,
    media: Option<media::MediaRestyle>,
    inline_root: Option<NodeId>,
    /// What the text nodes under a node all come to, the same inheritable part of it, held
    /// with the parent so its address stays its own.
    texts: FxHashMap<*const Style, (Arc<Style>, Arc<Style>)>,
    /// Whether an old style is the new one, by the two: the rows of a list are all compared
    /// with the same pair. Both are held, so that their addresses stay their own.
    compared: Compared,
    /// The `::marker` style of the list items that no rule is written for: it is a function of
    /// the item's style, so the items that share a style share it.
    /// The item's style is held with it, so that its address stands for it all the pass.
    markers: FxHashMap<*const Style, (Arc<Style>, Arc<Style>, Axes)>,
}

impl<'a> Pass<'a> {
    fn new(
        dom: &'a Dom,
        styler: &'a Styler,
        root_metrics: (f32, f32),
        memo: Memo,
        measured_containers: Arc<FxHashMap<NodeId, [f32; 2]>>,
    ) -> Self {
        Self {
            walk: Walk::new_with_memo(dom, styler, root_metrics, memo, measured_containers),
            media: None,
            inline_root: None,
            texts: FxHashMap::default(),
            compared: Compared::default(),
            markers: FxHashMap::default(),
        }
    }
}

/// What a pass has compared already: two styles by their addresses, held so that the addresses
/// stay their own, and whether they are equal.
type Compared = FxHashMap<(usize, usize), (Arc<Style>, Arc<Style>, bool)>;

/// 仅单一行内样式写入可直接追踪变量，不跨越结构、选择器或视口更新。
fn inline_change(
    dom: &Dom,
    styler: &Styler,
    changed: &[NodeId],
    touched: &HashMap<NodeId, Touch>,
    roots: &[(NodeId, RootMode)],
) -> Option<NodeId> {
    let (&[id], &[(root, mode)]) = (changed, roots) else {
        return None;
    };
    (root == id
        && touched.get(&id) == Some(&Touch::Style)
        && !styler.features().reads_style_attr
        && (mode == RootMode::StyleOnly || id == dom.html))
        .then_some(id)
}

/// Whether the style `old` is the one `new`, by address or else by content, remembering the answer
/// for the pair: the rows of a list are all compared with the same two.
fn is_same_style(compared: &mut Compared, old: &Arc<Style>, new: &Arc<Style>) -> bool {
    if Arc::ptr_eq(old, new) {
        return true;
    }
    if old.customs_definitely_differ(new) {
        return false;
    }
    compared
        .entry((Arc::as_ptr(old) as usize, Arc::as_ptr(new) as usize))
        .or_insert_with(|| (Arc::clone(old), Arc::clone(new), **old == **new))
        .2
}

/// What a [`Computed::refresh`] did.
#[derive(Default)]
pub struct Refreshed {
    /// The style each node it worked out had before, `None` for one that had none, by node.
    pub before: PreviousStyles,
    compared: Compared,
}

impl Refreshed {
    /// Whether `old` and `new` are equal, reusing style comparisons already performed in the pass.
    pub(crate) fn is_same(&mut self, old: &Option<Arc<Style>>, new: &Option<Arc<Style>>) -> bool {
        match (old, new) {
            (Some(a), Some(b)) => is_same_style(&mut self.compared, a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

/// The style of one node, worked out along its ancestors from the root: what
/// `getComputedStyle` answers in the middle of a turn, before the document is cascaded again.
pub fn style_of(dom: &Dom, styler: &Styler, id: NodeId) -> Style {
    style_along(dom, styler, id, Parts::No, false).0
}

/// The before-change starting style of `id`, including `@starting-style` rules on `id`.
pub(super) fn starting_style_of(dom: &Dom, styler: &Styler, id: NodeId) -> Style {
    style_along(dom, styler, id, Parts::No, true).0
}

/// [`style_of`] for one of the element's parts: `::before`'s style, which inherits from the
/// element and is set by the rules written `::before` — what `getComputedStyle(element, '::before')`
/// answers, whether or not the part has a box.
pub(crate) fn style_of_part(dom: &Dom, styler: &Styler, id: NodeId, part: PseudoElement) -> Style {
    style_along(dom, styler, id, Parts::Only(part), false).1
}

/// The style of `id` and of the `wanted` part of it, worked out down from the root.
fn style_along(
    dom: &Dom,
    styler: &Styler,
    id: NodeId,
    wanted: Parts,
    include_starting: bool,
) -> (Style, Style) {
    let mut chain = vec![id];
    let mut at = dom.flat_parent(id);
    while let Some(node) = at {
        chain.push(node);
        at = dom.flat_parent(node);
    }
    let mut walk = Walk::new(dom, styler, (ROOT_FONT_SIZE, ROOT_FONT_SIZE * 1.2));
    let mut style = Arc::new(Style::new());
    let mut part = Style::new();
    for node in chain.into_iter().rev() {
        if dom.is_iframe_document_root(node) {
            style = Arc::new(Style::new());
        }
        // Only the element itself has a part the caller asked about or `@starting-style` applied.
        let wanted = if node == id { wanted } else { Parts::No };
        let styled = walk.styled_with(node, &style, wanted, include_starting && node == id);
        style = styled.style;
        part = styled
            .parts
            .into_iter()
            .next()
            .map(|(_, part)| Arc::try_unwrap(part).unwrap_or_else(|shared| (*shared).clone()))
            .unwrap_or_default();
    }
    (
        Arc::try_unwrap(style).unwrap_or_else(|shared| (*shared).clone()),
        part,
    )
}

/// The cascaded style of every node in `chain` (ordered root-to-target), worked out along the
/// chain without cascading the rest of the document. When `cached` is provided (and already fresh
/// for `styler`), any clean prefix of `chain` (notably `html` and `body`, which hold theme custom
/// properties) is reused directly from `cached`.
pub(crate) fn styles_along(
    dom: &Dom,
    styler: &Styler,
    cached: Option<&Computed>,
    chain: &[NodeId],
) -> Vec<Arc<Style>> {
    let mut out = Vec::with_capacity(chain.len());
    let mut parent = Arc::new(Style::new());
    let mut start = 0;
    if let Some(computed) = cached {
        let features = styler.features();
        for &node in chain {
            let Some(style) = reach::clean_cached_ancestor(dom, features, computed, node) else {
                break;
            };
            parent = Arc::clone(&style);
            out.push(style);
            start += 1;
        }
    }
    if start < chain.len() {
        let root_metrics = cached
            .filter(|_| start > 0)
            .map_or((ROOT_FONT_SIZE, ROOT_FONT_SIZE * 1.2), |computed| {
                computed.root_metrics(dom)
            });
        let mut walk = Walk::new(dom, styler, root_metrics);
        if let Some(computed) = cached {
            walk.root_style = computed.styles.get(dom.html).cloned();
            walk.measured_containers = Arc::clone(&computed.measured_containers);
            seed_ancestor_containers(&mut walk, chain[start], &computed.styles);
        }
        for &node in &chain[start..] {
            if dom.is_iframe_document_root(node) {
                parent = Arc::new(Style::new());
            }
            let styled = walk.styled(node, &parent, Parts::No);
            parent = styled.style;
            out.push(Arc::clone(&parent));
        }
    }
    out
}

/// Where a declaration ranks in the cascade, lowest first: its precedence, then the layer it
/// is in, then the specificity of its selector, then `@scope` proximity, then the order of its rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Rank {
    pub(super) precedence: Precedence,
    /// The layer's place as [`layer::key`] gives it.
    pub(super) layer: u32,
    pub(super) specificity: (u32, u32, u32),
    /// `@scope` proximity (`0` for unscoped; `u32::MAX - hops` for scoped, higher wins).
    pub(super) proximity: u32,
    pub(super) order: usize,
}

impl Rank {
    /// HTML presentational attribute hints: above user-agent defaults, below any author rule.
    fn presentational(order: usize) -> Self {
        Self {
            precedence: Precedence::Presentational,
            layer: 0,
            specificity: (0, 0, 0),
            proximity: 0,
            order,
        }
    }

    /// The inline style's: over every rule of its precedence.
    fn inline(important: bool) -> Self {
        Self {
            precedence: if important {
                Precedence::ImportantInline
            } else {
                Precedence::Inline
            },
            layer: 0,
            specificity: (u32::MAX, 0, 0),
            proximity: 0,
            order: usize::MAX,
        }
    }

    /// The origin, importance and layer, which `revert-layer` rolls back by.
    pub(super) fn place(self) -> Place {
        (self.precedence, self.layer)
    }
}
