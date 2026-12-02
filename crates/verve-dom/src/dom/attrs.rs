//! A node's attributes, classes and inline style: written, read and logged for the observers.

use super::{AttrChange, Dom, Mutation, Namespace, Node, NodeId, parse_style};
use crate::field::Draft;

impl Dom {
    pub fn set_attr(&mut self, id: NodeId, name: &str, value: &str) {
        let name = if self.get(id).is_some_and(|n| n.namespace == Namespace::Html) {
            name.to_ascii_lowercase()
        } else {
            name.to_owned()
        };
        let old = if self.record_mutations || self.watch_attrs {
            self.get_attr(id, &name)
        } else {
            None
        };
        let Some(node) = self.node_mut(id) else {
            return;
        };
        let mut saw_inherit = false;
        match name.as_str() {
            "class" => {
                node.classes = value.split_whitespace().map(str::to_owned).collect();
                // An empty `class=""` is an attribute still.
                upsert(&mut node.attrs, "class", "");
            }
            "style" => {
                let (style, important) = parse_style(value);
                saw_inherit = style
                    .iter()
                    .any(|(_, v)| v.trim().eq_ignore_ascii_case("inherit"));
                node.style = style;
                node.important = important;
                upsert(&mut node.attrs, "style", "");
            }
            "value" if node.draft.is_some() => {
                // The default value: what the field shows until something is typed or set.
                upsert(&mut node.attrs, &name, value);
                if !node.dirty_value {
                    node.draft = Some(Draft::new(value));
                }
            }
            "checked" if node.tag() == Some("input") => {
                upsert(&mut node.attrs, &name, value);
                if !node.dirty_checked {
                    node.checked = true;
                }
            }
            _ => upsert(&mut node.attrs, &name, value),
        }
        if saw_inherit {
            self.inline_inherit = true;
        }
        if matches!(name.as_str(), "src" | "srcdoc") && !self.is_blank_iframe(id) {
            self.detach_iframe_document(id);
        }
        self.note_slot_input(Some(&name));
        if name == "style" {
            self.mark_style(id);
        } else {
            self.mark(id);
        }
        self.log_attr(id, &name, old.clone(), Some(value.to_owned()));
        self.record(Mutation::Attributes {
            target: id,
            name,
            old,
        });
    }

    fn log_attr(&mut self, id: NodeId, name: &str, old: Option<String>, new: Option<String>) {
        if self.watch_attrs {
            let name = name.to_owned();
            self.attr_log.push(AttrChange {
                node: id,
                name,
                old,
                new,
            });
        }
    }

    pub fn remove_attr(&mut self, id: NodeId, name: &str) {
        let name = if self.get(id).is_some_and(|n| n.namespace == Namespace::Html) {
            name.to_ascii_lowercase()
        } else {
            name.to_owned()
        };
        let old = self.get_attr(id, &name);
        if old.is_none() {
            return;
        }
        self.attr_ids.forget(id, &name);
        if let Some(node) = self.node_mut(id) {
            match name.as_str() {
                "class" => node.classes.clear(),
                "style" => {
                    node.style.clear();
                    node.important.clear();
                }
                "checked" if node.tag() == Some("input") && !node.dirty_checked => {
                    node.checked = false
                }
                _ => {}
            }
            node.attrs.retain(|(key, _)| *key != name);
            if name == "style" {
                self.mark_style(id);
            } else {
                self.mark(id);
            }
        }
        if matches!(name.as_str(), "src" | "srcdoc") && !self.is_blank_iframe(id) {
            self.detach_iframe_document(id);
        }
        self.note_slot_input(Some(&name));
        self.log_attr(id, &name, old.clone(), None);
        self.record(Mutation::Attributes {
            target: id,
            name,
            old,
        });
    }

