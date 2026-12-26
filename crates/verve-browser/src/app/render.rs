#[cfg(target_os = "linux")]
use gpui::ResizeEdge;
use gpui::prelude::*;
use gpui::{
    Context, KeyDownEvent, MouseButton, MouseMoveEvent, MouseUpEvent, Window, div, px, rgb,
};

use super::BrowserWindow;
use crate::ui::address_bar::render as render_address_bar;
use crate::ui::chrome::{
    NavButtons, SidebarProps, TabStripActions, TabStripItem, TopFrameProps, nav_button,
    render_canvas_frame, render_hover_pill, render_sidebar, render_sidebar_resize_handle,
    render_top_frame,
};
use crate::ui::icons::ChromeIcon;
use crate::ui::theme::BrowserTheme;
use crate::url_bar::START_URL;

struct ActiveTabSnapshot {
    can_back: bool,
    can_forward: bool,
    loading: bool,
    active_url: String,
    active_title: String,
    hover_url: String,
    active_view: Option<gpui::Entity<verve_webview::DomView>>,
}

impl BrowserWindow {
    fn active_tab_snapshot(&self) -> ActiveTabSnapshot {
        self.tabs
            .get(self.active)
            .map(|tab| {
                let session = tab.session.borrow();
                ActiveTabSnapshot {
                    can_back: session.can_back(),
                    can_forward: session.can_forward(),
                    loading: session.is_loading(),
                    active_url: session.url().to_owned(),
                    active_title: session.title().to_owned(),
                    hover_url: tab.rendered_hover_url.clone(),
                    active_view: Some(tab.view.clone()),
                }
            })
            .unwrap_or_else(|| ActiveTabSnapshot {
                can_back: false,
                can_forward: false,
                loading: false,
                active_url: START_URL.to_owned(),
                active_title: "Verve Browser".to_owned(),
                hover_url: String::new(),
                active_view: None,
            })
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
        active_url: &str,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        render_address_bar(
            &self.url_editor,
            active_url,
            &self.address_focus,
            window,
            theme,
            |this: &mut Self, _, window, cx| this.focus_address_bar(window, cx),
            |this: &mut Self, event, window, cx| this.on_address_key(event, window, cx),
            cx,
        )
    }

    fn render_sidebar_panel(
        &self,
        tab: &ActiveTabSnapshot,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let tabs: Vec<TabStripItem> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let session = item.session.borrow();
                TabStripItem {
                    index,
                    title: session.title().to_owned(),
                    loading: session.is_loading(),
                    active: index == self.active,
                    frozen: session.is_frozen(),
                    discarded: session.is_discarded(),
                    can_toggle_freeze: session.can_toggle_background_freeze(),
                }
            })
            .collect();
        let nav = self.build_nav_buttons(tab, theme, cx);
        let address = self.build_address_bar(&tab.active_url, window, theme, cx);
        render_sidebar(
            SidebarProps {
                width: self.sidebar_width,
                loading: tab.loading,
                drop_slot: self.tab_drop_slot,
                tabs,
                actions: TabStripActions {
                    on_select: Box::new(|this: &mut Self, index, window, cx| {
                        this.select_tab(index, window, cx);
                    }),
                    on_close: Box::new(|this: &mut Self, index, window, cx| {
                        this.close_tab(index, window, cx);
                    }),
                    on_toggle_freeze: Box::new(|this: &mut Self, index, _, cx| {
                        if let Some(tab) = this.tabs.get(index)
                            && tab.session.borrow_mut().toggle_background_freeze()
                        {
                            cx.notify();
                        }
                    }),
                    on_new_tab: Box::new(|this: &mut Self, window, cx| {
                        this.open_tab(START_URL.to_owned(), true, window, cx);
                    }),
                    on_drop_tab: Box::new(|this: &mut Self, from, target, window, cx| {
                        this.drop_tab_on_item(from, target, window, cx);
                    }),
                    on_drop_tail: Box::new(|this: &mut Self, from, slot, window, cx| {
                        this.move_tab_to_slot(from, slot, window, cx);
                    }),
                    on_hover_slot: Box::new(|this: &mut Self, slot, cx| {
                        this.set_tab_drop_slot(slot, cx);
                    }),
                    on_toggle_sidebar: Box::new(|this: &mut Self, window, cx| {
                        this.toggle_sidebar(window, cx);
                    }),
                },
                nav,
                address,
                theme,
            },
            cx,
        )
    }

    fn render_workspace(
        &self,
        tab: &ActiveTabSnapshot,
        viewport: gpui::Stateful<gpui::Div>,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        if self.dom_fullscreen {
            return render_canvas_frame(viewport, false, true, theme);
        }

        let top_props = if self.sidebar_open {
            TopFrameProps {
                sidebar_open: true,
                active_title: tab.active_title.clone(),
                theme,
                on_toggle_sidebar: None,
                nav: None,
                address: None,
            }
        } else {
            TopFrameProps {
                sidebar_open: false,
                active_title: tab.active_title.clone(),
                theme,
                on_toggle_sidebar: Some(Box::new(|this: &mut Self, window, cx| {
                    this.toggle_sidebar(window, cx);
                })),
                nav: Some(self.build_nav_buttons(tab, theme, cx)),
                address: Some(self.build_address_bar(&tab.active_url, window, theme, cx)),
            }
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

        let mut row = div()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .flex()
            .flex_row()
            .bg(rgb(theme.chrome));
        if self.sidebar_open {
            row = row
                .child(self.render_sidebar_panel(tab, window, theme, cx))
                .child(render_sidebar_resize_handle(
                    theme,
                    |this: &mut Self, cx| {
                        this.resizing_sidebar = true;
                        cx.notify();
                    },
                    cx,
                ));
        }
        row.child(main_col)
    }

    fn build_viewport(
        &self,
        tab: &ActiveTabSnapshot,
        theme: BrowserTheme,
    ) -> gpui::Stateful<gpui::Div> {
        let page_bg = if self.dom_fullscreen {
            rgb(0x0000_0000)
        } else {
            rgb(theme.page)
        };
        let mut viewport = div()
            .id("browser-viewport")
            .relative()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_hidden()
            .bg(page_bg);
        if let Some(view) = tab.active_view.clone() {
            viewport = viewport.child(view);
        }
        if !self.dom_fullscreen && !tab.hover_url.is_empty() {
            viewport = viewport.child(render_hover_pill(&tab.hover_url, theme));
        }
        viewport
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

        let tab = self.active_tab_snapshot();
        let appearance = window.appearance();
        self.dark = matches!(
            appearance,
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        );
        let theme = BrowserTheme::from_appearance(appearance);
        let shell_bg = if self.dom_fullscreen {
            rgb(0x0000_0000)
        } else {
            rgb(theme.chrome)
        };
        let viewport = self.build_viewport(&tab, theme);

        let mut root = div()
            .id("browser-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(shell_bg)
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if this.resizing_sidebar {
                    if event.pressed_button == Some(MouseButton::Left) {
                        this.set_sidebar_width(f32::from(event.position.x), window, cx);
                    } else {
                        this.resizing_sidebar = false;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _window, cx| {
                    if this.resizing_sidebar {
                        this.resizing_sidebar = false;
                        cx.notify();
                    }
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.capture_fullscreen_key(event, window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_global_shortcut(event, window, cx);
            }))
            .child(self.render_workspace(&tab, viewport, window, theme, cx));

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
