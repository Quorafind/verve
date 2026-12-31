//! 只构建实际展示的组件。停靠区域和网页视口都依据同一份有效布局。
mod title;

use std::cell::OnceCell;

use gpui::prelude::*;
use gpui::{AnyElement, Context, Div, MouseButton, MouseDownEvent, Stateful, Window, div, px, rgb};

use super::{ActiveTabSnapshot, BrowserTheme, BrowserWindow, render_canvas_frame};
use crate::app::resize::SidebarDrag;
use crate::shell::brand::Logo;
use crate::shell::components::{Component, Config, Dock, Edit, Resolved, TOP_ROW_HEIGHT};
use crate::shell::layout::{FRAME_PAD, TOP_FRAME_HEIGHT, TitlebarStyle as Bar, truncate_title};
use crate::shell::sidebar::{GUTTER, Row};
use crate::ui::chrome::{SidebarHeader, drag_region, render_sidebar_header, traffic_light_inset};
use crate::ui::components::{LayoutHost, Tab, grip, panel, tab_bar};

struct Desktop<'a> {
    tab: &'a ActiveTabSnapshot,
    window: &'a Window,
    theme: BrowserTheme,
    config: Config,
    resolved: Resolved,
    floating: bool,
    rows: OnceCell<Vec<Row>>,
}

fn list_component(item: Component) -> bool {
    matches!(
        item,
        Component::Favorites | Component::Pinned | Component::Tabs
    )
}

fn region(key: &'static str, cx: &mut Context<BrowserWindow>) -> Stateful<Div> {
    div()
        .id(key)
        .debug_selector(|| key.to_owned())
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|browser, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                let point = event.position;
                browser.layout_menu(None, (point.x.into(), point.y.into()), window, cx);
            }),
        )
}

impl BrowserWindow {
    pub(super) fn render_docks(
        &mut self,
        tab: &ActiveTabSnapshot,
        viewport: Stateful<Div>,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let frame = Desktop {
            tab,
            window,
            theme,
            config: self.component_config(),
            resolved: self.resolved_components(window),
            floating: self.sidebar_hover.visible,
            rows: OnceCell::new(),
        };
        let left = frame.resolved.left;
        let right = frame.resolved.right;
        let mut row = div().flex_1().min_h(px(0.)).w_full().flex();
        if let Some(width) = left {
            row = row
                .child(self.dock_sidebar(Dock::Left, width, &frame, cx))
                .child(sidebar_grip(Dock::Left, frame.config.left_width, theme, cx));
        }
        // 右侧面板在窗口控制按钮下方开始，使最大化、关闭等原生热区仍贴右上角。
        let mut body = div().w_full().min_h(px(0.)).flex_1().flex().child(
            div()
                .min_w(px(0.))
                .h_full()
                .flex_1()
                .flex()
                .flex_col()
                .children(self.top_components(&frame, cx))
                .child(render_canvas_frame(
                    viewport,
                    left.is_some(),
                    right.is_some(),
                    false,
                    theme,
                )),
        );
        if let Some(width) = right {
            body = body
                .child(sidebar_grip(
                    Dock::Right,
                    frame.config.right_width,
                    theme,
                    cx,
                ))
                .child(self.dock_sidebar(Dock::Right, width, &frame, cx));
        }
        row = row.child(
            div()
                .min_w(px(0.))
                .h_full()
                .flex_1()
                .flex()
                .flex_col()
                .child(self.dock_title(&frame, cx))
                .child(body),
        );
        if self.can_reveal_sidebar() {
            // 悬浮时复用同一份组件和滚动状态，不扣减网页尺寸。
            let hover = self.sidebar_hover_area(window, theme, cx);
            row = row.relative().child(hover.when(frame.floating, |layer| {
                layer.child(self.dock_sidebar(Dock::Left, self.sidebar_width, &frame, cx))
            }));
        }
        self.reveal_tab = false;
        self.reveal_address = false;
        row
    }

    // 仅跟踪地址栏所在容器。聚焦时按实际子项序号最小滚动一次，编辑期间允许手动滚动。
    fn address_container(&self, container: Stateful<Div>, index: usize) -> Stateful<Div> {
        if self.reveal_address {
            self.address_scroll.scroll_to_item(index);
        }
        container
            .overflow_y_scroll()
            .track_scroll(&self.address_scroll)
    }

