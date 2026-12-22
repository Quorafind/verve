//! Incremental layout classification for asynchronous image arrivals (`Snapshot::images` and
//! `Snapshot::image_sources`).
//!
//! When an image's bytes arrive or an `<img>`'s resolved source changes, fixed-dimension `<img>`
//! elements and CSS image consumers (`background-image`, `mask-image`, `border-image-source`) keep
//! identical layout geometry and repaint via `Step::Paint` with zero relayout. Auto-sized `<img>`
//! boxes whose intrinsic size changes patch in place via `Step::Patch` whenever topology stays
//! invariant, falling back conservatively to `Step::Full` otherwise.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use verve_dom::canvas::sources::{css_urls_for, resolve_against};
use verve_dom::{NodeId, Snapshot};

use crate::incremental::{Shown, restyle_candidate};
use crate::measure::TextMeasurer;
use crate::props::Display;
use crate::tree::{BoxTree, read_props, root_font_size};

/// Incremental updates required by image map / image-source changes between two snapshots.
#[derive(Default)]
pub(crate) struct ImageChanges {
    /// Boxes whose geometry is unchanged and only need their painted props refreshed.
    pub looks: Vec<usize>,
    /// Boxes whose replaced-element sizing changed in place (e.g. `width: auto` `<img>`).
    pub restyles: Vec<usize>,
}

/// Returns every DOM node whose rendered image (`<img>`, `<video poster>`, or CSS
/// `background-image` / `mask-image` / `border-image-source`) changed between `old` and `new`.
pub(crate) fn image_affected_nodes(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
) -> Vec<NodeId> {
    if same_images(old, new) {
        return Vec::new();
    }
    let changed_urls = diff_image_urls(old, new);
    let mut nodes = collect_replaced_nodes(old, new, &changed_urls);
    if !changed_urls.is_empty() {
        for box_node in &tree.boxes {
            if box_node.anonymous {
                continue;
            }
            let node = box_node.node;
            if let Some(dom_node) = new.dom.get(node)
                && dom_node.tag() == Some("video")
                && let Some(poster) = dom_node.attr("poster")
                && let Some(resolved) = resolve_against(&new.base_url, poster)
                && changed_urls.contains(resolved.as_str())
            {
                nodes.insert(node);
            }
            if style_references_any(old, node, &changed_urls)
                || style_references_any(new, node, &changed_urls)
            {
                nodes.insert(node);
            }
        }
    }
    nodes.into_iter().collect()
}

/// Whether both snapshots hold identical image byte tables and `<img>` source resolutions.
pub(crate) fn same_images(old: &Snapshot, new: &Snapshot) -> bool {
    old.images.len() == new.images.len()
        && old.image_sources == new.image_sources
        && old.images.iter().all(|(url, before)| {
            new.images.get(url).is_some_and(|after| {
                Arc::ptr_eq(&before.bytes, &after.bytes)
                    && before.mime == after.mime
                    && before.natural == after.natural
            })
        })
}

/// Classifies all image-byte and image-source differences between `old` and `new`.
/// Returns `None` when any affected visible box requires a full `BoxTree` rebuild.
pub(crate) fn classify_image_changes(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    shown: &mut Shown<'_>,
    same_root_font: bool,
    measurer: &dyn TextMeasurer,
) -> Option<ImageChanges> {
    if same_images(old, new) {
        return Some(ImageChanges::default());
    }
    let changed_urls = diff_image_urls(old, new);
    let affected_nodes = collect_replaced_nodes(old, new, &changed_urls);

    let mut out = ImageChanges::default();
    let root = root_font_size(new);

    for node in affected_nodes {
        if !shown.is_shown(node) {
            continue;
        }
        let index = tree.box_of(node)?;
        classify_replaced_box(new, tree, measurer, root, index, same_root_font, &mut out)?;
    }

    if !changed_urls.is_empty() {
        scan_css_and_poster_boxes(
            (old, new),
            tree,
            measurer,
            root,
            same_root_font,
            &changed_urls,
            &mut out,
        )?;
    }

    Some(out)
}

fn diff_image_urls<'a>(old: &'a Snapshot, new: &'a Snapshot) -> HashSet<&'a str> {
    let mut changed = HashSet::new();
    for (url, before) in &old.images {
        let same = new.images.get(url).is_some_and(|after| {
            Arc::ptr_eq(&before.bytes, &after.bytes)
                && before.mime == after.mime
                && before.natural == after.natural
        });
        if !same {
            changed.insert(url.as_str());
        }
    }
    for url in new.images.keys() {
        if !old.images.contains_key(url) {
            changed.insert(url.as_str());
        }
    }
    changed
}

