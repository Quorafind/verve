//! 轻量多行输入。复用网页输入框的 Draft，保留粘贴的换行、选区和输入法组合文本。

use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    Bounds, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, FocusHandle,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, ScrollEvent,
    ShapedLine, TextAlign, TextRun, UTF16Selection, Window, canvas, div, fill, point, px, rgb,
    rgba, size,
};
use verve_dom::Draft;

use crate::ui::theme::BrowserTheme;

const HEIGHT: f32 = 18.;

struct Line {
    start: usize,
    origin: Point<Pixels>,
    shape: ShapedLine,
}

impl Line {
    fn x(&self, byte: usize) -> Pixels {
        self.origin.x
            + self
                .shape
                .x_for_index(byte.saturating_sub(self.start).min(self.shape.len()))
    }
}

pub(super) struct CodeEditor {
    focus: FocusHandle,
    draft: Draft,
    single_line: bool,
    undo: Vec<Draft>,
    redo: Vec<Draft>,
    lines: Vec<Line>,
    scroll: Point<Pixels>,
    follow: bool,
    dragging: bool,
}

impl CodeEditor {
    pub(super) fn new(focus: FocusHandle, text: &str, single_line: bool) -> Self {
        let mut draft = Draft::new(text);
        if single_line {
            draft.select_all();
        }
        Self {
            focus,
            draft,
            single_line,
            undo: Vec::new(),
            redo: Vec::new(),
            lines: Vec::new(),
            scroll: Point::default(),
            follow: true,
            dragging: false,
        }
    }

    pub(super) fn text(&self) -> &str {
        self.draft.text()
    }

    pub(super) fn composing(&self) -> bool {
        self.draft.marked().is_some()
    }

    pub(super) fn clear(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.checkpoint();
        self.draft = Draft::default();
        self.changed(window, cx);
    }

    fn checkpoint(&mut self) {
        let limit = (2 * 1024 * 1024 / self.text().len().max(1)).clamp(1, 64);
        if self.undo.len() >= limit {
            self.undo.drain(..=self.undo.len() - limit);
        }
        self.undo.push(self.draft.clone());
        self.redo.clear();
    }

