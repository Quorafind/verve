//! Style scoping: a shadow tree's rules are its own, and four selectors reach across the
//! boundary — `:host` and `:host-context()` out to the element hosting the tree, `::slotted()`
//! out to what a slot shows, `::part()` in from the outside to an element a `part` attribute
//! names (CSS Scoping Module Level 1). Which tree a declaration comes from also decides the
//! cascade between it and one from another tree: [`Precedence`].

use super::calc::length;
use super::cascade::{Precedence, Rank, Style};
use super::layer;
use super::media::{ContainerQuery, Environment};
use super::profile;
use super::pseudo::PseudoElement;
use super::selector::{
    Combinator, Compound, MatchCache, MatchContext, MatchMemo, Parser, Pseudo, Selector,
    SelectorError, SelectorList,
};
use super::sheet::{Declaration, RegisteredProperty, ScopeBound};
use super::styler::{BucketEntry, Styler};
use super::values::ROOT_FONT_SIZE;
use crate::dom::{Dom, NodeId};
use crate::fxhash::FxHashMap;

/// How far a compound's subject reaches beyond the tree its sheet is in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Reach {
    /// The tree the sheet is in.
    #[default]
    Own,
    /// The element hosting that tree (`:host`).
    Host,
    /// What a slot of that tree shows (`::slotted`).
    Slotted,
    /// An element of a shadow tree the host reaches into (`::part`).
    Part,
}

impl Reach {
    pub(super) fn of(pseudo: &[Pseudo]) -> Self {
        let has = |f: fn(&Pseudo) -> bool| pseudo.iter().any(f);
        if has(|p| matches!(p, Pseudo::Host(_) | Pseudo::HostContext(_))) {
            Self::Host
        } else if has(|p| matches!(p, Pseudo::Slotted(_))) {
            Self::Slotted
        } else if has(|p| matches!(p, Pseudo::Part(_))) {
            Self::Part
        } else {
            Self::Own
        }
    }
}

/// Which of `::slotted` and `::part`, if either, is set aside while a compound is asked of the
/// element on the other side of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Aside {
    None,
    Slotted,
    Part(NodeId),
}

/// Whether `name` is among the names an element's `part` attribute gives.
fn is_part(dom: &Dom, id: NodeId, name: &str) -> bool {
    dom.get(id)
        .and_then(|node| node.attr("part"))
        .is_some_and(|parts| parts.split_whitespace().any(|part| part == name))
}

/// `:host-context(list)`: the host, or something it is in, matches `list`.
fn host_context_matches(
    dom: &Dom,
    host: NodeId,
    list: &SelectorList,
    matching: &MatchContext,
    cache: &mut MatchMemo,
) -> bool {
    std::iter::successors(Some(host), |node| dom.parent(*node)).any(|node| {
        dom.get(node).is_some_and(|n| n.is_element())
            && list.matches_cached(dom, node, matching, cache)
    })
}

impl Pseudo {
    /// Whether the scoped pseudo-class or -element `self` holds for `id`: `:host(sel)` and
    /// `:host-context(sel)` of the host, the `::slotted` or `::part` set aside (`aside`) while
    /// the rest of its compound is asked.
    pub(super) fn matches_scoped(
        &self,
        dom: &Dom,
        id: NodeId,
        aside: Aside,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        match self {
            Self::Slotted(_) => aside == Aside::Slotted,
            Self::Part(_) => false,
            Self::Host(arg) => arg
                .as_ref()
                .is_none_or(|arg| arg.matches_cached(dom, id, matching, cache)),
            Self::HostContext(list) => host_context_matches(dom, id, list, matching, cache),
            _ => false,
        }
    }
}

impl Selector {
    /// Where the part to the left of `part` is looked for: the shadow tree a `::part` reached
    /// into leaves through its host, and a slot's `::slotted` node through the slot.
    pub(super) fn step_out(&self, dom: &Dom, at: NodeId, part: usize) -> Option<NodeId> {
        match self.parts[part].0.reach {
            Reach::Slotted => dom.parent_element(dom.assigned_slot(at)?),
            Reach::Part => dom.shadow_host(dom.root_of(at)),
            Reach::Host => None,
            Reach::Own => {
                if self
                    .parts
                    .get(part + 1)
                    .is_some_and(|(next, _)| next.reach == Reach::Host)
                {
                    let root = if self.parts[part].1 == Combinator::Child {
                        dom.parent(at)?
                    } else {
                        dom.root_of(at)
                    };
                    return dom.shadow_host(root);
                }
                dom.parent_element(at)
            }
        }
    }
}

