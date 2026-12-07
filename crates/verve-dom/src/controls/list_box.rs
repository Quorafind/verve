//! A list box (`<select multiple>`, or `size` over 1): clicks, Ctrl and Shift clicks, drags and
//! keys, as Electron 39.8.10 does them (hidden window, a fresh one per case, CDP input; probe
//! `p32e/lb`).
//!
//! - A press picks the row under it at once: it alone, or with Ctrl toggled in (a list box that
//!   takes one option only picks it), or with Shift every row from the anchor to it, replacing
//!   the selection, and Ctrl+Shift does what Shift does (the union with the old selection was
//!   not what Electron showed). Moving with the button down reaches the selection from the
//!   anchor to the row under the pointer, and outside the box's rows it leaves it as it is. The
//!   page hears `input` and `change` once, after the `mouseup` and before the `click`, if the
//!   selection is not what the press found.
//! - Up, Down, Home, End, Page Up and Page Down (a page is the rows shown less one) pick one row;
//!   with Shift they reach from the anchor; with Ctrl they only move the active row. With no
//!   active row, Down and Page Down start above the first row and Up and Page Up below the last
//!   (Up picks the last row, Page Up the first). Space turns the active row on or off. A key
//!   that changes the selection gives `input` and `change`, and scrolls the box until the
//!   active row is in sight.
//! - Rows that are disabled are not picked and are passed over.
//! - Where the rows are (the first one's top, their height and the room they show in) is the
//!   layout's to say ([`Document::list_rows`]): a border, a padding or an author height moves
//!   them.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::dom::{Dom, NodeId};
use crate::{Document, Key, Pointer, ScrollRequest};

/// The option a `<select>` was last found to have chosen, and the [`Dom`] revision it was found
/// at: matching `:checked`, `selectedOptions` and the layout ask it for each of a select's
/// options, which would walk them all each time. Every change that can choose another option
/// marks a node and so moves the revision. A copy of the [`Dom`] starts without it, since a
/// copy changed apart from the original reaches the same revisions with other contents.
#[derive(Debug, Default)]
pub(crate) struct ChosenHint(Mutex<Option<(NodeId, u64, Option<NodeId>)>>);

impl Clone for ChosenHint {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Dom {
    /// The option a `<select>` has chosen. Only a drop-down shows its first option when nothing
    /// is chosen: a list box has no choice until a person or a `selected` attribute makes one.
    pub fn selected_option(&self, select: NodeId) -> Option<NodeId> {
        let hint = self.chosen_hint.0.lock().ok().and_then(|hint| *hint);
        if let Some((seen, revision, chosen)) = hint
            && seen == select
            && revision == self.revision
        {
            return chosen;
        }
        let chosen = self.find_selected_option(select);
        if let Ok(mut hint) = self.chosen_hint.0.lock() {
            *hint = Some((select, self.revision, chosen));
        }
        chosen
    }

    /// [`Dom::selected_option`], found from the options as they are.
    fn find_selected_option(&self, select: NodeId) -> Option<NodeId> {
        let options = self.options(select);
        match self.get(select)?.selected() {
            Some(usize::MAX) => None,
            Some(chosen) if options.contains(&(chosen as NodeId)) => Some(chosen as NodeId),
            // The first option marked selected (an option that joins later with its selectedness
            // set is chosen as it joins); else a drop-down shows its first option a person could
            // choose.
            _ => options
                .iter()
                .copied()
                .find(|o| self.option_own_selectedness(*o))
                .or_else(|| {
                    (!self.is_list_select(select))
                        .then(|| options.iter().copied().find(|o| !self.option_disabled(*o)))
                        .flatten()
                }),
        }
    }

