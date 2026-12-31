use gpui::prelude::*;
use gpui::{ClickEvent, Context, MouseButton, Window, WindowControlArea, div, px, rgb};

use crate::shell::brand::Logo;
use crate::shell::components::{Config, Control};
use crate::shell::layout::{TitlebarStyle as Bar, truncate_title};
use crate::shell::navigation::{StatusPill, StatusPillKind};
use crate::ui::corners::{CONTENT_RADIUS, FRAME_RADIUS, corner_mask};
use crate::ui::icons::{ChromeIcon, render_hover_icon, render_icon};
use crate::ui::theme::BrowserTheme;

pub use crate::shell::layout::{
    DEFAULT_SIDEBAR_WIDTH, FRAME_PAD, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, TOP_FRAME_HEIGHT,
};

pub type TabActionCallback<V> = Box<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;

/// 可拖动窗口的空白区。macOS 由应用移动窗口，双击遵循系统设置里的标题栏动作，
/// 其他平台交给系统处理。
pub(crate) fn drag_region<E: InteractiveElement>(element: E) -> E {
    let element = element.window_control_area(WindowControlArea::Drag);
    if !cfg!(target_os = "macos") {
        return element;
    }
    element.on_mouse_down(MouseButton::Left, |event, window, _| {
        if event.click_count == 2 {
            window.titlebar_double_click();
        } else {
            window.start_window_move();
        }
    })
}

/// macOS 红绿灯占用的左侧宽度。全屏时系统会隐藏这组按钮。
pub(crate) fn traffic_light_inset(window: &Window) -> f32 {
    if cfg!(target_os = "macos") && !window.is_fullscreen() {
        Bar::TRAFFIC_LIGHTS
    } else {
        0.
    }
}

/// Payload carried while dragging a vertical sidebar tab to reorder it.
#[derive(Clone, Debug)]
pub struct DraggedTab {
    pub id: u64,
    pub title: String,
    pub active: bool,
}

pub(crate) struct DraggedTabPreview {
    pub title: String,
    pub active: bool,
    pub theme: BrowserTheme,
}
impl gpui::Render for DraggedTabPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let dot = if self.active {
            self.theme.positive
        } else {
            self.theme.accent
        };
        div()
            .w(px(216.))
            .h(px(34.))
            .px(px(10.))
            .rounded(px(9.))
            .bg(rgb(self.theme.tab_active))
            .border_1()
            .border_color(rgb(self.theme.accent))
            .text_color(rgb(self.theme.text))
            .text_xs()
            .opacity(0.94)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(dot)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(truncate_title(&self.title, 26)),
            )
    }
}

pub struct NavButtons {
    pub back: gpui::AnyElement,
    pub forward: gpui::AnyElement,
    pub reload: gpui::AnyElement,
    pub home: gpui::AnyElement,
}

impl NavButtons {
    fn priorities(config: &Config) -> impl Iterator<Item = Control> + '_ {
        [
            Control::Reload,
            Control::Back,
            Control::Forward,
            Control::Home,
        ]
        .into_iter()
        .filter(|&control| config.control_visible(control))
    }

    pub(crate) fn count(config: &Config) -> usize {
        Self::priorities(config).count()
    }

    // 窄窗按优先级保留按钮，实际呈现仍保持原始导航顺序。
    fn visible(self, config: &Config, limit: usize) -> impl Iterator<Item = gpui::AnyElement> + '_ {
        [
            (Control::Back, self.back),
            (Control::Forward, self.forward),
            (Control::Reload, self.reload),
            (Control::Home, self.home),
        ]
        .into_iter()
        .filter_map(move |(control, element)| {
            Self::priorities(config)
                .take(limit)
                .any(|c| c == control)
                .then_some(element)
        })
    }

    pub(crate) fn row(self, config: &Config, limit: usize) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .gap(px(Bar::GAP))
            .children(self.visible(config, limit))
    }
}

pub struct TopFrameProps<V: 'static> {
    pub sidebar_open: bool,
    pub active_title: Option<String>,
    pub tools: Option<gpui::AnyElement>,
    pub theme: BrowserTheme,
    pub on_toggle_sidebar: Option<TabActionCallback<V>>,
    pub nav: Option<gpui::AnyElement>,
    pub address: Option<gpui::AnyElement>,
}

pub(crate) struct SidebarHeader {
    pub dock: crate::shell::components::Dock,
    pub width: f32,
    pub inset: f32,
    pub brand: Logo,
    pub theme: BrowserTheme,
}