impl Compound {
    /// The compound asked of `id` when it is a `::slotted` or a `::part` one; `None` for any
    /// other. Those are about the element on the other side of the boundary: a slotted node's
    /// argument is asked of the node and the rest of the compound of its slot, and a part's
    /// name of the element and the rest of the compound of its host.
    pub(super) fn matches_scoped(
        &self,
        dom: &Dom,
        id: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> Option<bool> {
        let pseudo = |wanted: fn(&Pseudo) -> bool| self.pseudo.iter().find(|p| wanted(p));
        match self.reach {
            Reach::Slotted => {
                let Some(Pseudo::Slotted(list)) = pseudo(|p| matches!(p, Pseudo::Slotted(_)))
                else {
                    return None;
                };
                let Some(slot) = dom.assigned_slot(id) else {
                    return Some(false);
                };
                Some(
                    list.matches_cached(dom, id, matching, cache)
                        && self.matches_own(dom, slot, matching, cache, Aside::Slotted),
                )
            }
            Reach::Part => {
                let Some(Pseudo::Part(names)) = pseudo(|p| matches!(p, Pseudo::Part(_))) else {
                    return None;
                };
                let Some(host) = dom.shadow_host(dom.root_of(id)) else {
                    return Some(false);
                };
                Some(
                    names.iter().all(|name| is_part(dom, id, name))
                        && self.matches_own(dom, host, matching, cache, Aside::Part(id)),
                )
            }
            Reach::Own | Reach::Host => None,
        }
    }
}

/// Where the rules that reach across a tree boundary are, filed by the tree they were written
/// in, so an element is asked only the ones that can reach it.
#[derive(Clone, Default)]
pub(super) struct ScopeIndex {
    /// The `:host` rules of each shadow root's sheets, by the root.
    host_rules: FxHashMap<NodeId, Vec<BucketEntry>>,
    /// The `::slotted` rules of each shadow root's sheets, by the root.
    slotted_rules: FxHashMap<NodeId, Vec<BucketEntry>>,
    /// The `::part` rules, which reach into a shadow tree from outside.
    part_rules: Vec<BucketEntry>,
}

impl ScopeIndex {
    /// Files `entry`, from a sheet in `tree`, by how far it reaches.
    pub(super) fn add(&mut self, tree: NodeId, entry: BucketEntry, reach: Reach) {
        match reach {
            Reach::Host => self.host_rules.entry(tree).or_default().push(entry),
            Reach::Slotted => self.slotted_rules.entry(tree).or_default().push(entry),
            Reach::Part => self.part_rules.push(entry),
            Reach::Own => {}
        }
    }

    #[inline]
    pub(super) fn has_any(&self) -> bool {
        !self.part_rules.is_empty() || !self.host_rules.is_empty() || !self.slotted_rules.is_empty()
    }

    /// Visits the slices of cross-tree rules that could apply to `id` without allocating.
    pub(super) fn for_each_extra(
        &self,
        dom: &Dom,
        id: NodeId,
        mut emit: impl FnMut(&[BucketEntry]),
    ) {
        if !self.part_rules.is_empty() && dom.shadow_host(dom.root_of(id)).is_some() {
            emit(&self.part_rules);
        }
        if !self.host_rules.is_empty()
            && let Some(hosted) = dom.shadow_root(id)
            && let Some(list) = self.host_rules.get(&hosted)
        {
            emit(list);
        }
        if !self.slotted_rules.is_empty()
            && let Some(slot) = dom.assigned_slot(id)
            && let Some(list) = self.slotted_rules.get(&dom.root_of(slot))
        {
            emit(list);
        }
    }
}

impl Parser<'_> {
    /// The argument of `:host(…)` or `:host-context(…)`, a compound selector kept as one
    /// selector.
    pub(super) fn host_pseudo(&mut self, name: &str) -> Result<Pseudo, SelectorError> {
        let list = SelectorList(vec![self.compound_argument()?]);
        Ok(match name {
            "host" => Pseudo::Host(Some(list)),
            _ => Pseudo::HostContext(list),
        })
    }