    /// Whether `select` is a list box rather than a drop-down: it is `multiple`, or its `size`
    /// is over 1.
    pub(crate) fn is_list_select(&self, select: NodeId) -> bool {
        let rows = (self.get_attr(select, "size")).and_then(|text| text.trim().parse::<u32>().ok());
        self.get_attr(select, "multiple").is_some() || rows.is_some_and(|rows| rows > 1)
    }
}

/// The rows a page of `select` moves by: its `size` (4 for a `multiple` one), whatever the
/// box's own `height` (Electron 39.8.10, `p32g/pick`: a `size=4` box 200px high pages A, D, G).
fn shown_rows(dom: &Dom, select: NodeId) -> usize {
    let size = dom
        .get_attr(select, "size")
        .and_then(|text| text.trim().parse::<usize>().ok())
        .filter(|rows| *rows > 0);
    size.unwrap_or(if dom.get_attr(select, "multiple").is_some() {
        4
    } else {
        1
    })
}

/// The rows a list box was last pointed at: where Shift reaches from, and where the keys are.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Marks {
    anchor: usize,
    active: usize,
}

/// A press that is held on a list box.
#[derive(Clone, Debug)]
pub(crate) struct Hold {
    select: NodeId,
    /// What was selected before the press: `change` is owed if it differs when the button is up.
    before: Vec<bool>,
    /// A Ctrl press toggles one row and does not follow the pointer.
    follows: bool,
}

/// What the document keeps of its list boxes.
#[derive(Default)]
pub(crate) struct Lists {
    marks: HashMap<NodeId, Marks>,
    held: Option<Hold>,
    owed: Option<NodeId>,
}

impl Lists {
    /// Forgets the list boxes `gone`.
    pub(crate) fn forget(&mut self, gone: &std::collections::HashSet<NodeId>) {
        self.marks.retain(|select, _| !gone.contains(select));
        self.held = self.held.take().filter(|hold| !gone.contains(&hold.select));
        self.owed = self.owed.filter(|select| !gone.contains(select));
    }
}

/// Which listed options of `select` are selected.
fn chosen(dom: &Dom, select: NodeId) -> Vec<bool> {
    let listed = dom.listed_options(select);
    listed
        .iter()
        .map(|option| dom.option_chosen(*option))
        .collect()
}

/// Selects exactly the listed options of `select` that `on` says.
fn choose(dom: &mut Dom, select: NodeId, on: &[bool]) {
    for (option, on) in dom.listed_options(select).into_iter().zip(on) {
        if crate::bind::element::option_selected(dom, option) != *on {
            crate::bind::element::set_option_selected(dom, option, *on);
        }
    }
}

/// The rows from `a` to `b`, either way round, that can be picked.
fn between(dom: &Dom, listed: &[NodeId], (a, b): (usize, usize)) -> Vec<bool> {
    let (low, high) = (a.min(b), a.max(b));
    (0..listed.len())
        .map(|at| (low..=high).contains(&at) && !dom.option_disabled(listed[at]))
        .collect()
}

impl Document {
    /// Whether `node` is a list box that a person can change.
    pub(crate) fn is_listbox(&self, node: NodeId) -> bool {
        let state = self.state.borrow();
        let Some(found) = state.dom.get(node) else {
            return false;
        };
        found.tag() == Some("select")
            && state.dom.is_list_select(node)
            && !state.dom.is_disabled(node)
    }

    /// The list box a press at `target` is on, if there is one.
    fn listbox_under(&self, target: NodeId) -> Option<NodeId> {
        let select = {
            let state = self.state.borrow();
            let dom = &state.dom;
            std::iter::successors(Some(target), |node| dom.parent(*node))
                .find(|node| dom.get(*node).and_then(|n| n.tag()) == Some("select"))
        };
        select.filter(|select| self.is_listbox(*select))
    }

    /// The row of `select` under the viewport's `y`: the layout's rows, as they are scrolled.
    /// `None` where there is none: above or below the room the rows show in, or past the last.
    fn list_row_at(&self, select: NodeId, y: f32) -> Option<usize> {
        let rows = self.list_rows(select)?;
        let state = self.state.borrow();
        let count = state.dom.listed_options(select).len();
        let scrolled = state.scroll_offsets.get(&select).map_or(0., |at| at[1]);
        let inside = y - rows.top;
        let at = ((inside + scrolled) / rows.pitch).floor();
        (inside >= 0. && inside < rows.height && at >= 0. && (at as usize) < count)
            .then_some(at as usize)
    }

