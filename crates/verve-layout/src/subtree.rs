//! Isolated subtree incremental layout (`Step::Subtree`).
//!
//! When DOM mutations (inserts, removals, display switches) are strictly contained inside a layout
//! boundary container (fixed pixel size + clipping overflow, or `contain: layout size` / `strict`),
//! we rebuild only that container's descendants, splice the contiguous DFS preorder range in
//! [`BoxTree`] in place, recycle detached Taffy node slots, and let Taffy reuse cached layouts
//! for every sibling branch outside the container. Any uncertain boundary falls back conservatively
//! to `Step::Full`.

use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;

use taffy::CompactLength;
use verve_dom::css::{ContentItem, PseudoElement};
use verve_dom::{Changes, NodeId, Snapshot};

use crate::cache::LayoutCache;
use crate::fonts::FontRegistry;
use crate::impact::Impact;
use crate::incremental::{
    Shown, inside_an_atom, is_comment, is_generated_part, media_sig, ordinary, reaches_a_drawing,
    same_but_children, same_but_style, same_inputs,
};
use crate::inline::{Ifc, Parts};
use crate::layout_tree::{CellPlacement, StylePool};
use crate::marker::Marker;
use crate::measure::TextMeasurer;
use crate::props::{BoxProps, Display, Follow, Position};
use crate::tree::{AtomRef, BoxNode, BoxTree, Builder, TreeFeatures, root_font_size};

/// Containment requirement for one changed DOM node.
struct Requirement {
    node: NodeId,
    /// When true, the isolated container must be a strict ancestor of `node` (not `node` itself).
    strict: bool,
}

/// Validated subtree rebuild prepared against an immutable `&BoxTree`.
pub(crate) struct PreparedSubtree {
    pub container: usize,
    pub(crate) old_start: usize,
    pub(crate) old_end: usize,
    /// `boxes[0]` is a stub for `container`; `boxes[1..]` are the newly built descendants.
    boxes: Vec<BoxNode>,
    box_children: Vec<Vec<usize>>,
    cell_placements: Vec<(usize, CellPlacement)>,
    ifcs: Vec<(usize, Parts)>,
    markers: Vec<(usize, Marker)>,
    unsupported: u32,
    new_features: TreeFeatures,
}

impl PreparedSubtree {
    #[inline]
    pub(crate) fn new_len(&self) -> usize {
        self.boxes.len().saturating_sub(1)
    }
}

/// Attempts to locate the innermost isolated container in `tree` that strictly encloses every
/// visible mutation between `old` and `new`. Returns `None` to fall back to `Step::Full`.
pub(crate) fn find_subtree_root(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    changes: &Changes,
) -> Option<usize> {
    if !global_subtree_preconditions((old, new), tree, changes) {
        return None;
    }
    let requirements = collect_requirements((old, new), tree, changes)?;
    let anchor = requirements.first()?;
    let mut cur = if anchor.strict {
        new.dom
            .parent(anchor.node)
            .or_else(|| old.dom.parent(anchor.node))
    } else {
        Some(anchor.node)
    };
    while let Some(cand_node) = cur {
        if let Some(container) = tree.box_of(cand_node)
            && all_contained((old, new), &requirements, cand_node)
            && is_isolated_container((old, new), tree, container)
        {
            return Some(container);
        }
        cur = new
            .dom
            .parent(cand_node)
            .or_else(|| old.dom.parent(cand_node));
    }
    None
}

fn global_subtree_preconditions(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    changes: &Changes,
) -> bool {
    same_inputs(old, new, changes, tree)
        && !tree.features.has(TreeFeatures::ANCHOR)
        && !tree.features.has(TreeFeatures::SUBGRID)
        && old.dom.top_layer() == new.dom.top_layer()
        && old.scroll_animations.is_empty()
        && new.scroll_animations.is_empty()
        && root_font_size(old).to_bits() == root_font_size(new).to_bits()
        && !has_quote_content(old)
        && !has_quote_content(new)
}

fn has_quote_content(snapshot: &Snapshot) -> bool {
    snapshot.pseudo.values().any(|entry| {
        entry
            .content
            .iter()
            .any(|item| matches!(item, ContentItem::OpenQuote | ContentItem::CloseQuote))
    })
}