pub(crate) fn render_sidebar_header<V: 'static>(
    header: SidebarHeader,
    on_toggle_sidebar: TabActionCallback<V>,
    nav: NavButtons,
    config: &Config,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    let SidebarHeader {
        dock,
        width,
        inset,
        brand,
        theme,
    } = header;
    // 与红绿灯同排时省去标识。窄侧栏按优先级保留放得下的导航按钮。
    let room = width - inset - Bar::SIDEBAR_PADDING - Bar::BUTTON_SIZE;
    let limit = if inset > 0. {
        (room / (Bar::BUTTON_SIZE + Bar::SIDEBAR_GAP)).max(0.) as usize
    } else {
        4
    };
    div()
        .id("sidebar-header")
        .h(px(TOP_FRAME_HEIGHT))
        .w_full()
        .px(px(Bar::SIDEBAR_PADDING))
        .gap(px(Bar::SIDEBAR_GAP))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .when(inset > 0., |header| header.pl(px(inset)))
        .when(inset <= 0., |header| {
            header.child(
                drag_region(div())
                    .w(px(Bar::BRAND_SIZE))
                    .h(px(Bar::BRAND_SIZE))
                    .flex_shrink_0()
                    .child(crate::ui::icons::logo(
                        brand,
                        theme.brand(),
                        Bar::BRAND_SIZE,
                    )),
            )
        })
        .child(sidebar_toggle_button(
            dock,
            "sidebar-collapse-btn",
            on_toggle_sidebar,
            theme,
            cx,
        ))
        .child(drag_region(div()).flex_1().h_full())
        .children(nav.visible(config, limit))
}

/// Renders the vertical drag handle between the sidebar and the framed web canvas.
pub fn render_sidebar_resize_handle<V: 'static>(
    theme: BrowserTheme,
    on_start_resize: impl Fn(&mut V, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    super::components::grip(
        crate::shell::components::Dock::Left,
        FRAME_PAD,
        theme,
        move |view, _, _, _, cx| on_start_resize(view, cx),
        cx,
    )
}

/// Renders the slim top frame bar above the canvas (window drag & controls, plus compact
/// navigation/address bar when the sidebar is collapsed).
pub fn render_top_frame<V: 'static>(
    props: TopFrameProps<V>,
    window: &Window,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    let theme = props.theme;
    let mut bar = div()
        .id("browser-top-frame")
        .h(px(TOP_FRAME_HEIGHT))
        .w_full()
        .px(px(Bar::PADDING))
        .gap(px(Bar::GAP))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center();

    if !props.sidebar_open {
        let inset = traffic_light_inset(window);
        if inset > 0. {
            bar = bar.child(
                drag_region(div())
                    .w(px(inset - Bar::PADDING))
                    .h_full()
                    .flex_shrink_0(),
            );
        }
        if let Some(on_toggle) = props.on_toggle_sidebar {
            bar = bar.child(sidebar_toggle_button(
                crate::shell::components::Dock::Left,
                "sidebar-expand-btn",
                on_toggle,
                theme,
                cx,
            ));
        }
        if let Some(nav) = props.nav {
            bar = bar.child(nav);
        }
        if let Some(address) = props.address {
            bar = bar.child(
                div()
                    .w(px(Bar::ADDRESS_WIDTH))
                    .max_w(px(460.))
                    .min_w(px(Bar::MIN_ADDRESS_WIDTH))
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(address),
            );
        }
        bar = bar.child(
            drag_region(div().id("window-drag-space"))
                .flex_1()
                .min_w(px(Bar::MIN_DRAG_WIDTH))
                .h_full(),
        );
    } else {
        bar = bar.child(
            drag_region(div().id("window-drag-space"))
                .flex_1()
                .min_w(px(Bar::MIN_DRAG_WIDTH))
                .h_full()
                .flex()
                .flex_row()
                .items_center()
                .when_some(props.active_title, |area, title| {
                    area.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.muted))
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .child(truncate_title(&title, Bar::MAX_TITLE_CHARS)),
                    )
                }),
        );
    }

    bar.children(props.tools)
        .child(render_window_controls(window, theme))
}
/// Wraps the active web viewport inside the Arc-style rounded framed canvas when not fullscreen.
pub fn render_canvas_frame(
    viewport: gpui::Stateful<gpui::Div>,
    sidebar_open: bool,
    right_open: bool,
    fullscreen: bool,
    theme: BrowserTheme,
) -> gpui::Div {
    if fullscreen {
        return div()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .flex()
            .flex_col()
            .child(viewport);
    }
    let left_pad = if sidebar_open { 0. } else { FRAME_PAD };
    div()
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .pl(px(left_pad))
        .pr(px(if right_open { 0. } else { FRAME_PAD }))
        .pb(px(FRAME_PAD))
        .flex()
        .flex_col()
        .child(
            div()
                .id("browser-canvas-frame")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .rounded(px(FRAME_RADIUS))
                .border_1()
                .border_color(rgb(theme.border))
                .overflow_hidden()
                .bg(rgb(theme.page))
                .flex()
                .flex_col()
                .child(viewport.child(corner_mask(
                    CONTENT_RADIUS,
                    theme.chrome,
                    Some(theme.border),
                    false,
                ))),
        )
}