    /// The `<option>` a pointer event at the viewport's `y` is for when it landed on `target`, a
    /// list box or something in it: Chromium targets the row's option (Electron 39.8.10,
    /// `p32f/lb2`, `target`: `mousedown`, `mouseup` and `click` all say `OPTION`).
    pub(crate) fn option_under(&self, target: NodeId, y: f32) -> Option<NodeId> {
        let select = self.listbox_under(target)?;
        let row = self.list_row_at(select, y)?;
        self.state
            .borrow()
            .dom
            .listed_options(select)
            .get(row)
            .copied()
    }

    /// The primary button went down on `target`: if it is in a list box, the row under the
    /// pointer is picked. Answers whether it was.
    pub(crate) fn list_pressed(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        pointer: &Pointer,
    ) -> bool {
        let Some(select) = self.listbox_under(target) else {
            return false;
        };
        let Some(row) = self.list_row_at(select, pointer.y) else {
            return true;
        };
        let held = pointer.modifiers;
        let (before, multiple, anchor, disabled) = {
            let state = self.state.borrow();
            let dom = &state.dom;
            let before = chosen(dom, select);
            let listed = dom.listed_options(select);
            // Shift reaches from the row last pressed, or from the option chosen if none was.
            let marks = self.view.borrow().select.lists.marks.get(&select).copied();
            let kept = marks.map(|marks| marks.anchor);
            let anchor = kept.filter(|at| *at < listed.len());
            let first = before.iter().position(|on| *on);
            (
                before,
                dom.get_attr(select, "multiple").is_some(),
                anchor.or(first).unwrap_or(row),
                dom.option_disabled(listed[row]),
            )
        };
        if disabled {
            return true;
        }
        let toggle = multiple && (held.ctrl || held.meta) && !held.shift;
        let how = (multiple && held.shift, toggle);
        let on = self.pressed_selection(select, &before, (anchor, row), how);
        let marks = Marks {
            anchor: if how.0 { anchor } else { row },
            active: row,
        };
        let mut lists = self.view.borrow_mut();
        lists.select.lists.marks.insert(select, marks);
        lists.select.lists.held = Some(Hold {
            select,
            before,
            follows: !toggle,
        });
        drop(lists);
        crate::bind::node::with_dom(runtime.context(), |dom| choose(dom, select, &on));
        true
    }

    /// What a press on `row` selects of `select`: with Shift the rows from the anchor to it,
    /// replacing the selection (Ctrl+Shift does the same); with Ctrl alone the row turned on or
    /// off beside the rest; else the row alone.
    fn pressed_selection(
        &self,
        select: NodeId,
        before: &[bool],
        (anchor, row): (usize, usize),
        (range, toggle): (bool, bool),
    ) -> Vec<bool> {
        let state = self.state.borrow();
        let listed = state.dom.listed_options(select);
        if range {
            return between(&state.dom, &listed, (anchor, row));
        }
        if toggle {
            let mut together = before.to_vec();
            together[row] = !before[row];
            return together;
        }
        let mut only = vec![false; listed.len()];
        only[row] = true;
        only
    }

    /// The pointer moved with a press held on a list box: the selection reaches the row under it.
    pub(crate) fn list_moved(&self, runtime: &mut verve::Runtime, pointer: &Pointer) -> bool {
        let held = self.view.borrow().select.lists.held.clone();
        let Some(Hold {
            select, follows, ..
        }) = held
        else {
            return false;
        };
        if pointer.buttons & 1 == 0 {
            return false;
        }
        let Some(row) = self.list_row_at(select, pointer.y).filter(|_| follows) else {
            return true;
        };
        let on = {
            let state = self.state.borrow();
            let listed = state.dom.listed_options(select);
            let multiple = state.dom.get_attr(select, "multiple").is_some();
            let anchor = self
                .view
                .borrow()
                .select
                .lists
                .marks
                .get(&select)
                .map_or(row, |m| m.anchor);
            let from = if multiple { anchor } else { row };
            between(&state.dom, &listed, (from, row))
        };
        if let Some(marks) = self.view.borrow_mut().select.lists.marks.get_mut(&select) {
            marks.active = row;
        }
        crate::bind::node::with_dom(runtime.context(), |dom| choose(dom, select, &on));
        true
    }