fn collect_requirements(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    changes: &Changes,
) -> Option<Vec<Requirement>> {
    let mut shown = Shown::new(old, new);
    let mut reqs: Vec<Requirement> = Vec::new();
    let mut push = |node: NodeId, strict: bool| {
        if let Some(existing) = reqs.iter_mut().find(|r| r.node == node) {
            existing.strict |= strict;
        } else {
            reqs.push(Requirement { node, strict });
        }
    };
    for &node in &changes.removed {
        if reaches_a_drawing(old, new, node, &mut shown) {
            return None;
        }
        if shown.is_shown(node) {
            if !ordinary(old, node) || !ordinary(new, node) {
                return None;
            }
            push(node, true);
        }
    }
    for &node in &changes.nodes {
        if reaches_a_drawing(old, new, node, &mut shown) {
            return None;
        }
        if !shown.is_shown(node)
            || same_but_style(old, new, node)
            || is_comment(old, node)
            || is_comment(new, node)
        {
            continue;
        }
        if !ordinary(old, node) || !ordinary(new, node) {
            return None;
        }
        let children_only = old.dom.get(node).is_some_and(|n| n.is_element())
            && new.dom.get(node).is_some_and(|n| n.is_element())
            && same_but_children(old, new, node);
        push(node, !children_only);
    }
    for &node in &changes.restyled {
        if reaches_a_drawing(old, new, node, &mut shown) {
            return None;
        }
        if !shown.is_shown(node) {
            continue;
        }
        if Impact::between(old.styles.style(node), new.styles.style(node)) == Impact::None {
            continue;
        }
        push(node, true);
    }
    collect_aux_requirements((old, new), tree, &mut shown, &mut push)?;
    (!reqs.is_empty()).then_some(reqs)
}

fn collect_aux_requirements(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    shown: &mut Shown<'_>,
    push: &mut impl FnMut(NodeId, bool),
) -> Option<()> {
    for node in crate::incremental_images::image_affected_nodes((old, new), tree) {
        if shown.is_shown(node) {
            push(node, true);
        }
    }
    if !Arc::ptr_eq(&old.pseudo, &new.pseudo) {
        let keys: BTreeSet<(NodeId, PseudoElement)> = old
            .pseudo
            .keys()
            .chain(new.pseudo.keys())
            .copied()
            .filter(|(_, part)| is_generated_part(*part))
            .collect();
        for key in keys {
            if old.pseudo.get(&key) != new.pseudo.get(&key) && shown.is_shown(key.0) {
                push(key.0, true);
            }
        }
    }
    for &node in old.canvases.keys().chain(new.canvases.keys()) {
        let same = match (old.canvases.get(&node), new.canvases.get(&node)) {
            (Some(a), Some(b)) => {
                a.width == b.width && a.height == b.height && a.generation == b.generation
            }
            (None, None) => true,
            _ => false,
        };
        if !same && shown.is_shown(node) {
            push(node, true);
        }
    }
    for &node in old.media.keys().chain(new.media.keys()) {
        if media_sig(old, node) != media_sig(new, node) && shown.is_shown(node) {
            push(node, true);
        }
    }
    Some(())
}

fn all_contained(
    (old, new): (&Snapshot, &Snapshot),
    requirements: &[Requirement],
    container_node: NodeId,
) -> bool {
    requirements.iter().all(|req| {
        (!old.dom.is_connected(req.node) || is_under(old, req.node, container_node, req.strict))
            && (!new.dom.is_connected(req.node)
                || is_under(new, req.node, container_node, req.strict))
    })
}

fn is_under(snapshot: &Snapshot, node: NodeId, container: NodeId, strict: bool) -> bool {
    if !strict && node == container {
        return true;
    }
    let mut cur = snapshot.dom.parent(node);
    while let Some(id) = cur {
        if id == container {
            return true;
        }
        cur = snapshot.dom.parent(id);
    }
    false
}

fn is_isolated_container((old, new): (&Snapshot, &Snapshot), tree: &BoxTree, c: usize) -> bool {
    let node = &tree.boxes[c];
    if node.anonymous
        || node.atomic
        || node.pseudo_of().is_some()
        || Some(c) == tree.html
        || Some(c) == tree.body
        || node.props.draws_itself
        || node.props.top_layer
        || node.props.float
        || node.ghost().is_some()
        || node.follows_ghost != [false; 2]
        || !matches!(
            node.props.display,
            Display::Block | Display::FlowRoot | Display::Flex | Display::Grid
        )
        || inside_an_atom(tree, c)
        || crate::replaced::has_no_inner_boxes(new, node.node)
        || !ordinary(old, node.node)
        || !ordinary(new, node.node)
        || !same_but_children(old, new, node.node)
        || Impact::between(old.styles.style(node.node), new.styles.style(node.node)) != Impact::None
        || has_select_ancestor(old, new, node.node)
    {
        return false;
    }
    if !(has_fixed_clip_isolation(tree, c) || has_contain_layout_size(new, tree, c)) {
        return false;
    }
    let Some((old_start, old_end)) = subtree_range(tree, c) else {
        return false;
    };
    if tree
        .float_bfc_nodes
        .iter()
        .chain(tree.hoisted_parents.iter())
        .any(|&idx| idx == c || (old_start..old_end).contains(&idx))
    {
        return false;
    }
    old_subtree_is_self_contained(tree, c, old_start, old_end)
}

