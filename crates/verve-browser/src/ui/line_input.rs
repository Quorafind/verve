//! 单行输入的 GPUI 绘制与平台输入。文字和选区来自 [`LineEditor`]，光标、鼠标和输入法读同一行排版。

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, DispatchPhase, Entity, FocusHandle, HitboxBehavior, InputHandler,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ShapedLine,
    SharedString, TextAlign, TextRun, UTF16Selection, Window, canvas, div, fill, point, px, rgb,
    rgba, size,
};

use crate::shell::line::{LineEditor, LineUpdate};

/// 一次排版的最大字节数。更长的文字只处理光标附近的一段。
const LAYOUT_BYTES: usize = 8 * 1024;
const CARET: f32 = 1.5;

/// 输入框所在的视图。同一视图可以有多个输入框，以 `K` 区分。
pub trait LineHost<K>: Sized + 'static {
    fn line(&self, kind: K) -> &LineEditor;
    fn edit_line(&mut self, kind: K) -> &mut LineEditor;
    /// 行内预览不参与光标定位、选区或 IME 替换。
    fn line_completion(&self, _: K) -> &str {
        ""
    }
    fn line_typed(&mut self, _: K) {}
    fn accepts_paste(&self, _: K) -> bool {
        true
    }
    /// 平台输入或鼠标改变了内容。按键的结果由视图自己的按键回调处理。
    fn line_updated(
        &mut self,
        kind: K,
        update: LineUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    );
}

#[derive(Clone)]
pub struct LineStyle {
    pub size: f32,
    /// 选区和光标的高度。
    pub height: f32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub placeholder: SharedString,
}

#[derive(Default)]
struct Shaped {
    line: Option<ShapedLine>,
    /// 排版的这一段在全文中的起点。
    start: usize,
    origin: Point<Pixels>,
    scroll: Pixels,
    selecting: bool,
}

impl Shaped {
    fn x(&self, byte: usize) -> Pixels {
        self.line.as_ref().map_or(self.origin.x, |line| {
            let at = byte.saturating_sub(self.start).min(line.len());
            self.origin.x + line.x_for_index(at)
        })
    }

    fn index_at(&self, x: Pixels) -> usize {
        self.line.as_ref().map_or(0, |line| {
            self.start + line.closest_index_for_x(x - self.origin.x)
        })
    }
}

struct Input<V, K> {
    view: Entity<V>,
    kind: K,
    focus: FocusHandle,
    shaped: Rc<RefCell<Shaped>>,
    bounds: Bounds<Pixels>,
}

impl<V, K: Copy> Clone for Input<V, K> {
    fn clone(&self) -> Self {
        Self {
            view: self.view.clone(),
            kind: self.kind,
            focus: self.focus.clone(),
            shaped: Rc::clone(&self.shaped),
            bounds: self.bounds,
        }
    }
}

/// 单行输入。高度由外层决定，文字垂直居中。
pub fn render<V: LineHost<K>, K: Copy + 'static>(
    id: &'static str,
    kind: K,
    focus: &FocusHandle,
    style: LineStyle,
    cx: &Context<V>,
) -> impl IntoElement + use<V, K> {
    let (view, focus) = (cx.entity(), focus.clone());
    div()
        .id(id)
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .cursor_text()
        .overflow_hidden()
        .child(
            canvas(
                move |bounds, window, cx| {
                    let shaped =
                        window.use_keyed_state("line", cx, |_, _| Rc::<RefCell<Shaped>>::default());
                    let input = Input {
                        view,
                        kind,
                        focus,
                        shaped: shaped.read(cx).clone(),
                        bounds,
                    };
                    (input, window.insert_hitbox(bounds, HitboxBehavior::Normal))
                },
                move |_, (input, hitbox), window, cx| {
                    let press = input.clone();
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                        if phase.bubble()
                            && event.button == MouseButton::Left
                            && hitbox.is_hovered(window)
                        {
                            press.press(event, window, cx);
                        }
                    });
                    input.paint(&style, window, cx);
                },
            )
            .size_full(),
        )
}

