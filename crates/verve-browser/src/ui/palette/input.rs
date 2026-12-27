//! 字段与网页共用 Draft 的字素边界、选区和 UTF-16 转换。光标、鼠标和 IME 读同一行排版。

use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    Bounds, Context, ElementInputHandler, EntityInputHandler, MouseButton, MouseDownEvent, Pixels,
    Point, ShapedLine, TextAlign, TextRun, UTF16Selection, Window, canvas, div, fill, point, px,
    rgb, size,
};

use super::{Palette, tint};

pub(super) struct FieldLayout {
    line: ShapedLine,
    origin: Point<Pixels>,
    scroll: Pixels,
}

impl Palette {
    pub(super) fn input(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity();
        let focus = self.focus.clone();
        div()
            .id("palette-input")
            .flex_1()
            .min_w(px(0.))
            .h(px(26.))
            .cursor_text()
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    window.request_virtual_keyboard();
                    this.selecting = true;
                    this.select_at(
                        event.position,
                        event.modifiers.shift,
                        event.click_count,
                        window,
                        cx,
                    );
                }),
            )
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, cx| {
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, entity.clone()),
                            cx,
                        );
                        entity.update(cx, |this, cx| this.paint_input(bounds, window, cx));
                    },
                )
                .size_full(),
            )
    }

    fn paint_input(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let theme = self.theme;
        let draft = self.model.draft();
        let (text, color) = if draft.is_empty() {
            (self.model.placeholder(), theme.muted)
        } else {
            (draft.text(), theme.text)
        };
        let run = TextRun {
            len: text.len(),
            font: window.text_style().font(),
            color: rgb(color).into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window
            .text_system()
            .shape_line(text.to_owned().into(), px(16.), &[run], None);
        let width = (bounds.size.width - px(2.)).max(px(0.));
        let caret = line.x_for_index(draft.caret());
        let previous = self.field.as_ref().map_or(px(0.), |layout| layout.scroll);
        // 输入过长时只滚动到刚好可见，左移光标不会令整行频繁跳动。
        let scroll = previous
            .min(line.width() - width)
            .min(caret)
            .max(caret - width)
            .max(px(0.));
        let origin = bounds.origin - point(scroll, px(0.));
        let rect = |range: Range<usize>, top: f32, height: f32| {
            let left = line.x_for_index(range.start);
            let right = line.x_for_index(range.end);
            Bounds::new(
                origin + point(left.min(right), px(top)),
                size((right - left).abs(), px(height)),
            )
        };
        if draft.has_selection() {
            window.paint_quad(fill(rect(draft.selection(), 2., 22.), tint(theme, 0x44)));
        }
        let _ = line.paint(
            origin,
            bounds.size.height,
            TextAlign::Left,
            None,
            window,
            cx,
        );
        if let Some(marked) = draft.marked() {
            window.paint_quad(fill(rect(marked, 24., 1.), rgb(theme.accent)));
        }
        if self.focus.is_focused(window) && !draft.has_selection() {
            window.paint_quad(fill(
                Bounds::new(origin + point(caret, px(3.)), size(px(1.5), px(20.))),
                rgb(theme.accent),
            ));
        }
        self.field = Some(FieldLayout {
            line,
            origin,
            scroll,
        });
    }

    fn index_at(&self, at: Point<Pixels>) -> Option<usize> {
        if self.model.draft().is_empty() {
            return Some(0);
        }
        let field = self.field.as_ref()?;
        (field.line.text.as_ref() == self.model.draft().text())
            .then(|| field.line.closest_index_for_x(at.x - field.origin.x))
    }

    pub(super) fn select_at(
        &mut self,
        at: Point<Pixels>,
        extend: bool,
        click_count: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.index_at(at) else {
            return;
        };
        self.model.select_at(index, extend, click_count);
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }
}

impl EntityInputHandler for Palette {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let draft = self.model.draft();
        let bytes = draft.range_from_utf16(range);
        *adjusted = Some(draft.range_to_utf16(bytes.clone()));
        Some(draft.text()[bytes].to_owned())
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        let draft = self.model.draft();
        Some(draft.offset_to_utf16(draft.text().len()))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let draft = self.model.draft();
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
        self.model.select_utf16(range, false);
        window.notify_text_selection_changed(&self.focus);
        cx.notify();
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let draft = self.model.draft();
        Some(draft.range_to_utf16(draft.marked()?))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let update = self.model.unmark();
        self.apply_update(update, window, cx);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let update = self.model.replace_utf16(range, text);
        self.apply_update(update, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let update = self.model.mark_utf16(range, text, selected);
        self.apply_update(update, window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let field = self.field.as_ref()?;
        let bytes = self.model.draft().range_from_utf16(range);
        let x =
            |i| (field.origin.x + field.line.x_for_index(i)).clamp(bounds.left(), bounds.right());
        Some(Bounds::from_corners(
            point(x(bytes.start), bounds.top()),
            point(x(bytes.end), bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        at: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.model.draft().offset_to_utf16(self.index_at(at)?))
    }
}
