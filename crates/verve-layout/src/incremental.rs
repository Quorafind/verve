//! Deciding how much of a layout a change of the document makes the engine do again.
//!
//! [`classify`] reads what changed (`Changes`), compares the style of each node it names before
//! and after, and answers the cheapest [`Step`] whose result is the one a layout from scratch
//! gives: nothing at all, a repaint with some boxes' looks replaced, or everything. It errs
//! towards everything: a change it does not recognise, or cannot place on a box, is a full
//! layout. `tests/incremental.rs` holds it to that by running both after random edits.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use taffy::CompactLength;
use verve_dom::css::PseudoElement;
use verve_dom::{Changes, Namespace, Node, NodeId, NodeKind, Snapshot};

use crate::atoms::has_percentages;
use crate::cache::LayoutCache;
use crate::fonts::FontRegistry;
use crate::impact::Impact;
use crate::inline::{Ifc, Parts};
use crate::measure::TextMeasurer;
use crate::props::{BoxProps, Display, Position};
use crate::tree::{BoxTree, Builder, read_props, root_font_size};

/// What one `LayoutEngine::update` did, for the trace and the tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateStats {
    /// Whether the list the engine hands out is not the one it had.
    pub changed: bool,
    /// How many boxes were laid out: all of them for a full layout, only the dirtied boxes for an
    /// incremental reread/patch, and none for a repaint or a scroll.
    pub relayout_nodes: usize,
    /// Whether this update rebuilt `BoxTree` from scratch (`Step::Full`).
    pub full: bool,
    /// How many chunks of the display list got a new revision.
    pub rebuilt_chunks: usize,
    /// How many chunks kept the revision they had.
    pub reused_chunks: usize,
    /// How many runs of text were shaped (asked of the measurer, which was not holding them).
    pub shaped_runs: usize,
    /// How many runs of text were found in the cache of shaped runs instead.
    pub cache_hits: usize,
    /// Whether the update may have moved a box, or changed a size, an extent or a line: whoever
    /// keeps the boxes' rects has to read them again. A repaint, a skip, a scroll that moved
    /// nothing and a text edit that [`UpdateStats::edited`] says were told leave it false.
    pub moved: bool,
    /// Whether the blocks that were read again were laid out in place: `moved` is false, and what
    /// changed in the tables of geometry is in [`crate::LayoutEngine::take_edits`].
    pub edited: bool,
}

/// What a change asks of the engine.
pub(crate) enum Step {
    /// Nothing that is on show moved: only the snapshot the engine keeps is replaced.
    Skip,
    /// The boxes stay where they are; these boxes (by index) look as their props say.
    Paint(Vec<(usize, Rc<BoxProps>)>),
    /// These blocks (by box index) hold inline content that changed, and nothing else did: they
    /// read it again and the tree around them is the one it was.
    Holders(Vec<usize>),
    /// Box-tree topology is unchanged: paint-only updates (`looks`), inline rereads (`holders`),
    /// and/or in-place Taffy style updates (`restyles`) can be applied without rebuilding
    /// `BoxTree`.
    Patch {
        looks: Vec<usize>,
        holders: Vec<usize>,
        restyles: Vec<usize>,
    },
    /// Mutations are strictly enclosed inside an isolated container box (by index): rebuild only
    /// that container's descendants and splice them into `BoxTree`.
    Subtree(usize),
    /// Everything is made again.
    Full,
}

/// Memoized `is_rendered` lookup over `old` and `new` snapshots so `classify` does not re-walk
/// ancestor chains for every changed or restyled node.
pub(crate) struct Shown<'a> {
    old: &'a Snapshot,
    new: &'a Snapshot,
    old_seen: HashMap<NodeId, bool>,
    new_seen: HashMap<NodeId, bool>,
}

impl<'a> Shown<'a> {
    pub(crate) fn new(old: &'a Snapshot, new: &'a Snapshot) -> Self {
        Self {
            old,
            new,
            old_seen: HashMap::new(),
            new_seen: HashMap::new(),
        }
    }

    fn is_rendered(snapshot: &Snapshot, seen: &mut HashMap<NodeId, bool>, node: NodeId) -> bool {
        if let Some(&known) = seen.get(&node) {
            return known;
        }
        let mut chain = Vec::new();
        let mut at = Some(node);
        let answer = loop {
            let Some(id) = at else {
                break snapshot.dom.is_connected(node);
            };
            if let Some(&known) = seen.get(&id) {
                break known;
            }
            if snapshot.styles.get(id, "display") == Some("none") {
                chain.push(id);
                break false;
            }
            chain.push(id);
            at = snapshot.dom.parent(id);
        };
        for id in chain {
            seen.insert(id, answer);
        }
        answer
    }

    pub(crate) fn is_shown(&mut self, node: NodeId) -> bool {
        Self::is_rendered(self.old, &mut self.old_seen, node)
            || Self::is_rendered(self.new, &mut self.new_seen, node)
    }
}

/// The cheapest [`Step`] from the layout of `old`, made into `tree`, to the document `new`, given
/// `changes`: what moved between the two snapshots.
pub(crate) fn classify(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    changes: &Changes,
    measurer: &dyn TextMeasurer,
) -> Step {
    if !same_inputs(old, new, changes, tree) {
        return Step::Full;
    }
    if let Some(step) = classify_fast((old, new), tree, changes, measurer) {
        return step;
    }
    crate::subtree::find_subtree_root((old, new), tree, changes).map_or(Step::Full, Step::Subtree)
}

