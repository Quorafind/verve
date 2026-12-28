//! 顶部和侧栏共用同一组宿主标签。组件编辑拖动和普通页面拖动使用不同载荷。

use super::{LayoutHost, hint, named, panel};
use crate::shell::components::{Component, TOP_ROW_HEIGHT};
use crate::shell::layout::truncate_title;
use crate::ui::chrome::{DraggedTab, DraggedTabPreview};
use crate::ui::icons::{ChromeIcon as Icon, render_icon};
use crate::ui::theme::BrowserTheme;
use gpui::prelude::*;
use gpui::{
    App, Context, Div, FontWeight, MouseButton, Role, ScrollHandle, Stateful, Window, div, px, rgb,
};
use std::cell::Cell;
use std::ops::Range;

pub struct Tab<T> {
    pub id: T,
    pub title: String,
    pub active: bool,
    /// 指向宿主的原生页面。没有分屏能力的宿主不发送页面拖放。
    pub drag_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabAction<T> {
    Select(T),
    Close(T),
    Menu(Component, T),
    New,
}

/// 行号只用于本帧惰性构建，事件回调一律返回稳定标签 ID。
pub fn tab_bar<V: LayoutHost, I: Copy + 'static>(
    component: Component,
    rows: Vec<I>,
    selected: Option<usize>,
    read: impl Fn(&V, I) -> Option<Tab<V::TabId>> + 'static,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let count = rows.len();
    let build = cx.processor(move |host, range: Range<usize>, _, cx| {
        rows[range]
            .iter()
            .filter_map(|&row| read(host, row))
            .map(|tab| tab_item(component, tab, theme, cx))
            .collect::<Vec<_>>()
    });
    panel(component, cx)
        .w_full()
        .min_w(px(0.))
        .h(px(TOP_ROW_HEIGHT))
        .flex_shrink_0()
        .flex()
        .items_center()
        .px(px(6.))
        .gap(px(4.))
        .child(Strip {
            component,
            count,
            selected,
            theme,
            build: Box::new(build),
        })
        .when(
            matches!(component, Component::Tabs | Component::TabBar),
            |d| {
                d.child(
                    hint(named(format!("{}-new", component.id())), "New tab", theme)
                        .role(Role::Button)
                        .size(px(26.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(7.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.tab_hover)))
                        .child(render_icon(Icon::Plus, 16., theme.muted))
                        .on_click(cx.listener(|host, _, window, cx| {
                            cx.stop_propagation();
                            host.tab_action(TabAction::New, window, cx);
                        })),
                )
            },
        )
}

type BuildRows = dyn Fn(Range<usize>, &mut Window, &mut App) -> Vec<Stateful<Div>>;

#[derive(IntoElement)]
struct Strip {
    component: Component,
    count: usize,
    selected: Option<usize>,
    theme: BrowserTheme,
    build: Box<BuildRows>,
}

impl RenderOnce for Strip {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        const STEP: f32 = 156.;
        // 窗口宽是当前列表宽度的上界，调整侧栏时无需等待下一次布局便覆盖新增区域。
        let width = f32::from(window.viewport_size().width);
        let state = window.use_state(cx, |_, _| (ScrollHandle::new(), Cell::new(None)));
        let (scroll, last) = state.read(cx);
        let scroll = scroll.clone();
        let active = self.selected.filter(|i| *i < self.count);
        let key = (active, width);
        let reveal = active.filter(|_| last.get() != Some(key));
        last.set(Some(key));
        let (_, range) = horizontal_range(
            self.count,
            width,
            -f32::from(scroll.offset().x),
            reveal,
            STEP,
        );
        if let Some(index) = reveal {
            // 首个子项为左侧占位。按当前实际容器宽度将标签完整滚入视口。
            scroll.scroll_to_item(1 + index - range.start);
        }
        let spacer = |n: usize| div().w(px(n as f32 * STEP)).flex_shrink_0();
        let tabs = (self.build)(range.clone(), window, cx);
        let previous_width = scroll.bounds().size.width;
        div()
            .when(active.is_some() && reveal.is_none(), |list| {
                let measured = scroll.clone();
                list.on_children_prepainted(move |_, window, cx| {
                    // 侧栏调宽不改变窗口尺寸；只有标签栏实际变窄时再定位一次。
                    if measured.bounds().size.width < previous_width {
                        state.read(cx).1.set(None);
                        window.request_animation_frame();
                    }
                })
            })
            .id("tab-list")
            .role(Role::TabList)
            .aria_label(self.component.label())
            .min_w(px(0.))
            .flex_1()
            .flex()
            .items_center()
            .overflow_x_scroll()
            .track_scroll(&scroll)
            .child(spacer(range.start))
            .children(tabs.into_iter().map(|tab| {
                div()
                    .flex()
                    .w(px(STEP))
                    .pr(px(4.))
                    .flex_shrink_0()
                    .child(tab)
            }))
            .child(spacer(self.count - range.end))
            .when(self.count == 0, |d| {
                d.child(
                    div()
                        .px(px(8.))
                        .text_xs()
                        .text_color(rgb(self.theme.muted))
                        .child(self.component.label()),
                )
            })
    }
}

