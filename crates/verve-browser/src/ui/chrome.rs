use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, CursorStyle, DragMoveEvent, MouseButton, MouseDownEvent, SharedString,
    Window, WindowControlArea, div, px, rgb,
};

use crate::ui::icons::{ChromeIcon, render_hover_icon, render_icon};
use crate::ui::theme::BrowserTheme;

/// Default width of the collapsible left vertical sidebar.
pub const DEFAULT_SIDEBAR_WIDTH: f32 = 244.;
/// Minimum user-resizable width of the sidebar.
pub const MIN_SIDEBAR_WIDTH: f32 = 196.;
/// Maximum user-resizable width of the sidebar.
pub const MAX_SIDEBAR_WIDTH: f32 = 360.;
/// Height of the slim integrated top window frame bar above the canvas.
pub const TOP_FRAME_HEIGHT: f32 = 36.;
/// Uniform outer frame inset separating the rounded web canvas from window edges and sidebar.
pub const FRAME_PAD: f32 = 8.;

pub type TabIndexCallback<V> = Box<dyn Fn(&mut V, usize, &mut Window, &mut Context<V>)>;
pub type TabMoveCallback<V> = Box<dyn Fn(&mut V, usize, usize, &mut Window, &mut Context<V>)>;
pub type TabHoverSlotCallback<V> = Box<dyn Fn(&mut V, Option<usize>, &mut Context<V>)>;
pub type TabActionCallback<V> = Box<dyn Fn(&mut V, &mut Window, &mut Context<V>)>;

/// Payload carried while dragging a vertical sidebar tab to reorder it.
#[derive(Clone, Debug)]
pub struct DraggedTab {
    pub from_index: usize,
    pub title: String,
    pub active: bool,
}

struct DraggedTabPreview {
    title: String,
    active: bool,
    theme: BrowserTheme,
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

pub struct TabStripItem {
    pub index: usize,
    pub title: String,
    pub loading: bool,
    pub active: bool,
    pub frozen: bool,
    pub discarded: bool,
    pub can_toggle_freeze: bool,
}

pub struct TabStripActions<V: 'static> {
    pub on_select: TabIndexCallback<V>,
    pub on_close: TabIndexCallback<V>,
    pub on_toggle_freeze: TabIndexCallback<V>,
    pub on_new_tab: TabActionCallback<V>,
    pub on_drop_tab: TabMoveCallback<V>,
    pub on_drop_tail: TabMoveCallback<V>,
    pub on_hover_slot: TabHoverSlotCallback<V>,
    pub on_toggle_sidebar: TabActionCallback<V>,
}

pub struct NavButtons {
    pub back: gpui::AnyElement,
    pub forward: gpui::AnyElement,
    pub reload: gpui::AnyElement,
    pub home: gpui::AnyElement,
}

pub struct SidebarProps<V: 'static> {
    pub width: f32,
    pub loading: bool,
    pub drop_slot: Option<usize>,
    pub tabs: Vec<TabStripItem>,
    pub actions: TabStripActions<V>,
    pub nav: NavButtons,
    pub address: gpui::AnyElement,
    pub theme: BrowserTheme,
}

pub struct TopFrameProps<V: 'static> {
    pub sidebar_open: bool,
    pub active_title: String,
    pub theme: BrowserTheme,
    pub on_toggle_sidebar: Option<TabActionCallback<V>>,
    pub nav: Option<NavButtons>,
    pub address: Option<gpui::AnyElement>,
}

/// Renders the Arc-style collapsible left vertical sidebar containing navigation, embedded URL bar,
/// new-tab row, and drag-and-drop reorderable vertical tabs.
pub fn render_sidebar<V: 'static>(
    props: SidebarProps<V>,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    let theme = props.theme;
    let active_drop_slot = cx.has_active_drag().then_some(props.drop_slot).flatten();
    let tab_list = render_vertical_tab_list(
        props.tabs,
        active_drop_slot,
        TabListCallbacks {
            on_select: Rc::new(props.actions.on_select),
            on_close: Rc::new(props.actions.on_close),
            on_toggle_freeze: Rc::new(props.actions.on_toggle_freeze),
            on_drop_tab: Rc::new(props.actions.on_drop_tab),
            on_drop_tail: Rc::new(props.actions.on_drop_tail),
            on_hover_slot: Rc::new(props.actions.on_hover_slot),
        },
        theme,
        cx,
    );

    let sidebar = div()
        .id("browser-sidebar")
        .w(px(props.width))
        .h_full()
        .flex_shrink_0()
        .bg(rgb(theme.chrome))
        .flex()
        .flex_col();

    #[cfg(target_os = "macos")]
    let sidebar = sidebar.child(
        div()
            .h(px(28.))
            .w_full()
            .flex_shrink_0()
            .window_control_area(WindowControlArea::Drag),
    );

    sidebar
        .child(render_sidebar_header(
            props.actions.on_toggle_sidebar,
            props.nav,
            theme,
            cx,
        ))
        .child(
            div()
                .w_full()
                .px(px(10.))
                .pt(px(2.))
                .pb(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .child(props.address),
        )
        .child(render_sidebar_divider(props.loading, theme))
        .child(render_new_tab_row(props.actions.on_new_tab, theme, cx))
        .child(tab_list)
}

