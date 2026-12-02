//! Which attribute an `Attr` object stands for. An `Attr` is a snapshot, so what ties it to
//! the attribute it was taken from is a number given when the `Attr` was first asked for: the
//! attribute keeps it until the attribute is removed, and an attribute set again after that is
//! another one, as in the DOM.

use std::collections::HashMap;

use super::NodeId;

/// The numbers given to the attributes scripts have taken an `Attr` of.
#[derive(Clone, Debug, Default)]
pub(super) struct AttrIds {
    by_name: HashMap<(NodeId, String), u32>,
    by_number: HashMap<u32, (NodeId, String)>,
    last: u32,
}

impl AttrIds {
    /// The number of the attribute `name` of `id`, given now when it has none.
    pub(super) fn number_of(&mut self, id: NodeId, name: &str) -> u32 {
        if let Some(number) = self.by_name.get(&(id, name.to_owned())) {
            return *number;
        }
        self.last += 1;
        self.by_name.insert((id, name.to_owned()), self.last);
        self.by_number.insert(self.last, (id, name.to_owned()));
        self.last
    }

    /// The element and the name of the attribute `number` stands for, while it is there.
    pub(super) fn attribute(&self, number: u32) -> Option<&(NodeId, String)> {
        self.by_number.get(&number)
    }

    /// The attribute is gone: its number is of no attribute any more.
    pub(super) fn forget(&mut self, id: NodeId, name: &str) {
        if self.by_name.is_empty() {
            return;
        }
        if let Some(number) = self.by_name.remove(&(id, name.to_owned())) {
            self.by_number.remove(&number);
        }
    }
}

impl super::Dom {
    /// The number that stands for the attribute `name` of `id`: what an `Attr` of it keeps.
    pub fn attr_number(&mut self, id: NodeId, name: &str) -> u32 {
        // An HTML element's attribute names are lower case, as `set_attr` keeps them.
        let html = self
            .get(id)
            .is_some_and(|n| n.namespace == super::Namespace::Html);
        let name = if html {
            name.to_ascii_lowercase()
        } else {
            name.to_owned()
        };
        self.attr_ids.number_of(id, &name)
    }

    /// The element and the name of the attribute a number stands for, while it is there.
    pub fn attribute_numbered(&self, number: u32) -> Option<(NodeId, String)> {
        self.attr_ids.attribute(number).cloned()
    }
}