fn has_select_ancestor(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let mut up = Some(id);
    while let Some(node) = up {
        let Some(found) = new.dom.get(node).or_else(|| old.dom.get(node)) else {
            return true;
        };
        if matches!(
            found.tag(),
            Some("select" | "option" | "optgroup" | "datalist")
        ) {
            return true;
        }
        up = found.parent();
    }
    false
}

/// Whether every grid column track template in `tracks` is content-independent (`px`, `%`, `fr`,
/// or `repeat(N, ...)` of them), so a clipping grid item's inline track width never depends on its
/// descendants.
fn grid_columns_definite(style: &taffy::Style) -> bool {
    use taffy::GridTemplateComponent;
    if style.grid_template_columns.is_empty() {
        return false;
    }
    let track_ok = |t: taffy::TrackSizingFunction| {
        let min_tag = t.min.into_raw().tag();
        let max_tag = t.max.into_raw().tag();
        let definite_min = matches!(
            min_tag,
            CompactLength::LENGTH_TAG | CompactLength::PERCENT_TAG
        );
        // CSS Grid `1fr` expands to `minmax(auto, 1fr)`; for a clipping grid item (`overflow !=
        // visible`), its automatic minimum size contribution is 0, so its descendants can never
        // grow an `fr` track.
        let fr_track = max_tag == CompactLength::FR_TAG
            && (definite_min || min_tag == CompactLength::AUTO_TAG);
        let definite_max = matches!(
            max_tag,
            CompactLength::LENGTH_TAG | CompactLength::PERCENT_TAG
        );
        fr_track || (definite_min && definite_max)
    };
    style.grid_template_columns.iter().all(|comp| match comp {
        GridTemplateComponent::Single(t) => track_ok(*t),
        GridTemplateComponent::Repeat(rep) => {
            matches!(rep.count, taffy::RepetitionCount::Count(_))
                && rep.tracks.iter().copied().all(track_ok)
        }
    })
}

/// Whether box `c`'s containing block width is completely independent of `c`'s own descendants
/// (no shrink-to-fit / intrinsic-width / auto-flex / auto-grid ancestor along the chain).
fn has_definite_containing_width(tree: &BoxTree, c: usize) -> bool {
    let is_px = |d: taffy::Dimension| d.into_raw().tag() == CompactLength::LENGTH_TAG;
    let is_pct = |d: taffy::Dimension| d.into_raw().tag() == CompactLength::PERCENT_TAG;
    let mut child = c;
    while let Some(parent) = tree.boxes[child].parent() {
        let pnode = &tree.boxes[parent];
        if Some(parent) == tree.html || Some(parent) == tree.body {
            return true;
        }
        let Some(pstyle) = tree.style_of(parent) else {
            return false;
        };
        if pnode.props.intrinsic_width.is_some()
            || pnode.props.float
            || pnode.props.multicol().is_some()
            || pnode.props.subgrid != [false; 2]
        {
            return false;
        }
        // Check if parent imposes a content-dependent width on `child`.
        match pnode.props.display {
            Display::Block | Display::FlowRoot => {}
            Display::Grid => {
                if !grid_columns_definite(pstyle) {
                    return false;
                }
            }
            _ => return false,
        }
        // If `parent` itself has an explicit pixel width, its inline size is fixed regardless of
        // higher ancestors.
        if is_px(pstyle.size.width)
            && (pstyle.min_size.width.is_auto() || is_px(pstyle.min_size.width))
            && (pstyle.max_size.width.is_auto() || is_px(pstyle.max_size.width))
        {
            return true;
        }
        // An absolute/fixed parent with explicit left+right or px/pct width inherits definiteness
        // from its own containing block; an auto-width OOF parent is shrink-to-fit.
        if pnode.props.position.is_out_of_flow() {
            let oof_w = is_pct(pstyle.size.width)
                || (!pstyle.inset.left.is_auto() && !pstyle.inset.right.is_auto());
            if !oof_w {
                return false;
            }
        } else if !pstyle.size.width.is_auto() && !is_pct(pstyle.size.width) {
            return false;
        }
        child = parent;
    }
    true
}

