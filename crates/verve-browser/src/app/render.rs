mod docks;
pub(super) mod glass;

#[cfg(target_os = "linux")]
use gpui::ResizeEdge;
use gpui::prelude::*;
use gpui::{Context, KeyDownEvent, MouseButton, Window, div, px, rgb};

use super::BrowserWindow;
use super::commands::Action;
use crate::appearance::Appearance;
use crate::ui::address_bar::render as render_address_bar;
use crate::ui::chrome::{NavButtons, nav_button, render_canvas_frame};
use crate::ui::components::overlay;
use crate::ui::icons::ChromeIcon;
use crate::ui::theme::BrowserTheme;
use crate::url_bar::START_URL;
use crate::zoom::Step;

use crate::shell::navigation::ActiveTabSnapshot;

pub(super) fn prefers_dark(window: &Window) -> bool {
    matches!(
        window.appearance(),
        gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
    )
}

/// 菜单、对话框和窗口材质也使用选定的外观。Linux 的窗口没有这些部分。
pub(super) fn apply_appearance(choice: Appearance, cx: &gpui::App) {
    cx.set_window_appearance(match choice {
        Appearance::System => None,
        Appearance::Light => Some(gpui::WindowAppearance::Light),
        Appearance::Dark => Some(gpui::WindowAppearance::Dark),
    });
}

impl BrowserWindow {
    /// 系统切换深浅色时，已打开的网页也要收到新的 `prefers-color-scheme`。
    pub(super) fn follow_appearance(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.dark = self.workspace.appearance.is_dark(prefers_dark(window));
        self.boost_panel.set_dark(self.dark, cx);
        for tab in &self.tabs {
            tab.session.borrow_mut().set_dark(self.dark);
            tab.view.update(cx, |view, cx| {
                view.set_prefers_dark(self.dark);
                cx.notify();
            });
        }
        cx.notify();
    }

    fn window_theme(&mut self, window: &Window) -> BrowserTheme {
        self.dark = self.workspace.appearance.is_dark(prefers_dark(window));
        match &self.sidebar_menu {
            Some(menu) if menu.kind == crate::shell::sidebar::MenuKind::Theme => {
                BrowserTheme::for_glass(menu.color, menu.glass, self.dark)
            }
            _ => BrowserTheme::for_space(self.workspace.current(), self.dark),
        }
    }

    fn window_background(
        &self,
        window: &mut Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Background {
        if self.dom_fullscreen {
            rgb(0x0000_0000).into()
        } else if self.little.is_some() {
            rgb(theme.chrome).into()
        } else {
            glass::gradient(theme.glass, glass::native(window, cx))
        }
    }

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
        loader: bool,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        render_address_bar(
            &self.url_editor,
            &tab.active_url,
            tab.loading && !self.workspace.reduce_motion && loader,
            &self.address_focus,
            window,
            theme,
            zoom_badge(tab.zoom, theme, cx),
            |this: &mut Self, window, cx| this.focus_address_bar(window, cx),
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
            return render_canvas_frame(viewport, false, false, true, theme);
        }
        if self.little.is_some() {
            let nav = self.build_nav_buttons(tab, theme, cx);
            let address = self.build_address_bar(tab, true, window, theme, cx);
            return self.render_little(viewport, nav, address, window, theme, cx);
        }
        self.render_docks(tab, viewport, window, theme, cx)
    }

    fn sidebar_hover_area(
        &self,
        window: &Window,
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
                    // 先遮住网页，再少量混入当前可见窗格的模糊结果。采样失败时保持实底。
                    .bg(glass::gradient(theme.glass, false))
                    .child(self.sidebar_backdrop(window, theme, cx))
                    .when(theme.glass.grain_opacity > 0., |d| {
                        d.child(glass::grain(theme.glass, None))
                    })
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
        if self.capture_layout_key(event, window, cx) {
            return;
        }
        if self.sidebar_menu.is_some() {
            self.menu_key = Some(event.keystroke.key.clone());
            self.capture_sidebar_key(event, window, cx);
            return;
        }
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
        if self.capture_dialog_key(event, window, cx) {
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
        if self.capture_find_key(event, window, cx) || self.capture_desk_key(event, window, cx) {
            return;
        }
        if self.capture_settings_key(event, window, cx) {
            return;
        }
        self.capture_fullscreen_key(event, window, cx);
    }

    fn prepare_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_menu.is_some() && !self.sidebar_menu_valid() {
            self.dismiss_sidebar_menu(cx);
        }
        if !self.can_reveal_sidebar() {
            self.sidebar_hover = Default::default();
        }
        self.update_pane_widths(window);
        self.sync_active_viewport(window, cx);
        if !self.component_overlay_open()
            && !self.address_focus.is_focused(window)
            && self.url_editor.is_editing()
        {
            let url = self
                .tabs
                .get(self.active)
                .map(|tab| tab.session.borrow().url().to_owned())
                .unwrap_or_else(|| START_URL.to_owned());
            self.url_editor.reset_to(&url);
        }
    }
}

impl Render for BrowserWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.prepare_workspace(window, cx);
        let tab = self.active_tab_snapshot();
        let theme = self.window_theme(window);
        let desktop = !self.dom_fullscreen && self.little.is_none();
        let shell_bg = self.window_background(window, theme, cx);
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
            .when(desktop && theme.glass.grain_opacity > 0., |d| {
                d.child(glass::grain(theme.glass, Some(self.window_layout(window))))
            })
            .child(self.resize_events(cx))
            .capture_key_down(cx.listener(Self::capture_browser_key))
            .on_modifiers_changed(cx.listener(Self::switcher_modifiers))
            .capture_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, cx| {
                if this.component_overlay_open()
                    || this.sidebar_menu.is_some()
                    || this.menu_key.as_ref() == Some(&event.keystroke.key)
                {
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
            .children(self.temporary_address(&tab, window, theme, cx))
            .children(self.render_peek(window, theme, cx))
            .children(self.resize_layer(window, theme))
            .children(self.render_snapshot(theme, cx))
            .children(self.render_boosts(theme, cx))
            .when(self.palette_open(), |d| d.child(self.palette.clone()))
            .children(self.render_notice(theme, cx))
            .children(self.render_page_menu(window, theme, cx))
            .children(self.render_sidebar_menu(window, theme, cx))
            .children(self.render_switcher(window, theme, cx))
            .children(self.render_page_dialog(window, theme, cx))
            .when_some(
                overlay(&self.component_editor, theme, window, cx),
                |root, editor| {
                    root.child(
                        div()
                            .id("component-overlay")
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .track_focus(&self.component_focus)
                            .child(editor),
                    )
                },
            );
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

/// 网页没有按原始大小显示时，在地址旁标出比例。点按后恢复。
fn zoom_badge(
    zoom: u16,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> Option<gpui::AnyElement> {
    (zoom != 100).then(|| {
        div()
            .id("page-zoom")
            .debug_selector(|| "page-zoom".into())
            .role(gpui::Role::Button)
            .aria_label("Reset page zoom")
            .flex_shrink_0()
            .px(px(6.))
            .rounded(px(6.))
            .cursor_pointer()
            .text_size(px(11.))
            .text_color(rgb(theme.muted))
            .hover(move |badge| badge.text_color(rgb(theme.text)))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, window, cx| {
                this.run_action(Action::Zoom(Step::Reset), "", window, cx);
            }))
            .child(format!("{zoom}%"))
            .into_any_element()
    })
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
