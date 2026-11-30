//! Incremental restyle reachability: which DOM nodes a set of pending mutations can affect, and
//! whether an ancestor's cached cascaded style is still clean.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::cascade::{Computed, Style};
use super::styler::Features;
use crate::dom::marks::Touch;
use crate::dom::{Dom, NodeId};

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
            if n > 0 && features.is_has_subject(dom, node) {
                self.subject(dom, features, node);
            }
            if features.has_before && self.before.insert(node) {
                for before in siblings(dom, node).take_while(|sibling| *sibling != node) {
                    if features.is_has_subject(dom, before) {
                        self.subject(dom, features, before);
                    }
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

/// What a change to `changed` can reach, ordered ancestors-first as `(root, prune)`:
/// a root that is inside another worked out whole is omitted, and each root can rely on its
/// parent already having been updated.
pub(super) fn roots(
    dom: &Dom,
    features: &Features,
    changed: &[NodeId],
    touched: &HashMap<NodeId, Touch>,
    child_from: &HashMap<NodeId, usize>,
) -> Vec<(NodeId, bool)> {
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
                if (features.has && features.is_has_subject(dom, id))
                    || (features.empty && features.is_empty_subject(dom, id))
                {
                    out.subject(dom, features, id);
                }
            }
        }
        // A text that gains or loses its data makes its parent empty or not.
        if !element
            && features.empty
            && let Some(parent) = dom.parent(id)
            && features.is_empty_subject(dom, parent)
        {
            out.subject(dom, features, parent);
        }
        if element || features.empty {
            out.above(dom, features, id);
        }
    }
    order(dom, out)
}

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

/// Returns `node`'s cached cascaded style if pending DOM changes cannot have invalidated `node`
/// itself (given its parent is already clean).
pub(super) fn clean_cached_ancestor(
    dom: &Dom,
    features: &Features,
    computed: &Computed,
    node: NodeId,
) -> Option<Arc<Style>> {
    let style = computed.cascaded(node)?;
    if dom.shadow_root(node).is_some() || select_of(dom, node).is_some() {
        return None;
    }
    if (features.has && features.is_has_subject(dom, node))
        || (features.empty && features.is_empty_subject(dom, node))
    {
        return None;
    }
    if dom.is_node_changed(node) && dom.touch_of(node) != Some(Touch::Children) {
        return None;
    }
    if features.sibling
        && let Some(parent) = dom.parent(node)
    {
        if dom.is_node_changed(parent) {
            return None;
        }
        let siblings = dom.children(parent);
        if siblings.len() > 32
            || siblings
                .iter()
                .any(|&sib| sib != node && dom.is_node_changed(sib))
        {
            return None;
        }
    }
    Some(style)
}
