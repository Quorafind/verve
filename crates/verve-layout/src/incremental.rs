//! Deciding how much of a layout a change of the document makes the engine do again.
//!
//! [`classify`] reads what changed (`Changes`), compares the style of each node it names before
//! and after, and answers the cheapest [`Step`] whose result is the one a layout from scratch
//! gives: nothing at all, a repaint with some boxes' looks replaced, or everything. It errs
//! towards everything: a change it does not recognise, or cannot place on a box, is a full
//! layout. `tests/incremental.rs` holds it to that by running both after random edits.

use std::sync::Arc;

use verve_dom::{Changes, Namespace, NodeId, Snapshot};

use crate::impact::Impact;
use crate::measure::TextMeasurer;
use crate::props::BoxProps;
use crate::tree::{BoxTree, read_props, root_font_size};

/// What one `LayoutEngine::update` did, for the trace and the tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UpdateStats {
    /// Whether the list the engine hands out is not the one it had.
    pub changed: bool,
    /// How many boxes were laid out: all of them for a full layout, none for a repaint or a
    /// scroll.
    pub relayout_nodes: usize,
    /// How many chunks of the display list got a new revision.
    pub rebuilt_chunks: usize,
    /// How many chunks kept the revision they had.
    pub reused_chunks: usize,
    /// How many runs of text were shaped. Nothing caches shaping yet, so this stays 0.
    pub shaped_runs: usize,
    /// How many times a cached shaping was used instead. 0 for the same reason.
    pub cache_hits: usize,
}

/// What a change asks of the engine.
pub(crate) enum Step {
    /// Nothing that is on show moved: only the snapshot the engine keeps is replaced.
    Skip,
    /// The boxes stay where they are; these boxes (by index) look as their props say.
    Paint(Vec<(usize, BoxProps)>),
    /// Everything is made again.
    Full,
}

/// The cheapest [`Step`] from the layout of `old`, made into `tree`, to the document `new`, given
/// `changes`: what moved between the two snapshots.
pub(crate) fn classify(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    changes: &Changes,
    measurer: &dyn TextMeasurer,
) -> Step {
    if !same_inputs(old, new, changes) {
        return Step::Full;
    }
    let shown = |node: NodeId| old.is_rendered(node) || new.is_rendered(node);
    // A changed node that is on show may be a new child, a new text, a new attribute. One whose
    // class or inline style changed only is in `changes.nodes` too, and its new look is in
    // `changes.restyled`. One that is not on show changes nothing that is, unless a drawing
    // copies from it.
    for &node in &changes.nodes {
        let reaches = if shown(node) {
            !same_but_style(old, new, node)
        } else {
            reaches_a_drawing(old, new, node)
        };
        if reaches {
            return Step::Full;
        }
    }
    if !same_surfaces(old, new, &shown) {
        return Step::Full;
    }
    let mut looks = Vec::new();
    for &node in &changes.restyled {
        let impact = Impact::between(old.styles.style(node), new.styles.style(node));
        if impact == Impact::None {
            continue;
        }
        if !shown(node) {
            if in_a_drawing(old, new, node) {
                return Step::Full;
            }
            continue;
        }
        match (impact, tree.by_node.get(&node)) {
            (Impact::Composite | Impact::Paint, Some(&index)) => looks.push(index),
            // Layout, or a node with no box of its own (text, an inline element), whose looks
            // live in the lines of the block that holds it.
            _ => return Step::Full,
        }
    }
    if looks.is_empty() {
        return Step::Skip;
    }
    looks.sort_unstable();
    looks.dedup();
    patches(new, tree, &looks, measurer).map_or(Step::Full, Step::Paint)
}

/// Whether the node is what it was but for its classes and inline style, which reach layout and
/// painting only as the computed style they make.
fn same_but_style(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let (Some(before), Some(after)) = (old.dom.get(id), new.dom.get(id)) else {
        return false;
    };
    before.kind == after.kind
        && before.namespace == after.namespace
        && before.children == after.children
        && plain_attrs(&before.attrs).eq(plain_attrs(&after.attrs))
        && before.draft == after.draft
        && before.dirty_value == after.dirty_value
        && before.checked == after.checked
        && before.dirty_checked == after.dirty_checked
        && before.indeterminate == after.indeterminate
        && before.selected == after.selected
        && old.dom.flat_children(id) == new.dom.flat_children(id)
        && old.dom.chosen_files(id) == new.dom.chosen_files(id)
}

