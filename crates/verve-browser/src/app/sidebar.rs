//! 左右侧栏和顶部复用工具、空间切换及列表行。只有列表随内容滚动。
#[cfg(test)]
mod hover_tests;
mod lists;
mod rows;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, Role, SharedString, Stateful, Window, div, px, rgb, rgba,
};

use super::{
    BrowserWindow,
    commands::{Action, Mode, Name},
    settings::Section,
};
use crate::shell::components::{Component, Control, Dock, TOP_ROW_HEIGHT};
use crate::shell::layout::TitlebarStyle;
use crate::shell::sidebar::{GUTTER, MenuKind, space_icon, visible_spaces};
use crate::ui::chrome::DraggedTab;
pub(super) use crate::ui::components::hint;
use crate::ui::icons::{ChromeIcon as Icon, render_icon};
use crate::ui::theme::BrowserTheme;

#[derive(Default)]
pub(super) struct Hover {
    pub(super) visible: bool,
    pending: Option<gpui::Task<()>>,
}

impl BrowserWindow {
    pub(super) fn can_reveal_sidebar(&self) -> bool {
        self.workspace.experiments.hover_sidebar
            && !self.sidebar_open
            && self.workspace.components.visible(Dock::Left).next().is_some()
            && !self.dom_fullscreen
            && self.little.is_none()
            && self.peek_parent().is_none()
            // 菜单会拦截网页交互，但主题预览仍需保留已经展开的侧栏。
            && (!self.interaction_blocked()
                || (self.sidebar_hover.visible && self.sidebar_menu.is_some()))
    }

    pub(super) fn over_floating_sidebar(
        &self,
        p: gpui::Point<gpui::Pixels>,
        window: &Window,
    ) -> bool {
        self.sidebar_hover.visible
            && p.x >= px(0.)
            && p.x < px(self.sidebar_width)
            && p.y >= px(0.)
            && p.y < window.viewport_size().height - px(self.devtools_reserved_height())
    }

    pub(super) fn drag_sidebar(
        &mut self,
        event: &gpui::DragMoveEvent<DraggedTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let p = event.event.position;
        if event.bounds.contains(&p) {
            // 捕获阶段先清除上一行的落点，随后由命中的子行指定新落点。
            self.set_tab_drop_slot(None, cx);
        }
        // 所有停靠区都能收到同一帧移动。离开右栏或顶部并不等于离开左侧浮层。
        if self.sidebar_hover.visible && !self.over_floating_sidebar(p, window) {
            self.sidebar_hover = Hover::default();
            cx.notify();
        }
    }

    pub(super) fn hover_sidebar(
        &mut self,
        entered: &bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !*entered {
            if self.sidebar_hover.visible && self.sidebar_menu.is_some() {
                return;
            }
            // GPUI 启动拖动也会报告悬停结束。此时由浮层的拖动监听器检测真正离开。
            if cx.has_active_drag() && self.over_floating_sidebar(window.mouse_position(), window) {
                return;
            }
            // 丢弃计时任务即可取消尚未触发的展开，不留下过期的延时回调。
            let redraw = self.sidebar_hover.visible;
            self.sidebar_hover = Hover::default();
            if redraw {
                cx.notify();
            }
        } else if self.can_reveal_sidebar()
            && !self.sidebar_hover.visible
            && self.sidebar_hover.pending.is_none()
            && !cx.has_active_drag()
        {
            let timer = cx
                .background_executor()
                .timer(std::time::Duration::from_millis(150));
            self.sidebar_hover.pending = Some(cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |browser, cx| {
                    if browser.can_reveal_sidebar() && !cx.has_active_drag() {
                        browser.sidebar_hover.visible = true;
                        browser.reveal_tab = true;
                        cx.notify();
                    }
                });
            }));
        }
    }
}

pub(super) fn control(
    key: &'static str,
    title: impl Into<SharedString>,
    theme: BrowserTheme,
) -> Stateful<Div> {
    hint(
        div()
            .id(key)
            .role(Role::Button)
            .debug_selector(|| key.to_owned()),
        title,
        theme,
    )
    .size(px(26.))
    .flex_shrink_0()
    .rounded(px(7.))
    .cursor_pointer()
    .flex()
    .items_center()
    .justify_center()
    .hover(move |s| s.bg(rgb(theme.tab_hover)))
}

fn button(
    key: &'static str,
    title: impl Into<SharedString>,
    icon: Icon,
    action: Action,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> Stateful<Div> {
    control(key, title, theme)
        .child(render_icon(icon, 15., theme.text))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            this.run_action(action, "", window, cx);
        }))
}

fn clip() -> Div {
    div().min_w(px(0.)).flex_1().truncate()
}