fn render_sidebar_header<V: 'static>(
    on_toggle_sidebar: TabActionCallback<V>,
    nav: NavButtons,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    div()
        .id("sidebar-header")
        .h(px(TOP_FRAME_HEIGHT))
        .w_full()
        .px(px(10.))
        .gap(px(4.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .child(
            div()
                .w(px(22.))
                .h(px(22.))
                .flex_shrink_0()
                .rounded(px(7.))
                .bg(rgb(theme.accent))
                .text_color(rgb(0x00ff_ffff))
                .text_xs()
                .font_weight(gpui::FontWeight::BOLD)
                .flex()
                .items_center()
                .justify_center()
                .window_control_area(WindowControlArea::Drag)
                .child("V"),
        )
        .child(sidebar_toggle_button(
            "sidebar-collapse-btn",
            on_toggle_sidebar,
            theme,
            cx,
        ))
        .child(
            div()
                .flex_1()
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        )
        .child(nav.back)
        .child(nav.forward)
        .child(nav.reload)
        .child(nav.home)
}

fn render_sidebar_divider(loading: bool, theme: BrowserTheme) -> impl IntoElement {
    div().w_full().px(px(12.)).py(px(5.)).child(
        div()
            .w_full()
            .h(px(if loading { 2. } else { 1. }))
            .rounded_full()
            .bg(rgb(if loading { theme.accent } else { theme.border })),
    )
}

fn render_new_tab_row<V: 'static>(
    on_new_tab: TabActionCallback<V>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    div().w_full().px(px(8.)).pb(px(4.)).child(
        div()
            .id("new-tab-btn")
            .group("new-tab-btn")
            .w_full()
            .h(px(32.))
            .px(px(10.))
            .rounded(px(9.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .text_xs()
            .text_color(rgb(theme.muted))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme.tab_hover)).text_color(rgb(theme.text)))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                on_new_tab(this, window, cx);
            }))
            .child(render_hover_icon(
                ChromeIcon::Plus,
                14.,
                theme.muted,
                "new-tab-btn",
                theme.text,
            ))
            .child(div().flex_1().child("New Tab"))
            .child(
                div()
                    .text_color(rgb(theme.muted))
                    .opacity(0.7)
                    .child("Ctrl+T"),
            ),
    )
}

struct TabListCallbacks<V: 'static> {
    on_select: Rc<TabIndexCallback<V>>,
    on_close: Rc<TabIndexCallback<V>>,
    on_toggle_freeze: Rc<TabIndexCallback<V>>,
    on_drop_tab: Rc<TabMoveCallback<V>>,
    on_drop_tail: Rc<TabMoveCallback<V>>,
    on_hover_slot: Rc<TabHoverSlotCallback<V>>,
}

fn render_vertical_tab_list<V: 'static>(
    tabs: Vec<TabStripItem>,
    drop_slot: Option<usize>,
    cbs: TabListCallbacks<V>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    let total = tabs.len();
    let mut list = div()
        .id("browser-tabs")
        .flex_1()
        .min_h(px(0.))
        .w_full()
        .px(px(8.))
        .pb(px(8.))
        .flex()
        .flex_col()
        .gap(px(2.))
        .overflow_y_scroll();

    for item in tabs {
        list = list.child(render_sidebar_tab_row(
            item, total, drop_slot, &cbs, theme, cx,
        ));
    }

    let tail_hover = Rc::clone(&cbs.on_hover_slot);
    let tail_drop = Rc::clone(&cbs.on_drop_tail);
    list.child(
        div()
            .id("sidebar-tabs-tail")
            .flex_1()
            .min_h(px(28.))
            .w_full()
            .window_control_area(WindowControlArea::Drag)
            .on_drag_move(cx.listener(
                move |this, event: &DragMoveEvent<DraggedTab>, _window, cx| {
                    if event.bounds.contains(&event.event.position) {
                        tail_hover(this, Some(total), cx);
                    }
                },
            ))
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                tail_drop(this, dragged.from_index, total, window, cx);
            })),
    )
}

