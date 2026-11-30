//! The cascade: which declaration wins where, and the computed styles it leaves.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::boxes::Boxes;
use super::calc::{length, length_calc, math_text};
use super::color::color_text;
use super::layer::{History, Place};
use super::logical::{LOGICAL, is_pair, maybe_logical, physical};
use super::media::Environment;
use super::profile::{self, Phase};
use super::pseudo::{PseudoBox, PseudoElement};
use super::scope::matched_rules;
use super::selector::MatchCache;
use super::sheet::Declaration;
use super::shorthand::{expansion, longhands, note_var, pending};
use super::styler::{Features, Styler};
use super::values::{
    FONT_LONGHANDS, MAX_VARIABLE_BYTES, absolutize_inherited_lengths, font_longhands, format_px,
    is_inherited, resolve_custom_into, set_declared, substitute,
};
use super::{ROOT_FONT_SIZE, font_size_px};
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
}

pub use super::style::Style;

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
        self.overlay
            .get(&node)
            .or_else(|| self.styles.get(&node))
            .map(|style| &**style)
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
        out.subtree(
            dom,
            styler,
            dom.document,
            &Style::new(),
            false,
            &mut HashMap::new(),
        );
        out.boxes.count(dom, &out.styles);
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
        if self.key != Some(key) {
            self.styles.clear();
            self.pointer.clear();
            self.boxes.clear();
            self.key = Some(key);
            self.subtree(
                dom,
                styler,
                dom.document,
                &Style::new(),
                false,
                &mut refreshed.before,
            );
            self.boxes.count(dom, &self.styles);
            return refreshed;
        }
        if touched.values().any(|touch| *touch == Touch::Children) {
            self.boxes.mark_dirty();
        }
        let reached = reached(dom, styler.features(), changed, touched, child_from);
        for (root, prune) in order(dom, reached) {
            let inherited = dom
                .flat_parent(root)
                .and_then(|parent| self.styles.get(&parent).map(|style| (**style).clone()))
                .unwrap_or_default();
            self.subtree(dom, styler, root, &inherited, prune, &mut refreshed.before);
        }
        self.boxes.count(dom, &self.styles);
        refreshed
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

    /// Forgets the styles of nodes that are gone.
    pub fn forget(&mut self, ids: &[NodeId]) {
        for id in ids {
            self.styles.remove(id);
            self.pointer.remove(id);
            self.overlay.remove(id);
        }
        self.boxes.forget(ids);
    }

    /// Works out `root` and what is below it from `inherited`. With `prune`, the children of a
    /// node whose style came out as it was are left alone. `before` gets the style each node had,
    /// the first time the pass reaches it.
    fn subtree(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        root: NodeId,
        inherited: &Style,
        prune: bool,
        before: &mut HashMap<NodeId, Option<Arc<Style>>>,
    ) {
        // A node's style is shared with the children that inherit from it, not copied for each.
        let mut stack = vec![(root, Arc::new(inherited.clone()))];
        let root_font_size = self
            .style(dom.html)
            .and_then(|style| style.get("font-size"))
            .and_then(|size| length(size, ROOT_FONT_SIZE))
            .unwrap_or(ROOT_FONT_SIZE);
        let mut walk = Walk::new(dom, styler, root_font_size);
        // What the text nodes under a node all come to, the same inheritable part of it, held
        // with the parent so its address stays its own.
        let mut texts: HashMap<*const Style, (Arc<Style>, Arc<Style>)> = HashMap::new();
        // Whether an old style is the new one, by the two: the rows of a list are all compared
        // with the same pair. Both are held, so that their addresses stay their own.
        let mut compared = Compared::new();
        // The `::marker` style of the list items that no rule is written for: it is a function of
        // the item's style, so the items that share a style share it.
        // The item's style is held with it, so that its address stands for it all the pass.
        let mut markers: HashMap<*const Style, (Arc<Style>, Arc<Style>)> = HashMap::new();
        while let Some((id, inherited)) = stack.pop() {
            let (style, pointer, mut parts) = if dom.get(id).is_some_and(|node| node.is_element()) {
                let Styled {
                    style,
                    pointer,
                    parts,
                } = walk.styled(id, &inherited, Parts::Matching);
                (style, pointer, parts)
            } else {
                let (_, shared) = texts
                    .entry(Arc::as_ptr(&inherited))
                    .or_insert_with(|| (Arc::clone(&inherited), Arc::new(inheritable(&inherited))));
                (Arc::clone(shared), false, Vec::new())
            };
            let _time = profile::time(Phase::Bookkeeping);
            let old = self.styles.get(&id).cloned();
            let same = old
                .as_ref()
                .is_some_and(|old| is_same_style(&mut compared, old, &style));
            // What the counters are counted from, so that a refresh that touched none of it does
            // not count them again.
            self.boxes.note_node(dom, id, old.as_deref(), &style);
            if !prune || !same {
                for child in dom.flat_children(id) {
                    stack.push((child, Arc::clone(&style)));
                }
            }
            // A style that came out as it was stays the one the snapshots already share.
            let style = old.clone().filter(|_| same).unwrap_or(style);
            before.entry(id).or_insert(old);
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
                let made = found
                    .filter(|_| rendered)
                    .map(|at| intern(&mut walk.pool, parts.swap_remove(at).1));
                if *part == PseudoElement::Marker && made.is_none() && item {
                    continue;
                }
                self.boxes.set(dom, id, *part, made);
            }
            if item {
                let made = markers
                    .entry(Arc::as_ptr(&style))
                    .or_insert_with(|| {
                        let marker = {
                            let made = walk.part_style(Vec::new(), &style);
                            intern(&mut walk.pool, made)
                        };
                        (Arc::clone(&style), marker)
                    })
                    .1
                    .clone();
                self.boxes.set(dom, id, PseudoElement::Marker, Some(made));
            } else if !styler.parts.contains(&PseudoElement::Marker) {
                // It may have been a list item.
                self.boxes.set(dom, id, PseudoElement::Marker, None);
            }
            self.styles.insert(id, style);
            if pointer {
                self.pointer.insert(id);
            } else {
                self.pointer.remove(&id);
            }
        }
    }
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
}