fn classify_fast(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    changes: &Changes,
    measurer: &dyn TextMeasurer,
) -> Option<Step> {
    let mut shown = Shown::new(old, new);
    // Generated boxes that changed: the looks of outside markers and of boxes `::before` and
    // `::after` made, and the content of the blocks that hold the inline ones.
    let generated = generated_changes(old, new, tree, &mut shown)?;
    for &node in &changes.removed {
        if shown.is_shown(node) || reaches_a_drawing(old, new, node, &mut shown) {
            return None;
        }
    }
    // The blocks that hold inline content that changed: text that came, went or was written
    // again, an inline element whose children or look changed.
    let mut holders: BTreeSet<usize> = BTreeSet::new();
    // Outer `<svg>` roots whose inner SVG graphics changed attributes/children without affecting
    // HTML layout or any externally referenced `#id`.
    let mut svg_looks: Vec<usize> = Vec::new();
    // A changed node that is on show may be a new child, a new text, a new attribute. One whose
    // class or inline style changed only is in `changes.nodes` too, and its new look is in
    // `changes.restyled`. One that is not on show changes nothing that is, unless a drawing
    // copies from it.
    for &node in &changes.nodes {
        if !shown.is_shown(node) {
            if reaches_a_drawing(old, new, node, &mut shown) {
                return None;
            }
            continue;
        }
        if same_but_style(old, new, node) || is_comment(old, node) || is_comment(new, node) {
            continue;
        }
        if let Some(root) = svg_graphic_repaint_root((old, new), tree, node) {
            svg_looks.push(root);
            continue;
        }
        let anchors = content_anchors(old, new, node)?;
        for anchor in anchors {
            holders.insert(holder_of((old, new), tree, anchor)?);
        }
    }
    let bars = surface_changes(old, new, &mut |node| shown.is_shown(node))?;
    for &anchor in &generated.anchors {
        holders.insert(holder_of((old, new), tree, anchor)?);
    }
    let same_root_font = root_font_size(old).to_bits() == root_font_size(new).to_bits();
    if !same_root_font {
        return None;
    }
    let (mut looks, restyles) = classify_restyled(
        (old, new),
        tree,
        &changes.restyled,
        &mut shown,
        same_root_font,
        &mut holders,
    )?;
    looks.extend(svg_looks);
    looks.extend(generated.looks);
    // A media element whose built-in controls show another state (time, buffered, volume,
    // paused, muted) is painted again; its box stays where it is.
    for node in bars {
        looks.push(tree.box_of(node)?);
    }
    looks.sort_unstable();
    looks.dedup();
    if !holders.is_empty() || !restyles.is_empty() {
        // When `hoist_floats` reordered Taffy children for an earlier layout, only isolated
        // out-of-flow updates (`skip_float_dirty = true`) may patch in place without disturbing
        // external hoisted float containers; other changes fall through to `Step::Subtree` / `Full`.
        let hoisted = !tree.hoisted_parents.is_empty();
        if hoisted && !indices_in_isolated_oof(tree, &restyles, &holders) {
            return None;
        }
        if !hoisted && restyles.is_empty() && looks.is_empty() {
            return Some(Step::Holders(holders.into_iter().collect()));
        }
        looks.retain(|idx| !holders.contains(idx) && !restyles.contains(idx));
        return Some(Step::Patch {
            looks,
            holders: holders.into_iter().collect(),
            restyles: restyles.into_iter().collect(),
        });
    }
    if looks.is_empty() {
        return Some(Step::Skip);
    }
    patches(new, tree, &looks, measurer).map(Step::Paint)
}

/// Classifies `restyled` nodes into paint-only `looks`, inline `holders`, and topology-preserving
/// container `restyles`; returns `None` when a full layout is required.
fn classify_restyled(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    restyled: &[NodeId],
    shown: &mut Shown<'_>,
    same_root_font: bool,
    holders: &mut BTreeSet<usize>,
) -> Option<(Vec<usize>, BTreeSet<usize>)> {
    let mut looks = Vec::new();
    let mut restyles: BTreeSet<usize> = BTreeSet::new();
    for &node in restyled {
        let visible = shown.is_shown(node);
        if !visible {
            if !in_a_drawing(old, new, node) {
                continue;
            }
            if Impact::between(old.styles.style(node), new.styles.style(node)) == Impact::None {
                continue;
            }
            if has_reachable_svg_ancestor(old, node, &mut shown.old_seen)
                || has_reachable_svg_ancestor(new, node, &mut shown.new_seen)
            {
                return None;
            }
            continue;
        }
        let impact = Impact::between(old.styles.style(node), new.styles.style(node));
        if impact == Impact::None {
            continue;
        }
        // A text node has no look of its own: the element it is in has it, and that is changed
        // too if it is.
        if is_text(old, node) || is_text(new, node) {
            continue;
        }
        match (impact, tree.box_of(node)) {
            (Impact::None, _) => {}
            (Impact::Composite | Impact::Paint, Some(index)) => looks.push(index),
            (Impact::Layout, Some(index)) => {
                if let Some(holder) = holder_of((old, new), tree, node) {
                    holders.insert(holder);
                } else if same_root_font && restyle_candidate(tree, index) {
                    restyles.insert(index);
                } else {
                    return None;
                }
            }
            // A node with no box of its own: either an SVG child graphic whose outer `<svg>`
            // drawing needs a repaint (its box layout size is unchanged), or an inline element
            // whose looks live in the lines of the block that holds it.
            (_, None) => {
                if in_a_drawing(old, new, node)
                    && let Some(root) = drawing_root_of((old, new), tree, node)
                {
                    looks.push(root);
                } else {
                    holders.insert(holder_of((old, new), tree, node)?);
                }
            }
        }
    }
    Some((looks, restyles))
}

/// A comment is in the tree and never drawn: a change to one, or to where it is, changes the
/// children of its parent, which is in the changes itself.
pub(crate) fn is_comment(snapshot: &Snapshot, id: NodeId) -> bool {
    snapshot
        .dom
        .get(id)
        .is_some_and(|node| matches!(node.kind, NodeKind::Comment(_)))
}

fn is_text(snapshot: &Snapshot, id: NodeId) -> bool {
    snapshot.dom.get(id).is_some_and(Node::is_text)
}

/// Whether two nodes are texts, or elements of one tag.
fn same_kind(a: &Node, b: &Node) -> bool {
    (a.is_text() && b.is_text()) || (a.is_element() && b.is_element() && a.tag() == b.tag())
}

/// The elements whose inline content a change of the node `id` is a change of: the element a
/// text is in, an element whose children changed (and the ones it was moved from and to), and
/// the parent of an element that came or went. `None` when it is a change of something else: a
/// node of another kind, an element whose attributes or state changed.
fn content_anchors(old: &Snapshot, new: &Snapshot, id: NodeId) -> Option<Vec<NodeId>> {
    let (before, after) = (old.dom.get(id), new.dom.get(id));
    let mut anchors = Vec::new();
    for found in [before, after].into_iter().flatten() {
        // A node taken out of the document keeps its place in the snapshot it was taken out of
        // only: the parent it had is the block that lost it.
        if found.is_text() {
            anchors.extend(found.parent());
        } else if found.is_element() {
            // An element that stayed is the block (or in one) whose content changed; one that
            // came or went changed its parent's, which is in the changes itself.
            if before.is_some() && after.is_some() {
                anchors.push(id);
            } else {
                anchors.extend(found.parent());
            }
        } else {
            return None;
        }
    }
    if let (Some(before), Some(after)) = (before, after)
        && !(same_kind(before, after) && same_but_children(old, new, id))
    {
        return None;
    }
    anchors.sort_unstable();
    anchors.dedup();
    Some(anchors)
}