fn collect_replaced_nodes(
    old: &Snapshot,
    new: &Snapshot,
    changed_urls: &HashSet<&str>,
) -> BTreeSet<NodeId> {
    let mut nodes = BTreeSet::new();
    for (&node, before) in &old.image_sources {
        let after = new.image_sources.get(&node);
        if after != Some(before) || changed_urls.contains(before.0.as_str()) {
            nodes.insert(node);
        }
    }
    for (&node, after) in &new.image_sources {
        if !old.image_sources.contains_key(&node) || changed_urls.contains(after.0.as_str()) {
            nodes.insert(node);
        }
    }
    nodes
}

fn classify_replaced_box(
    snapshot: &Snapshot,
    tree: &BoxTree,
    measurer: &dyn TextMeasurer,
    root: f32,
    index: usize,
    same_root_font: bool,
    out: &mut ImageChanges,
) -> Option<()> {
    let box_node = &tree.boxes[index];
    let container = box_node
        .flat_parent()
        .map(|parent| &tree.boxes[parent].props);
    let areas = container.and_then(|props| props.grid_areas());
    let flex = container.is_some_and(|props| props.display.is_flex_or_grid());
    let in_grid =
        container.is_some_and(|props| matches!(props.display, Display::Grid | Display::InlineGrid));
    let next_props = read_props(
        snapshot,
        measurer,
        root,
        box_node.node,
        (areas, flex, in_grid),
    );
    let allow_fixed_flip = box_node.props.contains_fixed == next_props.contains_fixed
        || !tree.subtree_has_fixed(index);
    if box_node
        .props
        .same_but_looks(&next_props, tree.style_of(index), allow_fixed_flip)
    {
        out.looks.push(index);
        return Some(());
    }
    if same_root_font
        && (restyle_candidate(tree, index) || atomic_replaced_candidate(tree, index))
        && box_node.props.same_structure(&next_props)
    {
        out.restyles.push(index);
        return Some(());
    }
    None
}

/// Whether `index` is a leaf replaced atomic inline box (such as an inline `<img>`) whose own
/// Taffy style and `follow` ratio can be updated in place while `invalidate_enclosing_atom`
/// triggers remeasurement inside its line holder.
fn atomic_replaced_candidate(tree: &BoxTree, index: usize) -> bool {
    let node = &tree.boxes[index];
    node.atomic
        && !node.anonymous
        && node.pseudo_of().is_none()
        && node.ghost().is_none()
        && node.follows_ghost == [false; 2]
        && !node.props.draws_itself
        && tree.children(index).is_empty()
        && tree.taffy.get_node_context(node.taffy).is_none()
        && tree.atoms.iter().any(|atom| atom.box_index == index)
}

const CSS_IMAGE_PROPS: [&str; 3] = ["background-image", "mask-image", "border-image-source"];

fn scan_css_and_poster_boxes(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    measurer: &dyn TextMeasurer,
    root: f32,
    same_root_font: bool,
    changed_urls: &HashSet<&str>,
    out: &mut ImageChanges,
) -> Option<()> {
    for (index, box_node) in tree.boxes.iter().enumerate() {
        if box_node.anonymous {
            continue;
        }
        let node = box_node.node;
        if let Some(dom_node) = new.dom.get(node)
            && dom_node.tag() == Some("video")
            && let Some(poster) = dom_node.attr("poster")
            && let Some(resolved) = resolve_against(&new.base_url, poster)
            && changed_urls.contains(resolved.as_str())
        {
            classify_replaced_box(new, tree, measurer, root, index, same_root_font, out)?;
        }
        if style_references_any(old, node, changed_urls)
            || style_references_any(new, node, changed_urls)
        {
            out.looks.push(index);
        }
    }
    Some(())
}

fn style_references_any(snapshot: &Snapshot, node: NodeId, changed_urls: &HashSet<&str>) -> bool {
    let Some(style) = snapshot.node_style(node) else {
        return false;
    };
    let dpr = snapshot.device_pixel_ratio;
    for prop in CSS_IMAGE_PROPS {
        let Some(value) = style.get(prop) else {
            continue;
        };
        if css_urls_for(&snapshot.base_url, value, dpr)
            .iter()
            .any(|url| changed_urls.contains(url.as_str()))
        {
            return true;
        }
    }
    false
}