    /// What follows `::` in a compound: `::part(name)` and `::slotted(selectors)` are kept, a
    /// pseudo-element with a part of its own (`::before`) is the part the compound is about,
    /// and any other makes a compound that matches no element.
    pub(super) fn pseudo_element(&mut self, out: &mut Compound) -> Result<(), SelectorError> {
        let name = self
            .ident()
            .ok_or_else(|| self.error())?
            .to_ascii_lowercase();
        if self.peek() != Some('(') {
            match PseudoElement::from_name(&name) {
                Some(part) => out.element = Some(part),
                // One the specs name, or a vendor's, that this engine has no part for matches
                // nothing; any other makes the selector no selector.
                None if known_foreign(&name) => out.foreign = true,
                None => return Err(self.error()),
            }
            return Ok(());
        }
        match name.as_str() {
            "part" => {
                self.at += 1;
                self.skip_space();
                let mut names = Vec::new();
                loop {
                    names.push(self.part_name()?);
                    if !self.skip_space() || self.peek() == Some(')') {
                        break;
                    }
                }
                self.close()?;
                out.pseudo.push(Pseudo::Part(names));
            }
            "slotted" => {
                self.at += 1;
                self.skip_space();
                let list = SelectorList(vec![self.compound_argument()?]);
                self.close()?;
                out.pseudo.push(Pseudo::Slotted(list));
            }
            "highlight"
            | "picker"
            | "scroll-button"
            | "cue"
            | "cue-region"
            | "view-transition-group"
            | "view-transition-image-pair"
            | "view-transition-old"
            | "view-transition-new" => {
                self.skip_arguments()?;
                out.foreign = true;
            }
            other if other.starts_with("-webkit-") || other.starts_with("-moz-") => {
                self.skip_arguments()?;
                out.foreign = true;
            }
            _ => return Err(self.error()),
        }
        Ok(())
    }
}

/// A pseudo-element without arguments that some spec names, or a vendor's (`-webkit-…`,
/// `-moz-…`), which this engine draws no part for.
fn known_foreign(name: &str) -> bool {
    name.starts_with("-webkit-")
        || name.starts_with("-moz-")
        || matches!(
            name,
            "file-selector-button"
                | "target-text"
                | "spelling-error"
                | "grammar-error"
                | "search-text"
                | "cue"
                | "cue-region"
                | "details-content"
                | "checkmark"
                | "picker-icon"
                | "scroll-marker"
                | "scroll-marker-group"
                | "column"
                | "view-transition"
                | "first-line-inherit"
        )
}