pub(crate) fn sidebar_toggle_button<V: 'static>(
    dock: crate::shell::components::Dock,
    id: &'static str,
    on_toggle: TabActionCallback<V>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    div()
        .id(id)
        .group(id)
        .w(px(Bar::BUTTON_SIZE))
        .h(px(Bar::BUTTON_SIZE))
        .flex_shrink_0()
        .rounded(px(Bar::BUTTON_RADIUS))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme.tab_hover)))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            on_toggle(this, window, cx);
        }))
        .child(render_hover_icon(
            if dock == crate::shell::components::Dock::Right {
                ChromeIcon::SidebarRight
            } else {
                ChromeIcon::Sidebar
            },
            Bar::ICON_SIZE,
            theme.muted,
            id,
            theme.text,
        ))
}

pub(crate) fn render_window_controls(
    window: &Window,
    theme: BrowserTheme,
) -> impl IntoElement + use<> {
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
            .flex_shrink_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.));
        if controls.minimize {
            row = row.child(window_control_button(
                "window-minimize",
                ChromeIcon::WindowMinimize,
                WindowControlArea::Min,
                theme,
            ));
        }
        if controls.maximize {
            row = row.child(window_control_button(
                "window-maximize",
                if window.is_maximized() {
                    ChromeIcon::WindowRestore
                } else {
                    ChromeIcon::WindowMaximize
                },
                WindowControlArea::Max,
                theme,
            ));
        }
        row.child(window_control_button(
            "window-close",
            ChromeIcon::WindowClose,
            WindowControlArea::Close,
            theme,
        ))
    }
}

#[cfg(not(target_os = "macos"))]
fn window_control_button(
    id: &'static str,
    icon: ChromeIcon,
    area: WindowControlArea,
    theme: BrowserTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover_icon_color = if area == WindowControlArea::Close {
        0x00ff_ffff
    } else {
        theme.text
    };
    div()
        .id(id)
        .group(id)
        .w(px(38.))
        .h(px(28.))
        .rounded(px(7.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| {
            if area == WindowControlArea::Close {
                style.bg(rgb(theme.negative))
            } else {
                style.bg(rgb(theme.tab_hover))
            }
        })
        .window_control_area(area)
        .child(render_hover_icon(
            icon,
            13.,
            theme.muted,
            id,
            hover_icon_color,
        ))
}

pub fn nav_button<V: 'static>(
    id: &'static str,
    icon: ChromeIcon,
    enabled: bool,
    theme: BrowserTheme,
    on_click: impl Fn(&mut V, &ClickEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let color = if enabled { theme.text } else { theme.muted };
    let mut button = div()
        .id(id)
        .debug_selector(move || id.into())
        .w(px(Bar::BUTTON_SIZE))
        .h(px(Bar::BUTTON_SIZE))
        .flex_shrink_0()
        .rounded(px(Bar::BUTTON_RADIUS))
        .flex()
        .items_center()
        .justify_center();
    if enabled {
        button = button
            .cursor_pointer()
            .hover(|style| style.bg(rgb(theme.tab_hover)))
            .on_click(cx.listener(on_click));
    }
    button
        .child(render_icon(icon, Bar::ICON_SIZE, color))
        .into_any_element()
}

pub fn render_hover_pill(url: &str, theme: BrowserTheme) -> impl IntoElement + use<> {
    let pill = StatusPill {
        text: url.to_owned(),
        kind: StatusPillKind::Hover,
    };
    render_status_pill(&pill, theme)
}

pub fn render_status_pill(pill: &StatusPill, theme: BrowserTheme) -> impl IntoElement + use<> {
    let progress = pill.progress();
    let mut inner = div()
        .px(px(12.))
        .py(px(5.))
        .flex()
        .items_center()
        .gap(px(6.));
    if progress.is_some() {
        inner = inner.child(
            div()
                .size(px(6.))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgb(theme.accent)),
        );
    }
    inner = inner.child(
        div()
            .min_w(px(0.))
            .whitespace_nowrap()
            .overflow_hidden()
            .child(truncate_title(&pill.text, 88)),
    );
    let mut shell = div()
        .debug_selector(|| "status-pill".into())
        .absolute()
        .bottom(px(10.))
        .left(px(10.))
        .max_w(px(560.))
        .rounded(px(9.))
        .bg(rgb(theme.toolbar))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_sm()
        .text_xs()
        .text_color(rgb(theme.text))
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(inner);
    if let Some(ratio) = progress {
        shell = shell.child(
            div().w_full().h(px(2.)).bg(rgb(theme.border)).child(
                div()
                    .h_full()
                    .w(gpui::relative(ratio))
                    .bg(rgb(theme.accent)),
            ),
        );
    }
    shell
}