fn has_fixed_clip_isolation(tree: &BoxTree, c: usize) -> bool {
    let node = &tree.boxes[c];
    let props = &node.props;
    if !props.clips() || !container_props_clean_for_clip(props) {
        return false;
    }
    let Some(style) = tree.style_of(c) else {
        return false;
    };
    let is_px = |d: taffy::Dimension| d.into_raw().tag() == CompactLength::LENGTH_TAG;
    let is_pct = |d: taffy::Dimension| d.into_raw().tag() == CompactLength::PERCENT_TAG;
    let bound_px_pct = |d: taffy::Dimension| d.is_auto() || is_px(d) || is_pct(d);
    let bound_px = |d: taffy::Dimension| d.is_auto() || is_px(d);
    if matches!(props.position, Position::Absolute | Position::Fixed) {
        let width_fixed = is_px(style.size.width)
            || is_pct(style.size.width)
            || (!style.inset.left.is_auto() && !style.inset.right.is_auto());
        let height_fixed = if style.aspect_ratio.is_some() {
            style.size.height.is_auto() || is_px(style.size.height) || is_pct(style.size.height)
        } else {
            is_px(style.size.height)
                || is_pct(style.size.height)
                || (!style.inset.top.is_auto() && !style.inset.bottom.is_auto())
        };
        return width_fixed
            && height_fixed
            && bound_px_pct(style.min_size.width)
            && bound_px_pct(style.min_size.height)
            && bound_px_pct(style.max_size.width)
            && bound_px_pct(style.max_size.height);
    }
    // Pure pixel width + pixel height (with no percentage padding) needs no ancestor walk.
    if props.padding_percent == [None; 2]
        && style.aspect_ratio.is_none()
        && is_px(style.size.width)
        && is_px(style.size.height)
        && bound_px(style.min_size.width)
        && bound_px(style.min_size.height)
        && bound_px(style.max_size.width)
        && bound_px(style.max_size.height)
    {
        return true;
    }
    // Responsive clipped containers inside a definite-width ancestor chain (e.g. `width: 100%;
    // height: 0; padding-top: 56.25%` 16:9 card covers, `aspect-ratio` boxes, or fixed-height
    // items inside definite-track grids/blocks).
    let width_definite = is_px(style.size.width)
        || ((is_pct(style.size.width) || style.size.width.is_auto())
            && has_definite_containing_width(tree, c));
    if !width_definite {
        return false;
    }
    if props.padding_percent != [None; 2] && !has_definite_containing_width(tree, c) {
        return false;
    }
    let height_fixed =
        is_px(style.size.height) || (style.aspect_ratio.is_some() && style.size.height.is_auto());
    height_fixed
        && bound_px_pct(style.min_size.width)
        && bound_px_pct(style.max_size.width)
        && bound_px(style.min_size.height)
        && bound_px(style.max_size.height)
}

fn container_props_clean_for_clip(props: &BoxProps) -> bool {
    props.intrinsic_width.is_none()
        && !props.has_calcs()
        && props.follow == Follow::Nothing
        && props.multicol().is_none()
        && props.subgrid == [false; 2]
        && props.anchor().is_none()
}

fn has_contain_layout_size(snapshot: &Snapshot, tree: &BoxTree, c: usize) -> bool {
    let props = &tree.boxes[c].props;
    if !container_props_clean(props) {
        return false;
    }
    let Some(raw) = snapshot.style(tree.boxes[c].node, "contain") else {
        return false;
    };
    let (mut layout, mut size) = (false, false);
    for word in raw.split_whitespace() {
        if word.eq_ignore_ascii_case("strict") {
            return true;
        }
        layout |= word.eq_ignore_ascii_case("layout");
        size |= word.eq_ignore_ascii_case("size");
    }
    layout && size
}

fn container_props_clean(props: &BoxProps) -> bool {
    props.intrinsic_width.is_none()
        && !props.has_calcs()
        && props.follow == Follow::Nothing
        && props.multicol().is_none()
        && props.padding_percent == [None; 2]
        && props.subgrid == [false; 2]
        && props.anchor().is_none()
}

/// Returns the contiguous DFS preorder descendant range `(old_start, old_end)` for `container`,
/// verifying it matches the exact descendant count reached via `tree.children`.
fn subtree_range(tree: &BoxTree, container: usize) -> Option<(usize, usize)> {
    let old_start = container + 1;
    let mut old_end = old_start;
    while old_end < tree.boxes.len() {
        let Some(fp) = tree.boxes[old_end].flat_parent() else {
            break;
        };
        if fp < container || fp >= old_end {
            break;
        }
        old_end += 1;
    }
    let mut dfs_count = 0usize;
    let mut stack: Vec<u32> = tree.children(container).to_vec();
    while let Some(child) = stack.pop() {
        let idx = child as usize;
        if idx < old_start || idx >= old_end {
            return None;
        }
        dfs_count += 1;
        stack.extend_from_slice(tree.children(idx));
    }
    (dfs_count == old_end - old_start).then_some((old_start, old_end))
}

fn old_subtree_is_self_contained(
    tree: &BoxTree,
    container: usize,
    old_start: usize,
    old_end: usize,
) -> bool {
    for idx in old_start..old_end {
        let b = &tree.boxes[idx];
        let in_sub = |p: Option<usize>| p.is_some_and(|i| i >= container && i < old_end);
        if !in_sub(b.parent())
            || !in_sub(b.flat_parent())
            || b.props.top_layer
            || b.props.float
            || b.props.subgrid != [false; 2]
            || b.props.anchor().is_some()
            || b.props.multicol().is_some()
        {
            return false;
        }
    }
    true
}