    fn changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.follow = true;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }

    fn at(&self, point: Point<Pixels>) -> usize {
        let Some(first) = self.lines.first() else {
            return 0;
        };
        let row = (f32::from(point.y - first.origin.y) / HEIGHT) as usize;
        let line = &self.lines[row.min(self.lines.len() - 1)];
        (line.start + line.shape.closest_index_for_x(point.x - line.origin.x))
            .min(self.text().len())
    }

    fn click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        window.request_virtual_keyboard();
        self.dragging = true;
        let byte = self.at(event.position);
        match event.click_count {
            2 => self.draft.select_word_around(byte),
            3 => self.draft.select_line_at(byte),
            _ if event.modifiers.shift => self.draft.extend_to(byte),
            _ => self.draft.place(byte),
        }
        self.changed(window, cx);
    }

    pub(super) fn key(&mut self, event: &KeyDownEvent, window: &Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let shift = ks.modifiers.shift;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        match ks.key.as_str() {
            "a" if ctrl => {
                self.draft.select_all();
            }
            "c" | "x" if ctrl && self.draft.has_selection() => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    self.draft.selected_text().to_owned(),
                ));
                if ks.key == "x" {
                    self.checkpoint();
                    self.draft.take_selection();
                }
            }
            "v" if ctrl => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.checkpoint();
                    self.draft
                        .insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
                }
            }
            "z" | "y" if ctrl => {
                let (from, to) = if shift || ks.key == "y" {
                    (&mut self.redo, &mut self.undo)
                } else {
                    (&mut self.undo, &mut self.redo)
                };
                if let Some(old) = from.pop() {
                    to.push(std::mem::replace(&mut self.draft, old));
                }
            }
            "enter" | "backspace" | "delete" => {
                self.checkpoint();
                match ks.key.as_str() {
                    "enter" => self.draft.insert("\n"),
                    "delete" => {
                        self.draft.delete();
                    }
                    _ if ctrl => {
                        self.draft.backspace_word();
                    }
                    _ => {
                        self.draft.backspace();
                    }
                }
            }
            "left" | "right" | "home" | "end" | "up" | "down" => {
                move_caret(&mut self.draft, &ks.key, ctrl, shift);
            }
            // 普通字符和组合输入由 GPUI 的输入法桥接提交，不能再按 key_char 插入一遍。
            _ if !ctrl || ks.modifiers.alt => return,
            _ => {}
        }
        cx.stop_propagation();
        self.changed(window, cx);
    }

    fn layout(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        let height = bounds.size.height;
        let width = (bounds.size.width - px(3.)).max(px(1.));
        let caret = self.draft.caret();
        let row = self.text()[..caret].matches('\n').count();
        let n = self.text().matches('\n').count() + 1;
        self.scroll.y = self
            .scroll
            .y
            .min((px(n as f32 * HEIGHT) - height).max(px(0.)));
        if self.follow {
            self.scroll.y = reveal(self.scroll.y, px(HEIGHT * row as f32), height, px(HEIGHT));
        }
        let first = (f32::from(self.scroll.y) / HEIGHT) as usize;
        let count = (f32::from(height) / HEIGHT).ceil() as usize + 1;
        let style = window.text_style();
        let mut start = 0;
        self.lines.clear();
        for (i, text) in self
            .draft
            .text()
            .split('\n')
            .take(first + count)
            .enumerate()
        {
            if i >= first {
                let run = TextRun {
                    len: text.len(),
                    font: style.font(),
                    color: style.color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shape =
                    window
                        .text_system()
                        .shape_line(text.to_owned().into(), px(13.), &[run], None);
                if i == row && self.follow {
                    self.scroll.x = reveal(
                        self.scroll.x,
                        shape.x_for_index(caret - start),
                        width,
                        px(1.),
                    );
                }
                let y = bounds.top() + px(i as f32 * HEIGHT) - self.scroll.y;
                self.lines.push(Line {
                    start,
                    origin: point(bounds.left(), y),
                    shape,
                });
            }
            start += text.len() + 1;
        }
        let widest = self
            .lines
            .iter()
            .map(|line| line.shape.width())
            .max()
            .unwrap_or_default();
        self.scroll.x = self.scroll.x.min((widest - width + px(1.)).max(px(0.)));
        for line in &mut self.lines {
            line.origin.x -= self.scroll.x;
        }
        self.follow = false;
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.layout(bounds, window);
        window.handle_input(
            &self.focus,
            ElementInputHandler::new(bounds, cx.entity()),
            cx,
        );
        let selected = self.draft.selection();
        let caret = self.draft.caret();
        let accent = BrowserTheme::from_appearance(window.appearance()).accent;
        for line in &self.lines {
            let end = line.start + line.shape.len();
            let y = line.origin.y;
            if line.start < selected.end && end >= selected.start && !selected.is_empty() {
                let x = line.x(selected.start);
                let other = line.x(selected.end);
                let left = x.min(other);
                let width = (other - x).abs().max(px(4.));
                window.paint_quad(fill(
                    Bounds::new(point(left, y), size(width, px(HEIGHT))),
                    rgba((accent << 8) | 0x55),
                ));
            }
            if self.focus.is_focused(window) && (line.start..=end).contains(&caret) {
                window.paint_quad(fill(
                    Bounds::new(point(line.x(caret), y), size(px(1.5), px(HEIGHT))),
                    rgb(accent),
                ));
            }
            let _ = line
                .shape
                .paint(line.origin, px(HEIGHT), TextAlign::Left, None, window, cx);
            if let Some(marked) = self.draft.marked()
                && line.start < marked.end
                && end >= marked.start
            {
                let from = line.x(marked.start);
                let to = line.x(marked.end);
                window.paint_quad(fill(
                    Bounds::new(
                        point(from.min(to), y + px(HEIGHT - 1.)),
                        size((to - from).abs(), px(1.)),
                    ),
                    rgb(accent),
                ));
            }
        }
    }
}

fn reveal(scroll: Pixels, at: Pixels, extent: Pixels, item: Pixels) -> Pixels {
    scroll.max(at + item - extent).min(at).max(px(0.))
}

