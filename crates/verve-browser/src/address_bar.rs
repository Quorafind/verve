//! Native GPUI single-line editable address bar model and renderer.

use gpui::prelude::*;
use gpui::{
    ClickEvent, ClipboardItem, Context, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent,
    Window, div, px, rgb,
};

use crate::url_bar::START_URL;

/// Pure editing state for the browser's single-line URL bar (tested without a window).
#[derive(Clone, Debug, Default)]
pub struct UrlEditor {
    text: String,
    /// Cursor position as a UTF-8 char index (`0..=self.text.chars().count()`).
    caret: usize,
    /// True when the entire URL is selected (e.g. after `Ctrl+L`, `Ctrl+A`, or initial click).
    selected_all: bool,
    /// True while the user is actively editing; cleared on submit, cancel, or blur.
    editing: bool,
}

impl UrlEditor {
    pub fn new(initial: &str) -> Self {
        let mut editor = Self::default();
        editor.sync_from_navigation(initial);
        editor
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn caret(&self) -> usize {
        self.caret
    }

    pub fn is_selected_all(&self) -> bool {
        self.selected_all
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    /// Updates displayed text when the active tab navigates, unless the user is mid-edit.
    pub fn sync_from_navigation(&mut self, url: &str) {
        if self.editing {
            return;
        }
        self.reset_to(url);
    }

    /// Force-resets text (used on tab switch, submit, or Escape cancel).
    pub fn reset_to(&mut self, url: &str) {
        self.text = if url.eq_ignore_ascii_case(START_URL) {
            String::new()
        } else {
            url.to_owned()
        };
        self.caret = self.text.chars().count();
        self.selected_all = false;
        self.editing = false;
    }

    /// Replaces the text verbatim without URL normalization (used by the console prompt).
    pub fn set_raw(&mut self, value: &str) {
        self.text = value.to_owned();
        self.caret = self.text.chars().count();
        self.selected_all = false;
        self.editing = true;
    }

    /// Clears the text and resets the caret to column 0.
    pub fn clear(&mut self) {
        self.text.clear();
        self.caret = 0;
        self.selected_all = false;
        self.editing = false;
    }

    /// Enters edit mode with all text selected (standard browser `Ctrl+L` / click behavior).
    pub fn focus_select_all(&mut self, current_url: &str) {
        if !self.editing {
            self.reset_to(current_url);
        }
        self.editing = true;
        self.selected_all = !self.text.is_empty();
        self.caret = self.text.chars().count();
    }

    pub fn select_all(&mut self) {
        self.editing = true;
        self.selected_all = !self.text.is_empty();
        self.caret = self.text.chars().count();
    }

    pub fn insert(&mut self, snippet: &str) {
        let clean: String = snippet
            .chars()
            .filter(|ch| !matches!(ch, '\r' | '\n' | '\t'))
            .collect();
        if clean.is_empty() {
            return;
        }
        self.editing = true;
        if self.selected_all {
            self.text.clear();
            self.caret = 0;
            self.selected_all = false;
        }
        let byte_idx = self.byte_index(self.caret);
        self.text.insert_str(byte_idx, &clean);
        self.caret += clean.chars().count();
    }

    pub fn backspace(&mut self) {
        self.editing = true;
        if self.selected_all {
            self.text.clear();
            self.caret = 0;
            self.selected_all = false;
            return;
        }
        if self.caret == 0 {
            return;
        }
        let end = self.byte_index(self.caret);
        let start = self.byte_index(self.caret - 1);
        self.text.replace_range(start..end, "");
        self.caret -= 1;
    }

    pub fn delete(&mut self) {
        self.editing = true;
        if self.selected_all {
            self.text.clear();
            self.caret = 0;
            self.selected_all = false;
            return;
        }
        let len = self.text.chars().count();
        if self.caret >= len {
            return;
        }
        let start = self.byte_index(self.caret);
        let end = self.byte_index(self.caret + 1);
        self.text.replace_range(start..end, "");
    }

    pub fn move_left(&mut self) {
        self.editing = true;
        if self.selected_all {
            self.selected_all = false;
            self.caret = 0;
        } else {
            self.caret = self.caret.saturating_sub(1);
        }
    }

    pub fn move_right(&mut self) {
        self.editing = true;
        let len = self.text.chars().count();
        if self.selected_all {
            self.selected_all = false;
            self.caret = len;
        } else {
            self.caret = (self.caret + 1).min(len);
        }
    }

    pub fn home(&mut self) {
        self.editing = true;
        self.selected_all = false;
        self.caret = 0;
    }

    pub fn end(&mut self) {
        self.editing = true;
        self.selected_all = false;
        self.caret = self.text.chars().count();
    }

    pub fn cut_all(&mut self) -> Option<String> {
        if self.text.is_empty() {
            return None;
        }
        self.editing = true;
        let taken = std::mem::take(&mut self.text);
        self.caret = 0;
        self.selected_all = false;
        Some(taken)
    }

    /// Splits text into `(before_caret, after_caret)` byte slices for rendering.
    pub fn split_at_caret(&self) -> (&str, &str) {
        let idx = self.byte_index(self.caret);
        (&self.text[..idx], &self.text[idx..])
    }

    fn byte_index(&self, char_idx: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_idx)
            .map_or(self.text.len(), |(idx, _)| idx)
    }
}

/// Outcome of handling one keyboard event inside the address bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddressKeyOutcome {
    Handled,
    Submit(String),
    Cancel,
    Propagate,
}