/// Builds the replacement descendants of `container` on a scratch [`Builder`] and validates that
/// every new box stays strictly contained inside `container`. Leaves `tree` untouched on failure.
pub(crate) fn prepare_subtree(
    snapshot: &Snapshot,
    tree: &BoxTree,
    measurer: &Arc<dyn TextMeasurer>,
    fonts: &FontRegistry,
    cache: &mut LayoutCache,
    container: usize,
) -> Option<PreparedSubtree> {
    let (old_start, old_end) = subtree_range(tree, container)?;
    let container_box = &tree.boxes[container];
    let container_node = container_box.node;
    let stub_props = if container_box.props.style.is_some() {
        Rc::clone(&container_box.props)
    } else {
        let mut cloned = (*container_box.props).clone();
        cloned.style = tree.style_of(container).cloned().map(Rc::new);
        Rc::new(cloned)
    };
    let areas = stub_props.grid_areas().cloned();
    let flex_or_grid = stub_props.display.is_flex_or_grid();
    let mut builder =
        Builder::for_subtree(snapshot, measurer, fonts, cache, container_node, stub_props);
    let mut children = Vec::new();
    builder.build_content(container_node, 0, areas.as_ref(), &mut children);
    if flex_or_grid {
        let boxes = &builder.boxes;
        children.sort_by_key(|child| boxes[*child].props.order);
    }
    builder.box_children[0] = children;
    if builder.quote_depth != 0 {
        return None;
    }
    let mut new_features = TreeFeatures::default();
    for b in &builder.boxes[1..] {
        if b.parent().is_none()
            || b.flat_parent().is_none()
            || b.props.top_layer
            || b.props.float
            || b.props.subgrid != [false; 2]
            || b.props.anchor().is_some()
            || b.props.multicol().is_some()
        {
            return None;
        }
        new_features.record_box(b, b.props.style.as_deref());
    }
    Some(PreparedSubtree {
        container,
        old_start,
        old_end,
        boxes: builder.boxes,
        box_children: builder.box_children,
        cell_placements: builder.cell_placements,
        ifcs: builder.ifcs,
        markers: builder.markers,
        unsupported: builder.unsupported,
        new_features,
    })
}

/// Installs a validated [`PreparedSubtree`] into `tree`, returning the count of relaid-out boxes.
pub(crate) fn install_subtree(
    tree: &mut BoxTree,
    measurer: &Arc<dyn TextMeasurer>,
    mut prepared: PreparedSubtree,
) -> usize {
    let container = prepared.container;
    let old_start = prepared.old_start;
    let old_end = prepared.old_end;
    let new_len = prepared.boxes.len() - 1;
    let old_len = old_end - old_start;
    let delta = new_len as isize - old_len as isize;

    // Isolated container bounds stay invariant, so external settled Taffy styles remain valid and
    // keep their layout cache hits without re-settling the whole page.
    free_old_subtree_taffy(tree, container, old_start, old_end);
    let (new_atoms, new_holders) = build_new_taffy_nodes(tree, measurer, &mut prepared);
    splice_box_tree(tree, prepared, delta, new_atoms, new_holders);
    let _ = tree.taffy.mark_dirty(tree.boxes[container].taffy);
    new_len + 1 + ancestor_depth(tree, container)
}

fn free_old_subtree_taffy(tree: &mut BoxTree, container: usize, old_start: usize, old_end: usize) {
    let container_taffy = tree.boxes[container].taffy;
    let _ = tree.taffy.set_children(container_taffy, &[]);
    let _ = tree.taffy.set_node_context(container_taffy, None);
    for idx in old_start..old_end {
        let node = &tree.boxes[idx];
        let taffy_id = node.taffy;
        let ghost = node.ghost();
        tree.taffy.free_node(taffy_id);
        if let Some(ghost_id) = ghost {
            tree.taffy.free_node(ghost_id);
        }
    }
    tree.taffy.compact_child_pool_if_needed();
}

