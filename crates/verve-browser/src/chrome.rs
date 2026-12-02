//! Browser window chrome rendering: multi-tab strip, navigation toolbar, and hover URL pill.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{ClickEvent, Context, MouseButton, MouseDownEvent, Window, div, px, rgb};

/// Callback invoked with a tab's index.
pub type TabIndexCallback<V> = Box<dyn Fn(&mut V, usize, &mut Window, &mut Context<V>)>;

/// Callback invoked for a parameterless tab-strip action.
pub type TabActionCallback<V> = Box<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;

/// Lightweight view snapshot of one tab for rendering the tab strip.
pub struct TabStripItem {
    pub index: usize,
    pub title: String,
    pub loading: bool,
    pub active: bool,
}

/// Callbacks for tab strip interactions.
pub struct TabStripActions<V: 'static> {
    pub on_select: TabIndexCallback<V>,
    pub on_close: TabIndexCallback<V>,
    pub on_new_tab: TabActionCallback<V>,
}

/// Renders the top multi-tab strip (`36px` tall).
pub fn render_tab_strip<V: 'static>(
    tabs: Vec<TabStripItem>,
    actions: TabStripActions<V>,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    let on_select = Rc::new(actions.on_select);
    let on_close = Rc::new(actions.on_close);
    let on_new_tab = actions.on_new_tab;

    let mut strip = div()
        .id("tab-strip")
        .h(px(36.))
        .w_full()
        .px(px(8.))
        .pt(px(5.))
        .bg(rgb(0x00e6_ebf2))
        .flex()
        .flex_row()
        .items_end()
        .gap(px(4.));

    for item in tabs {
        strip = strip.child(render_tab_item(
            item,
            Rc::clone(&on_select),
            Rc::clone(&on_close),
            cx,
        ));
    }

    strip.child(
        div()
            .id("new-tab-btn")
            .w(px(26.))
            .h(px(26.))
            .mb(px(3.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(rgb(0x0047_5569))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x00cf_d8e3)).text_color(rgb(0x000f_172a)))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                on_new_tab(this, window, cx);
            }))
            .child("+"),
    )
}

fn render_tab_item<V: 'static>(
    item: TabStripItem,
    on_select: Rc<TabIndexCallback<V>>,
    on_close: Rc<TabIndexCallback<V>>,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let idx = item.index;
    let mid_close = Rc::clone(&on_close);
    let tab_bg = if item.active {
        0x00ff_ffff
    } else {
        0x00d9_e0ea
    };
    let tab_fg = if item.active {
        0x000f_172a
    } else {
        0x0047_5569
    };
    let label = truncate_title(&item.title, 26);
    let dot_color = if item.loading {
        0x0025_63eb
    } else if item.active {
        0x0010_b981
    } else {
        0x0094_a3b8
    };

    div()
        .id(("browser-tab", idx))
        .h(px(31.))
        .min_w(px(108.))
        .max_w(px(210.))
        .px(px(10.))
        .rounded_t(px(8.))
        .bg(rgb(tab_bg))
        .text_color(rgb(tab_fg))
        .text_xs()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .cursor_pointer()
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                mid_close(this, idx, window, cx);
            }),
        )
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            on_select(this, idx, window, cx);
        }))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .overflow_hidden()
                .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(dot_color)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(label),
                ),
        )
        .child(render_tab_close_btn(idx, on_close, cx))
        .into_any_element()
}

fn render_tab_close_btn<V: 'static>(
    idx: usize,
    on_close: Rc<TabIndexCallback<V>>,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    div()
        .id(("close-tab", idx))
        .w(px(18.))
        .h(px(18.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(0x0064_748b))
        .hover(|s| s.bg(rgb(0x00cb_d5e1)).text_color(rgb(0x000f_172a)))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            on_close(this, idx, window, cx);
        }))
        .child("×")
        .into_any_element()
}

/// Renders one toolbar navigation button (Back, Forward, Reload/Stop, Home).
pub fn nav_button<V: 'static>(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    on_click: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let mut btn = div()
        .id(id)
        .w(px(28.))
        .h(px(28.))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .text_sm()
        .text_color(rgb(if enabled { 0x001e_293b } else { 0x00b0_b9c6 }));
    if enabled {
        btn = btn
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x00e9_eef5)))
            .on_click(cx.listener(on_click));
    }
    btn.child(label).into_any_element()
}

/// Renders the thin loading progress accent line at the bottom of the toolbar.
pub fn render_loading_bar(loading: bool) -> impl IntoElement {
    let color = if loading { 0x0025_63eb } else { 0x00e2_e8f0 };
    div()
        .h(px(if loading { 2. } else { 1. }))
        .w_full()
        .bg(rgb(color))
}

/// Renders the bottom-left hovered link URL status pill over the viewport.
pub fn render_hover_pill(url: &str) -> impl IntoElement {
    div()
        .absolute()
        .bottom(px(6.))
        .left(px(6.))
        .max_w(px(560.))
        .px(px(10.))
        .py(px(3.))
        .rounded(px(6.))
        .bg(rgb(0x00f1_f5f9))
        .border_1()
        .border_color(rgb(0x00cb_d5e1))
        .text_xs()
        .text_color(rgb(0x0033_4155))
        .whitespace_nowrap()
        .overflow_hidden()
        .child(truncate_title(url, 88))
}

fn truncate_title(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
