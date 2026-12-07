//! The cascade: which declaration wins where, and the computed styles it leaves.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::ROOT_FONT_SIZE;
use super::apply::{apply, says_revert};
use super::boxes::Boxes;
use super::calc::{Metrics, length};
use super::hints;
use super::layer::Place;
use super::logical::{LOGICAL, WritingMode, physical};
use super::media::Environment;
use super::post::{
    Memo, compute_font_size, compute_line_height, compute_math, normalize_colors,
    resolved_line_height,
};
use super::profile::{self, Phase};
use super::pseudo::{PseudoBox, PseudoElement};
use super::reach::{self, RootMode};
use super::scope::{ContainerBox, matched_rules, query_container_sizes, record_container_box};
use super::selector::MatchCache;
use super::sheet::Declaration;
use super::shorthand::{expansion, pending};
use super::styler::{Features, Styler};
use super::values::{
    MAX_VARIABLE_BYTES, absolutize_inherited_lengths, is_inherited, resolve_custom_into, substitute,
};
use crate::dom::marks::Touch;
use crate::dom::{Dom, Namespace, Node, NodeId};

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
    pub(super) styles: HashMap<NodeId, Arc<Style>>,
    key: Option<u64>,
    /// The nodes a `:hover` or `:active` rule would change: the ones a drawer follows the
    /// pointer on.
    pointer: HashSet<NodeId>,
    /// The boxes of the pseudo-elements.
    boxes: Boxes,
    /// What an animation makes of the nodes it drives, over what the cascade made of them.
    overlay: HashMap<NodeId, Arc<Style>>,
    /// Whether any cascaded `font-size` or CSS math expression resolved against viewport units.
    uses_viewport: bool,
    /// Whether any cascaded color used `light-dark()`.
    uses_color_scheme: bool,
    /// Whether any cascaded element established a CSS size container (`container-type`).
    has_containers: bool,
    /// Reusable color and math parse cache kept across refreshes on the live document.
    memo: ScratchMemo,
}