impl<V: LineHost<K>, K: Copy + 'static> Input<V, K> {
    fn update(
        &self,
        window: &mut Window,
        cx: &mut App,
        edit: impl FnOnce(&mut LineEditor) -> LineUpdate,
    ) {
        self.view.update(cx, |view, cx| {
            let update = edit(view.edit_line(self.kind));
            notify(update, &self.focus, window);
            view.line_updated(self.kind, update, window, cx);
        });
    }

    fn select_at(
        &self,
        at: Point<Pixels>,
        extend: bool,
        clicks: usize,
        window: &mut Window,
        cx: &mut App,
    ) {
        let index = self.shaped.borrow().index_at(at.x);
        self.update(window, cx, |line| {
            line.select_at(index, extend, clicks);
            LineUpdate::Moved
        });
    }

    fn press(&self, event: &MouseDownEvent, window: &mut Window, cx: &mut App) {
        // 还没有焦点时由外层决定，例如地址栏第一次点击会选中全部。
        if !self.focus.is_focused(window) {
            return;
        }
        window.request_virtual_keyboard();
        self.shaped.borrow_mut().selecting = true;
        self.select_at(
            event.position,
            event.modifiers.shift,
            event.click_count,
            window,
            cx,
        );
    }

    fn paint(self, style: &LineStyle, window: &mut Window, cx: &mut App) {
        let focused = self.focus.is_focused(window);
        self.shape(style, focused, window, cx);
        window.handle_input(&self.focus, self.clone(), cx);
        self.follow_pointer(window);

        let shaped = self.shaped.borrow();
        let Some(line) = &shaped.line else { return };
        let bounds = self.bounds;
        let top = bounds.top() + (bounds.size.height - px(style.height)) / 2.;
        let view = self.view.read(cx);
        let draft = view.line(self.kind).draft();
        let block = |range: Range<usize>, top: Pixels, height: f32| {
            let (left, right) = (shaped.x(range.start), shaped.x(range.end));
            Bounds::new(
                point(left.min(right), top),
                size((right - left).abs(), px(height)),
            )
        };
        let selection = draft.has_selection().then(|| draft.selection());
        let caret = shaped.x(draft.caret());
        let marked = draft.marked();
        let completion = view.line_completion(self.kind);
        let preview = (focused && !completion.is_empty()).then(|| {
            let run = TextRun {
                len: completion.len(),
                font: window.text_style().font(),
                color: rgb(style.muted).into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            window.text_system().shape_line(
                completion.to_owned().into(),
                px(style.size),
                &[run],
                None,
            )
        });
        if let Some(selection) = selection.clone() {
            let tint = rgba((style.accent << 8) | if focused { 0x55 } else { 0x2a });
            window.paint_quad(fill(block(selection, top, style.height), tint));
        }
        let _ = line.paint(
            shaped.origin,
            bounds.size.height,
            TextAlign::Left,
            None,
            window,
            cx,
        );
        if let Some(preview) = preview {
            let _ = preview.paint(
                point(caret, shaped.origin.y),
                bounds.size.height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
        if let Some(marked) = marked {
            let line = top + px(style.height - 1.);
            window.paint_quad(fill(block(marked, line, 1.), rgb(style.accent)));
        }
        if focused && selection.is_none() {
            window.paint_quad(fill(
                Bounds::new(point(caret, top), size(px(CARET), px(style.height))),
                rgb(style.accent),
            ));
        }
    }

    fn shape(&self, style: &LineStyle, focused: bool, window: &Window, cx: &App) {
        let view = self.view.read(cx);
        let editor = view.line(self.kind);
        let range = editor.window(LAYOUT_BYTES);
        let (text, color) = if editor.text().is_empty() {
            (style.placeholder.as_ref(), style.muted)
        } else {
            (&editor.text()[range.clone()], style.text)
        };
        let run = TextRun {
            len: text.len(),
            font: window.text_style().font(),
            color: rgb(color).into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line =
            window
                .text_system()
                .shape_line(text.to_owned().into(), px(style.size), &[run], None);
        let mut shaped = self.shaped.borrow_mut();
        let width = (self.bounds.size.width - px(CARET)).max(px(0.));
        let caret = line.x_for_index(editor.draft().caret() - range.start);
        // 输入过长时只滚动到光标刚好可见，左移光标不会令整行频繁跳动。
        shaped.scroll = if focused {
            shaped
                .scroll
                .min(line.width() - width)
                .min(caret)
                .max(caret - width)
                .max(px(0.))
        } else {
            px(0.)
        };
        shaped.origin = self.bounds.origin - point(shaped.scroll, px(0.));
        shaped.start = range.start;
        shaped.line = Some(line);
    }

    /// 选择文字时可以拖到输入框外面。
    fn follow_pointer(&self, window: &mut Window) {
        if !self.shaped.borrow().selecting {
            return;
        }
        let input = self.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture || !input.shaped.borrow().selecting {
                return;
            }
            if event.pressed_button == Some(MouseButton::Left) {
                input.select_at(event.position, true, 1, window, cx);
            } else {
                input.shaped.borrow_mut().selecting = false;
            }
        });
        let shaped = Rc::clone(&self.shaped);
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, _| {
            if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                shaped.borrow_mut().selecting = false;
            }
        });
    }

    fn read<R>(&self, cx: &App, read: impl FnOnce(&LineEditor) -> R) -> R {
        read(self.view.read(cx).line(self.kind))
    }
}

