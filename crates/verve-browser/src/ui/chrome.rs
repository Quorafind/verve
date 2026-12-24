use std::rc::Rc;

use gpui::WindowControlArea;
use gpui::prelude::*;
use gpui::{ClickEvent, Context, MouseButton, MouseDownEvent, Window, div, px, rgb};

use crate::ui::theme::BrowserTheme;

pub type TabIndexCallback<V> = Box<dyn Fn(&mut V, usize, &mut Window, &mut Context<V>)>;
pub type TabActionCallback<V> = Box<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;

pub struct TabStripItem {
    pub index: usize,
    pub title: String,
    pub loading: bool,
    pub active: bool,
}

pub struct TabStripActions<V: 'static> {
    pub on_select: TabIndexCallback<V>,
    pub on_close: TabIndexCallback<V>,
    pub on_new_tab: TabActionCallback<V>,
}

pub fn render_titlebar<V: 'static>(
    tabs: Vec<TabStripItem>,
    actions: TabStripActions<V>,
    window: &Window,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    let on_select = Rc::new(actions.on_select);
    let on_close = Rc::new(actions.on_close);
    let on_new_tab = actions.on_new_tab;

    let mut tab_list = div()
        .id("browser-tabs")
        .flex_1()
        .min_w(px(0.))
        .h_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.))
        .overflow_x_scroll();
    for item in tabs {
        tab_list = tab_list.child(render_tab_item(
            item,
            Rc::clone(&on_select),
            Rc::clone(&on_close),
            theme,
            cx,
        ));
    }

    let titlebar = div()
        .id("browser-titlebar")
        .h(px(44.))
        .w_full()
        .px(px(10.))
        .gap(px(8.))
        .bg(rgb(theme.chrome))
        .flex()
        .flex_row()
        .items_center();

    #[cfg(target_os = "macos")]
    let titlebar = titlebar.child(div().w(px(62.)));

    titlebar
        .child(
            div()
                .id("browser-brand")
                .h(px(28.))
                .gap(px(8.))
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .w(px(25.))
                        .h(px(25.))
                        .rounded(px(8.))
                        .bg(rgb(theme.accent))
                        .text_color(rgb(0x00ff_ffff))
                        .text_xs()
                        .font_weight(gpui::FontWeight::BOLD)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child("V"),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(rgb(theme.text))
                        .child("Verve"),
                ),
        )
        .child(tab_list)
        .child(
            div()
                .id("new-tab-btn")
                .w(px(27.))
                .h(px(27.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .justify_center()
                .text_lg()
                .text_color(rgb(theme.muted))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme.tab_hover)).text_color(rgb(theme.text)))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    on_new_tab(this, window, cx);
                }))
                .child("+"),
        )
        .child(
            div()
                .id("window-drag-space")
                .w(px(56.))
                .min_w(px(18.))
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        )
        .child(render_window_controls(window, theme))
}

fn render_tab_item<V: 'static>(
    item: TabStripItem,
    on_select: Rc<TabIndexCallback<V>>,
    on_close: Rc<TabIndexCallback<V>>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let index = item.index;
    let close = Rc::clone(&on_close);
    let background = if item.active {
        theme.tab_active
    } else {
        theme.tab_inactive
    };
    let foreground = if item.active { theme.text } else { theme.muted };
    let indicator = if item.loading {
        theme.accent
    } else if item.active {
        theme.positive
    } else {
        theme.muted
    };

    div()
        .id(("browser-tab", index))
        .w(px(188.))
        .min_w(px(112.))
        .max_w(px(230.))
        .h(px(32.))
        .px(px(10.))
        .rounded(px(10.))
        .bg(rgb(background))
        .text_color(rgb(foreground))
        .text_sm()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(theme.tab_hover)))
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                close(this, index, window, cx);
            }),
        )
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            on_select(this, index, window, cx);
        }))
        .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(indicator)))
        .child(
            div()
                .id(("browser-tab-title", index))
                .flex_1()
                .min_w(px(0.))
                .whitespace_nowrap()
                .overflow_hidden()
                .child(truncate_title(&item.title, 36)),
        )
        .child(
            div()
                .id(("close-tab", index))
                .w(px(20.))
                .h(px(20.))
                .rounded(px(6.))
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(theme.muted))
                .hover(|style| style.bg(rgb(theme.border)).text_color(rgb(theme.text)))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    on_close(this, index, window, cx);
                }))
                .child("×"),
        )
        .into_any_element()
}