/// Whether the element or text `id` is what it was but for its children (and its text).
pub(crate) fn same_but_children(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let (Some(before), Some(after)) = (old.dom.get(id), new.dom.get(id)) else {
        return false;
    };
    before.namespace == after.namespace
        && same_plain_attrs(before, after)
        && same_control_state(before, after)
        && old.dom.chosen_files(id) == new.dom.chosen_files(id)
}

/// Whether the node is an ordinary one for the flat tree: its flat children are its children (it
/// is no shadow host and no slot).
pub(crate) fn ordinary(snapshot: &Snapshot, id: NodeId) -> bool {
    snapshot
        .dom
        .get(id)
        .is_none_or(|node| !node.is_element() || snapshot.dom.flat_children(id) == node.children())
}

/// The box that holds the inline content `id` is part of: `id`'s own box, or that of the nearest
/// element above it that has one. `None` unless that box is a plain holder (see
/// [`holder_candidate`]), none of its ancestors is an atomic inline (the line it is in takes the
/// atom's size from the last time the atom was sized, and a reread does not size it again), and
/// no ancestor lets a form control size itself by its content.
fn holder_of((old, new): (&Snapshot, &Snapshot), tree: &BoxTree, id: NodeId) -> Option<usize> {
    let mut at = id;
    let index = loop {
        if !ordinary(old, at) || !ordinary(new, at) {
            return None;
        }
        if let Some(index) = tree.box_of(at) {
            break index;
        }
        at = new.dom.parent(at).or_else(|| old.dom.parent(at))?;
    };
    if !holder_candidate(tree, index) {
        return None;
    }
    // A `<select>` is as wide as its widest option, which is a text in the page.
    let mut up = Some(tree.boxes[index].node);
    while let Some(node) = up {
        let found = new.dom.get(node).or_else(|| old.dom.get(node))?;
        if matches!(
            found.tag(),
            Some("select" | "option" | "optgroup" | "datalist")
        ) {
            return None;
        }
        up = found.parent();
    }
    Some(index)
}

/// Whether an atomic inline is the box `index` or one of its ancestors.
pub(crate) fn inside_an_atom(tree: &BoxTree, index: usize) -> bool {
    let mut at = Some(index);
    while let Some(up) = at {
        if tree.boxes[up].atomic {
            return true;
        }
        at = tree.boxes[up].parent();
    }
    false
}

/// Whether the box is a block (or atomic inline-block) that lays its own lines out and holds
/// nothing but them and the atomic inlines in them: not an anonymous box, no non-atomic box inside,
/// not a control.
fn holder_candidate(tree: &BoxTree, index: usize) -> bool {
    let node = &tree.boxes[index];
    !node.anonymous
        && tree
            .children(index)
            .iter()
            .all(|&child| tree.boxes[child as usize].atomic)
        && !node.props.draws_itself
        && tree.taffy.get_node_context(node.taffy).is_some()
}

/// A block's content as read again.
pub(crate) struct Reread {
    pub index: usize,
    pub parts: Parts,
    pub props: Rc<BoxProps>,
}

/// Whether `index` is a non-table, non-root, non-atomic container box whose Taffy style can be
/// updated in place without rebuilding `BoxTree`.
fn restyle_candidate(tree: &BoxTree, index: usize) -> bool {
    let node = &tree.boxes[index];
    if node.anonymous
        || node.atomic
        || node.pseudo_of().is_some()
        || node.ghost().is_some()
        || node.follows_ghost != [false; 2]
        || Some(index) == tree.html
        || Some(index) == tree.body
        || node.props.draws_itself
        || node.props.display == Display::ListItem
        || tree.taffy.get_node_context(node.taffy).is_some()
        || tree.markers.contains_key(&index)
        || tree
            .children(index)
            .iter()
            .any(|&child| tree.boxes[child as usize].anonymous)
        || inside_an_atom(tree, index)
    {
        return false;
    }
    let is_table = |d: Display| {
        matches!(
            d,
            Display::Table
                | Display::TableHeaderGroup
                | Display::TableRowGroup
                | Display::TableFooterGroup
                | Display::TableRow
                | Display::TableCell
                | Display::TableCaption
                | Display::TableColumn
        )
    };
    if is_table(node.props.display) {
        return false;
    }
    if node
        .flat_parent()
        .is_some_and(|p| is_table(tree.boxes[p].props.display))
    {
        return false;
    }
    true
}

/// Whether `old` and `new` keep the same auto-inset axes (which controls ghost placement for
/// `position: absolute` / `fixed` boxes).
fn same_auto_inset_axes(old: &taffy::Style, new: &taffy::Style) -> bool {
    let axes = |s: &taffy::Style| {
        [
            s.inset.left.is_auto() && s.inset.right.is_auto(),
            s.inset.top.is_auto() && s.inset.bottom.is_auto(),
        ]
    };
    axes(old) == axes(new)
}

/// Reads updated [`BoxProps`] for each box in `restyles`, verifying topology and inset invariants.
pub(crate) fn prepare_restyles(
    snapshot: &Snapshot,
    tree: &BoxTree,
    measurer: &dyn TextMeasurer,
    restyles: &[usize],
) -> Option<Vec<(usize, Rc<BoxProps>)>> {
    let root = root_font_size(snapshot);
    let mut out = Vec::with_capacity(restyles.len());
    for &index in restyles {
        let node = &tree.boxes[index];
        let container = node.flat_parent().map(|parent| &tree.boxes[parent].props);
        let areas = container.and_then(|props| props.grid_areas());
        let flex = container.is_some_and(|props| props.display.is_flex_or_grid());
        let in_grid = container
            .is_some_and(|props| matches!(props.display, Display::Grid | Display::InlineGrid));
        let props = read_props(snapshot, measurer, root, node.node, (areas, flex, in_grid));
        if !node.props.same_structure(&props) {
            return None;
        }
        if matches!(node.props.position, Position::Absolute | Position::Fixed) {
            let old_style = tree.style_of(index)?;
            let new_style = props.style.as_deref()?;
            if !same_auto_inset_axes(old_style, new_style) {
                return None;
            }
        }
        out.push((index, Rc::new(props)));
    }
    Some(out)
}

/// Prepared in-place patch batch for [`Step::Patch`].
pub(crate) struct PreparedPatch {
    pub looks: Vec<(usize, Rc<BoxProps>)>,
    pub restyles: Vec<(usize, Rc<BoxProps>)>,
    pub rereads: Vec<Reread>,
}