fn build_new_taffy_nodes(
    tree: &mut BoxTree,
    _measurer: &Arc<dyn TextMeasurer>,
    prepared: &mut PreparedSubtree,
) -> (Vec<AtomRef>, Vec<usize>) {
    let container = prepared.container;
    let base_depth = ancestor_depth(tree, container);
    let container_taffy = tree.boxes[container].taffy;
    let mut style_pool = StylePool::default();
    let mut contents: HashMap<usize, Parts> =
        std::mem::take(&mut prepared.ifcs).into_iter().collect();
    let mut new_atoms = Vec::new();
    let mut new_holders = Vec::new();

    if let Some(mut parts) = contents.remove(&0) {
        for (slot, atom) in parts.atoms.iter_mut().enumerate() {
            let local_atom = atom.box_index;
            atom.box_index = container + local_atom;
            new_atoms.push(AtomRef {
                box_index: atom.box_index,
                holder: container,
                slot,
                depth: base_depth + local_depth(&prepared.boxes, local_atom),
            });
        }
        new_holders.push(container);
        let ifc = Ifc::of_box(parts, container, &tree.boxes[container].props);
        let _ = tree.taffy.set_node_context(container_taffy, Some(ifc));
    }

    for local in 1..prepared.boxes.len() {
        let global = container + local;
        let style = tree.taffy.materialize_style_rc_pooled(
            prepared.boxes[local].props.style_rc(),
            prepared.boxes[local].props.calcs(),
            &mut style_pool,
        );
        let taffy_node = match contents.remove(&local) {
            Some(mut parts) => {
                for (slot, atom) in parts.atoms.iter_mut().enumerate() {
                    let local_atom = atom.box_index;
                    atom.box_index = container + local_atom;
                    new_atoms.push(AtomRef {
                        box_index: atom.box_index,
                        holder: global,
                        slot,
                        depth: base_depth + local_depth(&prepared.boxes, local_atom),
                    });
                }
                new_holders.push(global);
                let ifc = Ifc::of_box(parts, global, &prepared.boxes[local].props);
                tree.taffy.new_leaf_with_context(style, ifc)
            }
            None => tree.taffy.new_leaf(style),
        };
        let taffy_node = taffy_node.expect("a taffy leaf is made from a style alone");
        if let Some(shape) = prepared.boxes[local].props.shape_outside() {
            tree.taffy.set_float_shape(taffy_node, Some(shape.clone()));
        }
        let natural = prepared.boxes[local].props.follow.natural();
        tree.taffy.set_natural(taffy_node, natural);
        prepared.boxes[local].taffy = taffy_node;
    }
    for (local, placement) in std::mem::take(&mut prepared.cell_placements) {
        if local > 0 {
            tree.taffy.set_cell(prepared.boxes[local].taffy, placement);
        }
    }
    join_new_taffy_children(tree, container_taffy, prepared, &mut style_pool);
    for b in &mut prepared.boxes[1..] {
        b.shed_style();
    }
    (new_atoms, new_holders)
}

fn join_new_taffy_children(
    tree: &mut BoxTree,
    container_taffy: taffy::NodeId,
    prepared: &mut PreparedSubtree,
    style_pool: &mut StylePool,
) {
    for node in &mut prepared.boxes[1..] {
        if node.follows_ghost != [false; 2] {
            let style = tree.taffy.materialize_style_rc_pooled(
                node.props.style_rc(),
                node.props.calcs(),
                style_pool,
            );
            node.set_ghost(tree.taffy.new_leaf(style).ok());
        }
    }
    let mut lists: Vec<Vec<taffy::NodeId>> = vec![Vec::new(); prepared.boxes.len()];
    for (local, children) in prepared.box_children.iter().enumerate() {
        for &child_local in children {
            let child = &prepared.boxes[child_local];
            if child.parent() == Some(local) && !child.atomic {
                lists[local].push(child.taffy);
            }
            if let Some(ghost) = child.ghost() {
                lists[local].push(ghost);
            }
        }
    }
    for node in &prepared.boxes[1..] {
        if let Some(parent) = node.parent()
            && node.flat_parent() != Some(parent)
        {
            lists[parent].push(node.taffy);
        }
    }
    let _ = tree.taffy.set_children(container_taffy, &lists[0]);
    for (local, list) in lists.into_iter().enumerate().skip(1) {
        if !list.is_empty() {
            let _ = tree.taffy.set_children(prepared.boxes[local].taffy, &list);
        }
    }
    for node in &prepared.boxes[1..] {
        if node.props.rendered_legend
            && let Some(fieldset) = node.parent()
        {
            let fieldset = match fieldset {
                0 => container_taffy,
                local => prepared.boxes[local].taffy,
            };
            tree.taffy.set_legend(fieldset, node.taffy);
        }
    }
}

