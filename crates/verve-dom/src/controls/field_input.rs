//! Text and choices an embedder puts into the document as a person would: typed, edited into a
//! field, or picked from a drop-down.

use verve::native::js_text;

use crate::dom::NodeId;
use crate::{Document, Draft, Key, bind};

impl Document {
    /// Text typed key by key into whatever has the focus: each character's `keydown`,
    /// `keypress`, `beforeinput`, `input` and `keyup`, as a person's typing makes them.
    pub fn type_text(&self, runtime: &mut verve::Runtime, text: &str) {
        for c in text.chars() {
            let key = if c == '\n' {
                Key::named("Enter")
            } else {
                Key::char(c)
            };
            self.key_down(runtime, &key);
            self.key_up(runtime, &key);
        }
    }

    /// Text put into the focused field at once — what an input method commits, or a paste:
    /// `beforeinput` and `input`, no keys.
    pub fn insert_text(&self, runtime: &mut verve::Runtime, text: &str) {
        let target = self.key_target();
        if self.is_text_field(target) {
            self.insert_into(runtime, target, text, "insertText");
        } else if let Some(host) = self.editable_host(target) {
            self.insert_into_host(runtime, host, text);
        }
        runtime.run_microtasks();
    }

    /// Does `edit` to a field's text — a drawer that edits fields itself (its own caret, its
    /// own input method) — and, when the text changed, dispatches the `input` event scripts
    /// hear (`onChange`, in React).
    pub fn edit_field(
        &self,
        runtime: &mut verve::Runtime,
        node: NodeId,
        edit: impl FnOnce(&mut Draft),
    ) {
        let changed = bind::node::with_dom(runtime.context(), |dom| {
            bind::element::ensure_draft(dom, node);
            let Some(draft) = dom.get_mut(node).and_then(|n| n.draft_mut()) else {
                return false;
            };
            let before = draft.text().to_owned();
            edit(draft);
            draft.text() != before
        });
        if changed {
            self.fire(
                runtime,
                node,
                "InputEvent",
                "input",
                &[("inputType", js_text("insertText"))],
            );
        }
        runtime.run_microtasks();
    }

    /// A field's text, caret and selection.
    pub fn draft(&self, node: NodeId) -> Option<Draft> {
        let node_id = node;
        let state = self.state.borrow();
        let node = state.dom.get(node)?;
        let draft = node.draft()?.clone();
        if !node.dirty_value() {
            return Some(Draft::new(state.dom.value(node_id)));
        }
        Some(draft)
    }

    /// A value the person changed, as the controls announce it: `input`, then `change`.
    pub(crate) fn fire_input_and_change(&self, runtime: &mut verve::Runtime, node: NodeId) {
        self.fire(runtime, node, "Event", "input", &[]);
        self.fire(runtime, node, "Event", "change", &[]);
    }

    /// The person is done with a field: its `change`.
    pub fn commit_field(&self, runtime: &mut verve::Runtime, node: NodeId) {
        self.fire(runtime, node, "Event", "change", &[]);
        runtime.run_microtasks();
    }

    /// One of a `<select>`'s options chosen, by its value: `input` and `change`.
    pub fn choose(&self, runtime: &mut verve::Runtime, select: NodeId, value: &str) {
        let changed = bind::node::with_dom(runtime.context(), |dom| dom.set_value(select, value));
        if changed {
            self.fire_input_and_change(runtime, select);
        }
        runtime.run_microtasks();
    }

    /// One of a `<select>`'s listed options chosen, by its index among the ones the list shows
    /// (hidden options are not counted): `input` and `change`. An option that cannot be chosen,
    /// or one that is already the chosen, is ignored, and so is any choice for a select without
    /// the focus: the pop-up is open only for the focused one, so that choice is stale (a reload
    /// may have given its number to another document's select).
    pub fn choose_option(&self, runtime: &mut verve::Runtime, select: NodeId, index: usize) {
        let changed = bind::node::with_dom(runtime.context(), |dom| {
            let option = *dom.listed_options(select).get(index)?;
            let select_off = dom.is_disabled(select) || dom.focused != Some(select);
            if select_off
                || dom.option_disabled(option)
                || dom.selected_option(select) == Some(option)
            {
                return None;
            }
            let at = dom.options(select).iter().position(|o| *o == option)?;
            dom.select_index(select, Some(at));
            Some(())
        });
        if changed.is_some() {
            self.fire_input_and_change(runtime, select);
        }
        runtime.run_microtasks();
    }
}