impl Computed {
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
        self.overlay.get(&node).or_else(|| self.styles.get(&node))
    }

    /// The node's style as the cascade made it, animations aside, shared: what a restyle is
    /// compared with and an animation starts from.
    pub(crate) fn cascaded(&self, node: NodeId) -> Option<Arc<Style>> {
        self.styles.get(&node).cloned()
    }

    /// Puts the values animations give the nodes they drive over the cascade's. Answers the
    /// nodes whose shown style changed by it.
    pub(crate) fn set_overlay(&mut self, overlay: HashMap<NodeId, Arc<Style>>) -> Vec<NodeId> {
        let moved = |a: &HashMap<NodeId, Arc<Style>>, b: &HashMap<NodeId, Arc<Style>>| {
            a.iter()
                .filter(|(node, style)| b.get(node) != Some(style))
                .map(|(node, _)| *node)
                .collect::<Vec<_>>()
        };
        let mut changed = moved(&overlay, &self.overlay);
        changed.extend(moved(&self.overlay, &overlay));
        changed.sort_unstable();
        changed.dedup();
        self.overlay = overlay;
        changed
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
    /// that are no boxes of their own, by the element and the part. They are not nodes.
    pub(crate) fn pseudo(&self) -> &Arc<HashMap<(NodeId, PseudoElement), PseudoBox>> {
        self.boxes.all()
    }

    /// The nodes whose pseudo-element boxes changed since this was last asked, which look
    /// different though their own style may not.
    pub(crate) fn take_pseudo_changes(&mut self) -> Vec<NodeId> {
        self.boxes.take_changed()
    }

    /// Cascades `styler` onto every node in the document.
    pub fn cascade(dom: &Dom, styler: &Styler) -> Self {
        let mut out = Computed::default();
        let mut pass = Pass::new(dom, styler, out.root_metrics(dom), Memo::default());
        out.subtree(
            &mut pass,
            dom,
            styler,
            dom.document,
            Arc::new(Style::new()),
            RootMode::Whole,
            &mut HashMap::new(),
        );
        out.boxes.count(dom, &out.styles);
        out.uses_viewport = pass.walk.used_viewport;
        out.uses_color_scheme = pass.walk.used_color_scheme;
        out.has_containers = pass.walk.saw_container;
        out.memo.0 = pass.walk.memo;
        out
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
    /// (`.a:has(.x) > .b`); see [`Features`]. What is not reached is what it was.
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
        let empty = Arc::new(Style::new());
        let mut memo = std::mem::take(&mut self.memo.0);
        memo.sync_env(styler.environment());
        if self.key != Some(key) {
            self.styles.clear();
            self.pointer.clear();
            self.boxes.clear();
            self.uses_viewport = false;
            self.uses_color_scheme = false;
            self.has_containers = false;
            self.key = Some(key);
            let mut pass = Pass::new(dom, styler, self.root_metrics(dom), memo);
            self.subtree(
                &mut pass,
                dom,
                styler,
                dom.document,
                empty,
                RootMode::Whole,
                &mut refreshed.before,
            );
            self.uses_viewport = pass.walk.used_viewport;
            self.uses_color_scheme = pass.walk.used_color_scheme;
            self.has_containers = pass.walk.saw_container;
            self.memo.0 = pass.walk.memo;
            self.boxes.count(dom, &self.styles);
            refreshed.compared = pass.compared;
            return refreshed;
        }
        if touched.values().any(|touch| *touch == Touch::Children) {
            self.boxes.mark_dirty();
        }
        let roots = reach::roots(dom, styler.features(), changed, touched, child_from);
        if !roots.is_empty() {
            let mut pass = Pass::new(dom, styler, self.root_metrics(dom), memo);
            for (root, mode) in roots {
                if styler.has_container_queries || self.has_containers {
                    seed_ancestor_containers(
                        dom,
                        root,
                        &self.styles,
                        styler.environment(),
                        &mut pass.walk.containers,
                    );
                }
                let inherited = if dom.is_iframe_document_root(root) {
                    Arc::clone(&empty)
                } else {
                    dom.flat_parent(root)
                        .and_then(|parent| self.styles.get(&parent).cloned())
                        .unwrap_or_else(|| Arc::clone(&empty))
                };
                self.subtree(
                    &mut pass,
                    dom,
                    styler,
                    root,
                    inherited,
                    mode,
                    &mut refreshed.before,
                );
            }
            self.uses_viewport |= pass.walk.used_viewport;
            self.uses_color_scheme |= pass.walk.used_color_scheme;
            self.has_containers |= pass.walk.saw_container;
            self.memo.0 = pass.walk.memo;
            refreshed.compared = pass.compared;
        } else {
            self.memo.0 = memo;
        }
        self.boxes.count(dom, &self.styles);
        refreshed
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
            .filter(|(id, style)| self.styles.get(id) != Some(style))
            .map(|(id, _)| *id)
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
                .filter(|key| !theirs.contains_key(key) && fresh.styles.contains_key(&key.0))
                .map(|key| key.0),
        );
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Whether these styles were worked out from the sheets `key` stands for.
    pub fn is_fresh(&self, key: u64) -> bool {
        self.key == Some(key)
    }

    /// Whether any cascaded `font-size` or math function depended on viewport units.
    pub(crate) fn uses_viewport(&self) -> bool {
        self.uses_viewport
    }

    /// Whether any cascaded color used `light-dark()`.
    pub(crate) fn uses_color_scheme(&self) -> bool {
        self.uses_color_scheme
    }

    /// Forgets the styles of nodes that are gone.
    pub fn forget(&mut self, ids: &[NodeId]) {
        for id in ids {
            self.styles.remove(id);
            self.pointer.remove(id);
            self.overlay.remove(id);
        }
        self.boxes.forget(ids);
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
        before: &mut HashMap<NodeId, Option<Arc<Style>>>,
    ) {
        // A node's style is shared with the children that inherit from it, not copied for each.
        let mut stack = vec![(root, inherited)];
        while let Some((id, inherited)) = stack.pop() {
            let is_element = dom.get(id).is_some_and(|node| node.is_element());
            let (style, pointer, parts) = if is_element {
                let Styled {
                    style,
                    pointer,
                    parts,
                } = pass.walk.styled(id, &inherited, Parts::Matching);
                (style, pointer, parts)
            } else {
                let (_, shared) = pass
                    .texts
                    .entry(Arc::as_ptr(&inherited))
                    .or_insert_with(|| (Arc::clone(&inherited), Arc::new(inheritable(&inherited))));
                (Arc::clone(shared), false, Vec::new())
            };
            let _time = profile::time(Phase::Bookkeeping);
            let old = self.styles.get(&id).cloned();
            let same = old
                .as_ref()
                .is_some_and(|old| is_same_style(&mut pass.compared, old, &style));
            // What the counters are counted from, so that a refresh that touched none of it does
            // not count them again.
            if is_element {
                self.boxes.note_node(dom, id, old.as_deref(), &style);
            }
            let is_container_change = !same
                && (is_size_container(&style) || old.as_deref().is_some_and(is_size_container));
            let descend = is_container_change
                || match mode {
                    RootMode::Whole => true,
                    RootMode::Prune => !same,
                    RootMode::StyleOnly => {
                        !same
                            && (dom.has_inline_inherit()
                                || old.as_deref().is_none_or(|old| {
                                    !same_propagated_style(old, &style, styler.features())
                                }))
                    }
                };
            if descend {
                for child in dom.flat_children(id) {
                    let next = if dom.is_iframe_document_root(child) {
                        Arc::new(Style::new())
                    } else {
                        Arc::clone(&style)
                    };
                    stack.push((child, next));
                }
            }
            // A style that came out as it was stays the one the snapshots already share.
            let style = old.clone().filter(|_| same).unwrap_or(style);
            before.entry(id).or_insert(old);
            if is_element {
                self.update_parts(pass, dom, styler, id, &style, parts);
            }
            self.styles.insert(id, style);
            if pointer {
                self.pointer.insert(id);
            } else {
                self.pointer.remove(&id);
            }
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
            let made = pass
                .markers
                .entry(Arc::as_ptr(style))
                .or_insert_with(|| {
                    let marker = pass.walk.part_style_shared(Vec::new(), style, (None, None));
                    (Arc::clone(style), marker)
                })
                .1
                .clone();
            self.boxes.set(dom, id, PseudoElement::Marker, Some(made));
        } else if !styler.parts.contains(&PseudoElement::Marker) {
            // It may have been a list item.
            self.boxes.set(dom, id, PseudoElement::Marker, None);
        }
    }
}

