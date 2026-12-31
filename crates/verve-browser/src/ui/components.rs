//! GPUI 浏览器和 Electron 共用的组件交互。宿主保留页面、焦点、配置和持久化职责。

mod editor;
mod tabs;
#[cfg(all(test, debug_assertions))]
mod tests;

pub use editor::overlay;
pub use tabs::{Tab, TabAction, horizontal_range, tab_bar, tab_item};

use gpui::prelude::*;
use gpui::{
    App, ClickEvent, Context, CursorStyle, Div, MouseButton, MouseDownEvent, Role, ScrollHandle,
    SharedString, Stateful, Window, div, px, rgb,
};
use std::cell::Cell;

use super::icons::{ChromeIcon as Icon, render_icon};
use super::theme::BrowserTheme;
use crate::shell::components::{Component, Dock, Edit, Editor};

/// 窗口事件始终回到原实体。Electron 的标签由应用标识，浏览器则使用工作区 ID。
pub trait LayoutHost: Sized + 'static {
    type TabId: Clone + std::fmt::Display + 'static;

    fn layout_editor(&mut self) -> &mut Editor;
    fn edit_layout(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>);
    fn layout_menu(
        &mut self,
        target: Option<Component>,
        position: (f32, f32),
        window: &mut Window,
        cx: &mut Context<Self>,
    );
    fn tab_action(
        &mut self,
        action: TabAction<Self::TabId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    );
}

fn named(name: impl Into<SharedString>) -> Stateful<Div> {
    let key = name.into();
    div()
        .id(key.clone())
        .debug_selector(move || key.to_string())
}

pub(super) fn context<V: LayoutHost>(
    element: Stateful<Div>,
    target: Option<Component>,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    // 冒泡阶段让标签、文件夹等子控件优先消费右键。
    element.on_mouse_down(
        MouseButton::Right,
        cx.listener(move |host, event: &MouseDownEvent, window, cx| {
            cx.stop_propagation();
            let p = event.position;
            host.layout_menu(target, (p.x.into(), p.y.into()), window, cx);
        }),
    )
}

/// 不附加尺寸和内边距，便于在横向工具栏和纵向侧栏复用。
pub fn panel<V: LayoutHost>(component: Component, cx: &mut Context<V>) -> Stateful<Div> {
    context(
        named(format!("component-{}", component.id())),
        Some(component),
        cx,
    )
}

/// 相邻的虚拟行可分属不同组件。每行都由自身组件接收右键。
pub fn panel_row<V: LayoutHost>(
    component: Component,
    index: usize,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    if index == 0 {
        return panel(component, cx);
    }
    context(div().id((component.id(), index)), Some(component), cx)
}

pub fn handle<V: LayoutHost>(theme: BrowserTheme, cx: &mut Context<V>) -> Stateful<Div> {
    let help = if cfg!(target_os = "macos") {
        "Customize layout  ⌘⇧U"
    } else {
        "Customize layout  Ctrl+Shift+U"
    };
    hint(context(named("layout-handle"), None, cx), help, theme)
        .aria_label("Customize layout")
        .role(Role::Button)
        .size(px(26.))
        .flex_shrink_0()
        .rounded(px(7.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(theme.tab_hover)))
        .child(render_icon(Icon::Layout, 15., theme.text))
        .on_click(edit(Edit::Start, cx))
}

/// 由宿主的分隔事件同步网页视口。两侧的宽度预算可以不同。
pub fn grip<V: 'static>(
    dock: Dock,
    width: f32,
    theme: BrowserTheme,
    on_start: impl Fn(&mut V, Dock, &MouseDownEvent, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    named(if dock == Dock::Right {
        "right-sidebar-resize-handle"
    } else {
        "sidebar-resize-handle"
    })
    .w(px(width))
    .h_full()
    .flex_shrink_0()
    .cursor(CursorStyle::ResizeLeftRight)
    .hover(move |s| s.bg(rgb(theme.tab_hover)))
    .on_mouse_down(
        MouseButton::Left,
        cx.listener(move |view, event, window, cx| {
            cx.stop_propagation();
            on_start(view, dock, event, window, cx);
        }),
    )
}

fn edit<V: LayoutHost>(
    action: Edit,
    cx: &mut Context<V>,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static + use<V> {
    let host = cx.weak_entity();
    move |_, window, cx| {
        cx.stop_propagation();
        let _ = host.update(cx, |host, cx| host.edit_layout(action, window, cx));
    }
}

struct Hint(SharedString, BrowserTheme);

pub fn hint(
    element: Stateful<Div>,
    text: impl Into<SharedString>,
    theme: BrowserTheme,
) -> Stateful<Div> {
    let text = text.into();
    element
        .aria_label(text.clone())
        .tooltip(move |_, cx| cx.new(|_| Hint(text.clone(), theme)).into())
}

impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let theme = self.1;
        div()
            .max_w(px(350.))
            .px(px(9.))
            .py(px(5.))
            .rounded(px(6.))
            .bg(rgb(theme.toolbar))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_sm()
            .text_color(rgb(theme.text))
            .text_size(px(12.))
            .child(self.0.clone())
    }
}

/// 滚动只跟随选择变化，其他重绘保留手动滚动位置。元素状态由父容器 ID 隔离。
#[derive(IntoElement)]
struct Reveal {
    list: Stateful<Div>,
    selected: Option<usize>,
}

impl RenderOnce for Reveal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_state(cx, |_, _| (ScrollHandle::new(), Cell::new(None)));
        let (scroll, last) = state.read(cx);
        if last.replace(self.selected) != self.selected
            && let Some(index) = self.selected
        {
            scroll.scroll_to_item(index);
        }
        self.list.track_scroll(scroll)
    }
}