    fn dock_sidebar(
        &mut self,
        dock: Dock,
        width: f32,
        frame: &Desktop<'_>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let key = if dock == Dock::Right {
            "workspace-sidebar-right"
        } else {
            "workspace-sidebar"
        };
        let mut column = region(key, cx)
            .w(px(width))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .when(dock == Dock::Right || !frame.floating, |d| {
                d.on_drag_move(cx.listener(Self::drag_sidebar))
            });
        let components: Vec<_> = frame.config.visible(dock).collect();
        // 导航排在首位时与红绿灯同排，其他布局为这组按钮单独留出一行。
        let spacer = dock == Dock::Left
            && components.first() != Some(&Component::Navigation)
            && traffic_light_inset(frame.window) > 0.;
        if spacer {
            column = column.child(
                drag_region(div())
                    .w_full()
                    .h(px(TOP_FRAME_HEIGHT))
                    .flex_shrink_0(),
            );
        }
        // 相邻标签分组放进同一虚拟列表。即使两个分组中间插入工具，顺序也由用户决定。
        let mut rest = components.as_slice();
        let mut index = usize::from(spacer);
        while let Some(&item) = rest.first() {
            if list_component(item) {
                let count = rest.iter().take_while(|&&c| list_component(c)).count();
                let rows = frame.rows.get_or_init(|| self.sidebar_rows());
                column = column.child(self.component_rows(
                    rows,
                    &rest[..count],
                    dock,
                    width,
                    frame.theme,
                    cx,
                ));
                rest = &rest[count..];
            } else {
                if item == Component::Address {
                    column = self.address_container(column, index);
                }
                column = column.child(self.dock_item(item, dock, width, frame, cx));
                rest = &rest[1..];
            }
            index += 1;
        }
        column
    }

    fn top_components(
        &mut self,
        frame: &Desktop<'_>,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let height = frame.resolved.top_extra();
        if height <= 0. {
            return None;
        }
        let width = self.expected_viewport(frame.window).0 + 2.;
        let mut header = region("top-components", cx)
            .w_full()
            .h(px(height))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .on_drag_move(cx.listener(Self::drag_sidebar))
            .when(frame.resolved.left.is_none(), |d| d.pl(px(FRAME_PAD)))
            .when(frame.resolved.right.is_none(), |d| d.pr(px(FRAME_PAD)));
        for (index, &component) in frame.resolved.top.iter().enumerate() {
            if component == Component::Address {
                header = self.address_container(header, index);
            }
            header = header.child(self.dock_item(component, Dock::Top, width, frame, cx));
        }
        Some(header)
    }

    fn dock_navigation(
        &self,
        dock: Dock,
        width: f32,
        frame: &Desktop<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = frame.theme;
        let buttons = self.build_nav_buttons(frame.tab, theme, cx);
        let row = panel(Component::Navigation, cx).w_full().flex_shrink_0();
        let logo = Logo::for_load(frame.tab.loading, self.workspace.reduce_motion);
        if dock == Dock::Top {
            return row
                .h(px(TOP_ROW_HEIGHT))
                .flex()
                .items_center()
                .px(px(Bar::SIDEBAR_PADDING))
                .gap(px(Bar::GAP))
                .child(crate::ui::icons::logo(logo, theme.brand(), Bar::BRAND_SIZE))
                .child(buttons.row(&frame.config, 4))
                .into_any_element();
        }
        let first = frame.config.visible(dock).next() == Some(Component::Navigation);
        let inset = if dock == Dock::Left && first {
            traffic_light_inset(frame.window)
        } else {
            0.
        };
        row.child(render_sidebar_header(
            SidebarHeader {
                dock,
                width,
                inset,
                brand: logo,
                theme,
            },
            Box::new(move |this: &mut Self, window, cx| {
                this.edit_layout(Edit::Toggle(dock), window, cx);
            }),
            buttons,
            &frame.config,
            cx,
        ))
        .into_any_element()
    }

    fn dock_item(
        &mut self,
        item: Component,
        dock: Dock,
        width: f32,
        frame: &Desktop<'_>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = frame.theme;
        let top = dock == Dock::Top;
        match item {
            Component::Favorites | Component::Pinned | Component::Tabs => {
                let rows = frame.rows.get_or_init(|| self.sidebar_rows());
                self.component_rows(rows, &[item], dock, width, theme, cx)
            }
            Component::TabBar => self.dock_tab_bar(theme, cx),
            Component::Spaces => panel(item, cx)
                .w_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .child(self.space_bar(width, theme, cx))
                .into_any_element(),
            Component::Tools => panel(item, cx)
                .w_full()
                .h(px(TOP_ROW_HEIGHT))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(self.window_tools(width, false, theme, cx))
                .into_any_element(),
            Component::Navigation => self.dock_navigation(dock, width, frame, cx),
            Component::Address => panel(item, cx)
                .w_full()
                .h(px(TOP_ROW_HEIGHT))
                .flex_shrink_0()
                .flex()
                .items_center()
                .px(px(GUTTER))
                .relative()
                .child(self.build_address_bar(frame.tab, top, frame.window, theme, cx))
                .when(!top && frame.tab.loading, |bar| {
                    bar.child(
                        div()
                            .absolute()
                            .bottom(px(5.))
                            .left(px(16.))
                            .right(px(16.))
                            .h(px(2.))
                            .rounded_full()
                            .bg(rgb(theme.accent)),
                    )
                })
                .into_any_element(),
        }
    }
    fn dock_tab_bar(&self, theme: BrowserTheme, cx: &mut Context<Self>) -> AnyElement {
        let scope = self.tab_scope();
        let rows = scope.current_indices();
        let selected = rows.iter().position(|&index| scope.sidebar_active(index));
        tab_bar(
            Component::TabBar,
            rows,
            selected,
            |browser: &Self, index| {
                let tab = browser.tabs.get(index)?;
                Some(Tab {
                    id: tab.id,
                    title: truncate_title(
                        tab.display_title(&tab.session.borrow(), &browser.workspace),
                        256,
                    ),
                    active: browser.tab_scope().sidebar_active(index),
                    drag_id: Some(tab.id),
                })
            },
            theme,
            cx,
        )
        .into_any_element()
    }
}

fn sidebar_grip(
    dock: Dock,
    width: f32,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> Stateful<Div> {
    grip(
        dock,
        FRAME_PAD,
        theme,
        move |browser, dock, event, window, cx| {
            if !browser.interaction_blocked() {
                browser.resizing_sidebar = Some(SidebarDrag::begin(dock, width, event, window));
                cx.notify();
            }
        },
        cx,
    )
}