/// Shared caches for one cascade/refresh pass across all roots.
struct Pass<'a> {
    walk: Walk<'a>,
    /// What the text nodes under a node all come to, the same inheritable part of it, held
    /// with the parent so its address stays its own.
    texts: HashMap<*const Style, (Arc<Style>, Arc<Style>)>,
    /// Whether an old style is the new one, by the two: the rows of a list are all compared
    /// with the same pair. Both are held, so that their addresses stay their own.
    compared: Compared,
    /// The `::marker` style of the list items that no rule is written for: it is a function of
    /// the item's style, so the items that share a style share it.
    /// The item's style is held with it, so that its address stands for it all the pass.
    markers: HashMap<*const Style, (Arc<Style>, Arc<Style>)>,
}

impl<'a> Pass<'a> {
    fn new(dom: &'a Dom, styler: &'a Styler, root_metrics: (f32, f32), memo: Memo) -> Self {
        Self {
            walk: Walk::new_with_memo(dom, styler, root_metrics, memo),
            texts: HashMap::new(),
            compared: Compared::new(),
            markers: HashMap::new(),
        }
    }
}

/// Whether `old` and `new` are identical on all properties that can propagate to descendants via
/// inheritance (custom properties, CSS inherited properties, and any property explicitly declared
/// `inherit` in the active stylesheets).
fn same_propagated_style(old: &Style, new: &Style, features: &Features) -> bool {
    if !old.same_customs(new) {
        return false;
    }
    if features.inherit_all {
        return old.plain() == new.plain();
    }
    for (key, value) in old.plain() {
        if features.propagates_to_children(key) && new.plain().get(key) != Some(value) {
            return false;
        }
    }
    for (key, value) in new.plain() {
        if features.propagates_to_children(key) && old.plain().get(key) != Some(value) {
            return false;
        }
    }
    true
}

/// What a pass has compared already: two styles by their addresses, held so that the addresses
/// stay their own, and whether they are equal.
type Compared = HashMap<(usize, usize), (Arc<Style>, Arc<Style>, bool)>;

/// Whether the style `old` is the one `new`, by address or else by content, remembering the answer
/// for the pair: the rows of a list are all compared with the same two.
fn is_same_style(compared: &mut Compared, old: &Arc<Style>, new: &Arc<Style>) -> bool {
    Arc::ptr_eq(old, new)
        || compared
            .entry((Arc::as_ptr(old) as usize, Arc::as_ptr(new) as usize))
            .or_insert_with(|| (Arc::clone(old), Arc::clone(new), **old == **new))
            .2
}

/// The map in `pool` equal to `style`, or `style` made shared and added to it.
fn intern(pool: &mut HashMap<u64, Vec<Arc<Style>>>, style: Style) -> Arc<Style> {
    let same = pool.entry(style.content_hash()).or_default();
    if let Some(found) = same.iter().find(|found| ***found == style) {
        return Arc::clone(found);
    }
    let made = Arc::new(style);
    same.push(Arc::clone(&made));
    made
}

