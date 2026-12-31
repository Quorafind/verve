//! 命令栏的 GPUI 适配，负责绘制、焦点、滚动和平台输入通知。

#[cfg(test)]
mod tests;

use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, EventEmitter, FocusHandle, FontWeight, KeyDownEvent, MouseMoveEvent,
    MouseUpEvent, ScrollStrategy, UniformListScrollHandle, Window, div, px, rgb, rgba,
    uniform_list,
};

use super::icons::{ChromeIcon, render_icon};
use super::line_input::{self, LineHost, LineStyle};
use super::theme::BrowserTheme;
use crate::shell::components::chord;
use crate::shell::line::{LineEditor, LineUpdate};
pub use crate::shell::palette::{PaletteEvent, Row, fuzzy_score};
use crate::shell::palette::{PaletteModel, PaletteUpdate};

const ROW_HEIGHT: f32 = 48.;
const PANEL_RADIUS: f32 = 17.;

pub struct Palette {
    focus: FocusHandle,
    theme: BrowserTheme,
    model: PaletteModel,
    peak_rows: usize,
    scroll: UniformListScrollHandle,
}

impl EventEmitter<PaletteEvent> for Palette {}

/// 命令栏的输入框。
#[derive(Clone, Copy)]
struct Query;

impl LineHost<Query> for Palette {
    fn line(&self, _: Query) -> &LineEditor {
        self.model.line()
    }

    fn edit_line(&mut self, _: Query) -> &mut LineEditor {
        self.model.edit()
    }

    fn line_updated(
        &mut self,
        _: Query,
        update: LineUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_update(self.model.updated(update), window, cx);
    }
}