/// Validates and reads all box/inline updates for a [`Step::Patch`]; returns `None` to fall back
/// to a full layout when any structural invariant does not hold.
pub(crate) fn prepare_patch(
    snapshot: &Snapshot,
    tree: &BoxTree,
    measurer: &Arc<dyn TextMeasurer>,
    fonts: &FontRegistry,
    cache: &mut LayoutCache,
    (looks, holders, restyles): (&[usize], &[usize], &[usize]),
) -> Option<PreparedPatch> {
    let looks = if looks.is_empty() {
        Vec::new()
    } else {
        patches(snapshot, tree, looks, &**measurer)?
    };
    let restyles = if restyles.is_empty() {
        Vec::new()
    } else {
        prepare_restyles(snapshot, tree, &**measurer, restyles)?
    };
    let rereads = if holders.is_empty() {
        Vec::new()
    } else {
        reread_inner(snapshot, tree, measurer, fonts, cache, holders, true)?
    };
    if !tree.hoisted_parents.is_empty() && isolated_oof_ranges(tree, &restyles, &rereads).is_none()
    {
        return None;
    }
    Some(PreparedPatch {
        looks,
        restyles,
        rereads,
    })
}

/// Applies a validated [`PreparedPatch`] in place on `tree`, returning `(look_indices,
/// dirty_count, isolated_oof)`. When `isolated_oof` is true, every relaid-out box lives inside an
/// out-of-flow (`position: absolute | fixed`) ancestor that contains no floats, so external
/// settled styles and unrelated `float_bfc_nodes` stay intact.
pub(crate) fn install_patch(
    tree: &mut BoxTree,
    measurer: &Arc<dyn TextMeasurer>,
    patch: PreparedPatch,
) -> (Vec<usize>, usize, bool) {
    let look_indices: Vec<usize> = patch.looks.iter().map(|(index, _)| *index).collect();
    for (index, props) in patch.looks {
        tree.boxes[index].props = props;
        tree.boxes[index].shed_style();
        tree.record_node_features(index);
    }
    let oof_ranges = isolated_oof_ranges(tree, &patch.restyles, &patch.rereads);
    let isolated_oof = oof_ranges.is_some();
    if let Some(ranges) = &oof_ranges {
        restore_settled_styles_in_ranges(tree, ranges);
    } else {
        restore_settled_styles(tree);
    }
    let mut dirty: HashSet<usize> = HashSet::new();
    for (index, props) in patch.restyles {
        let taffy = tree.boxes[index].taffy;
        if let Some(new_style) = props.style.as_ref() {
            let materialized = tree.taffy.materialize_style_rc(new_style, props.calcs());
            if tree
                .taffy
                .style(taffy)
                .is_ok_and(|current| *current != *materialized)
            {
                let _ = tree.taffy.set_style_rc(taffy, materialized);
            }
        }
        tree.boxes[index].props = props;
        tree.boxes[index].shed_style();
        tree.record_node_features(index);
        mark_dirty_ancestors(tree, index, &mut dirty);
    }
    for Reread {
        index,
        parts,
        props,
    } in patch.rereads
    {
        let taffy = tree.boxes[index].taffy;
        if let Some(new_style) = props.style.as_ref() {
            let materialized = tree.taffy.materialize_style_rc(new_style, props.calcs());
            if tree
                .taffy
                .style(taffy)
                .is_ok_and(|current| *current != *materialized)
            {
                let _ = tree.taffy.set_style_rc(taffy, materialized);
            }
        }
        install_one_reread(tree, measurer, index, parts, props, &mut dirty);
    }
    (look_indices, dirty.len(), isolated_oof)
}

/// Whether every box index in `restyles` and `holders` currently lies inside an isolated
/// out-of-flow (`position: absolute | fixed`) ancestor that contains no float BFC or hoisted float
/// container.
fn indices_in_isolated_oof(
    tree: &BoxTree,
    restyles: &BTreeSet<usize>,
    holders: &BTreeSet<usize>,
) -> bool {
    restyles.iter().chain(holders.iter()).all(|&idx| {
        enclosing_oof_root(tree, idx, None)
            .and_then(|root| oof_subtree_span(tree, root))
            .is_some()
    })
}

/// Returns the DFS box index ranges of enclosing out-of-flow (`position: absolute | fixed`) roots
/// if every box in `restyles` and `rereads` lies inside an out-of-flow ancestor that contains no
/// float BFC nodes (so changes inside cannot affect any external in-flow layout or float BFC).
fn isolated_oof_ranges(
    tree: &BoxTree,
    restyles: &[(usize, Rc<BoxProps>)],
    rereads: &[Reread],
) -> Option<Vec<(usize, usize)>> {
    if restyles.is_empty() && rereads.is_empty() {
        return None;
    }
    let mut ranges = Vec::new();
    for (idx, props) in restyles {
        let root = enclosing_oof_root(tree, *idx, Some(props))?;
        let range = oof_subtree_span(tree, root)?;
        ranges.push(range);
    }
    for read in rereads {
        let root = enclosing_oof_root(tree, read.index, Some(&read.props))?;
        let range = oof_subtree_span(tree, root)?;
        ranges.push(range);
    }
    Some(ranges)
}

fn enclosing_oof_root(
    tree: &BoxTree,
    index: usize,
    next_props: Option<&BoxProps>,
) -> Option<usize> {
    let mut at = Some(index);
    while let Some(cur) = at {
        let node = &tree.boxes[cur];
        let is_oof = if cur == index {
            node.props.position.is_out_of_flow()
                && next_props.is_none_or(|p| p.position.is_out_of_flow())
        } else {
            node.props.position.is_out_of_flow()
        };
        if is_oof {
            return Some(cur);
        }
        at = node.parent();
    }
    None
}

fn oof_subtree_span(tree: &BoxTree, root: usize) -> Option<(usize, usize)> {
    let mut end = root + 1;
    while end < tree.boxes.len() {
        let Some(fp) = tree.boxes[end].flat_parent() else {
            break;
        };
        if fp < root || fp >= end {
            break;
        }
        end += 1;
    }
    if tree
        .float_bfc_nodes
        .iter()
        .chain(tree.hoisted_parents.iter())
        .any(|&idx| idx >= root && idx < end)
    {
        return None;
    }
    Some((root, end))
}

fn restore_settled_styles_in_ranges(tree: &mut BoxTree, ranges: &[(usize, usize)]) {
    for &(start, end) in ranges {
        for node in &tree.boxes[start..end] {
            let Some(original) = node.props.style.as_ref().filter(|_| node.settled()) else {
                continue;
            };
            let materialized = tree
                .taffy
                .materialize_style_rc(original, node.props.calcs());
            if tree
                .taffy
                .style(node.taffy)
                .is_ok_and(|style| *style != *materialized)
            {
                let _ = tree.taffy.set_style_rc(node.taffy, materialized);
            }
        }
    }
}

