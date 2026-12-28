use gpui::prelude::*;
use gpui::{Context, KeyDownEvent, Window, div, px, rgb};
#[cfg(target_os = "linux")]
use gpui::{MouseButton, ResizeEdge};

use super::BrowserWindow;
use crate::ui::address_bar::render as render_address_bar;
use crate::ui::chrome::{
    NavButtons, TopFrameProps, nav_button, render_canvas_frame, render_sidebar_resize_handle,
    render_top_frame,
};
use crate::ui::icons::ChromeIcon;
use crate::ui::theme::BrowserTheme;
use crate::url_bar::START_URL;

use crate::shell::navigation::ActiveTabSnapshot;

impl BrowserWindow {
    fn active_tab_snapshot(&self) -> ActiveTabSnapshot {
        self.tabs
            .get(self.active)
            .map(|tab| ActiveTabSnapshot::from(&*tab.session.borrow()))
            .unwrap_or_default()
    }

    fn build_nav_buttons(
        &self,
        tab: &ActiveTabSnapshot,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> NavButtons {
        NavButtons {
            back: nav_button(
                "nav-back",
                ChromeIcon::Back,
                tab.can_back,
                theme,
                |this: &mut Self, _, window, cx| this.go_back(window, cx),
                cx,
            ),
            forward: nav_button(
                "nav-forward",
                ChromeIcon::Forward,
                tab.can_forward,
                theme,
                |this: &mut Self, _, window, cx| this.go_forward(window, cx),
                cx,
            ),
            reload: nav_button(
                "nav-reload",
                if tab.loading {
                    ChromeIcon::Stop
                } else {
                    ChromeIcon::Reload
                },
                true,
                theme,
                |this: &mut Self, _, window, cx| this.reload_or_stop(window, cx),
                cx,
            ),
            home: nav_button(
                "nav-home",
                ChromeIcon::Home,
                true,
                theme,
                |this: &mut Self, _, window, cx| this.navigate_active(START_URL, window, cx),
                cx,
            ),
        }
    }

    fn build_address_bar(
        &self,
        tab: &ActiveTabSnapshot,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        render_address_bar(
            &self.url_editor,
            &tab.active_url,
            tab.loading
                && !self.workspace.reduce_motion
                && (self.little.is_some() || !(self.sidebar_open || self.sidebar_hover.visible)),
            &self.address_focus,
            window,
            theme,
            |this: &mut Self, _, window, cx| this.focus_address_bar(window, cx),
            |this: &mut Self, event, window, cx| this.on_address_key(event, window, cx),
            cx,
        )
    }

    fn render_workspace(
        &mut self,
        tab: &ActiveTabSnapshot,
        viewport: gpui::Stateful<gpui::Div>,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if self.dom_fullscreen {
            return render_canvas_frame(viewport, false, true, theme);
        }

        let nav = self.build_nav_buttons(tab, theme, cx);
        let address = self.build_address_bar(tab, window, theme, cx);
        if self.little.is_some() {
            return self.render_little(viewport, nav, address, window, theme, cx);
        }
        let tools = Some(self.window_tools(window, theme, cx));
        let floating = self.sidebar_hover.visible;
        let (sidebar, top_props) = if self.sidebar_open || floating {
            (
                Some(self.render_sidebar_panel(nav, address, tab.loading, theme, cx)),
                TopFrameProps {
                    sidebar_open: true,
                    active_title: tab.active_title.clone(),
                    tools,
                    theme,
                    on_toggle_sidebar: None,
                    nav: None,
                    address: None,
                },
            )
        } else {
            (
                None,
                TopFrameProps {
                    sidebar_open: false,
                    active_title: tab.active_title.clone(),
                    tools,
                    theme,
                    on_toggle_sidebar: Some(Box::new(|this: &mut Self, window, cx| {
                        this.toggle_sidebar(window, cx);
                    })),
                    nav: Some(nav),
                    address: Some(address),
                },
            )
        };
        let main_col = div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(theme.chrome))
            .child(render_top_frame(top_props, window, cx))
            .child(render_canvas_frame(
                viewport,
                self.sidebar_open,
                false,
                theme,
            ));

        let row = div()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .flex()
            .flex_row()
            .bg(rgb(theme.chrome));
        if self.sidebar_open {
            return row
                .child(sidebar.expect("docked sidebar"))
                .child(render_sidebar_resize_handle(
                    theme,
                    |this: &mut Self, cx| {
                        this.resizing_sidebar = true;
                        cx.notify();
                    },
                    cx,
                ))
                .child(main_col);
        }
        // 浮动侧栏只覆盖画布，当前页与各分屏沿用收起时的视口。
        row.child(main_col).when(self.can_reveal_sidebar(), |d| {
            d.relative()
                .child(self.sidebar_hover_area(theme, cx).children(sidebar))
        })
    }