impl Palette {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            theme: BrowserTheme::from_appearance(gpui::WindowAppearance::Light),
            model: PaletteModel::default(),
            peak_rows: 0,
            scroll: UniformListScrollHandle::new(),
        }
    }

    pub fn open(
        &mut self,
        placeholder: &str,
        initial: &str,
        theme: BrowserTheme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.theme = theme;
        self.model.open(placeholder, initial);
        self.peak_rows = 0;
        self.reset_scroll(cx);
        self.focus.focus(window, cx);
        window.notify_text_input_changed(&self.focus);
    }

    pub fn set_rows(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) {
        self.peak_rows = self.peak_rows.max(rows.len());
        self.model.set_rows(rows);
        self.reset_scroll(cx);
    }

    pub fn query(&self) -> &str {
        self.model.draft().text()
    }

    /// 原位更新行内容，保留选中项和滚动位置。
    pub fn update_rows(&mut self, rows: Vec<Row>, cx: &mut Context<Self>) {
        self.peak_rows = self.peak_rows.max(rows.len());
        self.model.update_rows(rows);
        cx.notify();
    }

    fn reset_scroll(&self, cx: &mut Context<Self>) {
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let update = self.model.on_key(event.into(), visible_rows(window), cx);
        if update != PaletteUpdate::Propagate {
            self.apply_update(update, window, cx);
            cx.stop_propagation();
        }
    }

    fn apply_update(&self, update: PaletteUpdate, window: &Window, cx: &mut Context<Self>) {
        match update {
            PaletteUpdate::Propagate | PaletteUpdate::Handled => {}
            PaletteUpdate::Reveal(index) => {
                self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
                cx.notify();
            }
            PaletteUpdate::SelectionChanged => {
                window.notify_text_selection_changed(&self.focus);
                cx.notify();
            }
            PaletteUpdate::Preedit => {
                window.invalidate_character_coordinates();
                cx.notify();
            }
            PaletteUpdate::Event(event @ PaletteEvent::Changed(_)) => {
                window.notify_text_input_changed(&self.focus);
                window.invalidate_character_coordinates();
                cx.emit(event);
                cx.notify();
            }
            PaletteUpdate::Event(event) => cx.emit(event),
        }
    }

    fn render_row(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let row = &self.model.rows()[index];
        let theme = self.theme;
        let selected = self.model.selected() == Some(index);
        div().w_full().h(px(ROW_HEIGHT)).py(px(1.)).child(
            div()
                .id(("palette-row", index))
                .role(gpui::Role::ListBoxOption)
                .aria_position_in_set(index + 1)
                .aria_selected(selected)
                .when(selected, |row| row.aria_active_descendant())
                .size_full()
                .rounded(px(10.))
                .px(px(12.))
                .flex()
                .items_center()
                .gap(px(12.))
                .cursor_pointer()
                .when(selected, |row| row.bg(tint(theme, 0x21)))
                .when(!selected, |row| row.hover(|s| s.bg(rgb(theme.tab_hover))))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    if let Some(event) = this.model.activate(index) {
                        cx.emit(event);
                    }
                    cx.stop_propagation();
                }))
                .child(render_icon(
                    row.icon,
                    17.,
                    if selected { theme.accent } else { theme.muted },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .truncate()
                                .text_size(px(13.))
                                .line_height(px(18.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(row.title.clone()),
                        )
                        .when(!row.detail.is_empty(), |d| {
                            d.child(
                                div()
                                    .truncate()
                                    .text_size(px(11.))
                                    .line_height(px(16.))
                                    .text_color(rgb(theme.muted))
                                    .child(row.detail.clone()),
                            )
                        }),
                )
                .when(!row.hint.is_empty(), |d| {
                    d.child(
                        div()
                            .max_w(px(156.))
                            .truncate()
                            .text_size(px(11.))
                            .text_color(rgb(if selected { theme.accent } else { theme.muted }))
                            .child(row.hint.clone()),
                    )
                }),
        )
    }

    fn header(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = self.theme;
        let style = LineStyle {
            size: 16.,
            height: 22.,
            text: theme.text,
            muted: theme.muted,
            accent: theme.accent,
            placeholder: self.model.placeholder().to_owned().into(),
        };
        let input = line_input::render("palette-input", Query, &self.focus, style, cx);
        div()
            .w_full()
            .h(px(58.))
            .px(px(18.))
            .flex()
            .items_center()
            .gap(px(12.))
            .child(render_icon(ChromeIcon::Search, 19., theme.accent))
            .child(input)
            .child(
                keycap("Esc", theme)
                    .id("palette-cancel")
                    .role(gpui::Role::Button)
                    .aria_label("Close")
                    .aria_keyshortcuts("Escape")
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme.tab_hover)))
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.emit(PaletteEvent::Cancel);
                    })),
            )
    }

    fn results(&self, window: &Window, cx: &Context<Self>) -> impl IntoElement + use<> {
        let height = self.model.rows().len().min(visible_rows(window)) as f32 * ROW_HEIGHT;
        div()
            .id("palette-list")
            .role(gpui::Role::ListBox)
            .aria_label("Results")
            .aria_size_of_set(self.model.rows().len())
            .w_full()
            .p(px(8.))
            .border_t_1()
            .border_color(rgb(self.theme.border))
            .child(
                uniform_list(
                    "palette-results",
                    self.model.rows().len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range.map(|index| this.render_row(index, cx)).collect()
                    }),
                )
                .track_scroll(&self.scroll)
                .w_full()
                .h(px(height)),
            )
    }

    fn footer(&self) -> impl IntoElement + use<> {
        let theme = self.theme;
        div()
            .w_full()
            .h(px(38.))
            .px(px(16.))
            .flex()
            .items_center()
            .gap(px(7.))
            .border_t_1()
            .border_color(rgb(theme.border))
            // GPUI 的 overflow_hidden 仅做矩形裁剪，底色必须自身遵循内圆角。
            .rounded_b(px(PANEL_RADIUS - 1.))
            .bg(rgb(theme.chrome))
            .text_color(rgb(theme.muted))
            .text_size(px(11.))
            .when_some(self.model.selected(), |footer, selected| {
                footer
                    .child(format!("{} / {}", selected + 1, self.model.rows().len()))
                    .child(div().flex_1())
                    .child(keycap("↑", theme))
                    .child(keycap("↓", theme))
                    .child(div().mr(px(10.)).child("Navigate"))
            })
            .when(self.model.rows().is_empty(), |f| f.child(div().flex_1()))
            .child(keycap("Enter", theme))
            .child(if self.model.rows().is_empty() {
                "Submit"
            } else {
                "Select"
            })
    }
}

