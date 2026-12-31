//! The keyboard: a key's events, and what a browser does when no listener stops it — typing into
//! a field, Enter submitting its form, Tab moving the focus, the arrows moving the caret.

use boa_engine::JsValue;
use verve::native::js_text;

use crate::controls::field_undo;
use crate::dom::{Dom, NodeId};
use crate::field::past_the_edge;
use crate::person::Act;
use crate::{Document, Draft, Key, LineStep, Motion, TextKey, bind};

impl Dom {
    /// 和 HTMLInputElement.type 使用同一个类型归一化规则。
    pub fn input_type(&self, id: NodeId) -> String {
        bind::element::input_type(self, id)
    }

    /// 只读文本仍允许全选、复制。复选框等控件也有 draft，不能据此认定它们接受选区。
    pub(crate) fn selectable_field(&self, id: NodeId) -> bool {
        let field = match self.get(id).and_then(|node| node.tag()) {
            Some("textarea") => true,
            Some("input") => !matches!(
                self.input_type(id).as_str(),
                "checkbox"
                    | "radio"
                    | "button"
                    | "submit"
                    | "reset"
                    | "image"
                    | "file"
                    | "hidden"
                    | "range"
                    | "color"
            ),
            _ => false,
        };
        field && !self.is_disabled(id)
    }

    pub(crate) fn editable_field(&self, id: NodeId) -> bool {
        self.selectable_field(id) && self.get(id).is_some_and(|n| n.attr("readonly").is_none())
    }
}

impl Document {
    pub(crate) fn key_init(key: &Key, char_code: u32) -> Vec<(&'static str, JsValue)> {
        let code = key_code(&key.key);
        vec![
            ("key", js_text(&key.key)),
            ("code", js_text(&key.code)),
            ("keyCode", code.into()),
            (
                "which",
                (if char_code != 0 { char_code } else { code }).into(),
            ),
            ("charCode", char_code.into()),
            ("repeat", key.repeat.into()),
            ("ctrlKey", key.modifiers.ctrl.into()),
            ("shiftKey", key.modifiers.shift.into()),
            ("altKey", key.modifiers.alt.into()),
            ("metaKey", key.modifiers.meta.into()),
        ]
    }

    pub(crate) fn key_target(&self) -> NodeId {
        let state = self.state.borrow();
        state
            .dom
            .focused
            .filter(|f| state.dom.is_connected(*f))
            .unwrap_or(state.dom.body)
    }

    /// A key pressed: `keydown` at the focused element (or the body), and — unless prevented —
    /// what the key does there: a character typed into a field (`keypress`, `beforeinput`,
    /// `input`), Backspace and Delete, the caret's keys, Enter submitting a form or pressing a
    /// button, Tab moving the focus. Answers whether nothing prevented it.
    pub fn key_down(&self, runtime: &mut verve::Runtime, key: &Key) -> bool {
        self.person(Act::Key(key));
        if let Some(allowed) = self.composing_key(runtime, key, true) {
            return allowed;
        }
        if key.key == "Escape" && self.drag_cancel(runtime) {
            return false;
        }
        let target = self.key_target();
        let allowed = self.fire(
            runtime,
            target,
            "KeyboardEvent",
            "keydown",
            &Self::key_init(key, 0),
        );
        if allowed {
            self.key_default(runtime, target, key);
        }
        runtime.run_microtasks();
        allowed
    }

    /// A key let go: `keyup` — and Space on a button or a box presses it, as it does when let
    /// go in a browser.
    pub fn key_up(&self, runtime: &mut verve::Runtime, key: &Key) -> bool {
        if let Some(allowed) = self.composing_key(runtime, key, false) {
            return allowed;
        }
        let target = self.key_target();
        let allowed = self.fire(
            runtime,
            target,
            "KeyboardEvent",
            "keyup",
            &Self::key_init(key, 0),
        );
        if allowed && key.key == " " && self.is_button_like(target) {
            let context = runtime.context();
            let _ = bind::events::click(context, target, &[], Some(key.modifiers));
        }
        runtime.run_microtasks();
        allowed
    }

    /// 该表单控件是否接受文本编辑，排除只读或被禁用的输入框。
    pub fn is_text_field(&self, id: NodeId) -> bool {
        self.dom().editable_field(id)
    }

