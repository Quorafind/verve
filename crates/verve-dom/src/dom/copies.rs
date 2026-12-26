//! Copies of nodes, as `cloneNode` makes them: a node alone, or with everything in it.

use std::collections::HashMap;

use super::{Dom, NodeId, node};

impl Dom {
    /// A copy of the node — and of everything in it, when `deep`. The copy is in no tree.
    pub fn clone_node(&mut self, id: NodeId, deep: bool) -> Option<NodeId> {
        let copy = self.clone_one(id)?;
        if deep {
            self.clone_descendants(id, copy);
        }
        // Of the original's document.
        let owner = self.node_document(id);
        self.set_owner(copy, owner);
        Some(copy)
    }

    /// Copies what is under `from` to under `to`. A loop, not a recursion: a tree of any depth is
    /// copied.
    fn clone_descendants(&mut self, from: NodeId, to: NodeId) {
        let mut stack = vec![(from, to)];
        let mut copied = HashMap::new();
        while let Some((from, to)) = stack.pop() {
            copied.insert(from, to);
            let copies = self.clone_children(from, to, &mut stack);
            if let Some(node) = self.node_mut(to) {
                *node.children_mut() = node::Children::from_vec(copies);
            }
        }
        // A copied select has chosen the copy of the option its original chose.
        for (&original, &copy) in &copied {
            let chosen = self.get(original).and_then(|n| n.selected());
            if let Some(chosen) = chosen.filter(|c| *c != usize::MAX)
                && let Some(node) = self.node_mut(copy)
            {
                node.set_selected(copied.get(&(chosen as NodeId)).map(|o| *o as usize));
            }
        }
    }

    /// Copies the children of `from` as the children of `to` (the copies get `to` as their
    /// parent), and queues each pair of original and copy on `stack` to be copied in turn.
    fn clone_children(
        &mut self,
        from: NodeId,
        to: NodeId,
        stack: &mut Vec<(NodeId, NodeId)>,
    ) -> Vec<NodeId> {
        let children = self.children(from).to_vec();
        let mut copies = Vec::with_capacity(children.len());
        for child in children {
            let Some(made) = self.clone_one(child) else {
                continue;
            };
            if let Some(node) = self.node_mut(made) {
                node.set_parent(Some(to));
            }
            self.roots.remove(&made);
            copies.push(made);
            stack.push((child, made));
        }
        copies
    }

    /// A copy of the node alone, in no tree.
    fn clone_one(&mut self, id: NodeId) -> Option<NodeId> {
        let mut node = self.get(id)?.clone();
        node.set_custom_defined(false);
        node.set_custom_failed(false);
        *node.children_mut() = node::Children::Empty;
        node.set_parent(None);
        // A field's copy has its value, and the caret a new field has: at the start.
        if let Some(draft) = node.draft_mut() {
            draft.place(0);
        }
        let style = node.tag() == Some("style");
        let copy = self.insert(node);
        if style {
            self.styles.insert(copy);
        }
        // A script that has run has run: so does its copy (HTML's "already started").
        if self.started.contains(&id) {
            self.started.insert(copy);
        }
        if let Some(ids) = self.doctype_ids.get(&id).cloned() {
            self.doctype_ids.insert(copy, ids);
        }
        if let Some(nonce) = self.nonces.get(&id).cloned() {
            self.nonces.insert(copy, nonce);
        }
        self.copy_xml(id, copy);
        Some(copy)
    }
}