    fn sidebar_hover_area(
        &self,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let floating = self.sidebar_hover.visible;
        div()
            .id("sidebar-hover")
            .debug_selector(|| "sidebar-hover".into())
            .absolute()
            .left_0()
            .top(px(if floating {
                0.
            } else {
                crate::shell::layout::TOP_FRAME_HEIGHT
            }))
            .bottom_0()
            .w(px(if floating {
                self.sidebar_width
            } else {
                crate::shell::layout::FRAME_PAD
            }))
            .on_hover(cx.listener(Self::hover_sidebar))
            .when(floating, |overlay| {
                overlay
                    .occlude()
                    .shadow_xl()
                    .bg(rgb(theme.chrome))
                    .on_drag_move(cx.listener(Self::drag_sidebar))
            })
    }
}

impl BrowserWindow {
    fn capture_browser_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.capture_switcher_key(event, window, cx) {
            return;
        }
        if self.page_menu.is_some() {
            self.menu_key = Some(event.keystroke.key.clone());
            self.capture_menu_key(event, window, cx);
            return;
        }
        if self.menu_key.as_ref() == Some(&event.keystroke.key) {
            self.menu_key = None;
        }
        if self.dragging_resize() {
            self.finish_resize(None, event.keystroke.key == "escape", window, cx);
            cx.stop_propagation();
            return;
        }
        if self.palette_open() {
            return;
        }
        if self.boosts_open() {
            self.capture_boost_key(event, window, cx);
            return;
        }
        if self.snapshot_open() {
            if event.keystroke.key == "escape" {
                self.close_snapshot(window, cx);
                cx.stop_propagation();
            }
            return;
        }
        if self.capture_little_key(event, window, cx) {
            return;
        }
        if self.capture_desk_key(event, window, cx) {
            return;
        }
        if self.capture_settings_key(event, window, cx) {
            return;
        }
        self.capture_fullscreen_key(event, window, cx);
    }
}

impl Render for BrowserWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.can_reveal_sidebar() {
            self.sidebar_hover = Default::default();
        }
        self.update_pane_widths(window);
        self.sync_active_viewport(window, cx);
        if !self.address_focus.is_focused(window) && self.url_editor.is_editing() {
            let url = self
                .tabs
                .get(self.active)
                .map(|tab| tab.session.borrow().url().to_owned())
                .unwrap_or_else(|| START_URL.to_owned());
            self.url_editor.reset_to(&url);
        }

        let tab = self.active_tab_snapshot();
        let appearance = window.appearance();
        self.dark = matches!(
            appearance,
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        );
        let theme = BrowserTheme::from_appearance(appearance)
            .tinted(self.workspace.current().color, self.dark);
        let shell_bg = if self.dom_fullscreen {
            rgb(0x0000_0000)
        } else {
            rgb(theme.chrome)
        };
        if !cx.has_active_drag() {
            self.pane_drop = None;
            self.tab_drop_slot = None;
        }
        let viewport = self.render_pages(window, theme, cx);
        let mut root = div()
            .id("browser-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(shell_bg)
            .text_color(rgb(theme.text))
            .child(self.resize_events(cx))
            .capture_key_down(cx.listener(Self::capture_browser_key))
            .on_modifiers_changed(cx.listener(Self::switcher_modifiers))
            .capture_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, cx| {
                if this.menu_key.as_ref() == Some(&event.keystroke.key) {
                    this.menu_key = None;
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this.interaction_blocked() {
                    this.handle_global_shortcut(event, window, cx);
                }
            }))
            .child(self.render_workspace(&tab, viewport, window, theme, cx))
            .child(self.swipe_layer(cx));
        if let Some(panel) = self.render_devtools(window, cx) {
            root = root.child(panel);
        }
        root = root
            .children(self.render_peek(window, theme, cx))
            .children(self.resize_layer(window, theme))
            .children(self.render_snapshot(theme, cx))
            .children(self.render_boosts(theme, cx))
            .when(self.palette_open(), |d| d.child(self.palette.clone()))
            .children(self.render_notice(theme))
            .children(self.render_page_menu(window, theme, cx))
            .children(self.render_switcher(window, theme, cx));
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
