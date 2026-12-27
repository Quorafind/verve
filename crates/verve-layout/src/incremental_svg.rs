//! SVG drawing reachability and local graphic repaint checks for incremental layout.
//!
//! Drawings can pull definitions from anywhere in the document via `<use href="#id">` or
//! `url(#id)`, including inside hidden `<svg>` sprites. These helpers separate purely local
//! inner-SVG mutations (repainting only the enclosing `<svg>` root box) from edits that touch
//! an `#id`-bearing SVG subtree and must trigger a broader refresh.

use std::collections::HashMap;

use verve_dom::{Namespace, Node, NodeId, Snapshot};

use crate::incremental::Shown;
use crate::tree::{BoxTree, TreeFeatures};

pub(crate) fn is_gradient(node: &Node) -> bool {
    node.namespace == Namespace::Svg
        && matches!(node.tag(), Some("lineargradient" | "radialgradient"))
}

pub(crate) fn gradient_transform_only(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    let (Some(before), Some(after)) = (old.dom.get(id), new.dom.get(id)) else {
        return false;
    };
    is_gradient(before) && only_attrs_changed(before, after, &["gradientTransform"])
}

fn only_attrs_changed(before: &Node, after: &Node, names: &[&str]) -> bool {
    let other = |(name, _): &&(std::sync::Arc<str>, Box<str>)| !names.contains(&name.as_ref());
    before.namespace == after.namespace
        && before.kind == after.kind
        && before.parent() == after.parent()
        && before.children() == after.children()
        && names
            .iter()
            .any(|name| before.attr(name) != after.attr(name))
        && before
            .attrs()
            .iter()
            .filter(other)
            .eq(after.attrs().iter().filter(other))
}

/// 内部图元变化不影响外围布局时，返回需要重绘的 SVG 根盒。
/// 跨图引用由分类前的 `svg::invalidate_drawings` 同步失效。
pub(crate) fn svg_graphic_repaint_root(
    (old, new): (&Snapshot, &Snapshot),
    tree: &BoxTree,
    id: NodeId,
) -> Option<usize> {
    if !in_a_drawing(old, new, id) || tree.box_of(id).is_some() {
        return None;
    }
    let root = drawing_root_of((old, new), tree, id)?;
    let (before, after) = (old.dom.get(id), new.dom.get(id));
    // CSS 遮罩、裁剪和滤镜把定义直接嵌入盒属性。匿名子图元同样能改变被引用的定义。
    if tree.features.has(TreeFeatures::SVG_EFFECTS)
        && (crate::svg::has_identified_svg_ancestor(old, id)
            || crate::svg::has_identified_svg_ancestor(new, id))
    {
        return None;
    }
    if before.and_then(|n| n.attr("id")).is_some() || after.and_then(|n| n.attr("id")).is_some() {
        let (before, after) = (before?, after?);
        let moved = matches!(
            before.tag(),
            Some("rect" | "use" | "image" | "text" | "tspan")
        ) && only_attrs_changed(before, after, &["x", "y"]);
        return (moved || gradient_transform_only(old, new, id)).then_some(root);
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
pub(crate) fn in_a_drawing(old: &Snapshot, new: &Snapshot, id: NodeId) -> bool {
    [old, new].iter().any(|snapshot| {
        snapshot
            .dom
            .get(id)
            .is_some_and(|node| node.namespace == Namespace::Svg)
    })
}

/// The box index of the outermost `<svg>` drawing containing SVG child `id`, if both snapshots
/// keep `id` inside that same root box.
pub(crate) fn drawing_root_of(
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
pub(crate) fn has_reachable_svg_ancestor(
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
pub(crate) fn holds_identified_svg(snapshot: &Snapshot, id: NodeId) -> bool {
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