pub(crate) fn restore_settled_styles(tree: &mut BoxTree) {
    for node in &tree.boxes {
        let Some(original) = node.props.style.as_ref().filter(|_| node.settled()) else {
            continue;
        };
        let materialized = tree
            .taffy
            .materialize_style_rc(original, node.props.calcs());
        if tree
            .taffy
            .style(node.taffy)
            .is_ok_and(|style| *style != *materialized)
        {
            let _ = tree.taffy.set_style_rc(node.taffy, materialized);
        }
    }
}

fn mark_dirty_ancestors(tree: &BoxTree, index: usize, dirty: &mut HashSet<usize>) {
    let mut at = Some(index);
    while let Some(up) = at {
        if !dirty.insert(up) {
            break;
        }
        at = tree.boxes[up].parent();
    }
}

fn install_one_reread(
    tree: &mut BoxTree,
    measurer: &Arc<dyn TextMeasurer>,
    index: usize,
    parts: Parts,
    props: Rc<BoxProps>,
    dirty: &mut HashSet<usize>,
) {
    let mut ifc = Ifc::new(measurer.clone(), parts);
    ifc.box_index = index;
    ifc.intrinsic = props.intrinsic;
    let taffy = tree.boxes[index].taffy;
    if let Some(old) = tree.taffy.get_node_context(taffy)
        && old.atoms.len() == ifc.atoms.len()
    {
        for (atom, was) in ifc.atoms.iter_mut().zip(&old.atoms) {
            (atom.size, atom.baseline, atom.avail) = (was.size, was.baseline, was.avail);
            (atom.max_width, atom.min_width) = (was.max_width, was.min_width);
        }
    }
    tree.boxes[index].props = props;
    tree.boxes[index].shed_style();
    tree.record_node_features(index);
    let _ = tree.taffy.set_node_context(taffy, Some(ifc));
    // If this holder is an atomic inline (e.g. `inline-block`) or lives inside one, invalidate the
    // enclosing atom's cached size so `size_atoms` remeasures it and dirties its outer line holder.
    let mut at = Some(index);
    while let Some(up) = at {
        if tree.boxes[up].atomic {
            let _ = tree.taffy.mark_dirty(tree.boxes[up].taffy);
            if let Some(pos) = tree.atoms.iter().position(|a| a.box_index == up) {
                tree.atom_sized[pos] = None;
            }
            break;
        }
        at = tree.boxes[up].parent();
    }
    mark_dirty_ancestors(tree, index, dirty);
}

/// Reads the inline content of each block of `holders` again from `snapshot`. `None` when any of
/// them is not what a reread can stand for: its box changed in more than its looks, or it no
/// longer holds only inline content.
pub(crate) fn reread(
    snapshot: &Snapshot,
    tree: &BoxTree,
    measurer: &Arc<dyn TextMeasurer>,
    fonts: &FontRegistry,
    cache: &mut LayoutCache,
    holders: &[usize],
) -> Option<Vec<Reread>> {
    reread_inner(snapshot, tree, measurer, fonts, cache, holders, false)
}

fn reread_props_compatible(
    tree: &BoxTree,
    index: usize,
    props: &BoxProps,
    allow_restyle: bool,
) -> bool {
    let node = &tree.boxes[index];
    if !allow_restyle {
        return node.props.same_but_looks(
            props,
            tree.style_of(index),
            !subtree_has_fixed(tree, index),
        );
    }
    if !node.props.same_structure(props)
        || node.ghost().is_some()
        || node.follows_ghost != [false; 2]
        || Some(index) == tree.html
        || Some(index) == tree.body
        || matches!(
            node.props.display,
            Display::Table
                | Display::TableHeaderGroup
                | Display::TableRowGroup
                | Display::TableFooterGroup
                | Display::TableRow
                | Display::TableCell
                | Display::TableCaption
                | Display::TableColumn
        )
    {
        return false;
    }
    if matches!(node.props.position, Position::Absolute | Position::Fixed) {
        let Some(old_style) = tree.style_of(index) else {
            return false;
        };
        let Some(new_style) = props.style.as_deref() else {
            return false;
        };
        if !same_auto_inset_axes(old_style, new_style) {
            return false;
        }
    }
    true
}

fn reread_inner(
    snapshot: &Snapshot,
    tree: &BoxTree,
    measurer: &Arc<dyn TextMeasurer>,
    fonts: &FontRegistry,
    cache: &mut LayoutCache,
    holders: &[usize],
    allow_restyle: bool,
) -> Option<Vec<Reread>> {
    let root = root_font_size(snapshot);
    let mut builder = Builder::scratch(snapshot, measurer, fonts, cache);
    let mut out = Vec::with_capacity(holders.len());
    for &index in holders {
        let node = &tree.boxes[index];
        let container = node.flat_parent().map(|parent| &tree.boxes[parent].props);
        let areas = container.and_then(|props| props.grid_areas());
        let flex = container.is_some_and(|props| props.display.is_flex_or_grid());
        let in_grid = container
            .is_some_and(|props| matches!(props.display, Display::Grid | Display::InlineGrid));
        let props = read_props(
            snapshot,
            &**measurer,
            root,
            node.node,
            (areas, flex, in_grid),
        );
        if !reread_props_compatible(tree, index, &props, allow_restyle) {
            return None;
        }
        // An atom with a percentage width, in a block that is only as wide as its content, settles
        // in rounds from the width it had, and a layout from nothing may end at another.
        let percent = |&child: &u32| {
            let style = tree.taffy.style(tree.boxes[child as usize].taffy);
            style.is_ok_and(has_percentages)
        };
        if tree.children(index).iter().any(percent) && shrinks(tree, index, &props, flex) {
            return None;
        }
        if node.atomic
            && tree.taffy.style(node.taffy).is_ok_and(has_percentages)
            && let Some(parent) = node.parent()
        {
            let p_flex = tree.boxes[parent]
                .flat_parent()
                .is_some_and(|gp| tree.boxes[gp].props.display.is_flex_or_grid());
            if shrinks(tree, parent, &tree.boxes[parent].props, p_flex) {
                return None;
            }
        }
        let atoms: Vec<_> = tree
            .children(index)
            .iter()
            .map(|&child| {
                let child = child as usize;
                (tree.boxes[child].node, child)
            })
            .collect();
        let parts = builder.reread_inline(node.node, &props, &atoms)?;
        out.push(Reread {
            index,
            parts,
            props: Rc::new(props),
        });
    }
    Some(out)
}