/// The attributes but `class` and `style`: the DOM keeps a marker for each of those two, empty,
/// beside their values, and both only reach layout as the computed style they make.
fn plain_attrs(attrs: &[(String, String)]) -> impl Iterator<Item = &(String, String)> {
    attrs
        .iter()
        .filter(|(name, _)| name != "class" && name != "style")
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

/// Whether a change to the node `id`, which is not on show, can still change what is. A drawing
/// copies what its `<use>`, gradients and patterns point at from anywhere in the document (an
/// icon sprite in a hidden `<svg>`), by the first element with that `id`; so a node of an SVG
/// namespace, an `id` that came or went, or a subtree with SVG in it put in or taken out, all
/// reach the drawings that name it.
fn reaches_a_drawing(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    if in_a_drawing(old, new, id) {
        return true;
    }
    let (Some(before), Some(after)) = (old.dom.get(id), new.dom.get(id)) else {
        // It is not in one of the two: it came or went with its subtree.
        return [(old, id), (new, id)]
            .iter()
            .any(|(snapshot, id)| holds_svg(snapshot, *id));
    };
    if before.attr("id") != after.attr("id") {
        return true;
    }
    let came = after
        .children
        .iter()
        .filter(|child| !before.children.contains(child));
    let went = before
        .children
        .iter()
        .filter(|child| !after.children.contains(child));
    came.into_iter().any(|child| holds_svg(new, *child))
        || went.into_iter().any(|child| holds_svg(old, *child))
}

/// Whether `id` or anything below it is of an SVG namespace.
fn holds_svg(snapshot: &Snapshot, id: NodeId) -> bool {
    snapshot.dom.subtree(id).into_iter().any(|node| {
        snapshot
            .dom
            .get(node)
            .is_some_and(|found| found.namespace == Namespace::Svg)
    })
}

/// Whether what the snapshots hold besides styles and nodes is what it was: the engine reads
/// each of these while laying out or painting, and none of them is in `changes` by node. The
/// maps are small and hold `Arc`s, so they are compared by what they hold, not by how many.
fn same_inputs(old: &Snapshot, new: &Snapshot, changes: &Changes) -> bool {
    !changes.restyled_all
        && changes.removed.is_empty()
        && old.scroll_offsets == new.scroll_offsets
        && old.dom.focused == new.dom.focused
        && Arc::ptr_eq(&old.pseudo, &new.pseudo)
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

/// Whether what is drawn on the canvases that are on show is what it was: a canvas draws a
/// frame the document committed, which is a new generation of its pixels and nothing on its node.
/// (Nothing of `media` is read: a video's frames are the shell's.)
fn same_surfaces(old: &Snapshot, new: &Snapshot, shown: &dyn Fn(NodeId) -> bool) -> bool {
    old.canvases.len() == new.canvases.len()
        && new.canvases.iter().all(|(node, after)| {
            old.canvases.get(node).is_some_and(|before| {
                (before.generation, before.width, before.height)
                    == (after.generation, after.width, after.height)
            }) || !shown(*node)
        })
}

/// The props the boxes `looks` have now, if each is its old props but for how it looks.
fn patches(
    snapshot: &Snapshot,
    tree: &BoxTree,
    looks: &[usize],
    measurer: &dyn TextMeasurer,
) -> Option<Vec<(usize, BoxProps)>> {
    let root = root_font_size(snapshot);
    let mut patched = Vec::with_capacity(looks.len());
    for &index in looks {
        let node = &tree.boxes[index];
        let container = node.flat_parent.map(|parent| &tree.boxes[parent].props);
        let areas = container
            .map(|props| &props.grid_areas)
            .filter(|areas| !areas.is_empty());
        let flex = container.is_some_and(|props| props.display.is_flex_or_grid());
        let props = read_props(snapshot, measurer, root, node.node, (areas, flex));
        if !node.props.same_but_looks(&props) {
            return None;
        }
        patched.push((index, props));
    }
    Some(patched)
}
