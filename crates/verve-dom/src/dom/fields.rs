//! What a person has put in a field: the typed text, the chosen options, a checkbox ticked.

use super::{Dom, Node, NodeId};
use crate::field::Draft;

impl Dom {
    /// 仅在冻结前检查仍连在文档上的表单。直接遍历槽位，覆盖子文档和影子树，
    /// 不构建整棵树的节点列表，也不把字段内容交给宿主。
    pub fn has_form_draft(&self) -> bool {
        use crate::controls::input_value::{Facets, Mode, mode, sanitize, type_of};

        if self
            .files
            .iter()
            .any(|(&id, files)| !files.is_empty() && self.is_connected(id))
        {
            return true;
        }
        (0..self.slots.len()).any(|index| {
            let Some(slot) = self.slots.get(index).filter(|slot| slot.connected) else {
                return false;
            };
            let Some(node) = &slot.node else {
                return false;
            };
            if !node.dirty_value() && !node.dirty_checked() && node.selected().is_none() {
                return false;
            }
            let id = super::join(index, slot.generation);
            match node.tag() {
                Some("textarea") if node.dirty_value() => node
                    .draft()
                    .is_some_and(|draft| draft.text() != self.text_content(id)),
                Some("input") => {
                    let kind = type_of(node.attr("type"));
                    match mode(&kind) {
                        Mode::DefaultOn => {
                            node.dirty_checked() && node.checked() != node.attr("checked").is_some()
                        }
                        Mode::Value if node.dirty_value() && kind == "range" => {
                            self.range_value(id) != self.range_value_from(id, false)
                        }
                        Mode::Value if node.dirty_value() => node.draft().is_some_and(|draft| {
                            let default = node.attr("value").unwrap_or_default();
                            draft.text() != default
                                && draft.text() != sanitize(&kind, default, Facets::of(self, id))
                        }),
                        _ => false,
                    }
                }
                Some("option") if node.dirty_checked() => {
                    node.checked() != node.attr("selected").is_some()
                        && self
                            .select_of_option(id)
                            .is_some_and(|select| self.get_attr(select, "multiple").is_some())
                }
                Some("select") if node.attr("multiple").is_none() => {
                    let options = self.options(id);
                    let default = options
                        .iter()
                        .copied()
                        .find(|&o| self.get_attr(o, "selected").is_some())
                        .or_else(|| {
                            (!self.is_list_select(id))
                                .then(|| {
                                    options.iter().copied().find(|&o| !self.option_disabled(o))
                                })
                                .flatten()
                        });
                    self.selected_option(id) != default
                }
                _ => false,
            }
        })
    }

    /// What is in a field: the typed text of an `<input>` or `<textarea>`, the chosen option's
    /// value of a `<select>`.
    pub fn value(&self, id: NodeId) -> String {
        let Some(node) = self.get(id) else {
            return String::new();
        };
        if node.tag() == Some("textarea") && !node.dirty_value() {
            return self.text_content(id);
        }
        // A range keeps what was set in its draft apart from the default in its attribute.
        if node.tag() == Some("input") && crate::bind::element::input_type(self, id) == "range" {
            return self.range_value(id);
        }
        if let Some(draft) = node.draft() {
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
            let found = (self.options(id).into_iter()).find(|o| self.option_value(*o) == value);
            let changed = self.selected_option(id) != found || found.is_none();
            if let Some(node) = self.node_mut(id) {
                node.set_selected(Some(found.map_or(usize::MAX, |o| o as usize)));
            }
            self.set_option_dirty(id, found);
            self.mark(id);
            return changed;
        }
        let Some(node) = self.node_mut(id) else {
            return false;
        };
        let changed = match node.draft_mut() {
            Some(draft) => {
                let changed = draft.text() != value;
                if changed {
                    let mut fresh = Draft::new(value);
                    fresh.place(value.len());
                    *draft = fresh;
                }
                node.set_dirty_value(true);
                changed
            }
            None => {
                let changed = node.attr("value") != Some(value);
                node.element_mut().upsert_attr("value", value);
                changed
            }
        };
        if changed {
            self.mark(id);
        }
        changed
    }

