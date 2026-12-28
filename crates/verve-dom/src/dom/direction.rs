//! HTML's directionality of an element, which `:dir()` matches: its `dir` attribute's, or with
//! `dir=auto` (and on `<bdi>`) the direction of the first strongly directional character in its
//! text, or in its value for a text field; else its parent's, through a shadow root to the
//! host; `ltr` at the root.

use super::{Dom, Namespace, NodeId, NodeKind};

/// The direction text runs in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TextDirection {
    Ltr,
    Rtl,
}

/// The input types whose `dir=auto` follows their value.
const AUTO_VALUE_TYPES: &[&str] = &[
    "hidden", "text", "search", "tel", "url", "email", "password", "submit", "reset", "button",
];

/// The direction `c` is strongly of: right to left for the letters of the scripts written so
/// (bidirectional types R and AL), left to right for other letters (type L); none for digits,
/// punctuation, spaces and marks.
fn strong(c: char) -> Option<TextDirection> {
    match c {
        '\u{200E}' => return Some(TextDirection::Ltr),
        '\u{200F}' | '\u{061C}' => return Some(TextDirection::Rtl),
        _ => {}
    }
    if !c.is_alphabetic() {
        return None;
    }
    let right_to_left = matches!(
        u32::from(c),
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF
    );
    Some(if right_to_left {
        TextDirection::Rtl
    } else {
        TextDirection::Ltr
    })
}

/// The direction of the first strongly directional character of `text`.
pub(super) fn first_strong(text: &str) -> Option<TextDirection> {
    text.chars().find_map(strong)
}

impl Dom {
    /// The directionality of the element `id`.
    pub fn directionality(&self, id: NodeId) -> TextDirection {
        let mut at = id;
        loop {
            if let Some(own) = self.own_direction(at) {
                return own;
            }
            let parent = match self.parent(at) {
                Some(parent) if self.is_shadow_root(parent) => self.shadow_host(parent),
                parent => parent,
            };
            match parent.filter(|p| self.get(*p).is_some_and(|n| n.is_element())) {
                Some(parent) => at = parent,
                None => return TextDirection::Ltr,
            }
        }
    }

    /// The `dir` keyword of the HTML element `id`, lower-cased, when it is one of the three.
    fn dir_state(&self, id: NodeId) -> Option<String> {
        let node = self.get(id).filter(|n| n.namespace == Namespace::Html)?;
        let dir = node.attr("dir")?.to_ascii_lowercase();
        matches!(dir.as_str(), "ltr" | "rtl" | "auto").then_some(dir)
    }

    /// The direction the element `id` has of its own, not from its parent.
    fn own_direction(&self, id: NodeId) -> Option<TextDirection> {
        let html = self.get(id).filter(|n| n.namespace == Namespace::Html);
        let tag = html.and_then(|n| n.tag());
        match self.dir_state(id).as_deref() {
            Some("ltr") => Some(TextDirection::Ltr),
            Some("rtl") => Some(TextDirection::Rtl),
            Some(_) => Some(self.auto_direction(id).unwrap_or(TextDirection::Ltr)),
            None if tag == Some("bdi") => {
                Some(self.auto_direction(id).unwrap_or(TextDirection::Ltr))
            }
            None if tag == Some("input") && crate::bind::element::input_type(self, id) == "tel" => {
                Some(TextDirection::Ltr)
            }
            None => None,
        }
    }

    /// HTML's auto directionality: from a text field's value, a slot's assigned nodes, or the
    /// text inside; `None` when none of them has a strongly directional character.
    fn auto_direction(&self, id: NodeId) -> Option<TextDirection> {
        let tag = self
            .get(id)
            .filter(|n| n.namespace == Namespace::Html)
            .and_then(|n| n.tag());
        let value = match tag {
            Some("textarea") => Some(self.value(id)),
            Some("input")
                if AUTO_VALUE_TYPES
                    .contains(&crate::bind::element::input_type(self, id).as_str()) =>
            {
                Some(self.input_value(id))
            }
            _ => None,
        };
        if let Some(value) = value {
            return match first_strong(&value) {
                Some(TextDirection::Rtl) => Some(TextDirection::Rtl),
                _ if !value.is_empty() => Some(TextDirection::Ltr),
                _ => None,
            };
        }
        if tag == Some("slot") && self.is_shadow_root(self.root_of(id)) {
            let assigned = self.assigned_nodes(id, false);
            if !assigned.is_empty() {
                return assigned.into_iter().find_map(|node| {
                    match self.get(node).map(|n| &n.kind) {
                        Some(NodeKind::Text(text)) => first_strong(text),
                        Some(NodeKind::Element(_)) if !self.skips_auto(node) => {
                            self.contained_direction(node)
                        }
                        _ => None,
                    }
                });
            }
        }
        self.contained_direction(id)
    }

    /// Whether the text of the element `id` takes no part in the auto directionality of what it
    /// is in: it has its own direction, or holds no text that is read as the page's.
    fn skips_auto(&self, id: NodeId) -> bool {
        let tag = self
            .get(id)
            .filter(|n| n.namespace == Namespace::Html)
            .and_then(|n| n.tag());
        matches!(tag, Some("bdi" | "script" | "style" | "textarea")) || self.dir_state(id).is_some()
    }

    /// HTML's contained text auto directionality: the first strongly directional character in
    /// the text under `id`, past what [`Dom::skips_auto`] leaves out; a slot in a shadow tree
    /// stands for its host's direction.
    fn contained_direction(&self, id: NodeId) -> Option<TextDirection> {
        let mut stack: Vec<NodeId> = self.children(id).iter().rev().copied().collect();
        while let Some(node) = stack.pop() {
            match self.get(node).map(|n| &n.kind) {
                Some(NodeKind::Text(text)) => {
                    if let Some(found) = first_strong(text) {
                        return Some(found);
                    }
                }
                Some(NodeKind::Element(_)) => {
                    if self.skips_auto(node) {
                        continue;
                    }
                    let html = self
                        .get(node)
                        .is_some_and(|n| n.namespace == Namespace::Html);
                    if html
                        && self.get(node).and_then(|n| n.tag()) == Some("slot")
                        && let root = self.root_of(node)
                        && self.is_shadow_root(root)
                    {
                        return self.shadow_host(root).map(|host| self.directionality(host));
                    }
                    stack.extend(self.children(node).iter().rev().copied());
                }
                _ => {}
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_have_the_direction_of_their_script() {
        assert_eq!(first_strong("  12 abc"), Some(TextDirection::Ltr));
        assert_eq!(first_strong("(\u{5D0})"), Some(TextDirection::Rtl));
        assert_eq!(first_strong("\u{661}\u{627}"), Some(TextDirection::Rtl));
        assert_eq!(first_strong("123 !?"), None);
    }
}
