//! HTML Popover API state and top-layer stack management (HTML §6.12).
//!
//! Tracks open popovers, invoker relationships, ancestor nesting for `popover="auto"`,
//! `:popover-open` matching, and cleanup on DOM disconnect or attribute mutation.

use std::collections::{HashMap, HashSet};

use super::{Dom, Namespace, NodeId};

/// Parsed state of the HTML `popover` content attribute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopoverState {
    /// `popover` or `popover=""` or `popover="auto"`: light-dismissable and mutually exclusive
    /// except for nested ancestor popovers.
    Auto,
    /// `popover="manual"` or any invalid keyword value: explicitly opened/closed only.
    Manual,
    /// `popover="hint"`: subordinate light-dismissable hint popover.
    Hint,
}

/// Document-level popover tracking stored on [`Dom`].
#[derive(Clone, Debug, Default)]
pub(crate) struct Popovers {
    /// Open popovers in show order (bottom to top).
    showing: Vec<NodeId>,
    /// Optional invoker element recorded when a popover was shown.
    invokers: HashMap<NodeId, NodeId>,
}

impl PopoverState {
    /// Parses a `popover` attribute value per HTML §6.12 (invalid value default is `Manual`).
    pub fn from_attr(value: &str) -> Self {
        if value.is_empty() || value.eq_ignore_ascii_case("auto") {
            Self::Auto
        } else if value.eq_ignore_ascii_case("hint") {
            Self::Hint
        } else {
            Self::Manual
        }
    }
}

impl Dom {
    /// The popover state of `id`, or `None` if `id` is not an HTML element with a `popover`
    /// attribute.
    pub fn popover_state(&self, id: NodeId) -> Option<PopoverState> {
        let node = self.get(id)?;
        if !node.is_element() || node.namespace != Namespace::Html {
            return None;
        }
        node.attr("popover").map(PopoverState::from_attr)
    }

    /// Whether `id` is currently connected and showing as a popover (`:popover-open`).
    pub fn is_popover_open(&self, id: NodeId) -> bool {
        self.is_connected(id) && self.popovers.showing.contains(&id)
    }

    /// Whether `id` matches CSS `:modal` (in the top layer as a modal dialog or fullscreen
    /// element, but not as a non-modal popover).
    pub fn is_modal(&self, id: NodeId) -> bool {
        self.is_in_top_layer(id) && !self.is_popover_open(id)
    }

    /// Currently showing popovers, bottom to top.
    pub fn open_popovers(&self) -> &[NodeId] {
        &self.popovers.showing
    }

    /// Marks `id` as showing in the popover stack and pushes it to the HTML top layer.
    pub(crate) fn open_popover_state(&mut self, id: NodeId, invoker: Option<NodeId>) {
        if !self.popovers.showing.contains(&id) {
            self.popovers.showing.push(id);
        }
        if let Some(source) = invoker {
            self.popovers.invokers.insert(id, source);
        } else {
            self.popovers.invokers.remove(&id);
        }
        self.push_top_layer(id);
    }

    /// Removes `id` from the popover stack and HTML top layer. Returns whether it was open.
    pub(crate) fn close_popover_state(&mut self, id: NodeId) -> bool {
        self.popovers.invokers.remove(&id);
        if let Some(pos) = self.popovers.showing.iter().position(|&n| n == id) {
            self.popovers.showing.remove(pos);
            self.remove_top_layer(id);
            true
        } else {
            false
        }
    }

    /// The topmost open light-dismissable (`auto` or `hint`) popover, if any.
    pub(crate) fn topmost_auto_popover(&self) -> Option<NodeId> {
        self.popovers.showing.iter().rev().copied().find(|&id| {
            self.is_connected(id)
                && matches!(
                    self.popover_state(id),
                    Some(PopoverState::Auto | PopoverState::Hint)
                )
        })
    }

