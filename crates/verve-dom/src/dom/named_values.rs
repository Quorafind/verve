//! How many of the arena's elements have each value as their `id` or `name` attribute. A
//! document, a `<form>` and an `HTMLCollection` have their elements' names as properties, and
//! a document's and a form's come before the methods of their prototypes: every
//! `document.createElement` asks whether some element is named `createElement`. With the
//! counts, a word no element has as its `id` or `name` is answered at once, without a walk.
//!
//! The counts are of every element the arena holds, in a document or not: an element counted
//! that is not where the question looks is found missing by the walk that follows.

use std::collections::HashMap;
use std::sync::Arc;

use super::{Dom, Node};

/// The attributes whose values name an element.
const NAMING: [&str; 2] = ["id", "name"];

/// How many elements have each value as their `id` or `name`: shared by the arena's snapshots
/// until it changes.
#[derive(Clone, Debug, Default)]
pub(super) struct NamedValues(Arc<HashMap<Box<str>, u32>>);

impl NamedValues {
    /// One more element has `value` as an `id` or a `name`.
    pub(super) fn add(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        let counts = Arc::make_mut(&mut self.0);
        match counts.get_mut(value) {
            Some(count) => *count += 1,
            None => {
                counts.insert(value.into(), 1);
            }
        }
    }

    /// One element fewer has `value` as an `id` or a `name`.
    pub(super) fn remove(&mut self, value: &str) {
        if !self.0.contains_key(value) {
            return;
        }
        let counts = Arc::make_mut(&mut self.0);
        if let Some(count) = counts.get_mut(value) {
            *count -= 1;
            if *count == 0 {
                counts.remove(value);
            }
        }
    }

    /// `node` came into the arena.
    pub(super) fn add_node(&mut self, node: &Node) {
        for name in NAMING {
            if let Some(value) = node.attr(name) {
                self.add(value);
            }
        }
    }

    /// `node` left the arena.
    pub(super) fn remove_node(&mut self, node: &Node) {
        for name in NAMING {
            if let Some(value) = node.attr(name) {
                self.remove(value);
            }
        }
    }

    fn contains(&self, value: &str) -> bool {
        self.0.contains_key(value)
    }
}

/// Whether setting or removing the attribute `name` changes what names an element.
pub(super) fn is_naming(name: &str) -> bool {
    NAMING.contains(&name)
}

impl Dom {
    /// Whether some element of the arena may have `value` as its `id` or `name`: when not,
    /// none has.
    pub fn may_be_named(&self, value: &str) -> bool {
        self.named_values.contains(value)
    }
}

#[cfg(test)]
mod tests {
    use crate::dom::Dom;

    #[test]
    fn counts_follow_the_ids_and_names_set_removed_and_freed() {
        let mut dom = Dom::new();
        let form = dom.create_element("form");
        assert!(!dom.may_be_named("f"));
        dom.set_attr(form, "name", "f");
        dom.set_attr(form, "id", "f");
        assert!(dom.may_be_named("f"));
        dom.remove_attr(form, "name");
        assert!(dom.may_be_named("f"));
        dom.set_attr(form, "id", "g");
        assert!(!dom.may_be_named("f") && dom.may_be_named("g"));
        let copy = dom.clone_node(form, true).expect("a copy");
        dom.free(form);
        assert!(dom.may_be_named("g"));
        dom.free(copy);
        assert!(!dom.may_be_named("g"));
    }
}