fn move_caret(draft: &mut Draft, key: &str, ctrl: bool, shift: bool) {
    match (key, ctrl, shift) {
        ("left", true, true) => {
            draft.extend_word_left();
        }
        ("right", true, true) => {
            draft.extend_word_right();
        }
        ("left", true, false) => {
            draft.word_left();
        }
        ("right", true, false) => {
            draft.word_right();
        }
        ("left", false, true) => {
            draft.extend_left();
        }
        ("right", false, true) => {
            draft.extend_right();
        }
        ("left", false, false) => {
            draft.left();
        }
        ("right", false, false) => {
            draft.right();
        }
        _ => {
            let (before, after) = draft.split();
            let start = before.rfind('\n').map_or(0, |at| at + 1);
            let end = draft.caret() + after.find('\n').unwrap_or(after.len());
            let column = before[start..].chars().count();
            let target = match key {
                "home" if ctrl => 0,
                "end" if ctrl => draft.text().len(),
                "home" => start,
                "end" => end,
                "up" if start == 0 => 0,
                "down" if end == draft.text().len() => end,
                _ => {
                    let next = if key == "up" {
                        before[..start - 1].rfind('\n').map_or(0, |at| at + 1)
                    } else {
                        end + 1
                    };
                    let text = draft.text()[next..].split('\n').next().unwrap_or_default();
                    next + text
                        .char_indices()
                        .nth(column)
                        .map_or(text.len(), |(byte, _)| byte)
                }
            };
            if shift {
                draft.extend_to(target);
            } else {
                draft.place(target);
            }
        }
    }
}

impl Render for CodeEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = BrowserTheme::from_appearance(window.appearance());
        let input = cx.entity();
        div()
            .id("boost-code")
            .h(px(if self.single_line { 40. } else { 198. }))
            .w_full()
            .flex_shrink_0()
            .overflow_hidden()
            .cursor_text()
            .bg(rgb(theme.page))
            .text_color(rgb(theme.text))
            .font_family(if cfg!(windows) { "Consolas" } else { "Menlo" })
            .rounded(px(10.))
            .p(px(9.))
            .border_1()
            .border_color(rgb(theme.border))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::click))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if this.dragging && event.pressed_button == Some(MouseButton::Left) {
                    this.draft.extend_to(this.at(event.position));
                    this.changed(window, cx);
                } else {
                    this.dragging = false;
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = false),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(HEIGHT));
                this.scroll.x = (this.scroll.x - delta.x).max(px(0.));
                this.scroll.y = (this.scroll.y - delta.y).max(px(0.));
                this.follow = false;
                cx.stop_propagation();
                cx.notify();
            }))
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        input.update(cx, |editor, cx| editor.paint(bounds, window, cx));
                    },
                )
                .size_full(),
            )
    }
}

impl EntityInputHandler for CodeEditor {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let bytes = self.draft.range_from_utf16(range);
        *actual = Some(self.draft.range_to_utf16(bytes.clone()));
        Some(self.text()[bytes].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.draft.range_to_utf16(self.draft.selection()),
            reversed: self.draft.is_reversed(),
        })
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.draft
            .select_range(self.draft.range_from_utf16(range), false);
        self.follow = true;
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.text().encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.draft
            .marked()
            .map(|range| self.draft.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.draft.unmark();
        self.changed(window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.draft.marked().is_none() {
            self.checkpoint();
        }
        self.draft.replace_utf16(range, text);
        self.changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.draft.marked().is_none() {
            self.checkpoint();
        }
        self.draft.replace_and_mark_utf16(range, text, selected);
        self.changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let bytes = self.draft.range_from_utf16(range);
        let line = self
            .lines
            .iter()
            .rev()
            .find(|line| line.start <= bytes.start)?;
        let left = line.x(bytes.start);
        Some(Bounds::new(
            point(left, line.origin.y),
            size((line.x(bytes.end) - left).max(px(1.)), px(HEIGHT)),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.draft.offset_to_utf16(self.at(position)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_between_lines_preserves_unicode_columns_and_extends_selection() {
        let mut draft = Draft::new("甲乙\nxy\n😀");
        move_caret(&mut draft, "up", false, false);
        assert_eq!(draft.split().0, "甲乙\nx");
        move_caret(&mut draft, "up", false, true);
        assert_eq!(draft.selected_text(), "乙\nx");
        move_caret(&mut draft, "down", false, false);
        assert_eq!(draft.split().0, "甲乙\nx");
        move_caret(&mut draft, "home", false, false);
        assert_eq!(draft.split().0, "甲乙\n");
        move_caret(&mut draft, "end", true, false);
        assert_eq!(draft.caret(), draft.text().len());
    }
}