fn visible_rows(window: &Window) -> usize {
    let height = f32::from(window.viewport_size().height);
    ((height - 160.) / ROW_HEIGHT).clamp(1., 8.) as usize
}

fn tint(theme: BrowserTheme, alpha: u8) -> gpui::Rgba {
    rgba((theme.accent << 8) | u32::from(alpha))
}

fn keycap(keys: &'static str, theme: BrowserTheme) -> gpui::Div {
    div()
        .h(px(19.))
        .px(px(5.))
        .flex()
        .items_center()
        .rounded(px(5.))
        .bg(rgb(theme.toolbar))
        .text_color(rgb(theme.muted))
        .text_size(px(11.))
        .border_1()
        .border_color(rgb(theme.border))
        .child(chord(keys))
}

impl Render for Palette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        // 结果变少时只向上收起底边，让输入框与输入法候选窗保持在原位。
        let limit = visible_rows(window);
        let spare = self.peak_rows.min(limit) - self.model.rows().len().min(limit);
        let reserved = spare as f32 * ROW_HEIGHT
            + if self.peak_rows != 0 && self.model.rows().is_empty() {
                17.
            } else {
                0.
            };
        let panel = div()
            .id("command-palette")
            .role(gpui::Role::EditableComboBox)
            .aria_label(self.model.placeholder().to_owned())
            .aria_value(self.model.draft().text().to_owned())
            .aria_expanded(!self.model.rows().is_empty())
            .mb(px(reserved))
            .occlude()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .w(px(636.))
            .max_w(gpui::relative(0.92))
            .flex()
            .flex_col()
            .rounded(px(PANEL_RADIUS))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_2xl()
            .overflow_hidden()
            .bg(rgb(theme.toolbar))
            .text_color(rgb(theme.text))
            .child(self.header(cx))
            .when(!self.model.rows().is_empty(), |p| {
                p.child(self.results(window, cx))
            })
            .child(self.footer());

        div()
            .id("palette-overlay")
            .absolute()
            .top(px(0.))
            .left(px(0.))
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(modal_shield())
            .child(
                div()
                    .id("palette-scrim")
                    .absolute()
                    .size_full()
                    .bg(rgba(0x0a0b_2048))
                    .occlude()
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                        cx.emit(PaletteEvent::Cancel);
                        cx.stop_propagation();
                    })),
            )
            .child(panel)
    }
}

/// 插在网页和模态层之间。DomElement 在窗口冒泡阶段直接接收事件，
/// GPUI 的 occlude 只能拦截使用 hitbox 的元素，仍需截断传给网页的冒泡。
pub(crate) fn modal_shield() -> impl IntoElement {
    fn stop<E>(_: &E, phase: gpui::DispatchPhase, _: &mut Window, cx: &mut gpui::App) {
        if phase.bubble() {
            cx.stop_propagation();
        }
    }
    gpui::canvas(
        |_, _, _| (),
        |_, (), window, _| {
            window.on_mouse_event(stop::<gpui::MouseDownEvent>);
            window.on_mouse_event(stop::<MouseUpEvent>);
            window.on_mouse_event(stop::<MouseMoveEvent>);
            window.on_mouse_event(stop::<gpui::ScrollEvent>);
        },
    )
    .absolute()
    .top(px(0.))
    .left(px(0.))
    .size_full()
}