/// What a change reaches: the roots to work out again.
#[derive(Default)]
struct Reached {
    /// Worked out with everything below.
    whole: Vec<NodeId>,
    /// Worked out alone, and below only if the style came out different.
    own: Vec<NodeId>,
    seen_whole: HashSet<NodeId>,
    seen_own: HashSet<NodeId>,
    /// The parents whose children were all taken as siblings: a list of rows put in is each
    /// other's siblings once, not once for each.
    expanded: HashSet<NodeId>,
    /// The elements whose siblings before them were taken, with `:has(+ x)`.
    before: HashSet<NodeId>,
}

impl Reached {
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

    /// The elements `id` is among, worked out with everything below: those after it, and those
    /// before it that a selector counting from the end could be about.
    fn siblings(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        let all: Vec<NodeId> = siblings(dom, id).collect();
        if let Some(at) = all.iter().position(|sibling| *sibling == id) {
            all[at..].iter().for_each(|sibling| self.whole(*sibling));
            self.earlier(dom, features, &all[..at]);
        }
    }

    /// Of the elements `before` (the siblings in front of a change, in order), those that a
    /// selector reading what comes after its subject could be about: any it counts from the end
    /// for, and the last one for `:last-child` and `:only-child`.
    fn earlier(&mut self, dom: &Dom, features: &Features, before: &[NodeId]) {
        if !features.sibling_back.is_empty() {
            for sibling in before {
                if features
                    .sibling_back
                    .iter()
                    .any(|shape| shape.is_on(dom, *sibling))
                {
                    self.whole(*sibling);
                }
            }
        }
        if let Some(last) = before.last()
            && features
                .sibling_edge
                .iter()
                .any(|shape| shape.is_on(dom, *last))
        {
            self.whole(*last);
        }
    }

