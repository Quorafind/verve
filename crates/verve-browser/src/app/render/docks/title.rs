//! 保留窗口控制区和布局入口。收起面板时只回收用户仍希望显示的导航和地址。
use gpui::prelude::*;
use gpui::{Context, Stateful, Window, div, px, rgb};

use super::{BrowserWindow, Component, Config, Desktop, Dock, Edit, FRAME_PAD, Resolved, region};
use crate::shell::layout::{TOP_FRAME_HEIGHT, TitlebarStyle as Bar};
use crate::ui::chrome::{
    NavButtons, TopFrameProps, render_top_frame, sidebar_toggle_button, traffic_light_inset,
};
use crate::ui::components::{LayoutHost, handle, hint, panel};

struct Title {
    left_toggle: bool,
    right_toggle: bool,
    nav_count: usize,
    address: bool,
    tools_width: f32,
}

fn mounted(config: &Config, layout: &Resolved, floating: bool, item: Component) -> bool {
    config.is_visible(item)
        && match config.dock(item) {
            Dock::Left => layout.left.is_some() || floating,
            Dock::Right => layout.right.is_some(),
            Dock::Top => layout.top_extra() > 0.,
        }
}

impl Title {
    fn new(config: &Config, layout: &Resolved, floating: bool, window: &Window) -> Self {
        let visible = |item| mounted(config, layout, floating, item);
        let has_header =
            |dock| visible(Component::Navigation) && config.dock(Component::Navigation) == dock;
        let controls = if cfg!(target_os = "macos") {
            traffic_light_inset(window)
        } else {
            3. * 38. + 2. * 2.
        };
        let mut room = f32::from(window.viewport_size().width)
            - layout.left.map_or(0., |width| width + FRAME_PAD)
            - controls
            - Bar::MIN_DRAG_WIDTH
            - 2. * Bar::PADDING
            - 2. * Bar::GAP
            - Bar::BUTTON_SIZE;
        let mut take = |requested: bool, width: f32| {
            if requested && room >= width + Bar::GAP {
                room -= width + Bar::GAP;
                true
            } else {
                false
            }
        };
        let left_toggle = take(
            config.visible(Dock::Left).next().is_some() && !has_header(Dock::Left),
            Bar::BUTTON_SIZE,
        );
        let right_toggle = take(
            config.visible(Dock::Right).next().is_some() && !has_header(Dock::Right),
            Bar::BUTTON_SIZE,
        );
        let address = take(
            config.is_visible(Component::Address) && !visible(Component::Address),
            Bar::MIN_ADDRESS_WIDTH,
        );
        // 窄窗收起侧栏后优先保留刷新，再保留后退，空间充足时显示完整导航。
        let nav = config.is_visible(Component::Navigation) && !visible(Component::Navigation);
        let nav_count = (1..=NavButtons::count(config))
            .rev()
            .find(|&n| take(nav, n as f32 * (Bar::BUTTON_SIZE + Bar::GAP) - Bar::GAP))
            .unwrap_or(0);
        Self {
            left_toggle,
            right_toggle,
            nav_count,
            address,
            tools_width: room,
        }
    }
}

impl BrowserWindow {
    /// 是否有常驻地址栏。新标签页的自动聚焦不能把用户隐藏的控件重新展开。
    pub(in crate::app) fn address_available(&self, window: &Window) -> bool {
        if self.dom_fullscreen {
            return false;
        }
        if self.little.is_some() {
            return true;
        }
        let config = &self.workspace.components;
        let layout = self.resolved_components(window);
        let floating = self.sidebar_hover.visible;
        mounted(config, &layout, floating, Component::Address)
            || Title::new(config, &layout, floating, window).address
    }

    /// Ctrl+L 或 Alt+D 始终可用。复用原编辑器，失焦或取消后恢复用户选择的布局。
    pub(in crate::app) fn temporary_address(
        &self,
        tab: &super::ActiveTabSnapshot,
        window: &Window,
        theme: super::BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<gpui::Div>> {
        if self.dom_fullscreen
            || !self.address_focus.is_focused(window)
            || self.address_available(window)
        {
            return None;
        }
        let screen = f32::from(window.viewport_size().width);
        let width = (screen - 16.).clamp(1., Bar::ADDRESS_WIDTH);
        Some(
            panel(Component::Address, cx)
                .absolute()
                .left(px((screen - width) * 0.5))
                .top(px(TOP_FRAME_HEIGHT + 4.))
                .w(px(width))
                .p(px(6.))
                .flex()
                .occlude()
                .rounded(px(10.))
                .bg(rgb(theme.toolbar))
                .shadow_lg()
                .child(self.build_address_bar(tab, false, window, theme, cx)),
        )
    }

    pub(super) fn dock_title(
        &self,
        frame: &Desktop<'_>,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui::Div> {
        let title = Title::new(&frame.config, &frame.resolved, frame.floating, frame.window);
        let theme = frame.theme;
        let mut tools = div().flex().items_center().flex_shrink_0().gap(px(3.));
        if frame.resolved.tools && title.tools_width >= Bar::BUTTON_SIZE + Bar::GAP {
            tools = tools.child(panel(Component::Tools, cx).child(self.window_tools(
                title.tools_width,
                true,
                theme,
                cx,
            )));
        }
        if title.right_toggle {
            let toggle = sidebar_toggle_button(
                Dock::Right,
                "right-sidebar-toggle",
                Box::new(|this: &mut Self, window, cx| {
                    this.edit_layout(Edit::Toggle(Dock::Right), window, cx)
                }),
                theme,
                cx,
            );
            tools = tools.child(hint(
                div()
                    .id("right-toggle")
                    .debug_selector(|| "right-sidebar-toggle".into())
                    .child(toggle),
                "Toggle right sidebar",
                theme,
            ));
        }
        tools = tools.child(handle(theme, cx));
        let mut props = TopFrameProps::<Self> {
            sidebar_open: frame.resolved.left.is_some()
                && !title.left_toggle
                && title.nav_count == 0
                && !title.address,
            active_title: (!self.split_active()
                && !mounted(
                    &frame.config,
                    &frame.resolved,
                    frame.floating,
                    Component::TabBar,
                ))
            .then(|| frame.tab.active_title.clone()),
            tools: Some(tools.into_any_element()),
            theme,
            on_toggle_sidebar: None,
            nav: None,
            address: None,
        };
        if title.left_toggle {
            props.on_toggle_sidebar = Some(Box::new(|this, window, cx| {
                this.edit_layout(Edit::Toggle(Dock::Left), window, cx);
            }));
        }
        if title.nav_count > 0 {
            let buttons = self.build_nav_buttons(frame.tab, theme, cx);
            let row = buttons.row(&frame.config, title.nav_count);
            props.nav = Some(
                panel(Component::Navigation, cx)
                    .flex_shrink_0()
                    .child(row)
                    .into_any_element(),
            );
        }
        if title.address {
            props.address = Some(
                panel(Component::Address, cx)
                    .flex()
                    .flex_1()
                    .min_w(px(0.))
                    .child(self.build_address_bar(frame.tab, true, frame.window, theme, cx))
                    .into_any_element(),
            );
        }
        region("layout-titlebar", cx)
            .w_full()
            .h(px(TOP_FRAME_HEIGHT))
            .flex_shrink_0()
            .child(render_top_frame(props, frame.window, cx))
    }
}