fn render_sidebar_tab_row<V: 'static>(
    item: TabStripItem,
    total: usize,
    drop_slot: Option<usize>,
    cbs: &TabListCallbacks<V>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let index = item.index;
    let show_before = drop_slot == Some(index);
    let show_after = index + 1 == total && drop_slot == Some(total);
    let mut wrapper = div().w_full().flex().flex_col();
    if show_before {
        wrapper = wrapper.child(render_drop_indicator(theme));
    }
    wrapper = wrapper.child(render_tab_card(item, cbs, theme, cx));
    if show_after {
        wrapper = wrapper.child(render_drop_indicator(theme));
    }
    wrapper.into_any_element()
}

fn style_tab_card_base(
    index: usize,
    active: bool,
    theme: BrowserTheme,
) -> gpui::Stateful<gpui::Div> {
    let bg = if active {
        theme.tab_active
    } else {
        theme.tab_inactive
    };
    let fg = if active { theme.text } else { theme.muted };
    let card = div()
        .id(("browser-tab", index))
        .w_full()
        .h(px(34.))
        .px(px(10.))
        .rounded(px(9.))
        .bg(rgb(bg))
        .text_color(rgb(fg))
        .text_xs()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .cursor_pointer();
    if active {
        card.border_1().border_color(rgb(theme.border))
    } else {
        card.hover(|style| style.bg(rgb(theme.tab_hover)).text_color(rgb(theme.text)))
    }
}

fn render_tab_card<V: 'static>(
    item: TabStripItem,
    cbs: &TabListCallbacks<V>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> gpui::AnyElement {
    let index = item.index;
    let on_select = Rc::clone(&cbs.on_select);
    let on_close = Rc::clone(&cbs.on_close);
    let mid_close = Rc::clone(&cbs.on_close);
    let on_drop_tab = Rc::clone(&cbs.on_drop_tab);
    let on_hover_slot = Rc::clone(&cbs.on_hover_slot);
    let dot = if item.loading {
        theme.accent
    } else if item.active {
        theme.positive
    } else {
        theme.muted
    };
    let payload = DraggedTab {
        from_index: index,
        title: item.title.clone(),
        active: item.active,
    };
    let close_group = SharedString::from(format!("close-tab-{index}"));

    let mut card = style_tab_card_base(index, item.active, theme)
        .on_drag(payload, move |dragged, _offset, _window, cx| {
            let preview = DraggedTabPreview {
                title: dragged.title.clone(),
                active: dragged.active,
                theme,
            };
            cx.new(|_| preview)
        })
        .on_drag_move(cx.listener(
            move |this, event: &DragMoveEvent<DraggedTab>, _window, cx| {
                if event.bounds.contains(&event.event.position) {
                    let slot = if event.event.position.y < event.bounds.center().y {
                        index
                    } else {
                        index + 1
                    };
                    on_hover_slot(this, Some(slot), cx);
                }
            },
        ))
        .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
            on_drop_tab(this, dragged.from_index, index, window, cx);
        }))
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                mid_close(this, index, window, cx);
            }),
        )
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            on_select(this, index, window, cx);
        }))
        .child(
            div()
                .w(px(7.))
                .h(px(7.))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgb(dot)),
        )
        .child(
            div()
                .id(("browser-tab-title", index))
                .flex_1()
                .min_w(px(0.))
                .whitespace_nowrap()
                .overflow_hidden()
                .child(truncate_title(&item.title, 30)),
        );
    if item.discarded || item.frozen {
        card = card.child(
            div()
                .id(("browser-tab-state", index))
                .flex_shrink_0()
                .text_xs()
                .text_color(rgb(theme.muted))
                .child(if item.discarded {
                    "Discarded"
                } else {
                    "Frozen"
                }),
        );
    }
    if item.can_toggle_freeze {
        let on_toggle_freeze = Rc::clone(&cbs.on_toggle_freeze);
        card = card.child(
            div()
                .id(("toggle-tab-freeze", index))
                .flex_shrink_0()
                .px(px(4.))
                .rounded(px(6.))
                .text_xs()
                .text_color(rgb(theme.muted))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(theme.border)))
                .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    on_toggle_freeze(this, index, window, cx);
                }))
                .child(if item.frozen { "Resume" } else { "Freeze" }),
        );
    }
    card.child(render_tab_close_button(
        index,
        close_group,
        on_close,
        theme,
        cx,
    ))
    .into_any_element()
}

