//! 系统直接发来的粘贴事件（包括 Windows WM_PASTE）通过焦点输入处理器送达。

use std::ops::Range;

use gpui::{
    Bounds, ClipboardItem, Context, EntityInputHandler, Pixels, Point, UTF16Selection, Window,
};
use verve_dom::{utf8_offset_to_utf16, utf16_offset_to_utf8};

use super::BrowserWindow;

fn bytes(text: &str, range: Range<usize>) -> Range<usize> {
    let start = utf16_offset_to_utf8(text, range.start);
    start..utf16_offset_to_utf8(text, range.end).max(start)
}

fn units(text: &str, range: Range<usize>) -> Range<usize> {
    utf8_offset_to_utf16(text, range.start)..utf8_offset_to_utf16(text, range.end)
}

impl EntityInputHandler for BrowserWindow {
    fn accepts_text_input(&self, window: &mut Window, _: &mut Context<Self>) -> bool {
        self.address_focus.is_focused(window)
            && self.url_editor.is_editing()
            && !self.interaction_blocked()
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if self.accepts_text_input(window, cx)
            && let Some(text) = item.text()
        {
            self.url_editor.insert(&text);
            window.notify_text_input_changed(&self.address_focus);
            cx.notify();
        }
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let text = self.url_editor.text();
        let range = bytes(text, range);
        *adjusted = Some(units(text, range.clone()));
        Some(text[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let caret = self.url_editor.split_at_caret().0.encode_utf16().count();
        let start = if self.url_editor.is_selected_all() {
            0
        } else {
            caret
        };
        Some(UTF16Selection {
            range: start..caret,
            reversed: false,
        })
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.accepts_text_input(window, cx)
            && (text.is_empty() || !text.chars().all(char::is_control))
        {
            let range = range.map(|r| bytes(self.url_editor.text(), r));
            self.url_editor.native_edit(range, text, false);
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.accepts_text_input(window, cx) {
            let range = range.map(|r| bytes(self.url_editor.text(), r));
            self.url_editor.native_edit(range, text, true);
            cx.notify();
        }
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        Some(units(
            self.url_editor.text(),
            self.url_editor.marked_range()?,
        ))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.url_editor.unmark();
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}