/// Handles a GPUI keydown event targeting the address bar.
pub fn handle_key<T>(
    editor: &mut UrlEditor,
    event: &KeyDownEvent,
    cx: &mut Context<T>,
) -> AddressKeyOutcome {
    let ks = &event.keystroke;
    let accel = ks.modifiers.control || ks.modifiers.platform;
    if accel && !ks.modifiers.alt {
        return handle_shortcut(editor, ks.key.as_str(), cx);
    }
    if ks.modifiers.alt {
        return AddressKeyOutcome::Propagate;
    }
    match ks.key.as_str() {
        "enter" => {
            let submitted = editor.text().to_owned();
            editor.editing = false;
            editor.selected_all = false;
            AddressKeyOutcome::Submit(submitted)
        }
        "escape" => AddressKeyOutcome::Cancel,
        "backspace" => {
            editor.backspace();
            AddressKeyOutcome::Handled
        }
        "delete" => {
            editor.delete();
            AddressKeyOutcome::Handled
        }
        "left" => {
            editor.move_left();
            AddressKeyOutcome::Handled
        }
        "right" => {
            editor.move_right();
            AddressKeyOutcome::Handled
        }
        "home" => {
            editor.home();
            AddressKeyOutcome::Handled
        }
        "end" => {
            editor.end();
            AddressKeyOutcome::Handled
        }
        _ => {
            if let Some(ch) = ks.key_char.as_deref()
                && !ch.chars().all(char::is_control)
            {
                editor.insert(ch);
                AddressKeyOutcome::Handled
            } else {
                AddressKeyOutcome::Propagate
            }
        }
    }
}

fn handle_shortcut<T>(editor: &mut UrlEditor, key: &str, cx: &mut Context<T>) -> AddressKeyOutcome {
    match key {
        "a" => {
            editor.select_all();
            AddressKeyOutcome::Handled
        }
        "c" => {
            if !editor.text().is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(editor.text().to_owned()));
            }
            AddressKeyOutcome::Handled
        }
        "x" => {
            if let Some(cut) = editor.cut_all() {
                cx.write_to_clipboard(ClipboardItem::new_string(cut));
            }
            AddressKeyOutcome::Handled
        }
        "v" => {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                editor.insert(&text);
            }
            AddressKeyOutcome::Handled
        }
        _ => AddressKeyOutcome::Propagate,
    }
}

