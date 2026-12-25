//! The cascade: which declaration wins where, and the computed styles it leaves.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

mod walk;

use walk::{Parts, Styled, Walk, inheritable, is_size_container, seed_ancestor_containers};

use super::ROOT_FONT_SIZE;
use super::boxes::Boxes;
use super::calc::length;
use super::layer::Place;
use super::post::{Memo, resolved_line_height};
use super::profile::{self, Phase};
use super::pseudo::{PseudoBox, PseudoElement};
use super::reach::{self, RootMode};
use super::style_table::StyleTable;
use super::styler::{Features, Styler};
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
    /// Whether any cascaded `font-size` or CSS math expression resolved against viewport units.
    uses_viewport: bool,
    /// Whether any cascaded color used `light-dark()`.
    uses_color_scheme: bool,
    /// Whether any cascaded declaration used `sibling-index()` or `sibling-count()`.
    uses_sibling_fn: bool,
    /// Whether any cascaded element established a CSS size container (`container-type`), or is
    /// an iframe with a document, whose viewport it is.
    has_containers: bool,
    /// Post-layout content-box sizes `[w, h]` measured for size containers (shared copy-on-write).
    measured_containers: Arc<FxHashMap<NodeId, [f32; 2]>>,
    /// Reusable color and math parse cache kept across refreshes on the live document.
    memo: ScratchMemo,
}

impl Computed {
    /// Whether any element in this cascade is one the layout has to say the size of: a CSS size
    /// container (`container-type`), or an iframe with a document.
    pub fn has_containers(&self) -> bool {
        self.has_containers
    }

    /// The viewport of the frame `id` is in the document of, as it was last laid out; `None` in
    /// the window's own document.
    pub(crate) fn frame_viewport(&self, dom: &Dom, id: NodeId) -> Option<[f32; 2]> {
        if !self.has_containers {
            return None;
        }
        let host = dom.iframe_host(dom.node_document(id))?;
        self.measured_containers.get(&host).copied()
    }