    fn key_default(&self, runtime: &mut verve::Runtime, target: NodeId, key: &Key) {
        let field = self.is_text_field(target);
        if !field
            && let Some(host) = self.editable_host(target)
            && self.edit_key(runtime, host, key)
        {
            let typed = key.key.chars().count() == 1 && !key.modifiers.ctrl && !key.modifiers.meta;
            self.acted(!typed && key.key != "Enter");
            return;
        }
        let chord = key.modifiers.ctrl || key.modifiers.meta;
        if self.clipboard_key(runtime, key) {
            return;
        }
        if self.is_dropdown(target) && self.select_opener(runtime, target, key) {
            self.acted(true);
            return;
        }
        let printable = key.key.chars().count() == 1 && !chord && !key.modifiers.alt;
        if printable {
            self.type_printable(runtime, target, key, field);
            return;
        }
        self.named_key_default(runtime, target, key, field);
    }

    /// A character key nothing stopped: its `keypress`, then the character typed into a field or
    /// picked in a list.
    fn type_printable(&self, runtime: &mut verve::Runtime, target: NodeId, key: &Key, field: bool) {
        let char_code = key.key.chars().next().map_or(0, |c| c as u32);
        let allowed = self.fire(
            runtime,
            target,
            "KeyboardEvent",
            "keypress",
            &Self::key_init(key, char_code),
        );
        if allowed && field {
            self.insert_into(runtime, target, &key.key, "insertText");
        } else if allowed && self.takes_select_keys(target) {
            self.select_typed(runtime, target, &key.key);
        } else if allowed && self.is_media_controls(target) {
            let acted = self.media_key(runtime, target, &key.key, key.modifiers);
            self.acted(acted);
        }
    }

    /// A key that is not a character — Enter, Backspace, the arrows, Tab, a chord — and what it
    /// does in the element with the focus.
    fn named_key_default(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        key: &Key,
        field: bool,
    ) {
        if field && self.step_number(runtime, target, key) {
            self.acted(true);
            return;
        }
        if field && let Some(action) = TextKey::of(&key.key, key.modifiers) {
            self.text_key(runtime, target, action);
            self.acted(true);
            return;
        }
        let chord = key.modifiers.ctrl || key.modifiers.meta;
        let textarea =
            self.state.borrow().dom.get(target).and_then(|n| n.tag()) == Some("textarea");
        match key.key.as_str() {
            "Enter" if field && textarea => {
                self.insert_into(runtime, target, "\n", "insertLineBreak")
            }
            "Enter" if field => self.implicit_submit(runtime, target),
            "Enter"
                if self.is_button_like(target)
                    || self
                        .state
                        .borrow()
                        .dom
                        .get(target)
                        .is_some_and(|n| n.tag() == Some("a") && n.attr("href").is_some()) =>
            {
                self.press_enter(runtime, target, key.modifiers);
            }
            "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "Home" | "End" | "PageUp"
            | "PageDown"
                if self.is_range(target) =>
            {
                let moved = self.range_key(runtime, target, &key.key);
                self.acted(moved);
            }
            "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown" | "Home" | "End"
                if self.is_media_controls(target) =>
            {
                let acted = self.media_key(runtime, target, &key.key, key.modifiers);
                self.acted(acted);
            }
            "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" | "Home" | "End" | "PageUp"
            | "PageDown" | " "
                if self.takes_select_keys(target) =>
            {
                let moved = self.select_key(runtime, target, key);
                self.acted(moved);
            }
            "z" | "Z" | "y" | "Y" if field && chord && !key.modifiers.alt => {
                let redo = key.key.eq_ignore_ascii_case("y") || key.modifiers.shift;
                let did = self.undo_field(runtime, target, redo);
                self.acted(did);
            }
            "Escape" => {
                if bind::element::light_dismiss_escape(runtime.context()) {
                    self.acted(true);
                }
            }
            "Tab" => {
                let before = self.focused();
                self.tab(runtime, target, key.modifiers.shift);
                self.acted(self.focused() != before);
            }
            _ => {}
        }
    }