fn splice_box_tree(
    tree: &mut BoxTree,
    mut prepared: PreparedSubtree,
    delta: isize,
    new_atoms: Vec<AtomRef>,
    new_holders: Vec<usize>,
) {
    let container = prepared.container;
    let old_start = prepared.old_start;
    let old_end = prepared.old_end;
    let new_len = prepared.boxes.len() - 1;

    // Update kept holders' `Ifc` indices before box indices shift.
    if delta != 0 {
        for &h in &tree.holders {
            if h == container || (old_start..old_end).contains(&h) {
                continue;
            }
            let taffy_id = tree.boxes[h].taffy;
            if let Some(ifc) = tree.taffy.get_node_context_mut(taffy_id) {
                ifc.box_index = remap_old(ifc.box_index as usize, old_end, delta) as u32;
                for atom in &mut ifc.atoms {
                    atom.box_index = remap_old(atom.box_index, old_end, delta);
                }
            }
        }
    }

    // Remove old subtree entries from `by_node` and `unsupported`, then build the compacted child pool.
    let mut old_unsupported = 0u32;
    for idx in old_start..old_end {
        let b = &tree.boxes[idx];
        old_unsupported += b.props.unsupported;
        if !b.anonymous {
            tree.by_node.remove(&b.node);
        }
    }
    let (next_pool, child_ranges) = rebuild_child_pool(
        tree,
        container,
        old_start,
        old_end,
        &prepared.box_children,
        delta,
    );

    // Shift parent pointers on kept boxes and convert new local parent pointers to global indices.
    if delta != 0 {
        for idx in (0..old_start).chain(old_end..tree.boxes.len()) {
            let b = &mut tree.boxes[idx];
            if let Some(p) = b.parent() {
                b.set_parent(Some(remap_old(p, old_end, delta)));
            }
            if let Some(fp) = b.flat_parent() {
                b.set_flat_parent(Some(remap_old(fp, old_end, delta)));
            }
        }
    }
    let mut new_boxes: Vec<BoxNode> = prepared.boxes.drain(1..).collect();
    for b in &mut new_boxes {
        if let Some(p) = b.parent() {
            b.set_parent(Some(container + p));
        }
        if let Some(fp) = b.flat_parent() {
            b.set_flat_parent(Some(container + fp));
        }
    }

    tree.boxes.splice(old_start..old_end, new_boxes);
    for (node, (start, len)) in tree.boxes.iter_mut().zip(child_ranges) {
        node.set_children_range(start, len);
    }
    tree.replace_child_pool(next_pool);

    update_tree_metadata(
        tree,
        (container, old_start, old_end, new_len, delta),
        (old_unsupported, prepared.unsupported, prepared.new_features),
        (new_atoms, new_holders, prepared.markers),
    );
}

fn rebuild_child_pool(
    tree: &BoxTree,
    container: usize,
    old_start: usize,
    old_end: usize,
    new_box_children: &[Vec<usize>],
    delta: isize,
) -> (Vec<u32>, Vec<(u32, u32)>) {
    let final_len = (tree.boxes.len() as isize + delta) as usize;
    let mut pool = Vec::with_capacity(final_len);
    let mut ranges = Vec::with_capacity(final_len);
    for idx in 0..old_start {
        let start = pool.len() as u32;
        if idx == container {
            pool.extend(new_box_children[0].iter().map(|&c| (container + c) as u32));
        } else {
            pool.extend(
                tree.children(idx)
                    .iter()
                    .map(|&c| remap_old(c as usize, old_end, delta) as u32),
            );
        }
        ranges.push((start, pool.len() as u32 - start));
    }
    for list in &new_box_children[1..] {
        let start = pool.len() as u32;
        pool.extend(list.iter().map(|&c| (container + c) as u32));
        ranges.push((start, pool.len() as u32 - start));
    }
    for idx in old_end..tree.boxes.len() {
        let start = pool.len() as u32;
        pool.extend(
            tree.children(idx)
                .iter()
                .map(|&c| remap_old(c as usize, old_end, delta) as u32),
        );
        ranges.push((start, pool.len() as u32 - start));
    }
    (pool, ranges)
}