    /// A `<select>`'s list of options, in order: its own, those in its `<optgroup>`s, and those
    /// in the elements a customizable select wraps them in — but none under a `<select>`, a
    /// `<datalist>` or an `<hr>` inside it, nor inside an option or a group in a group.
    pub fn options(&self, id: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack: Vec<(NodeId, bool)> = self
            .children(id)
            .iter()
            .rev()
            .map(|c| (*c, false))
            .collect();
        while let Some((node, in_group)) = stack.pop() {
            let tag = self.get(node).and_then(Node::tag);
            match tag {
                Some("option") => out.push(node),
                Some("select" | "datalist" | "hr" | "selectedcontent") | None => {}
                Some("optgroup") if in_group => {}
                Some(tag) => {
                    let in_group = in_group || tag == "optgroup";
                    stack.extend(self.children(node).iter().rev().map(|c| (*c, in_group)));
                }
            }
        }
        out
    }

    /// The `<select>` whose list of options holds `option`, by the rules of
    /// [`Dom::options`] read upwards.
    pub fn select_of_option(&self, option: NodeId) -> Option<NodeId> {
        let mut groups = 0;
        let mut at = self.parent(option);
        while let Some(node) = at {
            match self.get(node).and_then(Node::tag) {
                Some("select") => return Some(node),
                Some("datalist" | "hr" | "option" | "selectedcontent") | None => return None,
                Some("optgroup") if groups == 1 => return None,
                Some("optgroup") => groups += 1,
                Some(_) => {}
            }
            at = self.parent(node);
        }
        None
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

    /// Whether an option cannot be chosen: it is disabled, or its `<optgroup>` is: the nearest
    /// one around it, through the elements a customizable select wraps options in, but not
    /// through an `<hr>`, an option, a `<datalist>` or a `<select>`.
    pub fn option_disabled(&self, option: NodeId) -> bool {
        let has = |id: NodeId| self.get(id).is_some_and(|n| n.attr("disabled").is_some());
        if has(option) {
            return true;
        }
        let mut at = self.parent(option);
        while let Some(node) = at {
            match self.get(node).and_then(Node::tag) {
                Some("optgroup") => return has(node),
                Some("select" | "option" | "hr" | "datalist") | None => return false,
                Some(_) => at = self.parent(node),
            }
        }
        false
    }

    /// An option's own selectedness: what a script set it to, or else its `selected`
    /// attribute.
    pub fn option_own_selectedness(&self, option: NodeId) -> bool {
        self.get(option).is_some_and(|n| {
            if n.dirty_checked() {
                n.checked()
            } else {
                n.attr("selected").is_some()
            }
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

    /// The radio buttons of `id`'s group: the same `name`, in the same form (or none).
    pub fn radio_group(&self, id: NodeId) -> Vec<NodeId> {
        let Some(name) = self.get_attr(id, "name").filter(|n| !n.is_empty()) else {
            return vec![id];
        };
        let form = |n: NodeId| {
            let mut at = self.parent(n);
            while let Some(p) = at {
                if self.get(p).and_then(|x| x.tag()) == Some("form") {
                    return Some(p);
                }
                at = self.parent(p);
            }
            None
        };
        let own_form = form(id);
        let root = own_form.unwrap_or_else(|| self.root_of(id));
        self.descendants(root)
            .into_iter()
            .filter(|n| {
                self.get(*n).is_some_and(|x| {
                    x.tag() == Some("input")
                        && x.attr("type")
                            .is_some_and(|t| t.eq_ignore_ascii_case("radio"))
                        && x.attr("name") == Some(name.as_str())
                }) && form(*n) == own_form
            })
            .collect()
    }

    /// Chooses the `index`th option of a `<select>`.
    pub fn select_index(&mut self, select: NodeId, index: Option<usize>) {
        let chosen = index.and_then(|i| self.options(select).get(i).copied());
        if let Some(node) = self.node_mut(select) {
            node.set_selected(Some(chosen.map_or(usize::MAX, |o| o as usize)));
        }
        self.set_option_dirty(select, chosen);
        self.mark(select);
    }

    /// A script chose `option` in `select`: its selectedness is set and dirty, so its `selected`
    /// attribute no longer moves the choice; the select's other options are no longer set.
    fn set_option_dirty(&mut self, select: NodeId, option: Option<NodeId>) {
        for other in self.options(select) {
            if let Some(node) = self.node_mut(other) {
                if Some(other) == option {
                    node.set_checked(true);
                    node.set_dirty_checked(true);
                } else {
                    node.set_checked(false);
                }
            }
        }
    }

    /// HTML's option insertion steps, for `nodes` just put in the tree: an option that joins a
    /// single-choice select's options with its selectedness set becomes the select's choice; of
    /// several joining at once, the last.
    pub(crate) fn options_inserted(&mut self, nodes: &[NodeId]) {
        // Only an option whose way up to its select passes through an inserted node can have a
        // new select: one in an inserted select, or in a tree put somewhere under a select. A
        // tree put anywhere else is not walked: walking each one made building a deep tree one
        // parent at a time quadratic.
        let mut chosen = Vec::new();
        for node in nodes {
            let walk = match self.get(*node).and_then(Node::tag) {
                Some("option" | "select") => true,
                Some(_) => !self.children(*node).is_empty() && self.select_above(*node),
                None => false,
            };
            if walk {
                self.selected_options_in(*node, &mut chosen);
            }
        }
        for option in chosen {
            self.choose_option(option);
        }
    }

    /// Whether a `<select>` is above `node` with nothing between that an option's way up to
    /// its select stops at.
    fn select_above(&self, node: NodeId) -> bool {
        let mut at = self.parent(node);
        while let Some(id) = at {
            match self.get(id).and_then(Node::tag) {
                Some("select") => return true,
                Some("datalist" | "hr" | "option" | "selectedcontent") | None => return false,
                Some(_) => at = self.parent(id),
            }
        }
        false
    }

    /// Adds to `out`, in tree order, the options with their selectedness set in the tree at
    /// `root` that a select above `root`, or `root` itself, could hold.
    fn selected_options_in(&self, root: NodeId, out: &mut Vec<NodeId>) {
        let mut stack = vec![root];
        while let Some(at) = stack.pop() {
            match self.get(at).and_then(Node::tag) {
                Some("option") => {
                    if self.option_own_selectedness(at) {
                        out.push(at);
                    }
                }
                Some("select") if at != root => {}
                Some("datalist" | "hr" | "selectedcontent") | None => {}
                Some(_) => stack.extend(self.children(at).iter().rev().copied()),
            }
        }
    }

    /// Makes `option` its select's choice, when the select has a single one.
    fn choose_option(&mut self, option: NodeId) {
        let Some(select) = self.select_of_option(option) else {
            return;
        };
        if self.get_attr(select, "multiple").is_some() {
            return;
        }
        if let Some(node) = self.node_mut(select) {
            node.set_selected(Some(option as usize));
        }
        self.mark(select);
    }

    /// An option's `selected` attribute came (`on`) or went: unless a script set the option's
    /// selectedness, the option becomes its select's choice, or stops being it.
    pub(crate) fn option_selected_attr_changed(&mut self, option: NodeId, on: bool) {
        let clean = self.get(option).is_some_and(|n| {
            n.namespace == super::Namespace::Html && n.tag() == Some("option") && !n.dirty_checked()
        });
        if !clean {
            return;
        }
        if on {
            self.choose_option(option);
            return;
        }
        let Some(select) = self.select_of_option(option) else {
            return;
        };
        if self.get(select).and_then(|n| n.selected()) == Some(option as usize)
            && let Some(node) = self.node_mut(select)
        {
            node.set_selected(None);
            self.mark(select);
        }
    }
}