/// What a [`Computed::refresh`] did.
#[derive(Default)]
pub struct Refreshed {
    /// The style each node it worked out had before, `None` for one that had none, by node.
    pub before: HashMap<NodeId, Option<Arc<Style>>>,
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

/// One pass of the cascade over a tree: what it reads, and what it keeps from one node to the
/// next.
struct Walk<'a> {
    dom: &'a Dom,
    styler: &'a Styler,
    cache: MatchCache,
    /// The root element's font size, which `rem` is measured against; sixteen until the root
    /// is styled.
    root_font_size: f32,
    /// The root element's line height, which `rlh` is measured against.
    root_line_height: f32,
    /// What values came to, kept for the pass: a page says the same few hundred values over and
    /// over, and working one out is a parse.
    memo: Memo,
    /// The styles of this pass, by what is in them: elements that come out the same (the rows of
    /// a list) share one map. Nothing changes a map once it is shared.
    pool: HashMap<u64, Vec<Arc<Style>>>,
    /// What elements with the same parent style, the same declarations and nothing of their own
    /// (no inline style) came to: they are the same style, worked out once. The parent's style is
    /// held with it, so that its address stays its own.
    shared: HashMap<Shared, (Arc<Style>, Arc<Style>, f32, f32)>,
    /// What pseudo-element parts with the same host element style and declarations came to
    /// (for instance a universal `::selection` rule matched on every element).
    part_shared: HashMap<PartShared, (Arc<Style>, Arc<Style>)>,
    /// Whether any `font-size` or math function in this pass read viewport units.
    used_viewport: bool,
    /// Whether any color in this pass read `light-dark()`.
    used_color_scheme: bool,
    /// Resolved size containers computed so far during this top-down walk (`@container` & `cq*`).
    containers: HashMap<NodeId, ContainerBox>,
    /// Whether any element walked in this pass established a size container.
    saw_container: bool,
}

/// Maximum inline declarations on an element that still participate in [`Walk::shared`].
const MAX_SHARED_INLINE: usize = 4;

/// What a style made by [`Walk::compute`] depends on, for elements with no or few inline styles.
#[derive(PartialEq, Eq, Hash)]
struct Shared {
    /// The address of the style they inherit.
    parent: usize,
    /// The stylesheet declarations that apply (never local inline pointers), by rank and address.
    rules: Vec<(Rank, usize)>,
    /// Short inline declarations, by value.
    inline: Vec<(String, String, bool)>,
    /// HTML presentational hint declarations, by value.
    hints: Vec<(String, String)>,
    root: bool,
    hidden: bool,
    revert: bool,
    /// The root font size's bits.
    root_font_size: u32,
    /// The root line height's bits.
    root_line_height: u32,
    /// Nearest query-container `(width, height)` bits (`u32::MAX` when absent).
    container_size: (u32, u32),
}

/// What a pseudo-element style made by [`Walk::part_style_shared`] depends on.
#[derive(PartialEq, Eq, Hash)]
struct PartShared {
    element: usize,
    rules: Vec<(Rank, usize)>,
    revert: bool,
    root_font_size: u32,
    root_line_height: u32,
    container_size: (u32, u32),
}

/// What the cascade makes of a node: its style, whether the pointer being on it would make
/// another rule apply, and the styles of those of its parts that are pseudo-elements.
struct Styled {
    style: Arc<Style>,
    pointer: bool,
    parts: Vec<(PseudoElement, Arc<Style>)>,
}

/// Which parts of an element are worked out beside it.
#[derive(Clone, Copy)]
enum Parts {
    /// None: the style of an ancestor, or of a text node.
    No,
    /// Those that rules are written for and the element can have: what a drawer is given.
    Matching,
    /// This one, whatever the rules say: what `getComputedStyle(element, '::before')` answers.
    Only(PseudoElement),
}

/// What differs between the styles of the things a walk works out.
#[derive(Clone, Copy, Default)]
struct Cascading {
    /// It is the root element, whose `rem` is the initial font size.
    root: bool,
    /// It has the `hidden` attribute, which is the user agent's `display: none`.
    hidden: bool,
    /// Some declaration of it says `revert-layer`.
    revert: bool,
}

impl<'a> Walk<'a> {
    fn new(dom: &'a Dom, styler: &'a Styler, root_metrics: (f32, f32)) -> Self {
        Self::new_with_memo(dom, styler, root_metrics, Memo::default())
    }

    fn new_with_memo(
        dom: &'a Dom,
        styler: &'a Styler,
        (root_font_size, root_line_height): (f32, f32),
        memo: Memo,
    ) -> Self {
        Self {
            dom,
            styler,
            cache: MatchCache::default(),
            root_font_size,
            root_line_height,
            memo,
            pool: HashMap::new(),
            shared: HashMap::new(),
            part_shared: HashMap::new(),
            used_viewport: false,
            used_color_scheme: false,
            containers: HashMap::new(),
            saw_container: false,
        }
    }

