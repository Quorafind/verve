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
    let grid = container.map_or(crate::props::ParentFlow::Other, |props| {
        crate::props::ParentFlow::from_box(props.display, props.is_vertical_writing_mode())
    });
    let next_props = read_props(
        snapshot,
        measurer,
        root,
        box_node.node,
        (areas, flex, grid),
        None,
    );
    let allow_fixed_flip = box_node.props.contains_fixed == next_props.contains_fixed
        || !tree.transform_rebinds_descendants(index);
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

/// What changed of the canvases and media surfaces on show: `None` when a canvas or a
/// `<video>` surface came, went or changed size (a layout), else the nodes whose painted surface
/// or built-in controls changed without altering geometry (same-size `<canvas>` frame commits and
/// media control bar state). Playback time alone changes nothing for an element without controls:
/// its frames flow through the separate `VideoFrameTable` without rebuilding the `DisplayList`.
pub(crate) fn surface_changes(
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