/// Renders the interactive URL input pill inside the browser toolbar.
pub fn render_address_bar<V: 'static>(
    editor: &UrlEditor,
    active_url: &str,
    focus: &FocusHandle,
    window: &Window,
    on_click: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<V>) + 'static,
    on_key: impl Fn(&mut V, &KeyDownEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let focused = focus.is_focused(window);
    let (badge_label, badge_bg, badge_fg) = scheme_badge(active_url);
    let border_col = if focused { 0x0025_63eb } else { 0x00d5_dae2 };
    let bg_col = if focused { 0x00ff_ffff } else { 0x00f1_f4f8 };

    let content = render_url_content(editor, focused);
    div()
        .id("address-bar")
        .flex_1()
        .min_w(px(120.))
        .h(px(30.))
        .px(px(10.))
        .rounded(px(15.))
        .bg(rgb(bg_col))
        .border_1()
        .border_color(rgb(border_col))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .overflow_hidden()
        .cursor_text()
        .track_focus(focus)
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(on_click))
        .on_key_down(cx.listener(on_key))
        .child(
            div()
                .px(px(6.))
                .py(px(1.))
                .rounded(px(6.))
                .bg(rgb(badge_bg))
                .text_color(rgb(badge_fg))
                .text_xs()
                .child(badge_label),
        )
        .child(content)
        .into_any_element()
}

fn render_url_content(editor: &UrlEditor, focused: bool) -> gpui::Div {
    let container = div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_row()
        .items_center()
        .whitespace_nowrap()
        .overflow_hidden()
        .text_sm();

    if editor.text().is_empty() {
        return if focused {
            container
                .child(div().w(px(1.5)).h(px(15.)).bg(rgb(0x0025_63eb)))
                .child(
                    div()
                        .pl(px(2.))
                        .text_color(rgb(0x0094_a3b8))
                        .child("Search or enter website URL"),
                )
        } else {
            container
                .text_color(rgb(0x0094_a3b8))
                .child("Search or enter website URL")
        };
    }

    if focused && editor.is_selected_all() {
        return container.child(
            div()
                .px(px(2.))
                .rounded(px(3.))
                .bg(rgb(0x00bf_dbfe))
                .text_color(rgb(0x000f_172a))
                .child(editor.text().to_owned()),
        );
    }

    if focused {
        let (before, after) = editor.split_at_caret();
        return container
            .text_color(rgb(0x000f_172a))
            .child(before.to_owned())
            .child(div().w(px(1.5)).h(px(15.)).bg(rgb(0x0025_63eb)))
            .child(after.to_owned());
    }

    container
        .text_color(rgb(0x001e_293b))
        .child(editor.text().to_owned())
}

fn scheme_badge(url: &str) -> (&'static str, u32, u32) {
    if url.starts_with("https://") {
        ("HTTPS", 0x00dc_fce7, 0x0015_803d)
    } else if url.starts_with("http://") {
        ("HTTP", 0x00fe_f3c7, 0x00b4_5309)
    } else {
        ("VERVE", 0x00db_eafe, 0x001d_4ed8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_select_all_insert_and_caret_movement() {
        let mut ed = UrlEditor::new("https://example.com");
        assert_eq!(ed.text(), "https://example.com");
        ed.focus_select_all("https://example.com");
        assert!(ed.is_selected_all());

        ed.insert("rust-lang.org");
        assert_eq!(ed.text(), "rust-lang.org");
        assert!(!ed.is_selected_all());

        ed.move_left();
        ed.move_left();
        ed.move_left();
        assert_eq!(ed.split_at_caret(), ("rust-lang.", "org"));

        ed.backspace();
        assert_eq!(ed.text(), "rust-langorg");
        ed.insert(".");
        assert_eq!(ed.text(), "rust-lang.org");

        ed.home();
        ed.insert("https://");
        assert_eq!(ed.text(), "https://rust-lang.org");
        ed.end();
        ed.insert("/learn");
        assert_eq!(ed.text(), "https://rust-lang.org/learn");
    }
}