    fn shared_key(
        &self,
        inherited: &Arc<Style>,
        rules: &[(Rank, &Declaration)],
        inline: &[Declaration],
        hints: &[Declaration],
        cascading: Cascading,
        container: (Option<f32>, Option<f32>),
    ) -> Option<Shared> {
        (inline.len() + hints.len() <= MAX_SHARED_INLINE).then(|| Shared {
            parent: Arc::as_ptr(inherited) as usize,
            rules: rules
                .iter()
                .map(|(rank, declaration)| (*rank, std::ptr::from_ref(*declaration) as usize))
                .collect(),
            inline: inline
                .iter()
                .map(|d| (d.name.clone(), d.value.clone(), d.important))
                .collect(),
            hints: hints
                .iter()
                .map(|d| (d.name.clone(), d.value.clone()))
                .collect(),
            root: cascading.root,
            hidden: cascading.hidden,
            revert: cascading.revert,
            root_font_size: self.root_font_size.to_bits(),
            root_line_height: self.root_line_height.to_bits(),
            container_size: (
                container.0.map_or(u32::MAX, f32::to_bits),
                container.1.map_or(u32::MAX, f32::to_bits),
            ),
        })
    }

    /// The style of one node from what it `inherited`, with those of its `wanted` parts.
    fn styled(&mut self, id: NodeId, inherited: &Arc<Style>, wanted: Parts) -> Styled {
        self.styled_with(id, inherited, wanted, false)
    }