/// 横向滚动仍按完整列表的像素距离计算，前后留出不可见项的宽度。
pub fn horizontal_range(
    count: usize,
    width: f32,
    left: f32,
    reveal: Option<usize>,
    item: f32,
) -> (f32, Range<usize>) {
    let item = item.max(1.);
    let width = width.max(1.);
    let max = (count as f32 * item - width).max(0.);
    let mut left = left.clamp(0., max);
    if let Some(i) = reveal.filter(|&i| i < count) {
        let start = i as f32 * item;
        left = left.min(start).max(start + item.min(width) - width);
    }
    let start = ((left / item).floor() as usize).saturating_sub(1);
    let end = (((left + width) / item).ceil() as usize).saturating_add(1);
    (left, start..end.min(count))
}

fn close_button<V: LayoutHost>(
    prefix: &str,
    id: V::TabId,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    named(format!("{prefix}-close-{id}"))
        .role(Role::Button)
        .aria_label("Close tab")
        .size(px(20.))
        .flex_shrink_0()
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(theme.border)))
        .child(render_icon(Icon::TabClose, 13., theme.muted))
        .on_click(cx.listener(move |host, _, window, cx| {
            cx.stop_propagation();
            host.tab_action(TabAction::Close(id.clone()), window, cx);
        }))
}

pub fn tab_item<V: LayoutHost>(
    component: Component,
    tab: Tab<V::TabId>,
    theme: BrowserTheme,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let prefix = component.id();
    let id = tab.id;
    let title = truncate_title(&tab.title, 256);
    let label = truncate_title(&title, 64);
    let row = hint(named(format!("{prefix}-tab-{id}")), title.clone(), theme)
        .role(Role::Tab)
        .aria_selected(tab.active)
        .h(px(32.))
        .min_w(px(110.))
        .max_w(px(224.))
        .flex_1()
        .rounded(px(9.))
        .pl(px(10.))
        .pr(px(6.))
        .flex()
        .items_center()
        .gap(px(6.))
        .text_size(px(13.))
        .text_color(rgb(theme.text))
        .cursor_pointer()
        .when(tab.active, |s| {
            s.bg(rgb(theme.tab_active))
                .shadow_sm()
                .font_weight(FontWeight::MEDIUM)
        })
        .when(!tab.active, |s| {
            s.hover(move |s| s.bg(rgb(theme.tab_hover)))
        })
        .child(render_icon(
            match component {
                Component::Favorites => Icon::Star,
                Component::Pinned => Icon::Pin,
                _ => Icon::Globe,
            },
            14.,
            if tab.active {
                theme.accent
            } else {
                theme.muted
            },
        ))
        .child(div().flex_1().min_w(px(0.)).truncate().child(label))
        .child(close_button(prefix, id.clone(), theme, cx));
    let row = tab_actions(row, component, id, cx);
    let Some(id) = tab.drag_id else {
        return row;
    };
    row.on_drag(
        DraggedTab {
            id,
            title,
            active: tab.active,
        },
        move |tab, _, _, cx| {
            cx.new(|_| DraggedTabPreview {
                title: tab.title.clone(),
                active: tab.active,
                theme,
            })
        },
    )
}

fn tab_actions<V: LayoutHost>(
    row: Stateful<Div>,
    component: Component,
    id: V::TabId,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let middle_id = id.clone();
    let menu_id = id.clone();
    row.on_mouse_down(
        MouseButton::Right,
        cx.listener(move |host, _, window, cx| {
            cx.stop_propagation();
            host.tab_action(TabAction::Menu(component, menu_id.clone()), window, cx);
        }),
    )
    .on_mouse_down(
        MouseButton::Middle,
        cx.listener(move |host, _, window, cx| {
            cx.stop_propagation();
            host.tab_action(TabAction::Close(middle_id.clone()), window, cx);
        }),
    )
    .on_click(cx.listener(move |host, _, window, cx| {
        cx.stop_propagation();
        host.tab_action(TabAction::Select(id.clone()), window, cx);
    }))
}

#[cfg(test)]
mod tests {

    #[test]
    fn horizontal_window_tracks_selection_without_materialising_the_whole_space() {
        let stride = crate::shell::components::MIN_SIDEBAR_WIDTH;
        let horizontal_range = |count, width, left, reveal| {
            super::horizontal_range(count, width, left, reveal, stride)
        };
        let width = 4. * stride;
        assert_eq!(horizontal_range(0, width, 50., None), (0., 0..0));
        assert_eq!(horizontal_range(2000, width, 0., None), (0., 0..5));
        let (left, range) = horizontal_range(2000, width, 0., Some(1999));
        assert_eq!(range, 1995..2000);
        assert_eq!(left, 1996. * stride);
        assert_eq!(horizontal_range(2, width, left, None), (0., 0..2));
        assert_eq!(
            horizontal_range(20, width, left, Some(5)),
            (5. * stride, 4..10)
        );
        assert_eq!(horizontal_range(20, 100., left, Some(2)).0, 2. * stride);
    }
}