fn render_window_controls(window: &Window, theme: BrowserTheme) -> impl IntoElement {
    #[cfg(target_os = "macos")]
    {
        let _ = (window, theme);
        div().w(px(0.))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let controls = window.window_controls();
        let mut row = div()
            .id("window-controls")
            .h_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.));
        if controls.minimize {
            row = row.child(window_control_button(
                "window-minimize",
                "−",
                WindowControlArea::Min,
                theme,
            ));
        }
        if controls.maximize {
            row = row.child(window_control_button(
                "window-maximize",
                if window.is_maximized() { "❐" } else { "□" },
                WindowControlArea::Max,
                theme,
            ));
        }
        row.child(window_control_button(
            "window-close",
            "×",
            WindowControlArea::Close,
            theme,
        ))
    }
}

#[cfg(not(target_os = "macos"))]
fn window_control_button(
    id: &'static str,
    label: &'static str,
    area: WindowControlArea,
    theme: BrowserTheme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .w(px(42.))
        .h(px(32.))
        .rounded(px(8.))
        .flex()
        .items_center()
        .justify_center()
        .text_sm()
        .text_color(rgb(theme.muted))
        .cursor_pointer()
        .hover(|style| {
            if area == WindowControlArea::Close {
                style.bg(rgb(theme.negative)).text_color(rgb(0x00ff_ffff))
            } else {
                style.bg(rgb(theme.tab_hover)).text_color(rgb(theme.text))
            }
        })
        .window_control_area(area)
        .child(label)
}

pub fn nav_button<V: 'static>(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    theme: BrowserTheme,
    on_click: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let mut button = div()
        .id(id)
        .w(px(32.))
        .h(px(32.))
        .rounded(px(10.))
        .flex()
        .items_center()
        .justify_center()
        .text_lg()
        .text_color(rgb(if enabled { theme.text } else { theme.muted }));
    if enabled {
        button = button
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme.tab_hover)))
            .on_click(cx.listener(on_click));
    }
    button.child(label).into_any_element()
}

pub fn render_toolbar(
    theme: BrowserTheme,
    back: gpui::AnyElement,
    forward: gpui::AnyElement,
    reload: gpui::AnyElement,
    home: gpui::AnyElement,
    address: gpui::AnyElement,
) -> impl IntoElement {
    div()
        .id("nav-toolbar")
        .h(px(46.))
        .w_full()
        .px(px(12.))
        .gap(px(8.))
        .bg(rgb(theme.toolbar))
        .border_b_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_row()
        .items_center()
        .child(back)
        .child(forward)
        .child(reload)
        .child(home)
        .child(address)
}

pub fn render_loading_bar(loading: bool, theme: BrowserTheme) -> impl IntoElement {
    div()
        .h(px(2.))
        .w_full()
        .bg(rgb(if loading { theme.accent } else { theme.border }))
}

pub fn render_hover_pill(url: &str, theme: BrowserTheme) -> impl IntoElement {
    div()
        .absolute()
        .bottom(px(10.))
        .left(px(10.))
        .max_w(px(560.))
        .px(px(12.))
        .py(px(5.))
        .rounded(px(9.))
        .bg(rgb(theme.toolbar))
        .border_1()
        .border_color(rgb(theme.border))
        .text_xs()
        .text_color(rgb(theme.text))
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