/// Whether the block `index`, read as `props` (`flex`: in a flex or grid container), is only as
/// wide as its content: it or a box it takes its width from is a flex or grid item, a float, out
/// of the flow, a cell, or no block. A block stretches to the box above it until a width of its own.
fn shrinks(tree: &BoxTree, index: usize, props: &BoxProps, flex: bool) -> bool {
    let (mut at, mut props, mut flex) = (index, props, flex);
    loop {
        let block = matches!(
            props.display,
            Display::Block | Display::FlowRoot | Display::ListItem | Display::Flex | Display::Grid
        );
        let out = matches!(props.position, Position::Absolute | Position::Fixed);
        if flex || !block || out || props.float {
            return true;
        }
        let own = if at == index {
            props.style.as_deref()
        } else {
            tree.style_of(at)
        };
        if own.is_some_and(|style| style.size.width.into_raw().tag() == CompactLength::LENGTH_TAG) {
            return false;
        }
        let Some(parent) = tree.boxes[at].flat_parent() else {
            return false;
        };
        at = parent;
        props = &tree.boxes[at].props;
        flex = tree.boxes[at]
            .flat_parent()
            .is_some_and(|up| tree.boxes[up].props.display.is_flex_or_grid());
    }
}

/// Puts the content in place: each block gets its new lines' content and the taffy nodes above
/// it are dirty. The styles `settle` made are taken back to what the boxes' props say first, so
/// that the layout from here is the one from scratch would be. Answers how many boxes are laid
/// out again: the blocks and what they are in.
pub(crate) fn install(
    tree: &mut BoxTree,
    measurer: &Arc<dyn TextMeasurer>,
    rereads: Vec<Reread>,
) -> usize {
    restore_settled_styles(tree);
    let mut dirty: HashSet<usize> = HashSet::new();
    for Reread {
        index,
        parts,
        props,
    } in rereads
    {
        install_one_reread(tree, measurer, index, parts, props, &mut dirty);
    }
    dirty.len()
}

/// Whether the node is what it was but for its classes and inline style, which reach layout and
/// painting only as the computed style they make.
pub(crate) fn same_but_style(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let (Some(before), Some(after)) = (old.dom.get(id), new.dom.get(id)) else {
        return false;
    };
    before.kind == after.kind
        && before.namespace == after.namespace
        && before.children() == after.children()
        && same_plain_attrs(before, after)
        && same_control_state(before, after)
        && old.dom.flat_children(id) == new.dom.flat_children(id)
        && old.dom.chosen_files(id) == new.dom.chosen_files(id)
}

fn same_control_state(before: &Node, after: &Node) -> bool {
    if before.control().is_none() && after.control().is_none() {
        return true;
    }
    before.draft() == after.draft()
        && before.dirty_value() == after.dirty_value()
        && before.checked() == after.checked()
        && before.dirty_checked() == after.dirty_checked()
        && before.indeterminate() == after.indeterminate()
        && before.selected() == after.selected()
}

fn same_plain_attrs(before: &Node, after: &Node) -> bool {
    if let (Some(a), Some(b)) = (before.element_data(), after.element_data())
        && Arc::ptr_eq(a, b)
    {
        return true;
    }
    plain_attrs(before.attrs()).eq(plain_attrs(after.attrs()))
}

/// The attributes that layout or painting reads directly outside CSS selector matching.
/// `class`, `style`, `data-*`, `aria-*`, and non-visual metadata attributes only reach layout via
/// computed styles (`changes.restyled`) and must not force a full relayout on their own.
fn plain_attrs(attrs: &[(Arc<str>, Box<str>)]) -> impl Iterator<Item = &(Arc<str>, Box<str>)> {
    attrs.iter().filter(|(name, _)| {
        let name = name.as_ref();
        !name.starts_with("data-")
            && !name.starts_with("aria-")
            && !matches!(
                name,
                "class"
                    | "style"
                    | "role"
                    | "title"
                    | "tabindex"
                    | "draggable"
                    | "spellcheck"
                    | "rel"
                    | "target"
                    | "loading"
                    | "decoding"
                    | "fetchpriority"
            )
    })
}

/// When `id` is an inner SVG graphic node (not an outer `<svg>` box itself) whose attributes or
/// un-identified children changed without affecting any `#id` target that another `<svg>` could
/// reference via `<use>`/`url(#...)`, returns the enclosing `<svg>` root box index so only that
/// drawing repaints with zero layout work.
fn svg_graphic_repaint_root(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    id: NodeId,
) -> Option<usize> {
    if !in_a_drawing(old, new, id) || tree.box_of(id).is_some() {
        return None;
    }
    let root = drawing_root_of((old, new), tree, id)?;
    let (before, after) = (old.dom.get(id), new.dom.get(id));
    if before.and_then(|n| n.attr("id")).is_some() || after.and_then(|n| n.attr("id")).is_some() {
        return None;
    }
    let children_changed = match (before, after) {
        (Some(b), Some(a)) => b.children() != a.children(),
        _ => true,
    };
    if children_changed && (holds_identified_svg(old, id) || holds_identified_svg(new, id)) {
        return None;
    }
    Some(root)
}

/// Whether a node of an SVG namespace is `id` in either document.
fn in_a_drawing(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    [old, new].iter().any(|snapshot| {
        snapshot
            .dom
            .get(id)
            .is_some_and(|node| node.namespace == Namespace::Svg)
    })
}

/// The box index of the outermost `<svg>` drawing containing SVG child `id`, if both snapshots
/// keep `id` inside that same root box.
fn drawing_root_of(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    id: NodeId,
) -> Option<usize> {
    let mut at = new.dom.parent(id).or_else(|| old.dom.parent(id));
    while let Some(cur) = at {
        if let Some(index) = tree.box_of(cur) {
            return (crate::svg::is_root(old, cur) && crate::svg::is_root(new, cur))
                .then_some(index);
        }
        let parent = new.dom.parent(cur).or_else(|| old.dom.parent(cur));
        if !in_a_drawing(old, new, cur) {
            return None;
        }
        at = parent;
    }
    None
}

