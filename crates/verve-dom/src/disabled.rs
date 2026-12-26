//! Which form controls are disabled: by their own `disabled`, or by a `<fieldset disabled>`
//! around them (P32).

use crate::dom::{Dom, Namespace, Node, NodeId};

impl Dom {
    pub(crate) fn css_option_or_optgroup_disabled(&self, id: NodeId) -> bool {
        let Some(subject) = self
            .get(id)
            .filter(|node| node.namespace == Namespace::Html)
        else {
            return false;
        };
        match subject.tag() {
            Some("option" | "optgroup") => {}
            _ => return false,
        }
        if subject.attr("disabled").is_some() {
            return true;
        }

        if subject.tag() == Some("option") {
            let mut ancestor = self.parent(id);
            while let Some(node) = ancestor {
                let Some(element) = self.get(node) else {
                    return false;
                };
                if element.namespace == Namespace::Html {
                    match element.tag() {
                        Some("optgroup") => {
                            if element.attr("disabled").is_some() {
                                return true;
                            }
                            break;
                        }
                        Some("select" | "hr" | "datalist" | "option") => break,
                        _ => {}
                    }
                }
                ancestor = self.parent(node);
            }
        }

        let mut groups = 0;
        let mut ancestor = self.parent(id);
        while let Some(node) = ancestor {
            let Some(element) = self.get(node) else {
                return false;
            };
            if element.namespace == Namespace::Html {
                match element.tag() {
                    Some("select") => return self.is_disabled(node),
                    Some("datalist" | "hr" | "option" | "selectedcontent") => return false,
                    Some("optgroup") if groups == 1 => return false,
                    Some("optgroup") => groups += 1,
                    _ => {}
                }
            }
            ancestor = self.parent(node);
        }
        false
    }

    /// Whether the form control `id` is disabled: by its own `disabled`, or by a `<fieldset
    /// disabled>` around it, unless it is in that fieldset's first `<legend>` (HTML's rule,
    /// which Chromium follows).
    pub fn is_disabled(&self, id: NodeId) -> bool {
        if self.get(id).is_some_and(|n| n.attr("disabled").is_some()) {
            return true;
        }
        let tag = |node: NodeId| {
            self.get(node)
                .filter(|element| element.namespace == Namespace::Html)
                .and_then(Node::tag)
        };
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
