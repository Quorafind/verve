//! 弹层直接挂到窗口，列表滚动或悬浮侧栏的布局不会裁掉菜单。
#[cfg(all(test, debug_assertions))]
mod tests;
mod theme;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, KeyDownEvent, MouseMoveEvent, Role, Window, div, px, rgb,
};

use super::BrowserWindow;
use crate::shell::commands::Action;
use crate::shell::components::{Component, DEFAULT_SIDEBAR_WIDTH, Dock};
use crate::shell::sidebar::{MenuEntry, MenuKey, MenuKind, SidebarMenu};
use crate::ui::icons::render_icon;
use crate::ui::palette::modal_shield;
use crate::ui::theme::BrowserTheme;

impl BrowserWindow {
    pub(super) fn toggle_sidebar_menu(
        &mut self,
        kind: MenuKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sidebar_menu.is_some() {
            self.dismiss_sidebar_menu(cx);
            return;
        }
        if self.interaction_blocked() || self.little.is_some() || cx.has_active_drag() {
            return;
        }
        let menu = SidebarMenu::new(kind, &self.tab_scope());
        if !menu.valid(&self.tab_scope()) {
            return;
        }
        if self.address_focus.is_focused(window) {
            self.focus_active_page(window, cx);
        }
        self.sidebar_menu_scroll = Default::default();
        self.sidebar_menu = Some(menu);
        cx.notify();
    }

    pub(super) fn sidebar_menu_valid(&self) -> bool {
        self.sidebar_menu.as_ref().is_some_and(|menu| {
            menu.valid(&self.tab_scope())
                && !self.palette_open()
                && !self.snapshot_open()
                && !self.boosts_open()
                && self.page_menu.is_none()
        })
    }

    pub(super) fn dismiss_sidebar_menu(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_menu.take().is_some() {
            self.sidebar_slider = None;
            if !self.sidebar_open {
                self.sidebar_hover = Default::default();
            }
            cx.notify();
        }
    }

    fn sidebar_choice(&mut self, choice: MenuKey, window: &mut Window, cx: &mut Context<Self>) {
        // 按下与松开之间可能已经切换标签，必须在写入或执行命令前再核对一次。
        let action = if self.sidebar_menu_valid() {
            match choice {
                MenuKey::None => {
                    cx.notify();
                    return;
                }
                MenuKey::Run(action) => Some(action),
                MenuKey::Commit => self.sidebar_menu.as_ref().and_then(|menu| {
                    // 复用空间配色命令，同步可见起始页并一次性持久化色彩和材质参数。
                    menu.apply(&mut self.workspace)
                        .then_some(Action::Color(menu.color))
                }),
                MenuKey::Dismiss => None,
            }
        } else {
            None
        };
        self.dismiss_sidebar_menu(cx);
        if let Some(action) = action {
            self.run_action(action, "", window, cx);
        }
    }