fn update_tree_metadata(
    tree: &mut BoxTree,
    (container, old_start, old_end, new_len, delta): (usize, usize, usize, usize, isize),
    (old_unsupported, new_unsupported, new_features): (u32, u32, TreeFeatures),
    (new_atoms, new_holders, new_markers): (Vec<AtomRef>, Vec<usize>, Vec<(usize, Marker)>),
) {
    if delta != 0 {
        if let Some(html) = tree.html.as_mut() {
            *html = remap_old(*html, old_end, delta);
        }
        if let Some(body) = tree.body.as_mut() {
            *body = remap_old(*body, old_end, delta);
        }
        for idx in tree.by_node.values_mut() {
            *idx = remap_old(*idx as usize, old_end, delta) as u32;
        }
        for idx in &mut tree.top_layer {
            *idx = remap_old(*idx, old_end, delta);
        }
        for idx in &mut tree.float_bfc_nodes {
            *idx = remap_old(*idx, old_end, delta);
        }
        for idx in &mut tree.hoisted_parents {
            *idx = remap_old(*idx, old_end, delta);
        }
    }
    for idx in old_start..old_start + new_len {
        let b = &tree.boxes[idx];
        if !b.anonymous {
            tree.by_node.insert(b.node, idx as u32);
        }
    }
    tree.unsupported = tree.unsupported.saturating_sub(old_unsupported) + new_unsupported;
    tree.features.merge(new_features);

    remap_atoms(tree, container, old_start, old_end, delta, new_atoms);

    // Update `settled_boxes` for removed/remapped/new boxes and invalidate cached `RoomFit`.
    let mut next_settled = Vec::with_capacity(tree.settled_boxes.len());
    for idx in tree.settled_boxes.drain(..) {
        if (old_start..old_end).contains(&idx) {
            continue;
        }
        next_settled.push(remap_old(idx, old_end, delta));
    }
    for idx in old_start..old_start + new_len {
        if tree.boxes[idx].settled() {
            next_settled.push(idx);
        }
    }
    tree.settled_boxes = next_settled;
    tree.invalidate_room_fits();

    // Keep `holders` sorted in DFS preorder.
    let mut holders = Vec::with_capacity(tree.holders.len() + new_holders.len());
    let mut inserted = false;
    for h in tree.holders.drain(..) {
        if h == container || (old_start..old_end).contains(&h) {
            continue;
        }
        let mapped = remap_old(h, old_end, delta);
        if !inserted && mapped > container {
            holders.extend_from_slice(&new_holders);
            inserted = true;
        }
        holders.push(mapped);
    }
    if !inserted {
        holders.extend(new_holders);
    }
    tree.holders = holders;

    tree.inline[container] = None;
    tree.inline
        .splice(old_start..old_end, std::iter::repeat_n(None, new_len));
    remap_atom_at(&mut tree.atom_at, old_start, old_end, delta);
    remap_markers(
        &mut tree.markers,
        container,
        old_start,
        old_end,
        delta,
        new_markers,
    );
}

fn remap_atoms(
    tree: &mut BoxTree,
    container: usize,
    old_start: usize,
    old_end: usize,
    delta: isize,
    new_atoms: Vec<AtomRef>,
) {
    // Update `atoms` and `atom_sized` in lockstep, keeping deepest-first order (`Reverse(depth)`).
    type SizedAtom = (AtomRef, Option<(Option<f32>, Option<f32>)>);
    let mut pairs: Vec<SizedAtom> = Vec::with_capacity(tree.atoms.len() + new_atoms.len());
    for (mut atom, sized) in tree.atoms.drain(..).zip(tree.atom_sized.drain(..)) {
        if atom.holder == container || (old_start..old_end).contains(&atom.holder) {
            continue;
        }
        atom.box_index = remap_old(atom.box_index, old_end, delta);
        atom.holder = remap_old(atom.holder, old_end, delta);
        pairs.push((atom, sized));
    }
    pairs.extend(new_atoms.into_iter().map(|atom| (atom, None)));
    pairs.sort_by_key(|(atom, _)| std::cmp::Reverse(atom.depth));
    tree.atoms = pairs.iter().map(|(a, _)| AtomRef { ..*a }).collect();
    tree.atom_sized = pairs.into_iter().map(|(_, s)| s).collect();
}

fn remap_atom_at(
    atom_at: &mut verve_dom::fxhash::FxHashMap<u32, [f32; 2]>,
    old_start: usize,
    old_end: usize,
    delta: isize,
) {
    if atom_at.is_empty() {
        return;
    }
    let old = std::mem::take(atom_at);
    *atom_at = old
        .into_iter()
        .filter_map(|(idx, pos)| {
            let idx = idx as usize;
            (!(old_start..old_end).contains(&idx))
                .then(|| (remap_old(idx, old_end, delta) as u32, pos))
        })
        .collect();
}

fn remap_markers(
    markers: &mut HashMap<usize, Marker>,
    container: usize,
    old_start: usize,
    old_end: usize,
    delta: isize,
    new_markers: Vec<(usize, Marker)>,
) {
    let old_markers = std::mem::take(markers);
    let mut next_markers = HashMap::with_capacity(old_markers.len() + new_markers.len());
    for (idx, marker) in old_markers {
        if (old_start..old_end).contains(&idx) {
            continue;
        }
        next_markers.insert(remap_old(idx, old_end, delta), marker);
    }
    for (local, marker) in new_markers {
        if local > 0 {
            next_markers.insert(container + local, marker);
        }
    }
    *markers = next_markers;
}

#[inline]
fn remap_old(idx: usize, old_end: usize, delta: isize) -> usize {
    if idx >= old_end {
        (idx as isize + delta) as usize
    } else {
        idx
    }
}

fn ancestor_depth(tree: &BoxTree, mut idx: usize) -> usize {
    let mut depth = 0;
    while let Some(p) = tree.boxes[idx].parent() {
        depth += 1;
        idx = p;
    }
    depth
}

fn local_depth(boxes: &[BoxNode], mut idx: usize) -> usize {
    let mut depth = 0;
    while idx != 0 {
        depth += 1;
        let Some(p) = boxes[idx].parent() else {
            break;
        };
        idx = p;
    }
    depth
}