impl BrowserWindow {
    pub(super) fn window_tools(
        &self,
        width: f32,
        inline: bool,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let config = &self.workspace.components;
        let split = self.split_active();
        let site = self
            .tabs
            .get(self.active)
            .is_some_and(|t| t.settings.is_none());
        let new_tab = !self.sidebar_open
            && !self.sidebar_hover.visible
            && config.dock(Component::Tabs) == Dock::Left
            && config.is_visible(Component::Tabs)
            && !config.is_visible(Component::TabBar);
        // 仅共享系统标题栏时需要按剩余宽度取舍。隐藏的按钮不占位。
        const GAP: f32 = 3.;
        let mut room = width + GAP;
        let mut take = |enabled: bool| {
            if enabled && (!inline || room >= TitlebarStyle::BUTTON_SIZE + GAP) {
                room -= TitlebarStyle::BUTTON_SIZE + GAP;
                true
            } else {
                false
            }
        };
        let shield = take(config.control_visible(Control::PrivacyShield));
        let downloads = take(self.downloads.watch.summary().is_some());
        let show_split = take(config.control_visible(Control::SplitView));
        let show_new = take(new_tab);
        let save = take(site && config.control_visible(Control::SaveSnapshot));
        let boost = take(site && config.control_visible(Control::EditBoost));
        let mut tools = div().flex().items_center().flex_shrink_0().gap(px(GAP));
        if show_new {
            tools = tools.child(button(
                "new-tab",
                "Search or new tab",
                Icon::Plus,
                Action::Mode(Mode::Search),
                theme,
                cx,
            ));
        }
        if downloads {
            tools = tools.children(self.downloads_button(theme, cx));
        }
        if save {
            tools = tools.child(button(
                "save-snapshot",
                "Save a snapshot of this view",
                Icon::Camera,
                Action::Save,
                theme,
                cx,
            ));
        }
        if boost {
            tools = tools.child(button(
                "edit-boost",
                "Customize this site",
                Icon::Brush,
                Action::Boosts,
                theme,
                cx,
            ));
        }
        if show_split {
            tools = tools.child(
                button(
                    "split-view",
                    "Split view",
                    Icon::Split,
                    Action::Mode(Mode::Split),
                    theme,
                    cx,
                )
                .when(split, |b| b.bg(rgb(theme.tab_active))),
            );
        }
        tools
            .when(shield, |t| t.child(self.shield_button(width, theme, cx)))
            .into_any_element()
    }

    fn shield_button(
        &self,
        width: f32,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let count = self.cookies.protection().counts().total();
        let shield = button(
            "privacy-shield",
            TitlebarStyle::SHIELD_LABEL,
            Icon::Shield,
            Action::Settings(Section::Protection),
            theme,
            cx,
        );
        if let Some(badge) = TitlebarStyle::shield_count(count, width) {
            hint(shield, badge.hint, theme)
                .w_auto()
                .px(px(6.))
                .gap(px(4.))
                .text_size(px(11.))
                .text_color(rgb(theme.text))
                .child(badge.text)
        } else {
            shield
        }
    }

    fn menu_button(
        &self,
        kind: MenuKind,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let open = self.sidebar_menu.as_ref().is_some_and(|m| m.kind == kind);
        let (key, title, icon, size) = match kind {
            MenuKind::Library => ("sidebar-library", "Library", Icon::Layers, 17.),
            MenuKind::Create if open => ("sidebar-create", "Close menu", Icon::TabClose, 17.),
            MenuKind::Create => ("sidebar-create", "Create", Icon::Plus, 19.),
            MenuKind::Theme => ("space-theme", "Edit space theme", Icon::Palette, 15.),
        };
        control(key, title, theme)
            .size(px(30.))
            .rounded(px(8.))
            .when(open, |s| s.bg(rgb(theme.tab_hover)))
            .child(render_icon(icon, size, theme.muted))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                cx.stop_propagation();
                this.toggle_sidebar_menu(kind, window, cx);
                if let Some(menu) = &mut this.sidebar_menu {
                    let p = event.position();
                    menu.anchor = Some((p.x.into(), p.y.into()));
                }
            }))
    }

    fn space_switcher(&self, width: f32, theme: BrowserTheme, cx: &mut Context<Self>) -> Div {
        let mut switcher = div()
            .debug_selector(|| "space-switcher".into())
            .flex()
            .items_center()
            .justify_center()
            .gap(px(3.))
            .flex_1()
            .min_w(px(0.));
        for space in visible_spaces(&self.workspace, width) {
            let id = space.id;
            let active = self.workspace.active == id;
            let color = if active {
                theme.accent
            } else {
                space.color.accent(self.dark)
            };
            let entry = hint(
                div()
                    .id(("switch-space", id))
                    .role(Role::Button)
                    .debug_selector(move || format!("switch-space-{id}")),
                space.name.clone(),
                theme,
            )
            .size(px(28.))
            .rounded(px(8.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(active, |s| s.bg(rgba((color << 8) | 0x20)))
            .hover(move |s| s.bg(rgba((color << 8) | 0x30)))
            .child(render_icon(space_icon(space), 16., color))
            .on_click(cx.listener(move |this, _, window, cx| this.switch_space(id, window, cx)));
            switcher = switcher.child(entry);
        }
        switcher
    }

    pub(super) fn space_bar(&self, width: f32, theme: BrowserTheme, cx: &mut Context<Self>) -> Div {
        let config = &self.workspace.components;
        let top = config.dock(Component::Spaces) == Dock::Top;
        div()
            .debug_selector(|| "space-bar".into())
            .flex()
            .items_center()
            .h(px(if top { TOP_ROW_HEIGHT } else { 46. }))
            .mx(px(GUTTER))
            .flex_shrink_0()
            .when(config.control_visible(Control::Library), |bar| {
                bar.child(self.menu_button(MenuKind::Library, theme, cx))
            })
            .child(self.space_switcher(width, theme, cx))
            .when(config.control_visible(Control::Create), |bar| {
                bar.child(self.menu_button(MenuKind::Create, theme, cx))
            })
    }
}