    /// The button came up: `input` and `change` are owed if the selection is not what the press
    /// found ([`Document::list_changed`]).
    pub(crate) fn list_released(&self) {
        let held = self.view.borrow_mut().select.lists.held.take();
        let Some(Hold { select, before, .. }) = held else {
            return;
        };
        if chosen(&self.state.borrow().dom, select) != before {
            self.view.borrow_mut().select.lists.owed = Some(select);
        }
    }

    /// Fires what a released list box owes, after the `mouseup`.
    pub(crate) fn list_changed(&self, runtime: &mut verve::Runtime) {
        let owed = self.view.borrow_mut().select.lists.owed.take();
        if let Some(select) = owed {
            self.fire_input_and_change(runtime, select);
        }
    }

    /// A key on the focused list box `select`. Answers whether it is one a list box takes.
    pub(crate) fn list_key(&self, runtime: &mut verve::Runtime, select: NodeId, key: &Key) -> bool {
        let held = key.modifiers;
        let (before, listed, multiple, shown, marks) = {
            let state = self.state.borrow();
            let dom = &state.dom;
            let listed = dom.listed_options(select);
            // Rows kept from before the options changed may be gone.
            let marks = self.view.borrow().select.lists.marks.get(&select).copied();
            let marks = marks.filter(|m| m.active < listed.len() && m.anchor < listed.len());
            let multiple = dom.get_attr(select, "multiple").is_some();
            let shown = shown_rows(dom, select);
            (chosen(dom, select), listed, multiple, shown, marks)
        };
        let first_chosen = before.iter().position(|on| *on);
        let active = marks.map(|m| m.active).or(first_chosen);
        let anchor = marks.map(|m| m.anchor).or(first_chosen);
        let len = listed.len();
        let open = |at: usize| {
            let state = self.state.borrow();
            let disabled = |option: &NodeId| state.dom.option_disabled(*option);
            listed.get(at).is_some_and(|option| !disabled(option))
        };
        let page = shown.saturating_sub(1).max(1);
        // With no active row a search down starts at the first row and one up at the last
        // (Electron 39.8.10, `p32f/lb2`).
        let forward = |from: usize| (from..len).find(|at| open(*at));
        let backward = |until: usize| (0..until.min(len)).rev().find(|at| open(*at));
        let to = match key.key.as_str() {
            "ArrowDown" => Some(forward(active.map_or(0, |at| at + 1))),
            "ArrowUp" => Some(backward(active.unwrap_or(len))),
            "Home" => Some(forward(0)),
            "End" => Some(backward(len)),
            "PageDown" => {
                let last = len.saturating_sub(1);
                let to = active.map_or(page - 1, |at| at + page).min(last);
                Some(forward(to).or_else(|| backward(to)))
            }
            "PageUp" => {
                let to = active.map_or(0, |at| at.saturating_sub(page));
                Some(backward(to + 1).or_else(|| forward(to + 1)))
            }
            // Within a second of typing, Space belongs to the search (`list_typed`).
            " " if self.is_searching(select) && !held.ctrl => return false,
            " " => return self.list_toggle(runtime, select, active),
            _ => return false,
        };
        let Some(Some(to)) = to else {
            return true;
        };
        let base = anchor.unwrap_or(to);
        let on = {
            let state = self.state.borrow();
            if multiple && held.shift {
                between(&state.dom, &listed, (base, to))
            } else if multiple && held.ctrl {
                before.clone()
            } else {
                between(&state.dom, &listed, (to, to))
            }
        };
        let anchor = if multiple && (held.shift || held.ctrl) {
            base
        } else {
            to
        };
        // The borrow ends here: the page's handlers run next, and they may read geometry.
        let marks = Marks { anchor, active: to };
        self.view
            .borrow_mut()
            .select
            .lists
            .marks
            .insert(select, marks);
        self.list_apply(runtime, select, (&on, &before), to);
        true
    }

