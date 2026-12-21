//! The list of active formatting elements, and the adoption agency algorithm that mends
//! misnested formatting with it.

use super::{Entry, Open, Scope, TreeBuilder, same_formatting};
use crate::dom::{Dom, Namespace, NodeId};
use crate::html::tokenizer::Tag;

impl TreeBuilder {
    pub(super) fn formatting_position(&self, id: NodeId) -> Option<usize> {
        self.formatting
            .iter()
            .rposition(|entry| matches!(entry, Entry::Element { id: at, .. } if *at == id))
    }

    /// Pushes an element on the list, the earliest of three like it after the last marker
    /// making way (the "Noah's Ark" clause).
    pub(super) fn push_formatting(&mut self, id: NodeId, tag: Tag) {
        let mut like = Vec::new();
        for (index, entry) in self.formatting.iter().enumerate().rev() {
            match entry {
                Entry::Marker => break,
                Entry::Element { tag: other, .. } if same_formatting(other, &tag) => {
                    like.push(index);
                }
                Entry::Element { .. } => {}
            }
        }
        if like.len() >= 3
            && let Some(earliest) = like.last()
        {
            self.formatting.remove(*earliest);
        }
        self.formatting.push(Entry::Element { id, tag });
    }

    pub(super) fn clear_to_marker(&mut self) {
        while let Some(entry) = self.formatting.pop() {
            if matches!(entry, Entry::Marker) {
                break;
            }
        }
    }

    /// Opens again the formatting elements closed while still in effect.
    pub(super) fn reconstruct(&mut self, dom: &mut Dom) {
        let open = |entry: &Entry| match entry {
            Entry::Marker => true,
            Entry::Element { id, .. } => self.in_stack(*id),
        };
        let Some(last) = self.formatting.last() else {
            return;
        };
        if open(last) {
            return;
        }
        let mut first = self.formatting.len() - 1;
        while first > 0 && !open(&self.formatting[first - 1]) {
            first -= 1;
        }
        for index in first..self.formatting.len() {
            let Entry::Element { tag, .. } = &self.formatting[index] else {
                continue;
            };
            let tag = tag.clone();
            let id = self.insert_element(dom, &tag, Namespace::Html);
            self.formatting[index] = Entry::Element { id, tag };
        }
    }

    /// The adoption agency algorithm, for an end tag (or `<a>`, `<nobr>`) named `subject`.
    /// Answers whether the tag is to be treated as any other end tag instead.
    #[allow(clippy::too_many_lines)]
    pub(super) fn adoption(&mut self, dom: &mut Dom, subject: &str) -> bool {
        if self.current().is(subject) {
            let id = self.current().id;
            if self.formatting_position(id).is_none() {
                self.stack.pop();
                return false;
            }
        }
        for _ in 0..8 {
            let mut found = None;
            for (index, entry) in self.formatting.iter().enumerate().rev() {
                match entry {
                    Entry::Marker => break,
                    Entry::Element { tag, .. } if tag.name == subject => {
                        found = Some(index);
                        break;
                    }
                    Entry::Element { .. } => {}
                }
            }
            let Some(at) = found else {
                return true;
            };
            let Entry::Element { id: element, .. } = self.formatting[at] else {
                return true;
            };
            let Some(in_stack) = self.stack.iter().rposition(|open| open.id == element) else {
                self.formatting.remove(at);
                return false;
            };
            if !self.id_in_scope(element, Scope::Default) {
                return false;
            }
            let furthest = (in_stack + 1..self.stack.len()).find(|i| self.stack[*i].is_special());
            let Some(furthest) = furthest else {
                self.stack.truncate(in_stack);
                self.formatting.remove(at);
                return false;
            };
            let common = in_stack - 1;
            let furthest_id = self.stack[furthest].id;
            let mut bookmark = at;
            let mut node_index = furthest;
            let mut last_node = furthest_id;
            let mut inner = 0;
            loop {
                inner += 1;
                node_index -= 1;
                let node = self.stack[node_index].id;
                if node == element {
                    break;
                }
                let mut entry = self.formatting_position(node);
                if inner > 3
                    && let Some(position) = entry
                {
                    self.formatting.remove(position);
                    if position < bookmark {
                        bookmark -= 1;
                    }
                    entry = None;
                }
                let Some(position) = entry else {
                    self.stack.remove(node_index);
                    continue;
                };
                let Entry::Element { tag, .. } = self.formatting[position].clone() else {
                    continue;
                };
                let fresh = self.create_element(dom, &tag, Namespace::Html);
                self.stack.replace(
                    node_index,
                    Open {
                        id: fresh,
                        name: tag.name.clone(),
                        ns: Namespace::Html,
                        html_annotation: false,
                    },
                );
                self.formatting[position] = Entry::Element { id: fresh, tag };
                if last_node == furthest_id {
                    bookmark = position + 1;
                }
                dom.append(fresh, last_node);
                last_node = fresh;
            }
            let (parent, before) = self.place(dom, Some(common));
            dom.insert_before(parent, last_node, before);
            let Some(position) = self.formatting_position(element) else {
                return false;
            };
            let Entry::Element { tag, .. } = self.formatting[position].clone() else {
                return false;
            };
            let fresh = self.create_element(dom, &tag, Namespace::Html);
            for child in dom.children(furthest_id).to_vec() {
                dom.append(fresh, child);
            }
            dom.append(furthest_id, fresh);
            self.formatting.remove(position);
            if position < bookmark {
                bookmark -= 1;
            }
            let bookmark = bookmark.min(self.formatting.len());
            self.formatting.insert(
                bookmark,
                Entry::Element {
                    id: fresh,
                    tag: tag.clone(),
                },
            );
            if let Some(old) = self.stack.iter().position(|open| open.id == element) {
                self.stack.remove(old);
            }
            let below = self
                .stack
                .iter()
                .position(|open| open.id == furthest_id)
                .map_or(self.stack.len(), |i| i + 1);
            self.stack.insert(
                below,
                Open {
                    id: fresh,
                    name: tag.name,
                    ns: Namespace::Html,
                    html_annotation: false,
                },
            );
        }
        false
    }
}