    /// Enter on a button or a link: a click.
    fn press_enter(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        modifiers: crate::Modifiers,
    ) {
        // A checkbox's Enter is not a click, and a file input's is (Electron 39.8.10).
        let checkbox = self.state.borrow().dom.get(target).and_then(|n| n.tag()) == Some("input")
            && !crate::controls::file_input::is_file_input(runtime.context(), target);
        if !checkbox {
            let context = runtime.context();
            let _ = bind::events::click(context, target, &[], Some(modifiers));
        }
        // A link is clicked on the keydown; a button, on the `keypress` (Electron 39.8.10,
        // menu-order `keys3` probe): only the link's is a command of the keydown.
        self.acted(!self.is_button_like(target));
    }

    /// Enter in a form's line of text: the form's first submit button pressed, or the form
    /// submitted when it has none.
    fn implicit_submit(&self, runtime: &mut verve::Runtime, field: NodeId) {
        let committed = crate::controls::field_input::commit_field(runtime.context(), field);
        if let Err(error) = committed {
            verve::report(runtime.context(), &error);
        }
        let (form, button) = {
            let state = self.state.borrow();
            let dom = &state.dom;
            let mut at = dom.parent(field);
            let mut form = None;
            while let Some(node) = at {
                if dom.get(node).and_then(|n| n.tag()) == Some("form") {
                    form = Some(node);
                    break;
                }
                at = dom.parent(node);
            }
            let button = form.and_then(|f| {
                dom.descendants(f)
                    .into_iter()
                    .find(|n| match dom.get(*n).and_then(|x| x.tag()) {
                        Some("button") => !matches!(
                            dom.get_attr(*n, "type")
                                .map(|t| t.to_ascii_lowercase())
                                .as_deref(),
                            Some("button" | "reset")
                        ),
                        Some("input") => matches!(
                            bind::element::input_type(dom, *n).as_str(),
                            "submit" | "image"
                        ),
                        _ => false,
                    })
            });
            (form, button)
        };
        let context = runtime.context();
        let result = match (form, button) {
            (_, Some(button)) => {
                bind::events::click(context, button, &[], Some(crate::Modifiers::default()))
                    .map(|_| ())
            }
            (Some(form), None) => bind::submission::submit(context, form, None),
            _ => Ok(()),
        };
        if let Err(error) = result {
            verve::report(context, &error);
        }
    }