    /// Space: the active row is turned on or off.
    fn list_toggle(
        &self,
        runtime: &mut verve::Runtime,
        select: NodeId,
        active: Option<usize>,
    ) -> bool {
        let Some(at) = active else {
            return true;
        };
        let (before, listed) = {
            let state = self.state.borrow();
            (chosen(&state.dom, select), state.dom.listed_options(select))
        };
        if at >= listed.len() || self.state.borrow().dom.option_disabled(listed[at]) {
            return true;
        }
        let multiple = self
            .state
            .borrow()
            .dom
            .get_attr(select, "multiple")
            .is_some();
        let mut on = if multiple {
            before.clone()
        } else {
            vec![false; listed.len()]
        };
        on[at] = !before[at] || !multiple;
        self.list_apply(runtime, select, (&on, &before), at);
        true
    }

    /// Makes `on` the selection of `select` if it is not already, tells the page, and scrolls
    /// the row `active` into sight.
    fn list_apply(
        &self,
        runtime: &mut verve::Runtime,
        select: NodeId,
        (on, before): (&[bool], &[bool]),
        active: usize,
    ) {
        if on != before {
            crate::bind::node::with_dom(runtime.context(), |dom| choose(dom, select, on));
            self.fire_input_and_change(runtime, select);
        }
        self.reveal_row(runtime, select, active);
        runtime.run_microtasks();
    }

    /// Scrolls the box until row `row` is in it, by the least that does. The document does it
    /// itself, as it does a script's `scrollTop`, so the offset reads at once and `scroll` is heard.
    fn reveal_row(&self, runtime: &mut verve::Runtime, select: NodeId, row: usize) {
        let Some(rows) = self.list_rows(select) else {
            return;
        };
        let top = self
            .state
            .borrow()
            .scroll_offsets
            .get(&select)
            .map_or(0., |at| at[1]);
        let (from, to) = (row as f32 * rows.pitch, (row as f32 + 1.) * rows.pitch);
        let wanted = if from < top {
            from
        } else if to > top + rows.height {
            to - rows.height
        } else {
            return;
        };
        let scroll = ScrollRequest::To {
            node: select,
            left: None,
            top: Some(wanted),
        };
        crate::bind::element::request_scroll(runtime.context(), scroll);
    }

    /// Whether letters were typed at the list box `select` in the last second: a Space is then
    /// part of what is searched for (Electron 39.8.10, `p32g/pick`: `a`, Space, `c` pick `a c`).
    fn is_searching(&self, select: NodeId) -> bool {
        let view = self.view.borrow();
        matches!(&view.select.typing, Some((owner, typing))
            if *owner == select && typing.is_typing(std::time::Instant::now()))
    }

    /// A character typed at the focused list box, after its `keypress`: the option that starts
    /// with the letters typed in the last second is picked.
    pub(crate) fn list_typed(&self, runtime: &mut verve::Runtime, select: NodeId, text: &str) {
        if text == " " && !self.is_searching(select) {
            let active = self
                .view
                .borrow()
                .select
                .lists
                .marks
                .get(&select)
                .map(|m| m.active);
            self.list_toggle(runtime, select, active);
            return;
        }
        let now = std::time::Instant::now();
        let mut typing = match self.view.borrow_mut().select.typing.take() {
            Some((owner, typing)) if owner == select => typing,
            _ => crate::controls::select_keys::TypeAhead::default(),
        };
        let (before, to) = {
            let state = self.state.borrow();
            let dom = &state.dom;
            let listed = dom.listed_options(select);
            let before = chosen(dom, select);
            let current = before.iter().position(|on| *on);
            let labels: Vec<(String, bool)> = (listed.iter())
                .map(|o| (dom.text_content(*o), !dom.option_disabled(*o)))
                .collect();
            let options: Vec<(&str, bool)> = labels.iter().map(|(l, o)| (l.as_str(), *o)).collect();
            (before, typing.find(text, now, current, &options))
        };
        self.view.borrow_mut().select.typing = Some((select, typing));
        let Some(to) = to else {
            return;
        };
        let mut on = vec![false; before.len()];
        on[to] = true;
        let marks = Marks {
            anchor: to,
            active: to,
        };
        self.view
            .borrow_mut()
            .select
            .lists
            .marks
            .insert(select, marks);
        self.list_apply(runtime, select, (&on, &before), to);
    }
}