    pub(super) fn capture_sidebar_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.prevent_default();
        cx.stop_propagation();
        let Some(menu) = &mut self.sidebar_menu else {
            return;
        };
        let key = &event.keystroke;
        let choice = menu.key(&key.key, key.modifiers.shift);
        if choice == MenuKey::None {
            // 主题面板在色卡前有标题，在两个滑块前另有一行预览。
            let index = match (menu.kind, menu.selected) {
                (MenuKind::Theme, 0) => 1,
                (MenuKind::Theme, i) => i + 2,
                (_, i) => i,
            };
            self.sidebar_menu_scroll.scroll_to_item(index);
        }
        self.sidebar_choice(choice, window, cx);
    }

    fn sidebar_menu_bounds(&self, menu: &SidebarMenu, window: &Window) -> [f32; 4] {
        let size = window.viewport_size();
        // 主题入口属于固定区，资源库和新增按钮跟随空间栏。两者可以独立停靠。
        let source = match menu.kind {
            MenuKind::Theme => Component::Pinned,
            MenuKind::Library | MenuKind::Create => Component::Spaces,
        };
        let config = self.component_config();
        let dock = config.dock(source);
        let size = (size.width.into(), size.height.into());
        let panes = config.resolve(size);
        let width = match dock {
            Dock::Left => panes.left.unwrap_or(config.left_width),
            Dock::Right => panes.right.unwrap_or(config.right_width),
            Dock::Top => DEFAULT_SIDEBAR_WIDTH,
        };
        menu.docked_bounds(width, size, dock)
    }

    pub(super) fn render_sidebar_menu(
        &self,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.sidebar_menu.as_ref()?;
        let [x, y, w, h] = self.sidebar_menu_bounds(menu, window);
        let (key, title, role) = match menu.kind {
            MenuKind::Create => ("sidebar-create-menu", "Create", Role::Menu),
            MenuKind::Library => ("sidebar-library-menu", "Library", Role::Menu),
            MenuKind::Theme => ("space-theme-panel", "Space theme", Role::Dialog),
        };
        // 先遮住下方文字，再只混入已模糊的页内图像。分离滚动容器和背景，
        // 可让菜单滚动时的采样位置、键盘定位索引都保持稳定。
        let backdrop = div()
            .absolute()
            .top(px(y))
            .left(px(x))
            .w(px(w))
            .h(px(h))
            .rounded(px(14.))
            .shadow_lg()
            .overflow_hidden()
            .bg(rgb(theme.toolbar))
            .when(menu.kind == MenuKind::Theme, |surface| {
                surface.child(self.sidebar_backdrop(window, theme, cx))
            });
        let mut panel = div()
            .id(key)
            .debug_selector(|| key.to_owned())
            .role(role)
            .aria_label(title)
            .occlude()
            .absolute()
            .top(px(y))
            .left(px(x))
            .w(px(w))
            .h(px(h))
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_menu_scroll)
            .rounded(px(14.))
            .border_1()
            .border_color(rgb(theme.border))
            .text_size(px(13.))
            .text_color(rgb(theme.text));
        if menu.kind == MenuKind::Theme {
            panel = panel
                .p(px(15.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .children(self.theme_controls(menu, theme, cx));
        } else {
            panel = panel.p(px(6.)).children(
                menu.entries
                    .iter()
                    .enumerate()
                    .map(|(i, &entry)| menu_item(entry, i, menu.selected == i, theme, cx)),
            );
        }
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .child(modal_shield())
                .child(
                    div()
                        .absolute()
                        .size_full()
                        .occlude()
                        .capture_any_mouse_up(cx.listener(|this, _, _, cx| {
                            if this.sidebar_slider.is_none() {
                                this.dismiss_sidebar_menu(cx);
                                cx.stop_propagation();
                            }
                        })),
                )
                .child(backdrop)
                .child(panel)
                .into_any_element(),
        )
    }
}

fn menu_item(
    entry: MenuEntry,
    index: usize,
    selected: bool,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> Div {
    let key = entry.key;
    div()
        .when(entry.separator, |group| {
            group.child(
                div()
                    .py(px(4.))
                    .px(px(6.))
                    .child(div().h(px(1.)).bg(rgb(theme.border))),
            )
        })
        .child(
            div()
                .id(key)
                .debug_selector(|| key.to_owned())
                .role(Role::MenuItem)
                .aria_label(entry.title)
                .aria_selected(selected)
                .cursor_pointer()
                .h(px(34.))
                .px(px(9.))
                .rounded(px(8.))
                .flex()
                .items_center()
                .gap(px(9.))
                .when(selected, |s| s.bg(rgb(theme.tab_hover)))
                .child(render_icon(entry.icon, 16., theme.text))
                .child(div().min_w(px(0.)).flex_1().truncate().child(entry.title))
                .when(!entry.hint.is_empty(), |row| {
                    row.child(
                        div()
                            .text_size(px(11.))
                            .text_color(rgb(theme.muted))
                            .child(crate::shell::components::chord(entry.hint)),
                    )
                })
                .on_mouse_move(cx.listener(move |this, _: &MouseMoveEvent, _, cx| {
                    if let Some(menu) = &mut this.sidebar_menu
                        && menu.selected != index
                        && menu.entries.get(index) == Some(&entry)
                    {
                        menu.selected = index;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.sidebar_choice(MenuKey::Run(entry.action), window, cx);
                    cx.stop_propagation();
                })),
        )
}