    /// `id` is an element whose answer to `:has()`, `:empty` or `:active` may have moved: its own
    /// style is worked out again, and what a rule goes on to from there when one does.
    fn subject(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        if self.seen_own.contains(&id) || self.seen_whole.contains(&id) {
            return;
        }
        if features.is_anchor(dom, id) {
            self.whole(id);
            if features.sibling {
                self.siblings(dom, features, id);
            }
        } else {
            self.own(id);
        }
    }

    /// What `:has()` can make `id` change for: every element it is in, and with `:has(+ x)` the
    /// siblings before it and before each of them.
    fn above(&mut self, dom: &Dom, features: &Features, id: NodeId) {
        if !features.has {
            return;
        }
        let mut chain = vec![id];
        // Matching reads the tree a node is in, and styles pass down the flat tree: both ways
        // up reach the host of a shadow tree, and each may reach a node the other does not.
        for up in [Dom::parent, Dom::flat_parent] {
            let mut at = up(dom, id);
            while let Some(ancestor) = at {
                if !chain.contains(&ancestor) {
                    chain.push(ancestor);
                }
                at = up(dom, ancestor);
            }
        }
        for (n, &node) in chain.iter().enumerate() {
            if n > 0 {
                self.subject(dom, features, node);
            }
            if features.has_before && self.before.insert(node) {
                for before in siblings(dom, node).take_while(|sibling| *sibling != node) {
                    self.subject(dom, features, before);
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

/// What a change to `changed` can reach: the nodes themselves, their siblings when selectors
/// read them, and what `:has()`, `:empty` and `:active` make of the elements around them. A
/// node of `touched` did not change itself.
fn reached(
    dom: &Dom,
    features: &Features,
    changed: &[NodeId],
    touched: &HashMap<NodeId, Touch>,
    child_from: &HashMap<NodeId, usize>,
) -> Reached {
    let mut out = Reached::default();
    for &id in changed {
        if !dom.exists(id) || !dom.is_connected(id) {
            continue;
        }
        let element = dom.get(id).is_some_and(|node| node.is_element());
        // What a host's light children are slotted into, and what its slots show when they have
        // none, follows them coming, going and changing their `slot`: the host is worked out
        // whole, the shadow tree with it.
        let host = if touched.get(&id) == Some(&Touch::Children) {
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
        match touched.get(&id) {
            None => {
                out.whole(id);
                if element && features.sibling {
                    out.siblings(dom, features, id);
                }
            }
            Some(Touch::Subject) => out.subject(dom, features, id),
            Some(Touch::Children) => {
                // The new child, if there is one, is a changed node of its own; the ones that
                // were there are counted differently, and the element may be empty or not.
                if features.sibling && out.expanded.insert(id) {
                    // Nothing before the lowest place that changed moved: of those, only what a
                    // selector that reads what comes after its subject could be about is reached.
                    let from = child_from.get(&id).copied().unwrap_or(0);
                    let elements: Vec<NodeId> = dom
                        .children(id)
                        .iter()
                        .copied()
                        .filter(|child| dom.get(*child).is_some_and(|node| node.is_element()))
                        .collect();
                    let split = dom.children(id)[..from.min(dom.children(id).len())]
                        .iter()
                        .filter(|child| dom.get(**child).is_some_and(|node| node.is_element()))
                        .count();
                    out.earlier(dom, features, &elements[..split]);
                    elements[split..].iter().for_each(|child| out.whole(*child));
                }
                if features.has || features.empty {
                    out.subject(dom, features, id);
                }
            }
        }
        // A text that gains or loses its data makes its parent empty or not.
        if !element
            && features.empty
            && let Some(parent) = dom.parent(id)
        {
            out.subject(dom, features, parent);
        }
        if element || features.empty {
            out.above(dom, features, id);
        }
    }
    out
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

/// The roots of what `reached` names, as (node, whether to leave what is below alone when its
/// style came out as it was), ancestors first: a root that is inside another that is worked out
/// whole is left out, and a root is worked out from the style of its parent as it is by then.
fn order(dom: &Dom, reached: Reached) -> Vec<(NodeId, bool)> {
    let Reached {
        whole,
        own,
        seen_whole,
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
    let mut roots: Vec<(usize, NodeId, bool)> = Vec::new();
    for id in whole {
        if !inside(id) {
            roots.push((depth(id), id, false));
        }
    }
    for id in own {
        if !seen_whole.contains(&id) && !inside(id) {
            roots.push((depth(id), id, true));
        }
    }
    roots.sort_by_key(|(depth, ..)| *depth);
    roots
        .into_iter()
        .map(|(_, id, prune)| (id, prune))
        .collect()
}

/// The style of one node, worked out along its ancestors from the root: what
/// `getComputedStyle` answers in the middle of a turn, before the document is cascaded again.
pub fn style_of(dom: &Dom, styler: &Styler, id: NodeId) -> Style {
    style_along(dom, styler, id, Parts::No).0
}

/// [`style_of`] for one of the element's parts: `::before`'s style, which inherits from the
/// element and is set by the rules written `::before` — what `getComputedStyle(el, '::before')`
/// answers, whether or not the part has a box.
pub(crate) fn style_of_part(dom: &Dom, styler: &Styler, id: NodeId, part: PseudoElement) -> Style {
    style_along(dom, styler, id, Parts::Only(part)).1
}

/// The style of `id` and of the `wanted` part of it, worked out down from the root.
fn style_along(dom: &Dom, styler: &Styler, id: NodeId, wanted: Parts) -> (Style, Style) {
    let mut chain = vec![id];
    let mut at = dom.flat_parent(id);
    while let Some(node) = at {
        chain.push(node);
        at = dom.flat_parent(node);
    }
    let mut walk = Walk::new(dom, styler, ROOT_FONT_SIZE);
    let mut style = Arc::new(Style::new());
    let mut part = Style::new();
    for node in chain.into_iter().rev() {
        // Only the element itself has a part the caller asked about.
        let wanted = if node == id { wanted } else { Parts::No };
        let styled = walk.styled(node, &style, wanted);
        style = styled.style;
        part = styled
            .parts
            .into_iter()
            .next()
            .map(|(_, part)| part)
            .unwrap_or_default();
    }
    (
        Arc::try_unwrap(style).unwrap_or_else(|shared| (*shared).clone()),
        part,
    )
}

/// The cascaded style of every node in `chain` (ordered root-to-target), worked out along the
/// chain without cascading the rest of the document.
pub(crate) fn styles_along(dom: &Dom, styler: &Styler, chain: &[NodeId]) -> Vec<Arc<Style>> {
    let mut walk = Walk::new(dom, styler, ROOT_FONT_SIZE);
    let mut parent = Arc::new(Style::new());
    let mut out = Vec::with_capacity(chain.len());
    for &node in chain {
        let styled = walk.styled(node, &parent, Parts::No);
        parent = styled.style;
        out.push(Arc::clone(&parent));
    }
    out
}

/// Where a declaration ranks in the cascade, lowest first: its precedence, then the layer it
/// is in, then the specificity of its selector, then the order of its rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Rank {
    pub(super) precedence: Precedence,
    /// The layer's place as [`layer::key`] gives it.
    pub(super) layer: u32,
    pub(super) specificity: (u32, u32, u32),
    pub(super) order: usize,
}

impl Rank {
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
            order: usize::MAX,
        }
    }

    /// The origin, importance and layer, which `revert-layer` rolls back by.
    fn place(self) -> Place {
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
    /// What values came to, kept for the pass: a page says the same few hundred values over and
    /// over, and working one out is a parse.
    memo: Memo,
    /// The styles of this pass, by what is in them: elements that come out the same (the rows of
    /// a list) share one map. Nothing changes a map once it is shared.
    pool: HashMap<u64, Vec<Arc<Style>>>,
    /// What elements with the same parent style, the same declarations and nothing of their own
    /// (no inline style) came to: they are the same style, worked out once. The parent's style is
    /// held with it, so that its address stays its own.
    shared: HashMap<Shared, (Arc<Style>, Arc<Style>, f32)>,
}

/// What a style made by [`Walk::compute`] depends on, for elements with no inline style.
#[derive(PartialEq, Eq, Hash)]
struct Shared {
    /// The address of the style they inherit.
    parent: usize,
    /// The declarations that apply, by rank and address.
    rules: Vec<(Rank, usize)>,
    root: bool,
    hidden: bool,
    revert: bool,
    /// The root font size's bits.
    root_font_size: u32,
}

/// The computed text of colors and math functions already worked out in a pass.
#[derive(Default)]
struct Memo {
    colors: HashMap<String, Option<String>>,
    /// By value, font size and root font size (their bits, as `f32` is no key).
    math: HashMap<(String, u32, u32), Option<String>>,
}

/// What the cascade makes of a node: its style, whether the pointer being on it would make
/// another rule apply, and the styles of those of its parts that are pseudo-elements.
struct Styled {
    style: Arc<Style>,
    pointer: bool,
    parts: Vec<(PseudoElement, Style)>,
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
    fn new(dom: &'a Dom, styler: &'a Styler, root_font_size: f32) -> Self {
        Self {
            dom,
            styler,
            cache: MatchCache::default(),
            root_font_size,
            memo: Memo::default(),
            pool: HashMap::new(),
            shared: HashMap::new(),
        }
    }

    /// The style of one node from what it `inherited`, with those of its `wanted` parts.
    fn styled(&mut self, id: NodeId, inherited: &Arc<Style>, wanted: Parts) -> Styled {
        let Some(node) = self.dom.get(id).filter(|node| node.is_element()) else {
            return Styled {
                style: Arc::new(inheritable(inherited)),
                pointer: false,
                parts: Vec::new(),
            };
        };
        let inline = inline_declarations(node);
        let styler = self.styler;
        profile::element();
        let mut matched = {
            let _time = profile::time(Phase::Matching);
            matched_rules(self.dom, styler, id, &mut self.cache)
        };
        matched.element.extend(
            inline
                .iter()
                .map(|declaration| (Rank::inline(declaration.important), declaration)),
        );
        matched.element.sort_by_key(|a| a.0);
        let root = id == self.dom.html;
        let cascading = Cascading {
            root,
            hidden: node.attr("hidden").is_some() && node.namespace == Namespace::Html,
            revert: styler.revert_layer || inline.iter().any(says_revert_layer),
        };
        let lookup = profile::time(Phase::SharedLookup);
        let shared = inline.is_empty().then(|| Shared {
            parent: Arc::as_ptr(inherited) as usize,
            rules: matched
                .element
                .iter()
                .map(|(rank, declaration)| (*rank, std::ptr::from_ref(*declaration) as usize))
                .collect(),
            root,
            hidden: cascading.hidden,
            revert: cascading.revert,
            root_font_size: self.root_font_size.to_bits(),
        });
        let found = shared.as_ref().and_then(|key| self.shared.get(key));
        drop(lookup);
        let style = if let Some((_, style, font_size)) = found {
            if root {
                self.root_font_size = *font_size;
            }
            Arc::clone(style)
        } else {
            let (style, font_size) = self.compute(matched.element, inherited, cascading);
            if root {
                self.root_font_size = font_size;
            }
            let style = {
                let _time = profile::time(Phase::Interning);
                intern(&mut self.pool, style)
            };
            if let Some(key) = shared {
                self.shared
                    .insert(key, (Arc::clone(inherited), Arc::clone(&style), font_size));
            }
            style
        };
        let parts = {
            let _time = profile::time(Phase::Parts);
            self.wanted_parts(node, matched.parts, wanted, &style)
        };
        Styled {
            style,
            pointer: matched.pointer,
            parts,
        }
    }

    /// The styles of the parts of `node` (as `wanted` says) that `matched` has rules for, with
    /// `style` the node's own.
    fn wanted_parts(
        &mut self,
        node: &Node,
        matched: Vec<(PseudoElement, Vec<(Rank, &Declaration)>)>,
        wanted: Parts,
        style: &Arc<Style>,
    ) -> Vec<(PseudoElement, Style)> {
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
                parts.push((part, self.part_style(declarations, style)));
            }
        }
        if let Parts::Only(only) = wanted
            && parts.is_empty()
        {
            parts.push((only, self.part_style(Vec::new(), style)));
        }
        parts
    }

    /// The style of a part of an element, which inherits from the element and is set by the
    /// rules written for the part.
    fn part_style(&mut self, declarations: Vec<(Rank, &Declaration)>, element: &Style) -> Style {
        let cascading = Cascading {
            revert: self.styler.revert_layer,
            ..Cascading::default()
        };
        self.compute(declarations, element, cascading).0
    }

    /// The style `matched`, lowest rank first, makes over what is `inherited`, with the size of
    /// its font in pixels.
    fn compute(
        &mut self,
        matched: Vec<(Rank, &Declaration)>,
        inherited: &Style,
        cascading: Cascading,
    ) -> (Style, f32) {
        let mut style = {
            let _time = profile::time(Phase::Inheritance);
            inheritable(inherited)
        };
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
            apply(&mut style, matched, inherited, cascading.revert)
        };
        {
            let _time = profile::time(Phase::Variables);
            if varied || style.plain().keys().any(|key| key.starts_with('\u{0}')) {
                resolve_variables(&mut style, inherited);
            }
        }
        {
            let _time = profile::time(Phase::Colors);
            normalize_colors(&mut style, &mut self.memo.colors);
        }
        font.open(&mut style);
        let root = if cascading.root {
            ROOT_FONT_SIZE
        } else {
            self.root_font_size
        };
        let env = self.styler.environment();
        let font_size = {
            let _time = profile::time(Phase::FontAndMath);
            let font_size = compute_font_size(&mut style, inherited, root, env);
            compute_math(&mut style, (font_size, root), env, &mut self.memo.math);
            font_size
        };
        {
            let _time = profile::time(Phase::Absolutize);
            absolutize_inherited_lengths(&mut style, font_size, root);
        }
        style.clear_touched();
        (style, font_size)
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

/// Whether a declaration's value is the keyword `revert-layer`.
pub(super) fn says_revert_layer(declaration: &Declaration) -> bool {
    declaration
        .value
        .trim()
        .eq_ignore_ascii_case("revert-layer")
}

/// The `font` shorthand is opened up once its `var()`s are resolved: the longhands a node
/// declares after its own `font` win over it, as later declarations do.
#[derive(Default)]
struct Font<'a> {
    own: bool,
    overridden: Vec<&'a str>,
}

impl<'a> Font<'a> {
    fn note(&mut self, property: &'a str) {
        if property == "font" {
            self.own = true;
            self.overridden.clear();
        } else if self.own && FONT_LONGHANDS.contains(&property) {
            self.overridden.push(property);
        }
    }

    fn open(&self, style: &mut Style) {
        if !self.own {
            return;
        }
        if let Some(longhands) = style.get("font").and_then(|font| font_longhands(font)) {
            for (name, value) in longhands {
                if !self.overridden.contains(&name) {
                    style.insert(name.to_owned(), value);
                }
            }
        }
    }
}

/// Sets `style` by `matched`, lowest rank first. With `revert`, what each longhand was is kept
/// so that `revert-layer` can roll it back: by longhand, so that `padding: revert-layer` finds
/// what `padding-top` said and the other way round.
fn apply<'a>(
    style: &mut Style,
    matched: Vec<(Rank, &'a Declaration)>,
    inherited: &Style,
    revert: bool,
) -> Font<'a> {
    let mut font = Font::default();
    let mut history = History::default();
    // Logical properties are swapped for the physical ones the element's own `direction` makes
    // of them, so `direction` is settled first, over every declaration of the element.
    let rtl = matched
        .iter()
        .any(|(_, d)| maybe_logical(&d.name))
        .then(|| is_rtl(style, &matched));
    // `direction: revert` is what the user agent's sheet said (`dir=rtl` is one of its rules),
    // and the inherited direction when it said nothing.
    let mut ua_direction: Option<&str> = None;
    for (rank, declaration) in matched {
        font.note(&declaration.name);
        let mut text = declaration.value.as_str();
        if declaration.name == "direction" {
            if rank.precedence == Precedence::UserAgent {
                ua_direction = Some(text);
            } else if text.trim().eq_ignore_ascii_case("revert") {
                text = ua_direction.unwrap_or("inherit");
            }
        }
        let mapped = rtl.and_then(|rtl| physical(&declaration.name, text, rtl));
        match mapped {
            Some(declared) => {
                for (name, value) in &declared {
                    apply_one(style, &mut history, rank, name, value, inherited, revert);
                }
                // The two values of `margin-inline: var(--m)` are told apart once `--m` is
                // known: until then each edge holds the whole text, marked, and the
                // declaration is kept to be mapped again (see `resolve_variables`).
                if text.contains("var(") && is_pair(&declaration.name) {
                    for (name, _) in &declared {
                        note_var(style, name, true);
                    }
                    style.insert(
                        format!("{LOGICAL}{}", declaration.name),
                        format!("{}{}", u8::from(rtl.unwrap_or(false)), text),
                    );
                }
            }
            None => {
                let name = &declaration.name;
                let value = text;
                apply_one(style, &mut history, rank, name, value, inherited, revert);
            }
        }
    }
    // Keywords are not case sensitive, and what reads `direction` compares it as `rtl`.
    if let Some(direction) = style.get_mut("direction")
        && !direction.contains("var(")
        && direction.bytes().any(|b| b.is_ascii_uppercase())
    {
        direction.make_ascii_lowercase();
    }
    font
}

/// Whether the element ends up with `direction: rtl`: the last declaration of it that says a
/// direction, or what it inherited. (A `var()` there is not known yet, and leaves it as it was.)
fn is_rtl(style: &Style, matched: &[(Rank, &Declaration)]) -> bool {
    let mut rtl = style
        .get("direction")
        .is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"));
    let inherited = rtl;
    // What the user agent's sheet said, which `revert` goes back to.
    let mut user_agent = None;
    for (rank, declaration) in matched {
        if declaration.name == "direction" {
            let now = match declaration.value.trim().to_ascii_lowercase().as_str() {
                "rtl" => Some(true),
                "ltr" | "initial" | "revert-layer" => Some(false),
                "inherit" | "unset" => Some(inherited),
                "revert" => Some(user_agent.unwrap_or(inherited)),
                _ => None,
            };
            if rank.precedence == Precedence::UserAgent {
                user_agent = now;
            }
            rtl = now.unwrap_or(rtl);
        }
    }
    rtl
}

/// Applies one declaration, noting what it changed for `revert-layer` when one is about.
fn apply_one(
    style: &mut Style,
    history: &mut History,
    rank: Rank,
    name: &str,
    value: &str,
    inherited: &Style,
    revert: bool,
) {
    if !revert {
        set_declared(style, name, value, inherited);
    } else if value.trim().eq_ignore_ascii_case("revert-layer") {
        for longhand in longhands(name) {
            // What the layers under it said, opened up as a declaration is; `unset` when
            // none did, as a property nothing set.
            match history.revert(&longhand, rank.place()).map(str::to_owned) {
                Some(before) => style.insert(longhand, before),
                // The shorthand's own key: `unset` on it would reach every longhand, and undo
                // the ones this loop has rolled back already (`longhands` comes in no order).
                None if longhand == name && expansion(name).is_some() => style.remove(&longhand),
                None => {
                    set_declared(style, &longhand, "unset", inherited);
                    None
                }
            };
        }
    } else {
        let before = style.clone();
        set_declared(style, name, value, inherited);
        for (key, now) in style.iter() {
            if before.get(key) != Some(now) {
                history.record(key, rank.place(), now);
            }
        }
    }
}

/// The declarations of an element's `style` attribute.
fn inline_declarations(node: &Node) -> Vec<Declaration> {
    node.style
        .iter()
        .map(|(name, value)| Declaration {
            name: name.clone(),
            value: value.clone(),
            important: node.important.contains(name),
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
                if longhand == key || style.contains_key(&pending(&longhand)) {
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
        let (rtl, value) = text.split_at(1.min(text.len()));
        let rtl = rtl == "1";
        let names = physical(&name, "", rtl).unwrap_or_default();
        let values = physical(&name, value, rtl).unwrap_or_default();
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

/// Whether `property` is a color's: what `getComputedStyle` answers as `rgb()`.
fn is_color_property(property: &str) -> bool {
    !property.starts_with("--")
        && (property == "color"
            || property.ends_with("-color")
            || matches!(property, "fill" | "stroke"))
}

/// A color is computed to the sRGB it comes to, as `getComputedStyle` answers it, except for
/// those of the newer spaces, which keep the text and the space they were written in.
fn normalize_colors(style: &mut Style, memo: &mut HashMap<String, Option<String>>) {
    // What a node inherits is normalized already: only its own custom properties are looked at.
    let own: Vec<String> = style.touched().to_vec();
    let mut normalize = |property: &String, value: &mut String| {
        if is_color_property(property)
            && let Some(text) = memo
                .entry(value.clone())
                .or_insert_with_key(|value| color_text(value))
        {
            value.clone_from(text);
        }
    };
    for (property, value) in style.plain_iter_mut() {
        normalize(property, value);
    }
    for name in &own {
        if let Some(value) = style.get_mut(name) {
            normalize(name, value);
        }
    }
    // `currentcolor` in any other color property computes to the element's own color, as
    // Chrome answers it.
    let current = style
        .get("color")
        .cloned()
        .unwrap_or_else(|| "rgb(0, 0, 0)".to_owned());
    for (property, value) in style.plain_iter_mut() {
        if property.ends_with("-color") && value.eq_ignore_ascii_case("currentcolor") {
            value.clone_from(&current);
        }
    }
    for name in &own {
        if name.ends_with("-color")
            && let Some(value) = style.get_mut(name)
            && value.eq_ignore_ascii_case("currentcolor")
        {
            value.clone_from(&current);
        }
    }
}

/// [`font_size_px`], with what `rem` and the viewport units are measured against, and
/// `calc()` too.
fn computed_font_size(value: &str, parent: f32, root: f32, env: &Environment) -> Option<f32> {
    let value = value.trim();
    if value.contains('(') || value.ends_with("rem") {
        let amount = length_calc(value, parent, root, env)?;
        return Some(amount.px + amount.percent / 100. * parent);
    }
    font_size_px(value, parent)
}

/// A font size is computed to pixels, so what inherits it inherits the size and not `1.5em`
/// to apply again. Answers the size in pixels, the node's own or its parent's.
fn compute_font_size(style: &mut Style, inherited: &Style, root: f32, env: &Environment) -> f32 {
    let parent_size = inherited
        .get("font-size")
        .and_then(|v| length(v, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE);
    let own = style
        .get("font-size")
        .and_then(|size| computed_font_size(size, parent_size, root, env));
    if let Some(px) = own {
        style.insert("font-size".into(), format_px(px));
        return px;
    }
    // Written in pixels already, or not a size at all: the parent's.
    style
        .get("font-size")
        .and_then(|size| length(size, parent_size))
        .unwrap_or(parent_size)
}

/// A value that is a mathematical function is computed: what is all absolute folds into
/// pixels, what has a percentage in it keeps a `calc()` for the drawer to resolve against its
/// basis.
fn compute_math(
    style: &mut Style,
    (font_size, root): (f32, f32),
    env: &Environment,
    memo: &mut HashMap<(String, u32, u32), Option<String>>,
) {
    for (property, value) in style.plain_iter_mut() {
        if property.starts_with("--") || !value.contains('(') {
            continue;
        }
        let key = (value.clone(), font_size.to_bits(), root.to_bits());
        if let Some(text) = memo
            .entry(key)
            .or_insert_with_key(|(value, ..)| math_text(value, font_size, root, env))
        {
            value.clone_from(text);
        }
    }
}