    /// Tab: the focus to the next focusable element in flat-tree document order (`tabindex` order
    /// first, descending into shadow trees and iframes), or the previous with Shift.
    fn tab(&self, runtime: &mut verve::Runtime, from: NodeId, backward: bool) {
        let context = runtime.context();
        let candidates: Vec<NodeId> = {
            let state = self.state.borrow();
            let dom = &state.dom;
            let mut walked = Vec::new();
            let mut stack = vec![dom.document];
            while let Some(id) = stack.pop() {
                walked.push(id);
                let children = dom.flat_children(id);
                for child in children.into_iter().rev() {
                    stack.push(child);
                }
            }
            walked
                .into_iter()
                .filter(|n| {
                    dom.get_attr(*n, "tabindex")
                        .and_then(|t| t.parse::<i32>().ok())
                        .is_none_or(|t| t >= 0)
                })
                .collect()
        };
        let candidates: Vec<NodeId> = candidates
            .into_iter()
            .filter(|n| bind::node::read_dom(context, |dom| bind::events::is_focusable(dom, *n)))
            .collect();
        if candidates.is_empty() {
            return;
        }
        let mut ordered: Vec<(i32, usize, NodeId)> = {
            let state = self.state.borrow();
            candidates
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    let index = state
                        .dom
                        .get_attr(*n, "tabindex")
                        .and_then(|t| t.parse::<i32>().ok())
                        .unwrap_or(0);
                    (if index > 0 { index } else { i32::MAX }, i, *n)
                })
                .collect()
        };
        ordered.sort();
        let at = ordered.iter().position(|(_, _, n)| *n == from);
        let next = match (at, backward) {
            (Some(at), false) => ordered.get(at + 1).or(ordered.first()),
            (Some(at), true) => {
                if at == 0 {
                    ordered.last()
                } else {
                    ordered.get(at - 1)
                }
            }
            (None, false) => ordered.first(),
            (None, true) => ordered.last(),
        };
        if let Some((_, _, next)) = next.copied()
            && let Err(error) = bind::events::set_focus_from(context, Some(next), true)
        {
            verve::report(context, &error);
        }
    }

    pub(crate) fn insert_into(
        &self,
        runtime: &mut verve::Runtime,
        field: NodeId,
        text: &str,
        input_type: &str,
    ) {
        let init = [("data", js_text(text)), ("inputType", js_text(input_type))];
        let allowed = self.fire(runtime, field, "InputEvent", "beforeinput", &init);
        if !allowed {
            return;
        }
        let before = self.draft_before(field);
        let changed = bind::node::with_dom(runtime.context(), |dom| {
            bind::element::ensure_draft(dom, field);
            let max = dom
                .get_attr(field, "maxlength")
                .and_then(|m| m.parse::<usize>().ok());
            let single_line = dom.get(field).and_then(|n| n.tag()) == Some("input");
            let Some(node) = dom.get_mut(field) else {
                return false;
            };
            let Some(draft) = node.draft_mut() else {
                return false;
            };
            let mut text = if single_line {
                text.replace(['\r', '\n'], "")
            } else {
                text.to_owned()
            };
            if let Some(max) = max {
                let room = max.saturating_sub(
                    draft.text().encode_utf16().count()
                        - draft.selected_text().encode_utf16().count(),
                );
                let fits: String = text
                    .chars()
                    .scan(0, |used, c| {
                        *used += c.len_utf16();
                        (*used <= room).then_some(c)
                    })
                    .collect();
                text = fits;
            }
            if text.is_empty() && !draft.has_selection() {
                return false;
            }
            draft.insert(&text);
            true
        });
        if changed {
            let kind = if input_type == "insertText" {
                field_undo::Edit::Typing
            } else {
                field_undo::Edit::Other
            };
            self.edited(field, before, kind);
            self.fire(runtime, field, "InputEvent", "input", &init);
        }
    }

    /// 上下方向键让数字输入框增减一步，依次触发 `input` 和 `change`。返回这个键是否用于步进。
    fn step_number(&self, runtime: &mut verve::Runtime, field: NodeId, key: &Key) -> bool {
        let up = key.key == "ArrowUp";
        let held = key.modifiers;
        if !(up || key.key == "ArrowDown") || held.ctrl || held.meta || held.alt {
            return false;
        }
        let stepped = {
            let state = self.state.borrow();
            if bind::element::input_type(&state.dom, field) != "number" {
                return false;
            }
            let now = state.dom.input_value(field);
            let stepped = state.dom.stepped_value(field, 1., up);
            // 已到上下限时值不变，也就不触发事件。
            stepped.map(|text| text.filter(|text| *text != now))
        };
        if let Ok(Some(text)) = stepped {
            let before = self.draft_before(field);
            bind::node::with_dom(runtime.context(), |dom| dom.set_value(field, &text));
            self.edited(field, before, field_undo::Edit::Other);
            self.fire_input_and_change(runtime, field);
        }
        true
    }

    /// 执行输入框里的一次编辑键。
    fn text_key(&self, runtime: &mut verve::Runtime, field: NodeId, action: TextKey) {
        match action {
            TextKey::SelectAll => select_field(runtime.context(), field),
            TextKey::Delete { motion, forward } => {
                self.delete_in(runtime, field, motion, forward);
            }
            TextKey::Move {
                motion,
                forward,
                extend,
            } => {
                bind::node::with_dom(runtime.context(), |dom| {
                    bind::element::ensure_draft(dom, field);
                });
                let Some(draft) = self.draft_before(field) else {
                    return;
                };
                let from = draft.motion_start(forward, extend);
                if motion != Motion::Row {
                    self.state.borrow_mut().editing.column = None;
                }
                let to = self.line_target(field, from, motion, forward);
                bind::node::with_dom(runtime.context(), |dom| {
                    if let Some(draft) = dom.get_mut(field).and_then(|n| n.draft_mut()) {
                        draft.apply_at(action, to);
                    }
                });
            }
        }
    }

    /// 多行文本框会自动换行，行的位置只有排版知道。其余情况由文字本身决定。
    fn line_target(
        &self,
        field: NodeId,
        from: usize,
        motion: Motion,
        forward: bool,
    ) -> Option<usize> {
        let step = match (motion, forward) {
            (Motion::Line, false) => LineStep::Start,
            (Motion::Line, true) => LineStep::End,
            (Motion::Row, false) => LineStep::Up,
            (Motion::Row, true) => LineStep::Down,
            _ => return None,
        };
        let textarea = self.state.borrow().dom.get(field).and_then(|n| n.tag()) == Some("textarea");
        if !textarea {
            return None;
        }
        let to = self.line_step(field, (field, from), step)?;
        Some(match to {
            Some((_, at)) => at,
            None if forward => past_the_edge(from, usize::MAX),
            None => past_the_edge(from, 0),
        })
    }

    pub(crate) fn delete_in(
        &self,
        runtime: &mut verve::Runtime,
        field: NodeId,
        motion: Motion,
        forward: bool,
    ) -> bool {
        let init = [
            ("inputType", js_text(deletion_type(motion, forward))),
            ("data", JsValue::null()),
        ];
        if !self.fire(runtime, field, "InputEvent", "beforeinput", &init) {
            return false;
        }
        bind::node::with_dom(runtime.context(), |dom| {
            bind::element::ensure_draft(dom, field);
        });
        let before = self.draft_before(field);
        let caret = before.as_ref().map_or(0, Draft::caret);
        let to = self.line_target(field, caret, motion, forward);
        let changed = bind::node::with_dom(runtime.context(), |dom| {
            dom.get_mut(field)
                .and_then(|n| n.draft_mut())
                .is_some_and(|draft| draft.apply_at(TextKey::Delete { motion, forward }, to))
        });
        if changed {
            // Backspace and Delete join each other; a word deletion is a step of its own.
            let kind = if motion == Motion::Character {
                field_undo::Edit::Delete
            } else {
                field_undo::Edit::Other
            };
            self.edited(field, before, kind);
            self.fire(runtime, field, "InputEvent", "input", &init);
        }
        changed
    }
}