fn render_tab_close_button<V: 'static>(
    index: usize,
    close_group: SharedString,
    on_close: Rc<TabIndexCallback<V>>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("close-tab", index))
        .group(close_group.clone())
        .w(px(20.))
        .h(px(20.))
        .flex_shrink_0()
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .hover(|style| style.bg(rgb(theme.border)))
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            cx.stop_propagation();
            on_close(this, index, window, cx);
        }))
        .child(render_hover_icon(
            ChromeIcon::TabClose,
            12.,
            theme.muted,
            close_group,
            theme.text,
        ))
}

fn render_drop_indicator(theme: BrowserTheme) -> gpui::Div {
    div()
        .h(px(2.))
        .mx(px(6.))
        .my(px(1.))
        .rounded_full()
        .bg(rgb(theme.accent))
}

/// Renders the vertical drag handle between the sidebar and the framed web canvas.
pub fn render_sidebar_resize_handle<V: 'static>(
    theme: BrowserTheme,
    on_start_resize: impl Fn(&mut V, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id("sidebar-resize-handle")
        .w(px(FRAME_PAD))
        .h_full()
        .flex_shrink_0()
        .bg(rgb(theme.chrome))
        .flex()
        .items_center()
        .justify_center()
        .cursor(CursorStyle::ResizeLeftRight)
        .hover(|s| s.bg(rgb(theme.tab_hover)))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _: &MouseDownEvent, _window, cx| {
                on_start_resize(this, cx);
            }),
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
        .px(px(8.))
        .gap(px(6.))
        .flex_shrink_0()
        .bg(rgb(theme.chrome))
        .flex()
        .flex_row()
        .items_center();

    if !props.sidebar_open {
        #[cfg(target_os = "macos")]
        {
            bar = bar.child(div().w(px(66.)).flex_shrink_0());
        }
        if let Some(on_toggle) = props.on_toggle_sidebar {
            bar = bar.child(sidebar_toggle_button(
                "sidebar-expand-btn",
                on_toggle,
                theme,
                cx,
            ));
        }
        if let Some(nav) = props.nav {
            bar = bar
                .child(nav.back)
                .child(nav.forward)
                .child(nav.reload)
                .child(nav.home);
        }
        if let Some(address) = props.address {
            bar = bar.child(
                div()
                    .w(px(420.))
                    .max_w(px(460.))
                    .min_w(px(160.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(address),
            );
        }
        bar = bar.child(
            div()
                .id("window-drag-space")
                .flex_1()
                .min_w(px(24.))
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        );
    } else {
        bar = bar.child(
            div()
                .id("window-drag-space")
                .flex_1()
                .min_w(px(24.))
                .h_full()
                .flex()
                .flex_row()
                .items_center()
                .window_control_area(WindowControlArea::Drag)
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.muted))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(truncate_title(&props.active_title, 72)),
                ),
        );
    }

    bar.child(render_window_controls(window, theme))
}

/// Wraps the active web viewport inside the Arc-style rounded framed canvas when not fullscreen.
pub fn render_canvas_frame(
    viewport: gpui::Stateful<gpui::Div>,
    sidebar_open: bool,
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
        .pr(px(FRAME_PAD))
        .pb(px(FRAME_PAD))
        .bg(rgb(theme.chrome))
        .flex()
        .flex_col()
        .child(
            div()
                .id("browser-canvas-frame")
                .flex_1()
                .min_h(px(0.))
                .w_full()
                .rounded(px(12.))
                .border_1()
                .border_color(rgb(theme.border))
                .overflow_hidden()
                .bg(rgb(theme.page))
                .flex()
                .flex_col()
                .child(viewport),
        )
}

fn sidebar_toggle_button<V: 'static>(
    id: &'static str,
    on_toggle: TabActionCallback<V>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> impl IntoElement + use<V> {
    div()
        .id(id)
        .group(id)
        .w(px(26.))
        .h(px(26.))
        .flex_shrink_0()
        .rounded(px(7.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme.tab_hover)))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            on_toggle(this, window, cx);
        }))
        .child(render_hover_icon(
            ChromeIcon::Sidebar,
            15.,
            theme.muted,
            id,
            theme.text,
        ))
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
        .w(px(26.))
        .h(px(26.))
        .flex_shrink_0()
        .rounded(px(7.))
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
        .child(render_icon(icon, 15., color))
        .into_any_element()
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