    /// The attribute as `getAttribute` answers it, `class` and `style` included.
    pub fn get_attr(&self, id: NodeId, name: &str) -> Option<String> {
        let node = self.get(id)?;
        let lower;
        let name = if node.namespace == Namespace::Html {
            lower = name.to_ascii_lowercase();
            lower.as_str()
        } else {
            name
        };
        match name {
            "class" => node.attr("class").map(|_| node.classes.join(" ")),
            "style" => node.attr("style").map(|_| style_text(node)),
            other => node.attr(other).map(str::to_owned),
        }
    }

    /// Every attribute, `class` and `style` as their text, in the order they were set.
    pub fn attributes(&self, id: NodeId) -> Vec<(String, String)> {
        let Some(node) = self.get(id) else {
            return Vec::new();
        };
        node.attrs
            .iter()
            .map(|(key, value)| match key.as_str() {
                "class" => (key.clone(), node.classes.join(" ")),
                "style" => (key.clone(), style_text(node)),
                _ => (key.clone(), value.clone()),
            })
            .collect()
    }

    /// Changes the classes with `f`, as one change to the `class` attribute.
    pub fn change_classes(&mut self, id: NodeId, f: impl FnOnce(&mut Vec<String>)) {
        let old = self.get_attr(id, "class");
        let Some(node) = self.node_mut(id) else {
            return;
        };
        let before = node.classes.clone();
        f(&mut node.classes);
        if node.classes == before && node.attr("class").is_some() {
            return;
        }
        upsert(&mut node.attrs, "class", "");
        self.mark(id);
        self.record(Mutation::Attributes {
            target: id,
            name: "class".into(),
            old,
        });
    }

    pub fn add_class(&mut self, id: NodeId, class: &str) {
        if class.is_empty() {
            return;
        }
        self.change_classes(id, |classes| {
            if !classes.iter().any(|c| c == class) {
                classes.push(class.to_owned());
            }
        });
    }

    pub fn remove_class(&mut self, id: NodeId, class: &str) {
        if !self.get(id).is_some_and(|n| n.has_class(class)) {
            return;
        }
        self.change_classes(id, |classes| classes.retain(|c| c != class));
    }

    /// Sets one inline property — an empty value takes it away — as `style.setProperty` does.
    pub fn set_style(&mut self, id: NodeId, property: &str, value: &str) {
        self.set_style_important(id, property, value, false);
    }

    pub fn set_style_important(
        &mut self,
        id: NodeId,
        property: &str,
        value: &str,
        important: bool,
    ) {
        let old = self.get_attr(id, "style");
        let Some(node) = self.node_mut(id) else {
            return;
        };
        if value.is_empty() {
            if node.style_value(property).is_none() {
                return;
            }
            node.style.retain(|(k, _)| k != property);
            node.important.retain(|k| k != property);
        } else {
            if node.style_value(property) == Some(value)
                && node.important.iter().any(|k| k == property) == important
            {
                return;
            }
            // Setting a property that is there takes it from its place to the end, as
            // CSSOM's "set a CSS declaration" does, so the later of two names in one logical
            // group (`margin-left`, `margin-inline-start`) wins.
            node.style.retain(|(k, _)| k != property);
            node.style.push((property.to_owned(), value.to_owned()));
            node.important.retain(|k| k != property);
            if important {
                node.important.push(property.to_owned());
            }
        }
        upsert(&mut node.attrs, "style", "");
        if value.trim().eq_ignore_ascii_case("inherit") {
            self.inline_inherit = true;
        }
        self.mark_style(id);
        self.record(Mutation::Attributes {
            target: id,
            name: "style".into(),
            old,
        });
    }
}

pub(super) fn upsert(list: &mut Vec<(String, String)>, key: &str, value: &str) {
    match list.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = value.to_owned(),
        None => list.push((key.to_owned(), value.to_owned())),
    }
}

/// The inline style as `style="…"` writes it.
fn style_text(node: &Node) -> String {
    node.style
        .iter()
        .map(|(k, v)| {
            if node.important.contains(k) {
                format!("{k}: {v} !important;")
            } else {
                format!("{k}: {v};")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