/// 不经过窗口绘制的平台输入接口。
#[cfg(test)]
pub(crate) fn handler<V: LineHost<K>, K: Copy + 'static>(
    view: &Entity<V>,
    kind: K,
    focus: &FocusHandle,
) -> impl InputHandler + use<V, K> {
    Input {
        view: view.clone(),
        kind,
        focus: focus.clone(),
        shaped: Rc::default(),
        bounds: Bounds::default(),
    }
}

/// 编辑后告诉平台输入法，候选窗需要移动或重新读取文字。
pub fn notify(update: LineUpdate, focus: &FocusHandle, window: &Window) {
    match update {
        LineUpdate::Propagate | LineUpdate::Handled => {}
        LineUpdate::Moved => window.notify_text_selection_changed(focus),
        LineUpdate::Preedit => window.invalidate_character_coordinates(),
        LineUpdate::Changed => {
            window.notify_text_input_changed(focus);
            window.invalidate_character_coordinates();
        }
    }
}

impl<V: LineHost<K>, K: Copy + 'static> InputHandler for Input<V, K> {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        self.read(cx, |line| {
            let draft = line.draft();
            Some(UTF16Selection {
                range: draft.range_to_utf16(draft.selection()),
                reversed: draft.is_reversed(),
            })
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.read(cx, |line| {
            let draft = line.draft();
            Some(draft.range_to_utf16(draft.marked()?))
        })
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted: &mut Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        self.read(cx, |line| {
            let draft = line.draft();
            let bytes = draft.range_from_utf16(range);
            *adjusted = Some(draft.range_to_utf16(bytes.clone()));
            Some(draft.text()[bytes].to_owned())
        })
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.view.update(cx, |view, cx| {
            let update = view.edit_line(self.kind).replace_utf16(range, text);
            if update == LineUpdate::Changed && !text.is_empty() {
                view.line_typed(self.kind);
            }
            notify(update, &self.focus, window);
            view.line_updated(self.kind, update, window, cx);
        });
    }

    fn paste(&mut self, item: gpui::ClipboardItem, window: &mut Window, cx: &mut App) {
        if self.focus.is_focused(window)
            && self.view.read(cx).accepts_paste(self.kind)
            && let Some(text) = item.text()
        {
            self.update(window, cx, |line| line.insert(&text));
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.update(window, cx, |line| line.mark_utf16(range, text, selected));
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut App) {
        self.update(window, cx, LineEditor::unmark);
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        let bytes = self.read(cx, |line| line.draft().range_from_utf16(range));
        let shaped = self.shaped.borrow();
        let bounds = self.bounds;
        let x = |byte| shaped.x(byte).clamp(bounds.left(), bounds.right());
        Some(Bounds::from_corners(
            point(x(bytes.start), bounds.top()),
            point(x(bytes.end), bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        at: Point<Pixels>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<usize> {
        let index = self.shaped.borrow().index_at(at.x);
        Some(self.read(cx, |line| line.draft().offset_to_utf16(index)))
    }

    fn set_selected_text_range(&mut self, range: Range<usize>, window: &mut Window, cx: &mut App) {
        self.update(window, cx, |line| {
            line.select_utf16(range, false);
            LineUpdate::Moved
        });
    }

    fn text_length_utf16(&mut self, _: &mut Window, cx: &mut App) -> Option<usize> {
        Some(self.read(cx, |line| line.draft().offset_to_utf16(line.text().len())))
    }

    fn element_bounds(&mut self, _: &mut Window, _: &mut App) -> Option<Bounds<Pixels>> {
        Some(self.bounds)
    }
}
