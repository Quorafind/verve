use gpui::prelude::*;
use gpui::{Context, KeyDownEvent, Window, div, px, rgb};
#[cfg(target_os = "linux")]
use gpui::{MouseButton, ResizeEdge};

use super::BrowserWindow;
use crate::ui::address_bar::render as render_address_bar;
use crate::ui::chrome::{
    TabStripActions, TabStripItem, nav_button, render_hover_pill, render_loading_bar,
    render_titlebar, render_toolbar,
};
use crate::ui::theme::BrowserTheme;
use crate::url_bar::START_URL;

impl BrowserWindow {
    fn render_toolbar(
        &self,
        can_back: bool,
        can_forward: bool,
        loading: bool,
        active_url: &str,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let address = render_address_bar(
            &self.url_editor,
            active_url,
            &self.address_focus,
            window,
            theme,
            |this: &mut Self, _, window, cx| this.focus_address_bar(window, cx),
            |this: &mut Self, event, window, cx| this.on_address_key(event, window, cx),
            cx,
        );
        let back = nav_button(
            "nav-back",
            "‹",
            can_back,
            theme,
            |this: &mut Self, _, window, cx| this.go_back(window, cx),
            cx,
        );
        let forward = nav_button(
            "nav-forward",
            "›",
            can_forward,
            theme,
            |this: &mut Self, _, window, cx| this.go_forward(window, cx),
            cx,
        );
        let reload = nav_button(
            "nav-reload",
            if loading { "×" } else { "↻" },
            true,
            theme,
            |this: &mut Self, _, window, cx| this.reload_or_stop(window, cx),
            cx,
        );
        let home = nav_button(
            "nav-home",
            "⌂",
            true,
            theme,
            |this: &mut Self, _, window, cx| this.navigate_active(START_URL, window, cx),
            cx,
        );
        render_toolbar(theme, back, forward, reload, home, address)
    }

    fn render_tabs(
        &self,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let strip_items: Vec<TabStripItem> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let session = tab.session.borrow();
                TabStripItem {
                    index,
                    title: session.title().to_owned(),
                    loading: session.is_loading(),
                    active: index == self.active,
                }
            })
            .collect();
        render_titlebar(
            strip_items,
            TabStripActions {
                on_select: Box::new(|this: &mut Self, index, window, cx| {
                    this.select_tab(index, window, cx);
                }),
                on_close: Box::new(|this: &mut Self, index, window, cx| {
                    this.close_tab(index, window, cx);
                }),
                on_new_tab: Box::new(|this: &mut Self, window, cx| {
                    this.open_tab(START_URL.to_owned(), true, window, cx);
                }),
            },
            window,
            theme,
            cx,
        )
    }
}

impl Render for BrowserWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_active_viewport(window, cx);
        if !self.address_focus.is_focused(window) && self.url_editor.is_editing() {
            let url = self
                .tabs
                .get(self.active)
                .map(|tab| tab.session.borrow().url().to_owned())
                .unwrap_or_else(|| START_URL.to_owned());
            self.url_editor.reset_to(&url);
        }

        let (can_back, can_forward, loading, active_url, hover_url, active_view) = self
            .tabs
            .get(self.active)
            .map(|tab| {
                let session = tab.session.borrow();
                (
                    session.can_back(),
                    session.can_forward(),
                    session.is_loading(),
                    session.url().to_owned(),
                    tab.rendered_hover_url.clone(),
                    Some(tab.view.clone()),
                )
            })
            .unwrap_or_else(|| {
                (
                    false,
                    false,
                    false,
                    START_URL.to_owned(),
                    String::new(),
                    None,
                )
            });

        let fullscreen = self.dom_fullscreen;
        let appearance = window.appearance();
        self.dark = matches!(
            appearance,
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        );
        let theme = BrowserTheme::from_appearance(appearance);
        let background = if fullscreen {
            rgb(0x0000_0000)
        } else {
            rgb(theme.page)
        };
        let mut content = div()
            .id("browser-viewport")
            .relative()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_hidden()
            .bg(background);
        if let Some(view) = active_view {
            content = content.child(view);
        }
        if !fullscreen && !hover_url.is_empty() {
            content = content.child(render_hover_pill(&hover_url, theme));
        }

        let mut root = div()
            .id("browser-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(background)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.capture_fullscreen_key(event, window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_global_shortcut(event, window, cx);
            }));
        if !fullscreen {
            root = root
                .child(self.render_tabs(window, theme, cx))
                .child(self.render_toolbar(
                    can_back,
                    can_forward,
                    loading,
                    &active_url,
                    window,
                    theme,
                    cx,
                ))
                .child(render_loading_bar(loading, theme));
        }
        root = root.child(content);
        if let Some(panel) = self.render_devtools(window, cx) {
            root = root.child(panel);
        }
        #[cfg(target_os = "linux")]
        {
            root = root.child(render_resize_handles());
        }
        root
    }
}