/// What the rules say about an element and the parts of it that are pseudo-elements, and
/// whether the pointer being on it would make another rule match.
#[derive(Default)]
pub(super) struct Matched<'a> {
    /// The declarations that apply to the element itself, each with its rank.
    pub(super) element: Vec<(Rank, &'a Declaration)>,
    /// The declarations of the rules written for a part of it, by part.
    pub(super) parts: Vec<(PseudoElement, Vec<(Rank, &'a Declaration)>)>,
    pub(super) pointer: bool,
}

impl<'a> Matched<'a> {
    pub(super) fn clear(&mut self, part_pool: &mut Vec<Vec<(Rank, &'a Declaration)>>) {
        self.element.clear();
        for (_, mut vec) in self.parts.drain(..) {
            vec.clear();
            part_pool.push(vec);
        }
        self.pointer = false;
    }

    /// The declarations for `part`, in the order they are met.
    fn part(
        &mut self,
        part: PseudoElement,
        part_pool: &mut Vec<Vec<(Rank, &'a Declaration)>>,
    ) -> &mut Vec<(Rank, &'a Declaration)> {
        let at = self
            .parts
            .iter()
            .position(|(found, _)| *found == part)
            .unwrap_or_else(|| {
                let vec = part_pool.pop().unwrap_or_default();
                self.parts.push((part, vec));
                self.parts.len() - 1
            });
        &mut self.parts[at].1
    }
}

/// Resolved container metrics (size and/or named style container) for an ancestor element.
#[derive(Clone, Debug)]
pub(super) struct ContainerBox {
    pub(super) names: Vec<String>,
    pub(super) width: Option<f32>,
    pub(super) height: Option<f32>,
    pub(super) style: Option<std::sync::Arc<Style>>,
    pub(super) parent_style: Option<std::sync::Arc<Style>>,
}

fn ancestor_container_bounds(
    dom: &Dom,
    id: NodeId,
    env: &Environment,
    containers: &FxHashMap<NodeId, ContainerBox>,
) -> (f32, f32) {
    let mut anc = dom.flat_parent(id);
    while let Some(p) = anc {
        if let Some(cbox) = containers.get(&p)
            && let Some(width) = cbox.width
        {
            return (width, cbox.height.unwrap_or(env.height));
        }
        anc = dom.flat_parent(p);
    }
    (env.width, env.height)
}

fn container_len(style: &Style, prop: &str, basis: f32, font_size: f32) -> Option<f32> {
    let raw = style.get(prop)?.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        return None;
    }
    if let Some(pct) = raw.strip_suffix('%') {
        return pct.trim().parse::<f32>().ok().map(|p| basis * p / 100.);
    }
    length(raw, font_size)
}

fn container_border_width(style: &Style, side: &str, cb_w: f32, font_size: f32) -> f32 {
    if matches!(
        style
            .get(&format!("border-{side}-style"))
            .map(String::as_str)
            .map(str::trim),
        None | Some("none" | "hidden")
    ) {
        return 0.;
    }
    container_len(style, &format!("border-{side}-width"), cb_w, font_size).unwrap_or(0.)
}

/// The content box of `id` as its style alone tells it, before any layout: a width of `auto` is
/// what the box it is in leaves it, a height of `auto` is not known.
fn content_box(
    dom: &Dom,
    id: NodeId,
    style: &Style,
    env: &Environment,
    containers: &FxHashMap<NodeId, ContainerBox>,
) -> (f32, Option<f32>) {
    let font_size = style
        .get("font-size")
        .and_then(|s| length(s, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE);
    let (cb_w, cb_h) = ancestor_container_bounds(dom, id, env, containers);
    let border_box = style
        .get("box-sizing")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("border-box"));
    let pad = |p| container_len(style, p, cb_w, font_size).unwrap_or(0.);
    let (pad_l, pad_r, pad_t, pad_b) = (
        pad("padding-left"),
        pad("padding-right"),
        pad("padding-top"),
        pad("padding-bottom"),
    );
    let (bl, br, bt, bb) = (
        container_border_width(style, "left", cb_w, font_size),
        container_border_width(style, "right", cb_w, font_size),
        container_border_width(style, "top", cb_w, font_size),
        container_border_width(style, "bottom", cb_w, font_size),
    );
    let width = match container_len(style, "width", cb_w, font_size) {
        Some(w) if border_box => (w - pad_l - pad_r - bl - br).max(0.),
        Some(w) => w.max(0.),
        None => (cb_w - pad("margin-left") - pad("margin-right") - pad_l - pad_r - bl - br).max(0.),
    };
    let height = container_len(style, "height", cb_h, font_size).map(|h| {
        if border_box {
            (h - pad_t - pad_b - bt - bb).max(0.)
        } else {
            h.max(0.)
        }
    });
    (width, height)
}

/// The viewport of the document in the iframe `id`: its content box as it was `measured`, or as
/// its style tells it, 300 by 150 being what an `auto` one is (CSS 2 §10.3.2).
pub(super) fn frame_viewport(
    dom: &Dom,
    id: NodeId,
    style: &Style,
    env: &Environment,
    measured: &FxHashMap<NodeId, [f32; 2]>,
    containers: &FxHashMap<NodeId, ContainerBox>,
) -> [f32; 2] {
    if let Some(size) = measured.get(&id) {
        return *size;
    }
    let (width, height) = content_box(dom, id, style, env, containers);
    let auto = |property: &str| {
        style
            .get(property)
            .is_none_or(|value| value.trim().eq_ignore_ascii_case("auto"))
    };
    [
        if auto("width") { 300. } else { width },
        height.unwrap_or(150.),
    ]
}

pub(super) fn record_container_box(
    dom: &Dom,
    id: NodeId,
    style: &std::sync::Arc<Style>,
    parent_style: Option<&std::sync::Arc<Style>>,
    env: &Environment,
    measured: &FxHashMap<NodeId, [f32; 2]>,
    containers: &mut FxHashMap<NodeId, ContainerBox>,
) {
    let size_mode = match style
        .get("container-type")
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("inline-size") => Some(false),
        Some("size") => Some(true),
        _ => None,
    };
    let names = style
        .get("container-name")
        .map(|raw| {
            raw.split_whitespace()
                .filter(|n| !n.eq_ignore_ascii_case("none"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if size_mode.is_none() && names.is_empty() {
        containers.remove(&id);
        return;
    }
    let (width, height) = if let Some(tracks_block) = size_mode {
        if let Some(&[mw, mh]) = measured.get(&id) {
            (Some(mw), tracks_block.then_some(mh))
        } else {
            let (width, height) = content_box(dom, id, style, env, containers);
            (Some(width), tracks_block.then_some(height).flatten())
        }
    } else {
        (None, None)
    };
    containers.insert(
        id,
        ContainerBox {
            names,
            width,
            height,
            style: Some(std::sync::Arc::clone(style)),
            parent_style: parent_style.map(std::sync::Arc::clone),
        },
    );
}

fn matches_container_queries(
    dom: &Dom,
    id: NodeId,
    queries: &[ContainerQuery],
    containers: &FxHashMap<NodeId, ContainerBox>,
    parent_style: Option<&Style>,
    properties: &FxHashMap<String, RegisteredProperty>,
    env: &Environment,
) -> bool {
    for query in queries {
        let mut anc = dom.flat_parent(id);
        let mut found: Option<&ContainerBox> = None;
        let wants_style = query.has_style_query();
        while let Some(parent) = anc {
            if let Some(cbox) = containers.get(&parent) {
                let name_ok = query
                    .name
                    .as_ref()
                    .is_none_or(|want| cbox.names.iter().any(|n| n == want));
                let kind_ok = wants_style || cbox.width.is_some();
                if name_ok && kind_ok {
                    found = Some(cbox);
                    break;
                }
            }
            anc = dom.flat_parent(parent);
        }
        match found {
            Some(cbox) => {
                let c_style = cbox.style.as_deref().or(parent_style);
                let p_style = cbox.parent_style.as_deref();
                if !query.matches_with_styles(
                    cbox.width,
                    cbox.height,
                    env,
                    c_style,
                    p_style,
                    properties,
                ) {
                    return false;
                }
            }
            None if wants_style && query.name.is_none() => {
                // Every parent element is implicitly a style container for unnamed `style(...)` queries.
                let grand_style = dom
                    .flat_parent(id)
                    .and_then(|p| dom.flat_parent(p))
                    .and_then(|gp| containers.get(&gp))
                    .and_then(|cb| cb.style.as_deref());
                if !query.matches_with_styles(
                    None,
                    None,
                    env,
                    parent_style,
                    grand_style,
                    properties,
                ) {
                    return false;
                }
            }
            None => return false,
        }
    }
    true
}

/// Resolves the nearest query container's inline (`width`) and block (`height`) sizes for
/// container-query length units (`cqw`, `cqh`, `cqi`, `cqb`, `cqmin`, `cqmax`).
pub(super) fn query_container_sizes(
    dom: &Dom,
    id: NodeId,
    containers: &FxHashMap<NodeId, ContainerBox>,
) -> (Option<f32>, Option<f32>) {
    if containers.is_empty() {
        return (None, None);
    }
    let mut width = None;
    let mut height = None;
    let mut anc = dom.flat_parent(id);
    while let Some(p) = anc {
        if let Some(cbox) = containers.get(&p) {
            if width.is_none() && cbox.width.is_some() {
                width = cbox.width;
            }
            if height.is_none() && cbox.height.is_some() {
                height = cbox.height;
            }
            if width.is_some() && height.is_some() {
                break;
            }
        }
        // The containers of the page are none to the document in an iframe.
        if dom.is_iframe_document_root(p) {
            break;
        }
        anc = dom.flat_parent(p);
    }
    (width, height)
}

/// Checks whether `id` falls within every enclosing `@scope` boundary and returns the innermost
/// scope root together with its hop distance (for CSS Cascading 6 proximity ranking).
///
/// `@scope` is strictly tree-scoped: ancestor traversal walks `dom.parent` (never crossing Shadow
/// DOM boundaries via `flat_parent`), and nested `@scope` roots must lie within the enclosing
/// scope's active subtree.
fn match_scopes(
    dom: &Dom,
    id: NodeId,
    scopes: &[ScopeBound],
    implicit_root: Option<NodeId>,
) -> Option<(Option<NodeId>, u32)> {
    let mut chain = vec![id];
    let mut cur = dom.parent(id);
    while let Some(parent) = cur {
        chain.push(parent);
        cur = dom.parent(parent);
    }
    match_scope_chain(dom, &chain, scopes, implicit_root, chain.len() - 1, None)
}

fn scope_limit_blocks(
    dom: &Dom,
    chain: &[NodeId],
    hop: usize,
    bound: &ScopeBound,
    cand_root: NodeId,
) -> bool {
    let Some(limit_sel) = &bound.limit else {
        return false;
    };
    let ctx = MatchContext {
        scope: Some(cand_root),
        hover_probe: None,
    };
    // Explicit `:scope`/`&` in `<scope-end>` can match the scoping root itself (`chain[..=hop]`);
    // otherwise `<scope-end>` is implicitly scoped to descendants (`chain[..hop]`) so donut scopes
    // like `@scope (.a) to (.a)` keep the outer `.a` in scope.
    let end = if bound.limit_has_scope { hop + 1 } else { hop };
    chain[..end]
        .iter()
        .any(|&node| limit_sel.matches_with(dom, node, &ctx))
}

fn match_scope_chain(
    dom: &Dom,
    chain: &[NodeId],
    scopes: &[ScopeBound],
    implicit_root: Option<NodeId>,
    outer_hop: usize,
    outer_root: Option<NodeId>,
) -> Option<(Option<NodeId>, u32)> {
    let Some((bound, rest)) = scopes.split_first() else {
        return Some((outer_root, outer_hop as u32));
    };
    let Some(root_sel) = &bound.root else {
        // Implicit `@scope`: scoped to the parent of the owning `<style>` element (CSS Cascading 6),
        // which may be an element or a `ShadowRoot` in the same tree.
        if let Some(root_node) = implicit_root {
            let hop = chain[..=outer_hop].iter().position(|&n| n == root_node)?;
            if scope_limit_blocks(dom, chain, hop, bound, root_node) {
                return None;
            }
            return match_scope_chain(dom, chain, rest, implicit_root, hop, Some(root_node));
        }
        if let Some(limit_sel) = &bound.limit {
            let ctx = MatchContext {
                scope: outer_root,
                hover_probe: None,
            };
            if chain[..=outer_hop]
                .iter()
                .any(|&n| limit_sel.matches_with(dom, n, &ctx))
            {
                return None;
            }
        }
        return match_scope_chain(dom, chain, rest, implicit_root, outer_hop, outer_root);
    };
    let root_ctx = MatchContext {
        scope: outer_root,
        hover_probe: None,
    };
    for (hop, &cand_root) in chain[..=outer_hop].iter().enumerate() {
        if !root_sel.matches_with(dom, cand_root, &root_ctx) {
            continue;
        }
        if scope_limit_blocks(dom, chain, hop, bound, cand_root) {
            continue;
        }
        if let Some(matched) =
            match_scope_chain(dom, chain, rest, implicit_root, hop, Some(cand_root))
        {
            return Some(matched);
        }
    }
    None
}

/// Populates `matched` with the declarations of the rules that match `id`, reusing its buffers.
/// When `want_parts` is false, pseudo-element rules are skipped completely.
#[allow(clippy::too_many_arguments)]
pub(super) fn matched_rules_into<'a>(
    dom: &Dom,
    styler: &'a Styler,
    id: NodeId,
    want_parts: bool,
    include_starting: bool,
    cache: &mut MatchCache,
    containers: &FxHashMap<NodeId, ContainerBox>,
    parent_style: Option<&Style>,
    matched: &mut Matched<'a>,
    part_pool: &mut Vec<Vec<(Rank, &'a Declaration)>>,
) {
    matched.clear(part_pool);
    let matching = MatchContext::default();
    let tree = dom.root_of(id);
    let same_tree = styler.is_single_tree(tree);
    let MatchCache { memo, ancestors } = cache;
    let bloom = styler.uses_ancestors().then(|| ancestors.of(dom, id));
    styler.for_each_candidate(dom, id, |cand, from_scope| {
        if !want_parts && cand.is_pseudo() {
            return;
        }
        // Reject rules requiring an ancestor absent from `bloom` directly from the inline bucket
        // entry, before chasing into `styler.rules`.
        if let Some(bloom) = bloom
            && cand.has_req()
            && !bloom.may_have_bits(cand.bit0(), cand.bit1())
        {
            return;
        }
        let entry = &styler.rules[cand.rule as usize];
        if entry.rule.starting && !include_starting {
            return;
        }
        if !from_scope && !same_tree && cand.is_author() && entry.tree != tree {
            return;
        }
        if !entry.rule.containers.is_empty()
            && !matches_container_queries(
                dom,
                id,
                &entry.rule.containers,
                containers,
                parent_style,
                &styler.properties,
                styler.environment(),
            )
        {
            return;
        }
        let (scope_root, proximity) = if entry.rule.scopes.is_empty() {
            (None, 0u32)
        } else {
            let Some((root, hops)) = match_scopes(dom, id, &entry.rule.scopes, entry.scope_root)
            else {
                return;
            };
            (root, u32::MAX - hops.min(u32::MAX - 1))
        };
        let k = cand.selector as usize;
        if let Some(bloom) = bloom
            && cand.has_multi_req()
            && !entry.rule.required[k][1..]
                .iter()
                .all(|token| bloom.may_have(*token))
        {
            return;
        }
        let selector = &entry.rule.selectors.0[k];
        let matched_sel = if scope_root.is_some() {
            let scoped = MatchContext {
                scope: scope_root,
                hover_probe: None,
            };
            selector.matches_with(dom, id, &scoped)
        } else {
            selector.matches_cached(dom, id, &matching, memo)
        };
        if matched_sel {
            push_matched_declarations(
                matched,
                part_pool,
                entry,
                selector,
                tree,
                styler.layers,
                proximity,
            );
        } else if cand.is_pointer() && !matched.pointer {
            // Would the pointer on it make this selector apply?
            let probe = MatchContext {
                scope: scope_root,
                hover_probe: Some(id),
            };
            matched.pointer = selector.matches_with(dom, id, &probe);
        }
    });
}

fn push_matched_declarations<'a>(
    matched: &mut Matched<'a>,
    part_pool: &mut Vec<Vec<(Rank, &'a Declaration)>>,
    entry: &'a super::styler::RuleEntry,
    selector: &Selector,
    tree: NodeId,
    layers: u32,
    proximity: u32,
) {
    profile::count(profile::Counter::Matched, 1);
    let specificity = selector.specificity();
    // The tree a declaration comes from decides between it and one from another tree.
    let inner =
        matches!(selector.subject().reach, Reach::Host | Reach::Slotted) && entry.tree != tree;
    let declarations = match selector.pseudo_element() {
        Some(part) => matched.part(part, part_pool),
        None => &mut matched.element,
    };
    for declaration in &entry.rule.declarations {
        let rank = Rank {
            precedence: Precedence::of(declaration.important, entry.origin, inner),
            layer: layer::key(entry.layer, declaration.important, layers),
            specificity,
            proximity,
            order: entry.order,
        };
        declarations.push((rank, declaration));
    }
}