    fn styled_with(
        &mut self,
        id: NodeId,
        inherited: &Arc<Style>,
        wanted: Parts,
        include_starting: bool,
    ) -> Styled {
        let Some(node) = self.dom.get(id).filter(|node| node.is_element()) else {
            return Styled {
                style: Arc::new(inheritable(inherited)),
                pointer: false,
                parts: Vec::new(),
            };
        };
        let inline = inline_declarations(node);
        let hints = hints::presentational(self.dom, id, node);
        let styler = self.styler;
        profile::element();
        let want_parts = !matches!(wanted, Parts::No);
        let mut matched = {
            let _time = profile::time(Phase::Matching);
            matched_rules(
                self.dom,
                styler,
                id,
                want_parts,
                include_starting,
                &mut self.cache,
                &self.containers,
            )
        };
        matched.element.sort_by_key(|a| a.0);
        let root = id == self.dom.html || self.dom.is_iframe_document_root(id);
        let cascading = Cascading {
            root,
            hidden: node.attr("hidden").is_some() && node.namespace == Namespace::Html,
            revert: styler.revert || inline.iter().any(says_revert),
        };
        let container = query_container_sizes(self.dom, id, &self.containers);
        let style = self.resolve_element_style(
            inherited,
            matched.element,
            &inline,
            &hints,
            cascading,
            root,
            container,
        );
        if styler.has_container_queries || is_size_container(&style) {
            if is_size_container(&style) {
                self.saw_container = true;
            }
            record_container_box(
                self.dom,
                id,
                &style,
                styler.environment(),
                &mut self.containers,
            );
        }
        let parts = {
            let _time = profile::time(Phase::Parts);
            self.wanted_parts(node, matched.parts, wanted, &style, container)
        };
        Styled {
            style,
            pointer: matched.pointer,
            parts,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_element_style<'b>(
        &mut self,
        inherited: &Arc<Style>,
        mut matched: Vec<(Rank, &'b Declaration)>,
        inline: &'b [Declaration],
        hints: &'b [Declaration],
        cascading: Cascading,
        root: bool,
        container: (Option<f32>, Option<f32>),
    ) -> Arc<Style> {
        let lookup = profile::time(Phase::SharedLookup);
        let shared = self.shared_key(inherited, &matched, inline, hints, cascading, container);
        let found = shared.as_ref().and_then(|key| self.shared.get(key));
        drop(lookup);
        if let Some((_, style, font_size, line_height)) = found {
            if root {
                self.root_font_size = *font_size;
                self.root_line_height = *line_height;
            }
            return Arc::clone(style);
        }
        if !hints.is_empty() || !inline.is_empty() {
            matched.extend(
                hints
                    .iter()
                    .enumerate()
                    .map(|(i, declaration)| (Rank::presentational(i), declaration)),
            );
            matched.extend(
                inline
                    .iter()
                    .map(|declaration| (Rank::inline(declaration.important), declaration)),
            );
            matched.sort_by_key(|a| a.0);
        }
        let (style, font_size, line_height) =
            self.compute(matched, inherited, cascading, container);
        if root {
            self.root_font_size = font_size;
            self.root_line_height = line_height;
        }
        let style = {
            let _time = profile::time(Phase::Interning);
            intern(&mut self.pool, style)
        };
        if let Some(key) = shared {
            self.shared.insert(
                key,
                (
                    Arc::clone(inherited),
                    Arc::clone(&style),
                    font_size,
                    line_height,
                ),
            );
        }
        style
    }

    /// The styles of the parts of `node` (as `wanted` says) that `matched` has rules for, with
    /// `style` the node's own.
    fn wanted_parts(
        &mut self,
        node: &Node,
        matched: Vec<(PseudoElement, Vec<(Rank, &Declaration)>)>,
        wanted: Parts,
        style: &Arc<Style>,
        container: (Option<f32>, Option<f32>),
    ) -> Vec<(PseudoElement, Arc<Style>)> {
        let mut parts = Vec::new();
        for (part, mut declarations) in matched {
            let wanted = match wanted {
                Parts::No => false,
                // A reset like `*, ::before, ::after { box-sizing: border-box }` is about every
                // element, but a generated box with no `content` is no box.
                Parts::Matching => {
                    let generated = matches!(part, PseudoElement::Before | PseudoElement::After);
                    part.is_part_of(node, style)
                        && (!generated || declarations.iter().any(|(_, d)| d.name == "content"))
                }
                Parts::Only(only) => part == only,
            };
            if wanted {
                declarations.sort_by_key(|a| a.0);
                parts.push((part, self.part_style_shared(declarations, style, container)));
            }
        }
        if let Parts::Only(only) = wanted
            && parts.is_empty()
        {
            parts.push((only, self.part_style_shared(Vec::new(), style, container)));
        }
        parts
    }

    /// The style of a part of an element, which inherits from the element and is set by the
    /// rules written for the part, shared across elements with the same host style and rules.
    fn part_style_shared(
        &mut self,
        declarations: Vec<(Rank, &Declaration)>,
        element: &Arc<Style>,
        container: (Option<f32>, Option<f32>),
    ) -> Arc<Style> {
        let key = PartShared {
            element: Arc::as_ptr(element) as usize,
            rules: declarations
                .iter()
                .map(|(rank, declaration)| (*rank, std::ptr::from_ref(*declaration) as usize))
                .collect(),
            revert: self.styler.revert,
            root_font_size: self.root_font_size.to_bits(),
            root_line_height: self.root_line_height.to_bits(),
            container_size: (
                container.0.map_or(u32::MAX, f32::to_bits),
                container.1.map_or(u32::MAX, f32::to_bits),
            ),
        };
        if let Some((_, style)) = self.part_shared.get(&key) {
            return Arc::clone(style);
        }
        let cascading = Cascading {
            revert: self.styler.revert,
            ..Cascading::default()
        };
        let made = self.compute(declarations, element, cascading, container).0;
        let style = intern(&mut self.pool, made);
        self.part_shared
            .insert(key, (Arc::clone(element), Arc::clone(&style)));
        style
    }

    /// The style `matched`, lowest rank first, makes over what is `inherited`, with the size of
    /// its font and line height in pixels.
    fn compute(
        &mut self,
        matched: Vec<(Rank, &Declaration)>,
        inherited: &Style,
        cascading: Cascading,
        container: (Option<f32>, Option<f32>),
    ) -> (Style, f32, f32) {
        let mut style = {
            let _time = profile::time(Phase::Inheritance);
            inheritable(inherited)
        };
        self.seed_registered_properties(&mut style);
        // `hidden` is the user agent's `display: none`, under any author rule.
        if cascading.hidden {
            style.insert("display".into(), "none".into());
        }
        // What a node inherits is resolved already, so only a node that declares a custom
        // property or a `var()` has anything to work out; the rest would copy every inherited
        // custom property (a theme has hundreds) to find them unchanged.
        let varied = matched
            .iter()
            .any(|(_, d)| d.name.starts_with("--") || d.value.contains("var("));
        let font = {
            let _time = profile::time(Phase::Declarations);
            apply(
                &mut style,
                matched,
                inherited,
                cascading.revert,
                cascading.hidden,
            )
        };
        {
            let _time = profile::time(Phase::Variables);
            if varied
                || !self.styler.properties.is_empty()
                || style.plain().keys().any(|key| key.starts_with('\u{0}'))
            {
                resolve_variables(&mut style, inherited);
            }
        }
        self.validate_registered_properties(&mut style, inherited);
        let env = self.styler.environment();
        {
            let _time = profile::time(Phase::Colors);
            normalize_colors(
                &mut style,
                env.dark,
                &mut self.memo,
                &mut self.used_color_scheme,
            );
        }
        font.open(&mut style);
        let (root_font, root_lh) = if cascading.root {
            (ROOT_FONT_SIZE, ROOT_FONT_SIZE * 1.2)
        } else {
            (self.root_font_size, self.root_line_height)
        };
        let (font_size, line_height) = self.resolve_font_and_math(
            &mut style,
            inherited,
            cascading.root,
            (root_font, root_lh),
            container,
        );
        {
            let _time = profile::time(Phase::Absolutize);
            absolutize_inherited_lengths(&mut style, font_size, root_font);
        }
        style.clear_touched();
        style.intern_customs(&mut self.memo.customs);
        (style, font_size, line_height)
    }

    fn seed_registered_properties(&self, style: &mut Style) {
        for reg in self.styler.properties.values() {
            if !reg.inherits {
                style.remove(&reg.name);
            }
            if style.get(&reg.name).is_none()
                && let Some(init) = &reg.initial_value
            {
                style.insert(reg.name.clone(), init.clone());
            }
        }
    }

    fn validate_registered_properties(&self, style: &mut Style, inherited: &Style) {
        for reg in self.styler.properties.values() {
            if let Some(val) = style.get(&reg.name)
                && !super::sheet::matches_property_syntax(&reg.syntax, val)
            {
                let fallback = if reg.inherits {
                    inherited
                        .get(&reg.name)
                        .cloned()
                        .or_else(|| reg.initial_value.clone())
                } else {
                    reg.initial_value.clone()
                };
                match fallback {
                    Some(fb) => {
                        style.insert(reg.name.clone(), fb);
                    }
                    None => {
                        style.remove(&reg.name);
                    }
                }
            }
        }
    }

    fn resolve_font_and_math(
        &mut self,
        style: &mut Style,
        inherited: &Style,
        is_root: bool,
        (root_font, root_lh): (f32, f32),
        container: (Option<f32>, Option<f32>),
    ) -> (f32, f32) {
        let _time = profile::time(Phase::FontAndMath);
        let env = self.styler.environment();
        let font_size = compute_font_size(
            style,
            inherited,
            (root_font, root_lh),
            container,
            env,
            &mut self.used_viewport,
        );
        let line_height = compute_line_height(
            style,
            inherited,
            font_size,
            (root_font, root_lh),
            container,
            env,
            &mut self.used_viewport,
        );
        let metrics = Metrics {
            font_size,
            root_font_size: if is_root { font_size } else { root_font },
            line_height,
            root_line_height: if is_root { line_height } else { root_lh },
            container_width: container.0,
            container_height: container.1,
        };
        compute_math(style, metrics, env, &mut self.memo, &mut self.used_viewport);
        (font_size, line_height)
    }
}

/// The properties of a parent a child takes unless something says otherwise.
fn inheritable(parent: &Style) -> Style {
    // Sized for what is passed down; the custom properties, which are most of it, are shared.
    let mut out = parent.with_shared_customs(parent.plain().len());
    out.extend(
        parent
            .plain()
            .iter()
            .filter(|(key, _)| is_inherited(key))
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    out
}

/// The declarations of an element's `style` attribute.
fn inline_declarations(node: &Node) -> Vec<Declaration> {
    node.style()
        .iter()
        .map(|(name, value)| Declaration {
            name: name.to_string(),
            value: value.to_string(),
            important: node.has_important(name),
        })
        .collect()
}

/// The custom properties of `style` with a `var()` in them, taken out of it: the ones the node
/// declares, since what it inherits is resolved already.
fn take_own_customs(style: &mut Style) -> HashMap<String, String> {
    let mut names: Vec<String> = style.touched().to_vec();
    names.sort_unstable();
    names.dedup();
    let varied: Vec<String> = names
        .into_iter()
        .filter(|name| style.get(name).is_some_and(|value| value.contains("var(")))
        .collect();
    varied
        .into_iter()
        .filter_map(|name| style.remove(&name).map(|value| (name, value)))
        .collect()
}

/// Whether `property`, once a `var()` in it is read, may be several words of a shorthand's,
/// which can be told apart only then.
fn is_reopened_shorthand(property: &str) -> bool {
    matches!(
        property,
        "transition"
            | "animation"
            | "background"
            | "mask"
            | "list-style"
            | "margin"
            | "padding"
            | "inset"
            | "border"
            | "border-top"
            | "border-right"
            | "border-bottom"
            | "border-left"
            | "border-width"
            | "border-style"
            | "border-color"
            | "border-radius"
            | "outline"
            | "grid-template"
    )
}

/// `var()` resolved against what `style` holds, custom properties included; a value that
/// cannot be falls back to what it inherits, if it is inherited.
fn resolve_variables(style: &mut Style, inherited: &Style) {
    // What a node inherits is resolved already (no `var()` left in a custom property): a custom
    // property is substituted on the node that declares it, and its children take that value.
    // So only the custom properties with a `var()` in them are the node's own to work out, among
    // themselves (a cycle makes them invalid) and against the rest, which are as they are. The
    // other properties then read `style` itself.
    let own = take_own_customs(style);
    if !own.is_empty() {
        resolve_custom_into(&own, style);
    }
    // Only the node's own custom properties can be too long to be substituted: they are dropped,
    // as they are when resolved.
    let too_long = style.touched().iter().filter(|name| {
        style
            .get(name)
            .is_some_and(|value| value.len() > MAX_VARIABLE_BYTES)
    });
    let mut resolutions: Vec<(String, Option<String>, bool)> =
        too_long.map(|name| (name.clone(), None, false)).collect();
    resolutions.extend(
        style
            .plain()
            .iter()
            .filter(|(_, value)| value.contains("var("))
            .map(|(key, value)| (key.clone(), substitute(value, &*style, 0), true)),
    );
    let mut reopen = Vec::new();
    for (key, resolved, varied) in resolutions {
        match resolved {
            Some(value) => {
                // What a `var()` stood for may be several words of a shorthand's, which can be
                // told apart only now.
                if varied && is_reopened_shorthand(&key) {
                    reopen.push((key.clone(), value.clone()));
                }
                style.insert(key, value);
            }
            None => {
                style.remove(&key);
                if !key.starts_with("--")
                    && is_inherited(&key)
                    && let Some(value) = inherited.get(&key)
                {
                    style.insert(key, value.clone());
                }
            }
        }
    }
    for (key, value) in reopen {
        if let Some(expand) = expansion(&key) {
            // Only the longhands nothing declared after the shorthand take what it comes to.
            let mut opened = Style::new();
            expand(&mut opened, &key, &value);
            for (longhand, text) in opened {
                // A longhand is the shorthand's to set when it marked it last.
                let marked = style
                    .get(&pending(&longhand))
                    .is_some_and(|owner| owner.is_empty() || *owner == key);
                if longhand == key || marked {
                    style.insert(longhand, text);
                }
            }
        }
    }
    map_waiting_logical(style);
    style.retain_plain(|k| !k.starts_with('\u{0}'));
}

/// The logical shorthands with a `var()` in them, mapped now that the `var()` is read: their two
/// values, or none (invalid at computed-value time, so what they set is unset).
fn map_waiting_logical(style: &mut Style) {
    let waiting: Vec<(String, String)> = style
        .plain()
        .iter()
        .filter(|(key, _)| key.starts_with(LOGICAL))
        .map(|(key, text)| (key[LOGICAL.len()..].to_owned(), text.clone()))
        .collect();
    for (name, text) in waiting {
        let mut chars = text.chars();
        let rtl = chars.next() == Some('1');
        let wm = chars
            .next()
            .map_or(WritingMode::HorizontalTb, WritingMode::from_code);
        let value = chars.as_str();
        let names = physical(&name, "", rtl, wm).unwrap_or_default();
        let values = physical(&name, value, rtl, wm).unwrap_or_default();
        for (at, (edge, _)) in names.iter().enumerate() {
            if !style.contains_key(&pending(edge)) {
                continue;
            }
            match values.get(at) {
                Some((_, text)) => style.insert(edge.clone(), text.clone()),
                None => style.remove(edge),
            };
        }
    }
}

fn is_size_container(style: &Style) -> bool {
    style.get("container-type").is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "inline-size" | "size"
        )
    })
}

fn seed_ancestor_containers(
    dom: &Dom,
    root: NodeId,
    styles: &HashMap<NodeId, Arc<Style>>,
    env: &Environment,
    containers: &mut HashMap<NodeId, ContainerBox>,
) {
    let mut chain = Vec::new();
    let mut anc = dom.flat_parent(root);
    while let Some(id) = anc {
        chain.push(id);
        anc = dom.flat_parent(id);
    }
    for id in chain.into_iter().rev() {
        if let Some(style) = styles.get(&id) {
            record_container_box(dom, id, style, env, containers);
        }
    }
}