/// Whether `id` or any of its SVG ancestors either carries an `id` attribute (so an external
/// `<use>` / `url(#...)` can reference it via `svg::find_id`) or is itself rendered (so it lives
/// inside a visible `<svg>`).
fn has_reachable_svg_ancestor(
    snapshot: &Snapshot,
    id: NodeId,
    seen: &mut HashMap<NodeId, bool>,
) -> bool {
    let mut at = Some(id);
    while let Some(cur) = at {
        let Some(node) = snapshot.dom.get(cur) else {
            break;
        };
        if node.namespace == Namespace::Svg
            && (node.attr("id").is_some() || Shown::is_rendered(snapshot, seen, cur))
        {
            return true;
        }
        at = node.parent();
    }
    false
}

/// Whether a change to the node `id`, which is not on show, can still change what is. A drawing
/// copies what its `<use>`, gradients and patterns point at from anywhere in the document (an
/// icon sprite in a hidden `<svg>`), by the first element with that `id`; so a node inside an
/// identified or visible SVG ancestor, an `id` that came or went, or a subtree carrying an
/// identified SVG element put in or taken out, can reach visible drawings. Plain un-identified
/// `<svg>` icons inside `display: none` subtrees cannot be referenced externally.
pub(crate) fn reaches_a_drawing(
    old: &Snapshot,
    new: &Snapshot,
    id: NodeId,
    shown: &mut Shown<'_>,
) -> bool {
    if has_reachable_svg_ancestor(old, id, &mut shown.old_seen)
        || has_reachable_svg_ancestor(new, id, &mut shown.new_seen)
    {
        return true;
    }
    let (Some(before), Some(after)) = (old.dom.get(id), new.dom.get(id)) else {
        // It is not in one of the two: it came or went with its subtree.
        return [(old, id), (new, id)]
            .iter()
            .any(|(snapshot, id)| holds_identified_svg(snapshot, *id));
    };
    if before.attr("id") != after.attr("id") {
        return true;
    }
    let came = after
        .children()
        .iter()
        .filter(|child| !before.children().contains(child));
    let went = before
        .children()
        .iter()
        .filter(|child| !after.children().contains(child));
    came.into_iter()
        .any(|child| holds_identified_svg(new, *child))
        || went
            .into_iter()
            .any(|child| holds_identified_svg(old, *child))
}

/// Whether `id` or anything below it is an SVG element with an `id` attribute.
fn holds_identified_svg(snapshot: &Snapshot, id: NodeId) -> bool {
    let mut stack = vec![id];
    while let Some(node) = stack.pop() {
        let Some(found) = snapshot.dom.get(node) else {
            continue;
        };
        if found.namespace == Namespace::Svg && found.attr("id").is_some() {
            return true;
        }
        stack.extend(found.children().iter().copied());
    }
    false
}

/// Whether moving the keyboard focus between the two snapshots changes nothing but styles: only a
/// control draws that it has the focus (a caret, a ring the platform draws), and a node with no
/// box or a box that draws nothing of its own does not.
fn same_focus(old: &Snapshot, new: &Snapshot, tree: &BoxTree) -> bool {
    old.dom.focused == new.dom.focused
        || [old.dom.focused, new.dom.focused]
            .into_iter()
            .flatten()
            .all(|node| {
                old.dom.editing_host(node).is_none()
                    && new.dom.editing_host(node).is_none()
                    && tree
                        .box_of(node)
                        .is_none_or(|index| !tree.boxes[index].props.draws_itself)
            })
}

/// Whether what the snapshots hold besides styles and nodes is what it was: the engine reads
/// each of these while laying out or painting, and none of them is in `changes` by node. The
/// maps are small and hold `Arc`s, so they are compared by what they hold, not by how many.
pub(crate) fn same_inputs(
    old: &Snapshot,
    new: &Snapshot,
    _changes: &Changes,
    tree: &BoxTree,
) -> bool {
    same_focus(old, new, tree)
        && old.dom.top_layer() == new.dom.top_layer()
        && ((old.scroll_animations.is_empty() && new.scroll_animations.is_empty())
            || Arc::ptr_eq(&old.scroll_animations, &new.scroll_animations))
        && old.base_url == new.base_url
        && old.images.len() == new.images.len()
        && old.images.iter().all(|(url, before)| {
            new.images.get(url).is_some_and(|after| {
                Arc::ptr_eq(&before.bytes, &after.bytes)
                    && before.mime == after.mime
                    && before.natural == after.natural
            })
        })
        && old.image_sources == new.image_sources
}

/// What the generated boxes that changed ask for.
#[derive(Default)]
struct Generated {
    /// The boxes (of items with an outside `::marker`, and of `::before` and `::after`) that look
    /// different and are the same otherwise.
    looks: Vec<usize>,
    /// The elements whose inline content has an inline `::before` or `::after` that changed
    /// (one that has no box of its own, or a box that changed what it takes): the block that
    /// holds them reads its content again.
    anchors: Vec<NodeId>,
}

/// Whether `verve-layout` builds or paints boxes from `part`. Non-generated pseudo-elements
/// such as `::selection`, `::placeholder`, `::first-line`, `::first-letter`, `::backdrop`, and
/// `::-webkit-scrollbar*` do not produce layout boxes here and must not force a full relayout.
pub(crate) fn is_generated_part(part: PseudoElement) -> bool {
    matches!(
        part,
        PseudoElement::Before
            | PseudoElement::After
            | PseudoElement::Marker
            | PseudoElement::Placeholder
            | PseudoElement::FirstLetter
    )
}

/// What the generated boxes that changed between `old` and `new` need: a repaint of the box where
/// the box's style moved in its looks only (the colour of an outside marker, the background of
/// a `::after` a `:hover` changes), a reread of the lines where it is the content of a block that
/// changed. `None` when one came or went, or its `content` changed, or it moved a box: a layout.
fn generated_changes(
    old: &Snapshot,
    new: &Snapshot,
    tree: &BoxTree,
    shown: &mut Shown<'_>,
) -> Option<Generated> {
    let mut found = Generated::default();
    if Arc::ptr_eq(&old.pseudo, &new.pseudo) {
        return Some(found);
    }
    let mut old_generated = 0usize;
    for (key, before) in old.pseudo.iter() {
        let (node, part) = *key;
        if !is_generated_part(part) || !shown.is_shown(node) {
            continue;
        }
        old_generated += 1;
        let after = new.pseudo.get(key)?;
        if before == after {
            continue;
        }
        if before.content != after.content {
            return None;
        }
        match part {
            PseudoElement::Marker => {
                if !paints_only(&before.style, &after.style) {
                    return None;
                }
                let index = tree.box_of(node)?;
                if !tree.markers.contains_key(&index) {
                    return None;
                }
                found.looks.push(index);
            }
            PseudoElement::Before | PseudoElement::After => {
                let own =
                    verve_dom::dom::pseudo_node(node, part).and_then(|made| tree.box_of(made));
                match (
                    Impact::between(Some(&before.style), Some(&after.style)),
                    own,
                ) {
                    (Impact::None, _) => {}
                    (Impact::Composite | Impact::Paint, Some(index)) => found.looks.push(index),
                    // A box that moved or changed what it takes is a layout.
                    (_, Some(_)) => return None,
                    // An inline box has no box of its own: the lines of the block hold what it
                    // looks like.
                    (_, None) => found.anchors.push(node),
                }
            }
            PseudoElement::Placeholder => {
                found.anchors.push(node);
            }
            PseudoElement::FirstLetter => {
                return None;
            }
            _ => {}
        }
    }
    let new_generated = new
        .pseudo
        .keys()
        .filter(|(node, part)| is_generated_part(*part) && shown.is_shown(*node))
        .count();
    if new_generated != old_generated {
        return None;
    }
    found.anchors.sort_unstable();
    found.anchors.dedup();
    Some(found)
}