    /// Updates layout-measured content-box sizes `[w, h]` for size containers and returns the
    /// container nodes whose measured size changed by more than `0.5px`.
    pub(crate) fn update_measured_containers(
        &mut self,
        sizes: &[(NodeId, [f32; 2])],
    ) -> Vec<NodeId> {
        let mut changed = Vec::new();
        for &(id, sz) in sizes {
            let prev = self.measured_containers.get(&id).copied();
            let differs = match prev {
                Some([pw, ph]) => (pw - sz[0]).abs() > 0.5 || (ph - sz[1]).abs() > 0.5,
                None => true,
            };
            if differs {
                changed.push(id);
            }
        }
        if !changed.is_empty() {
            let map = Arc::make_mut(&mut self.measured_containers);
            for &(id, sz) in sizes {
                map.insert(id, sz);
            }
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
        let mut changed: Vec<NodeId> = overlay
            .iter()
            .filter(|(key, style)| self.pseudo_overlay.get(key) != Some(style))
            .map(|((node, _), _)| *node)
            .collect();
        changed.extend(
            self.pseudo_overlay
                .iter()
                .filter(|(key, style)| overlay.get(key) != Some(style))
                .map(|((node, _), _)| *node),
        );
        changed.sort_unstable();
        changed.dedup();
        self.pseudo_overlay = overlay;
        self.rebuild_pseudo_shown();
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
        let mut out = Computed::default();
        let mut pass = Pass::new(
            dom,
            styler,
            out.root_metrics(dom),
            Memo::default(),
            Arc::clone(&out.measured_containers),
        );
        out.subtree(
            &mut pass,
            dom,
            styler,
            dom.document,
            Arc::new(Style::new()),
            RootMode::Whole,
            None,
        );
        out.boxes.count(dom, &out.styles);
        out.uses_viewport = pass.walk.used_viewport;
        out.uses_color_scheme = pass.walk.used_color_scheme;
        out.uses_sibling_fn = pass.walk.used_sibling_fn;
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
            if !self.pointer.is_empty() {
                self.pointer = Arc::default();
            }
            self.boxes.clear();
            self.uses_viewport = false;
            self.uses_color_scheme = false;
            self.uses_sibling_fn = false;
            self.has_containers = false;
            self.key = Some(key);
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
                empty,
                RootMode::Whole,
                None,
            );
            self.uses_viewport = pass.walk.used_viewport;
            self.uses_color_scheme = pass.walk.used_color_scheme;
            self.uses_sibling_fn = pass.walk.used_sibling_fn;
            self.has_containers = pass.walk.saw_container;
            self.memo.0 = pass.walk.memo;
            self.boxes.count(dom, &self.styles);
            refreshed.compared = pass.compared;
            return refreshed;
        }
        if touched.values().any(|touch| *touch == Touch::Children)
            || changed
                .iter()
                .any(|id| dom.get(*id).and_then(|n| n.tag()) == Some("details"))
        {
            self.boxes.mark_dirty();
        }
        let roots = reach::roots(
            dom,
            styler.features(),
            self.uses_sibling_fn,
            changed,
            touched,
            child_from,
        );
        if !roots.is_empty() {
            let mut pass = Pass::new(
                dom,
                styler,
                self.root_metrics(dom),
                memo,
                Arc::clone(&self.measured_containers),
            );
            pass.walk.root_style = self.styles.get(dom.html).cloned();
            pass.walk.sync_root_viewport();
            for (root, mode) in roots {
                if styler.has_container_queries || self.has_containers {
                    seed_ancestor_containers(&mut pass.walk, root, &self.styles);
                }
                let inherited = if dom.is_iframe_document_root(root) {
                    Arc::clone(&empty)
                } else {
                    dom.flat_parent(root)
                        .and_then(|parent| self.styles.get(parent).cloned())
                        .unwrap_or_else(|| Arc::clone(&empty))
                };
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
            self.uses_viewport |= pass.walk.used_viewport;
            self.uses_color_scheme |= pass.walk.used_color_scheme;
            self.uses_sibling_fn |= pass.walk.used_sibling_fn;
            self.has_containers |= pass.walk.saw_container;
            self.memo.0 = pass.walk.memo;
            refreshed.compared = pass.compared;
        } else {
            self.memo.0 = memo;
        }
        self.boxes.count(dom, &self.styles);
        self.rebuild_pseudo_shown();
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
        for &id in ids {
            self.styles.remove(id);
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
        mut before: Option<&mut HashMap<NodeId, Option<Arc<Style>>>>,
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
            let old = self.styles.get(id).cloned();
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
                for child in dom.style_children(id) {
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
            if let Some(before) = before.as_deref_mut() {
                before.entry(id).or_insert(old);
            }
            if is_element {
                self.update_parts(pass, dom, styler, id, &style, parts);
            }
            self.styles.insert(id, style);
            if pointer {
                if !self.pointer.contains(&id) {
                    Arc::make_mut(&mut self.pointer).insert(id);
                }
            } else if self.pointer.contains(&id) {
                Arc::make_mut(&mut self.pointer).remove(&id);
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
                    let marker = pass
                        .walk
                        .part_style_shared(None, None, &[], style, (None, None));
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
    texts: FxHashMap<*const Style, (Arc<Style>, Arc<Style>)>,
    /// Whether an old style is the new one, by the two: the rows of a list are all compared
    /// with the same pair. Both are held, so that their addresses stay their own.
    compared: Compared,
    /// The `::marker` style of the list items that no rule is written for: it is a function of
    /// the item's style, so the items that share a style share it.
    /// The item's style is held with it, so that its address stands for it all the pass.
    markers: FxHashMap<*const Style, (Arc<Style>, Arc<Style>)>,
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
            texts: FxHashMap::default(),
            compared: Compared::default(),
            markers: FxHashMap::default(),
        }
    }
}

/// Whether `old` and `new` are identical on all properties that can propagate to descendants via
/// inheritance (custom properties, CSS inherited properties, and any property explicitly declared
/// `inherit` in the active stylesheets).
fn same_propagated_style(old: &Style, new: &Style, features: &Features) -> bool {
    if !old.same_customs(new) || !old.same_inherited(new) {
        return false;
    }
    if features.inherit_all {
        return old.own() == new.own();
    }
    if features.explicit_inherits.is_empty() {
        return true;
    }
    for (key, value) in old.own() {
        if features.explicit_inherits.contains(key) && new.own().get(key) != Some(value) {
            return false;
        }
    }
    for (key, value) in new.own() {
        if features.explicit_inherits.contains(key) && old.own().get(key) != Some(value) {
            return false;
        }
    }
    true
}

/// What a pass has compared already: two styles by their addresses, held so that the addresses
/// stay their own, and whether they are equal.
type Compared = FxHashMap<(usize, usize), (Arc<Style>, Arc<Style>, bool)>;

/// Whether the style `old` is the one `new`, by address or else by content, remembering the answer
/// for the pair: the rows of a list are all compared with the same two.
fn is_same_style(compared: &mut Compared, old: &Arc<Style>, new: &Arc<Style>) -> bool {
    Arc::ptr_eq(old, new)
        || compared
            .entry((Arc::as_ptr(old) as usize, Arc::as_ptr(new) as usize))
            .or_insert_with(|| (Arc::clone(old), Arc::clone(new), **old == **new))
            .2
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
