//! Boosts 的代码框和取值框。编辑由共用的 [`LineEditor`] 完成，这里负责逐行绘制、滚动和平台输入。

use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    Bounds, Context, ElementInputHandler, EntityInputHandler, FocusHandle, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, ScrollEvent, ShapedLine, TextAlign,
    TextRun, UTF16Selection, Window, canvas, div, fill, point, px, rgb, rgba, size,
};

use crate::shell::keys::KeyInput;
use crate::shell::line::{LineEditor, LineUpdate};
use crate::ui::line_input;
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

pub(in crate::app) struct CodeEditor {
    pub(super) dark: bool,
    focus: FocusHandle,
    line: LineEditor,
    lines: Vec<Line>,
    scroll: Point<Pixels>,
    follow: bool,
    dragging: bool,
}

impl CodeEditor {
    /// 单行取值会全部选中，直接输入即可替换。
    pub(in crate::app) fn new(focus: FocusHandle, text: &str, single: bool, dark: bool) -> Self {
        let mut line = if single {
            LineEditor::text_field()
        } else {
            LineEditor::multiline()
        };
        line.reset(text);
        if single {
            let _ = line.select_all();
        }
        Self {
            focus,
            dark,
            line,
            lines: Vec::new(),
            scroll: Point::default(),
            follow: true,
            dragging: false,
        }
    }

    pub(in crate::app) fn text(&self) -> &str {
        self.line.text()
    }

    pub(in crate::app) fn composing(&self) -> bool {
        self.line.is_composing()
    }

    pub(super) fn clear(&mut self, window: &Window, cx: &mut Context<Self>) {
        let _ = self.line.select_all();
        let update = self.line.insert("");
        self.updated(update, window, cx);
    }

    fn updated(&mut self, update: LineUpdate, window: &Window, cx: &mut Context<Self>) {
        if matches!(update, LineUpdate::Propagate | LineUpdate::Handled) {
            return;
        }
        self.follow = true;
        line_input::notify(update, &self.focus, window);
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
        self.line
            .select_at(byte, event.modifiers.shift, event.click_count);
        self.updated(LineUpdate::Moved, window, cx);
    }

    pub(in crate::app) fn key(
        &mut self,
        event: &KeyDownEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let key = KeyInput::from(event);
        let update = self.line.key(key, cx);
        // 编辑期间窗口快捷键不生效，避免误关标签。普通字符由 GPUI 的输入法桥接提交。
        if update != LineUpdate::Propagate || (key.accel() && !key.alt) {
            cx.stop_propagation();
        }
        self.updated(update, window, cx);
    }

    fn layout(&mut self, bounds: Bounds<Pixels>, window: &Window) {
        let height = bounds.size.height;
        let width = (bounds.size.width - px(3.)).max(px(1.));
        let caret = self.line.draft().caret();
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
        for (i, text) in self.line.text().split('\n').take(first + count).enumerate() {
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
        let draft = self.line.draft();
        let selected = draft.selection();
        let caret = draft.caret();
        let accent = BrowserTheme::new(self.dark).accent;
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
            if let Some(marked) = draft.marked()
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

impl Render for CodeEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = BrowserTheme::new(self.dark);
        let input = cx.entity();
        div()
            .id("boost-code")
            .w_full()
            .flex_shrink_0()
            .overflow_hidden()
            .cursor_text()
            .text_color(rgb(theme.text))
            .h(px(if self.line.is_multiline() { 198. } else { 40. }))
            .bg(rgb(theme.page))
            .font_family(super::panel::MONO)
            .rounded(px(10.))
            .p(px(9.))
            .border_1()
            .border_color(rgb(theme.border))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::click))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if this.dragging && event.pressed_button == Some(MouseButton::Left) {
                    this.line.select_at(this.at(event.position), true, 1);
                    this.updated(LineUpdate::Moved, window, cx);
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
        let draft = self.line.draft();
        let bytes = draft.range_from_utf16(range);
        *actual = Some(draft.range_to_utf16(bytes.clone()));
        Some(self.text()[bytes].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let draft = self.line.draft();
        Some(UTF16Selection {
            range: draft.range_to_utf16(draft.selection()),
            reversed: draft.is_reversed(),
        })
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.line.select_utf16(range, false);
        self.updated(LineUpdate::Moved, window, cx);
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.text().encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let draft = self.line.draft();
        draft.marked().map(|range| draft.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let update = self.line.unmark();
        self.updated(update, window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let update = self.line.replace_utf16(range, text);
        self.updated(update, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let update = self.line.mark_utf16(range, text, selected);
        self.updated(update, window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let bytes = self.line.draft().range_from_utf16(range);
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
        Some(self.line.draft().offset_to_utf16(self.at(position)))
    }
}