/// Whether two styles of an outside `::marker` differ in what is painted only: the colour (the
/// marker is no part of the lines, so its colour is read when it is painted) and what a box's
/// repaint covers.
fn paints_only(before: &verve_dom::css::Style, after: &verve_dom::css::Style) -> bool {
    before.for_each_plain_diff(after, |name| {
        name == "color" || Impact::of(name) <= Impact::Paint
    })
}

/// What changed of the canvases and media surfaces on show: `None` when a canvas or a
/// `<video>` surface came, went or changed size (a layout), else the nodes whose painted surface
/// or built-in controls changed without altering geometry (same-size `<canvas>` frame commits and
/// media control bar state). Playback time alone changes nothing for an element without controls:
/// its frames flow through the separate `VideoFrameTable` without rebuilding the `DisplayList`.
fn surface_changes(
    old: &Snapshot,
    new: &Snapshot,
    shown: &mut dyn FnMut(NodeId) -> bool,
) -> Option<Vec<NodeId>> {
    let mut repaints = Vec::new();
    let canvas_nodes: BTreeSet<NodeId> = old
        .canvases
        .keys()
        .chain(new.canvases.keys())
        .copied()
        .collect();
    for node in canvas_nodes {
        let (before, after) = (old.canvases.get(&node), new.canvases.get(&node));
        if !shown(node) {
            continue;
        }
        match (before, after) {
            (Some(b), Some(a)) if (b.width, b.height) == (a.width, a.height) => {
                if b.generation != a.generation {
                    repaints.push(node);
                }
            }
            (None, None) => {}
            _ => return None,
        }
    }
    let nodes: BTreeSet<NodeId> = old.media.keys().chain(new.media.keys()).copied().collect();
    for node in nodes {
        let (before, after) = (media_sig(old, node), media_sig(new, node));
        if before == after || !shown(node) {
            continue;
        }
        if before.0 != after.0 {
            return None;
        }
        repaints.push(node);
    }
    Some(repaints)
}

/// Signature of the parts of a media element's state that affect layout or painted controls:
/// intrinsic video dimensions (`ready_state >= 2`) and built-in `controls` bar state.
/// Plain `currentTime` ticks on a `<video>` without `controls` produce identical signatures.
#[allow(clippy::type_complexity)]
pub(crate) fn media_sig(
    snap: &Snapshot,
    node: NodeId,
) -> (
    Option<(u32, u32)>,
    Option<Option<(bool, bool, u8, bool, u32, u32)>>,
) {
    let video = snap
        .media
        .get(&node)
        .filter(|m| m.ready_state >= 2 && m.width > 0 && m.height > 0)
        .map(|m| (m.width, m.height));
    let has_controls = snap
        .dom
        .get(node)
        .is_some_and(|n| n.attr("controls").is_some());
    let bar = has_controls.then(|| {
        snap.media.get(&node).map(|m| {
            let dur = m
                .duration
                .filter(|d| d.is_finite() && *d > 0.)
                .unwrap_or(0.);
            let shown_time = m.pending_seek_time.unwrap_or(m.current_time);
            let progress = if dur > 0. {
                ((shown_time / dur).clamp(0., 1.) * 500.).round() as u32
            } else {
                0
            };
            let buffered = if dur > 0. {
                let end = m
                    .buffered
                    .iter()
                    .map(|(_, e)| *e)
                    .reduce(f64::max)
                    .unwrap_or(0.);
                ((end / dur).clamp(0., 1.) * 200.).round() as u32
            } else {
                0
            };
            (
                m.pending_paused.unwrap_or(m.paused),
                m.settings.muted,
                (m.settings.volume.clamp(0., 1.) * 100.).round() as u8,
                dur > 0.,
                progress,
                buffered,
            )
        })
    });
    (video, bar)
}

/// The props the boxes `looks` have now, if each is its old props but for how it looks.
fn patches(
    snapshot: &Snapshot,
    tree: &BoxTree,
    looks: &[usize],
    measurer: &dyn TextMeasurer,
) -> Option<Vec<(usize, Rc<BoxProps>)>> {
    let root = root_font_size(snapshot);
    let mut patched = Vec::with_capacity(looks.len());
    for &index in looks {
        let node = &tree.boxes[index];
        let container = node.flat_parent().map(|parent| &tree.boxes[parent].props);
        let areas = container.and_then(|props| props.grid_areas());
        let flex = container.is_some_and(|props| props.display.is_flex_or_grid());
        let in_grid = container
            .is_some_and(|props| matches!(props.display, Display::Grid | Display::InlineGrid));
        let props = read_props(snapshot, measurer, root, node.node, (areas, flex, in_grid));
        let allow_fixed_flip =
            node.props.contains_fixed == props.contains_fixed || !subtree_has_fixed(tree, index);
        if !node
            .props
            .same_but_looks(&props, tree.style_of(index), allow_fixed_flip)
        {
            return None;
        }
        patched.push((index, Rc::new(props)));
    }
    Some(patched)
}

/// Whether any descendant box of `root` in `tree` uses `position: fixed`. When false, flipping
/// `contains_fixed` (e.g. starting a CSS `transform` / `filter` animation) cannot reparent any
/// fixed-position box, so `BoxTree` and Taffy layout remain identical.
fn subtree_has_fixed(tree: &BoxTree, root: usize) -> bool {
    let mut stack: Vec<usize> = tree
        .children(root)
        .iter()
        .map(|&child| child as usize)
        .collect();
    while let Some(index) = stack.pop() {
        if tree.boxes[index].props.position == Position::Fixed {
            return true;
        }
        stack.extend(tree.children(index).iter().map(|&child| child as usize));
    }
    false
}