    /// Finds the highest open `auto` popover in the stack that is an ancestor of `target` (or of
    /// `invoker`), walking across shadow boundaries and recorded invoker chains (HTML §6.12.2).
    pub(crate) fn topmost_popover_ancestor(
        &self,
        target: NodeId,
        invoker: Option<NodeId>,
        include_self: bool,
    ) -> Option<NodeId> {
        let mut best: Option<(usize, NodeId)> = None;
        let mut consider = |candidate: NodeId| {
            if !self.is_connected(candidate)
                || self.popover_state(candidate) != Some(PopoverState::Auto)
            {
                return;
            }
            if let Some(pos) = self.popovers.showing.iter().position(|&n| n == candidate)
                && best.is_none_or(|(best_pos, _)| pos > best_pos)
            {
                best = Some((pos, candidate));
            }
        };

        let mut visited = HashSet::new();
        let mut queue = Vec::new();
        if include_self {
            queue.push(target);
        } else if let Some(parent) = self.flat_parent_or_host(target) {
            queue.push(parent);
        }
        if let Some(source) = invoker {
            queue.push(source);
        }
        while let Some(mut cur) = queue.pop() {
            loop {
                if !visited.insert(cur) {
                    break;
                }
                if cur != target || include_self {
                    consider(cur);
                }
                if include_self
                    && let Some(node) = self.get(cur)
                    && matches!(node.tag(), Some("button" | "input"))
                    && let Some(target_id) = node.attr("popovertarget")
                    && !target_id.is_empty()
                    && let Some(pop) = self.element_by_id(self.root_of(cur), target_id)
                {
                    consider(pop);
                }
                if let Some(&inv) = self.popovers.invokers.get(&cur)
                    && !visited.contains(&inv)
                {
                    queue.push(inv);
                }
                match self.flat_parent_or_host(cur) {
                    Some(next) => cur = next,
                    None => break,
                }
            }
        }
        best.map(|(_, id)| id)
    }

    /// Returns all open `auto`/`hint` popovers strictly above `ancestor` in the stack (or all of
    /// them when `ancestor` is `None`), ordered top-to-bottom (LIFO).
    pub(crate) fn auto_popovers_above(&self, ancestor: Option<NodeId>) -> Vec<NodeId> {
        let start = match ancestor {
            Some(anc) => match self.popovers.showing.iter().position(|&n| n == anc) {
                Some(pos) => pos + 1,
                None => 0,
            },
            None => 0,
        };
        self.popovers.showing[start..]
            .iter()
            .rev()
            .copied()
            .filter(|&id| {
                self.is_connected(id)
                    && matches!(
                        self.popover_state(id),
                        Some(PopoverState::Auto | PopoverState::Hint)
                    )
            })
            .collect()
    }

    /// Returns all open `hint` popovers strictly above `ancestor` in top-to-bottom order.
    pub(crate) fn hint_popovers_above(&self, ancestor: Option<NodeId>) -> Vec<NodeId> {
        let start = match ancestor {
            Some(anc) => match self.popovers.showing.iter().position(|&n| n == anc) {
                Some(pos) => pos + 1,
                None => 0,
            },
            None => 0,
        };
        self.popovers.showing[start..]
            .iter()
            .rev()
            .copied()
            .filter(|&id| {
                self.is_connected(id) && self.popover_state(id) == Some(PopoverState::Hint)
            })
            .collect()
    }

    /// Walks up to the parent node, crossing shadow roots to their host element.
    fn flat_parent_or_host(&self, id: NodeId) -> Option<NodeId> {
        self.parent(id).or_else(|| self.shadow_host(id))
    }

    /// Cleans up any open popovers inside a subtree being disconnected from the document.
    pub(crate) fn clean_popovers_on_unlink(&mut self, root: NodeId) {
        if self.popovers.showing.is_empty() {
            return;
        }
        let closing: Vec<NodeId> = self
            .popovers
            .showing
            .iter()
            .copied()
            .filter(|&id| self.contains(root, id))
            .collect();
        for id in closing {
            self.close_popover_state(id);
        }
        let dead_invokers: Vec<NodeId> = self
            .popovers
            .invokers
            .iter()
            .filter_map(|(&pop, &inv)| self.contains(root, inv).then_some(pop))
            .collect();
        for pop in dead_invokers {
            self.popovers.invokers.remove(&pop);
        }
    }

    /// Closes an open popover if its `popover` attribute state changed or was removed.
    pub(crate) fn popover_attr_changed(&mut self, id: NodeId, old_state: Option<PopoverState>) {
        if self.popovers.showing.contains(&id) && self.popover_state(id) != old_state {
            self.close_popover_state(id);
        }
    }

    /// Drops references to freed nodes during arena reclamation.
    pub(crate) fn clean_popovers_on_free(&mut self, gone: &HashSet<NodeId>) {
        self.popovers.showing.retain(|n| !gone.contains(n));
        self.popovers
            .invokers
            .retain(|k, v| !gone.contains(k) && !gone.contains(v));
    }
}