/// 删除操作的 `InputEvent.inputType`。
pub(crate) fn deletion_type(motion: Motion, forward: bool) -> &'static str {
    match (motion, forward) {
        (Motion::Word, false) => "deleteWordBackward",
        (Motion::Word, true) => "deleteWordForward",
        (Motion::Line, false) => "deleteSoftLineBackward",
        (Motion::Line, true) => "deleteSoftLineForward",
        (Motion::Paragraph, false) => "deleteHardLineBackward",
        (Motion::Paragraph, true) => "deleteHardLineForward",
        (_, false) => "deleteContentBackward",
        (_, true) => "deleteContentForward",
    }
}

pub(crate) fn select_field(cx: &mut boa_engine::Context, target: NodeId) {
    bind::node::with_dom(cx, |dom| {
        bind::element::ensure_draft(dom, target);
        if let Some(draft) = dom.get_mut(target).and_then(|n| n.draft_mut()) {
            draft.select_all();
        }
    });
}

/// The legacy `keyCode` of a key, as browsers answer it.
fn key_code(key: &str) -> u32 {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return match c {
            'a'..='z' => c.to_ascii_uppercase() as u32,
            'A'..='Z' | '0'..='9' => c as u32,
            ' ' => 32,
            ';' | ':' => 186,
            '=' | '+' => 187,
            ',' | '<' => 188,
            '-' | '_' => 189,
            '.' | '>' => 190,
            '/' | '?' => 191,
            '`' | '~' => 192,
            '[' | '{' => 219,
            '\\' | '|' => 220,
            ']' | '}' => 221,
            '\'' | '"' => 222,
            _ => 0,
        };
    }
    match key {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "Shift" => 16,
        "Control" => 17,
        "Alt" => 18,
        "Pause" => 19,
        "CapsLock" => 20,
        "Escape" => 27,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Insert" => 45,
        "Delete" => 46,
        "Meta" => 91,
        "F1" => 112,
        "F2" => 113,
        "F3" => 114,
        "F4" => 115,
        "F5" => 116,
        "F6" => 117,
        "F7" => 118,
        "F8" => 119,
        "F9" => 120,
        "F10" => 121,
        "F11" => 122,
        "F12" => 123,
        _ => 0,
    }
}