#[cfg(target_os = "linux")]
fn render_resize_handles() -> impl IntoElement {
    div()
        .id("window-resize-handles")
        .absolute()
        .size_full()
        .child(resize_handle("resize-top", ResizeEdge::Top))
        .child(resize_handle("resize-bottom", ResizeEdge::Bottom))
        .child(resize_handle("resize-left", ResizeEdge::Left))
        .child(resize_handle("resize-right", ResizeEdge::Right))
        .child(resize_handle("resize-top-left", ResizeEdge::TopLeft))
        .child(resize_handle("resize-top-right", ResizeEdge::TopRight))
        .child(resize_handle("resize-bottom-left", ResizeEdge::BottomLeft))
        .child(resize_handle(
            "resize-bottom-right",
            ResizeEdge::BottomRight,
        ))
}

#[cfg(target_os = "linux")]
fn resize_handle(id: &'static str, edge: ResizeEdge) -> gpui::Stateful<gpui::Div> {
    let cursor = match edge {
        ResizeEdge::Top | ResizeEdge::Bottom => gpui::CursorStyle::ResizeUpDown,
        ResizeEdge::Left | ResizeEdge::Right => gpui::CursorStyle::ResizeLeftRight,
        ResizeEdge::TopLeft | ResizeEdge::BottomRight => gpui::CursorStyle::ResizeUpLeftDownRight,
        ResizeEdge::TopRight | ResizeEdge::BottomLeft => gpui::CursorStyle::ResizeUpRightDownLeft,
    };
    let mut handle = div().id(id).absolute().cursor(cursor).on_mouse_down(
        MouseButton::Left,
        move |_, window, _| {
            window.start_window_resize(edge);
        },
    );
    match edge {
        ResizeEdge::Top => {
            handle = handle.top(px(0.)).left(px(8.)).right(px(8.)).h(px(5.));
        }
        ResizeEdge::Bottom => {
            handle = handle.bottom(px(0.)).left(px(8.)).right(px(8.)).h(px(5.));
        }
        ResizeEdge::Left => {
            handle = handle.left(px(0.)).top(px(8.)).bottom(px(8.)).w(px(5.));
        }
        ResizeEdge::Right => {
            handle = handle.right(px(0.)).top(px(8.)).bottom(px(8.)).w(px(5.));
        }
        ResizeEdge::TopLeft => handle = handle.top(px(0.)).left(px(0.)).size(px(8.)),
        ResizeEdge::TopRight => handle = handle.top(px(0.)).right(px(0.)).size(px(8.)),
        ResizeEdge::BottomLeft => {
            handle = handle.bottom(px(0.)).left(px(0.)).size(px(8.));
        }
        ResizeEdge::BottomRight => {
            handle = handle.bottom(px(0.)).right(px(0.)).size(px(8.));
        }
    }
    handle
}
