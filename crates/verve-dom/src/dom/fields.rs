//! What a person has put in a field: the typed text, the chosen options, a checkbox ticked.

use super::attrs::upsert;
use super::{Dom, Node, NodeId};
use crate::field::Draft;

impl Dom {
    /// What is in a field: the typed text of an `<input>` or `<textarea>`, the chosen option's
    /// value of a `<select>`.
    pub fn value(&self, id: NodeId) -> String {
        let Some(node) = self.get(id) else {
            return String::new();
        };
        if node.tag() == Some("textarea") && !node.dirty_value {
            return self.text_content(id);
        }
        // A range keeps what was set in its draft apart from the default in its attribute.
        if node.tag() == Some("input") && crate::bind::element::input_type(self, id) == "range" {
            return self.range_value(id);
        }
        if let Some(draft) = &node.draft {
            return draft.text().to_owned();
        }
        if node.tag() == Some("select") {
            return self
                .selected_option(id)
                .map(|option| self.option_value(option))
                .unwrap_or_default();
        }
        node.attr("value").unwrap_or_default().to_owned()
    }

    /// Sets what is in a field, as setting `value` does: the caret goes to the end. Answers
    /// whether it changed.
    pub fn set_value(&mut self, id: NodeId, value: &str) -> bool {
        if self.get(id).and_then(|n| n.tag()) == Some("select") {
            let options = self.options(id);
            let index = options.iter().position(|o| self.option_value(*o) == value);
            let changed = self.get(id).and_then(|n| n.selected) != index || index.is_none();
            if let Some(node) = self.node_mut(id) {
                node.selected = index.or(Some(usize::MAX));
            }
            self.mark(id);
            return changed;
        }
        let Some(node) = self.node_mut(id) else {
            return false;
        };
        let changed = match &mut node.draft {
            Some(draft) => {
                let changed = draft.text() != value;
                if changed {
                    let mut fresh = Draft::new(value);
                    fresh.place(value.len());
                    *draft = fresh;
                }
                node.dirty_value = true;
                changed
            }
            None => {
                let changed = node.attr("value") != Some(value);
                upsert(&mut node.attrs, "value", value);
                changed
            }
        };
        if changed {
            self.mark(id);
        }
        changed
    }

    /// A `<select>`'s options, in order: its own and those in its `<optgroup>`s.
    pub fn options(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        for child in self.children(id) {
            match self.get(*child).and_then(Node::tag) {
                Some("option") => out.push(*child),
                Some("optgroup") => out.extend(
                    self.children(*child)
                        .iter()
                        .copied()
                        .filter(|c| self.get(*c).and_then(Node::tag) == Some("option")),
                ),
                _ => {}
            }
        }
        out
    }

    /// The options a list shows: all of them but the ones with the `hidden` attribute.
    pub fn listed_options(&self, select: NodeId) -> Vec<NodeId> {
        let mut options = self.options(select);
        options.retain(|option| {
            self.get(*option)
                .is_some_and(|n| n.attr("hidden").is_none())
        });
        options
    }

    /// Whether an option cannot be chosen: it is disabled, or its `<optgroup>` is.
    pub fn option_disabled(&self, option: NodeId) -> bool {
        let has = |id: NodeId| self.get(id).is_some_and(|n| n.attr("disabled").is_some());
        has(option)
            || self.parent(option).is_some_and(|parent| {
                self.get(parent).and_then(Node::tag) == Some("optgroup") && has(parent)
            })
    }

    /// An option's value: its `value` attribute, or its text.
    pub fn option_value(&self, option: NodeId) -> String {
        self.get(option).and_then(|n| n.attr("value")).map_or_else(
            || self.text_content(option).trim().to_owned(),
            str::to_owned,
        )
    }

    /// Whether `option` is chosen, as a `multiple` select or a drop-down holds it.
    pub fn option_chosen(&self, option: NodeId) -> bool {
        crate::bind::element::option_selected(self, option)
    }

    /// Chooses the `index`th option of a `<select>`.
    pub fn select_index(&mut self, select: NodeId, index: Option<usize>) {
        if let Some(node) = self.node_mut(select) {
            node.selected = Some(index.unwrap_or(usize::MAX));
        }
        self.mark(select);
    }
}
