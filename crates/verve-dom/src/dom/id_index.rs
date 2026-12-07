//! Fast `id` attribute index for O(1) `getElementById` and `#id` selector lookups.
//!
//! Tracks every element in the arena that carries a non-empty `id` attribute, using a
//! single-entry fast representation (`One(NodeId)`) so unique IDs incur zero extra heap
//! allocation beyond the map entry. Snapshots share the index via `Arc` copy-on-write.

use std::sync::Arc;

use super::{Dom, Node, NodeId};
use crate::fxhash::FxHashMap;

/// Element IDs currently sharing one `id` attribute value.
#[derive(Clone, Debug)]
enum IdNodes {
    One(NodeId),
    Many(Vec<NodeId>),
}

impl IdNodes {
    fn as_slice(&self) -> &[NodeId] {
        match self {
            Self::One(id) => std::slice::from_ref(id),
            Self::Many(ids) => ids.as_slice(),
        }
    }

    fn push(&mut self, id: NodeId) {
        match self {
            Self::One(existing) => {
                if *existing != id {
                    *self = Self::Many(vec![*existing, id]);
                }
            }
            Self::Many(ids) => {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }

    /// Removes `id` and returns whether this bucket is now empty.
    fn remove(&mut self, id: NodeId) -> bool {
        match self {
            Self::One(existing) => *existing == id,
            Self::Many(ids) => {
                if let Some(pos) = ids.iter().position(|n| *n == id) {
                    ids.swap_remove(pos);
                }
                if ids.len() == 1 {
                    *self = Self::One(ids[0]);
                    false
                } else {
                    ids.is_empty()
                }
            }
        }
    }
}

/// Arena-wide index from `id` attribute value to the element node(s) holding it.
#[derive(Clone, Debug, Default)]
pub(super) struct IdIndex(Arc<FxHashMap<Box<str>, IdNodes>>);

impl IdIndex {
    /// Records that `id` now has the `id` attribute `value`.
    pub(super) fn add(&mut self, value: &str, id: NodeId) {
        if value.is_empty() {
            return;
        }
        let map = Arc::make_mut(&mut self.0);
        if let Some(entry) = map.get_mut(value) {
            entry.push(id);
        } else {
            map.insert(value.into(), IdNodes::One(id));
        }
    }

    /// Removes `id` from the bucket for `value`.
    pub(super) fn remove(&mut self, value: &str, id: NodeId) {
        if value.is_empty() || !self.0.contains_key(value) {
            return;
        }
        let map = Arc::make_mut(&mut self.0);
        if let Some(entry) = map.get_mut(value)
            && entry.remove(id)
        {
            map.remove(value);
        }
    }

    /// Indexes `node` when it enters the arena.
    pub(super) fn add_node(&mut self, id: NodeId, node: &Node) {
        if node.is_element()
            && let Some(value) = node.attr("id")
        {
            self.add(value, id);
        }
    }

    /// Removes `node` from the index when it leaves the arena.
    pub(super) fn remove_node(&mut self, id: NodeId, node: &Node) {
        if node.is_element()
            && let Some(value) = node.attr("id")
        {
            self.remove(value, id);
        }
    }

    /// Candidates currently carrying `value` as their `id` attribute.
    pub(super) fn candidates(&self, value: &str) -> &[NodeId] {
        self.0.get(value).map_or(&[], IdNodes::as_slice)
    }
}

impl Dom {
    /// First element descendant under `root` whose `id` attribute equals `wanted`, in tree order.
    pub fn element_by_id(&self, root: NodeId, wanted: &str) -> Option<NodeId> {
        if wanted.is_empty() {
            return None;
        }
        let candidates = self.id_index.candidates(wanted);
        match candidates {
            [] => None,
            [only] => (*only != root && self.contains(root, *only)).then_some(*only),
            many => {
                let mut best: Option<NodeId> = None;
                for &id in many {
                    if id == root || !self.contains(root, id) {
                        continue;
                    }
                    best = match best {
                        None => Some(id),
                        Some(current) if self.order(id, current).is_lt() => Some(id),
                        Some(current) => Some(current),
                    };
                }
                best
            }
        }
    }

    /// All element descendants under `root` whose `id` attribute equals `wanted`, in tree order.
    pub(crate) fn elements_by_id(&self, root: NodeId, wanted: &str) -> Vec<NodeId> {
        if wanted.is_empty() {
            return Vec::new();
        }
        let candidates = self.id_index.candidates(wanted);
        match candidates {
            [] => Vec::new(),
            [only] => {
                if *only != root && self.contains(root, *only) {
                    vec![*only]
                } else {
                    Vec::new()
                }
            }
            many => {
                let mut found: Vec<NodeId> = many
                    .iter()
                    .copied()
                    .filter(|&id| id != root && self.contains(root, id))
                    .collect();
                if found.len() > 1 {
                    found.sort_by(|a, b| self.order(*a, *b));
                }
                found
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::dom::Dom;

    #[test]
    fn id_index_tracks_lifecycle_and_document_order() {
        let mut dom = Dom::new();
        let a = dom.create_element("div");
        let b = dom.create_element("span");
        let c = dom.create_element("p");
        dom.set_attr(a, "id", "dup");
        dom.set_attr(b, "id", "dup");
        dom.set_attr(c, "id", "unique");

        // Detached elements are not found under `dom.document`.
        assert_eq!(dom.element_by_id(dom.document, "unique"), None);

        dom.append(dom.body, b);
        dom.append(dom.body, c);
        dom.insert_before(dom.body, a, Some(b));

        // Document order: a -> b -> c.
        assert_eq!(dom.element_by_id(dom.document, "dup"), Some(a));
        assert_eq!(dom.elements_by_id(dom.document, "dup"), vec![a, b]);
        assert_eq!(dom.element_by_id(dom.document, "unique"), Some(c));
        // `root` itself is excluded, matching `descendants(root)`.
        assert_eq!(dom.element_by_id(c, "unique"), None);

        // Renaming and removing updates the index.
        dom.set_attr(a, "id", "moved");
        assert_eq!(dom.element_by_id(dom.document, "dup"), Some(b));
        assert_eq!(dom.element_by_id(dom.document, "moved"), Some(a));
        dom.remove_attr(a, "id");
        assert_eq!(dom.element_by_id(dom.document, "moved"), None);

        // Cloning and freeing maintain consistency.
        let copy = dom.clone_node(c, false).expect("cloned");
        dom.append(dom.body, copy);
        assert_eq!(dom.elements_by_id(dom.document, "unique"), vec![c, copy]);
        dom.free(c);
        assert_eq!(dom.element_by_id(dom.document, "unique"), Some(copy));
        dom.free(copy);
        assert_eq!(dom.element_by_id(dom.document, "unique"), None);
    }

    #[test]
    fn id_index_isolates_fragments() {
        let mut dom = Dom::new();
        let frag = dom.create_fragment();
        let item = dom.create_element("div");
        dom.set_attr(item, "id", "inside");
        dom.append(frag, item);

        assert_eq!(dom.element_by_id(dom.document, "inside"), None);
        assert_eq!(dom.element_by_id(frag, "inside"), Some(item));
    }
}
