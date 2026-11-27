//! Which form controls are disabled: by their own `disabled`, or by a `<fieldset disabled>`
//! around them (P32).

use crate::dom::{Dom, Node, NodeId};

impl Dom {
    /// Whether the form control `id` is disabled: by its own `disabled`, or by a `<fieldset
    /// disabled>` around it, unless it is in that fieldset's first `<legend>` (HTML's rule,
    /// which Chromium follows).
    pub fn is_disabled(&self, id: NodeId) -> bool {
        if self.get(id).is_some_and(|n| n.attr("disabled").is_some()) {
            return true;
        }
        let tag = |node: NodeId| self.get(node).and_then(Node::tag);
        let (mut inside, mut at) = (id, self.parent(id));
        while let Some(up) = at {
            let off = tag(up) == Some("fieldset")
                && self.get(up).is_some_and(|n| n.attr("disabled").is_some());
            let first_legend = self
                .children(up)
                .iter()
                .copied()
                .find(|c| tag(*c) == Some("legend"));
            if off && first_legend != Some(inside) {
                return true;
            }
            (inside, at) = (up, self.parent(up));
        }
        false
    }
}
