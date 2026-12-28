//! 宿主提供的稳定 id 是标签操作的唯一依据。面板行号只在当前渲染周期有效。

use std::cell::Cell;
use std::ops::Range;

use gpui::{
    App, FontWeight, Role, ScrollStrategy, UniformList, UniformListScrollHandle, uniform_list,
};
use verve_browser::shell::layout::truncate_title;
use verve_browser::ui::components::Tab;
use verve_browser::ui::icons::{ChromeIcon as Icon, render_icon};

use super::*;

const ROW_HEIGHT: f32 = 38.;

fn offers_new(item: Component) -> bool {
    matches!(item, Component::Tabs | Component::TabBar)
}

impl ChromeRoot {
    fn rows(&self, item: Component) -> Vec<Option<usize>> {
        // 没有应用提供的列表时，展示本窗口的真实页面，不创建第二份会话。
        if self.tabs.tabs.is_empty() && offers_new(item) {
            return vec![None];
        }
        self.tabs
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| match item {
                Component::Favorites => t.favorite,
                Component::Pinned => t.pinned && !t.favorite,
                Component::Tabs => !t.pinned && !t.favorite,
                Component::TabBar => true,
                _ => false,
            })
            .map(|(i, _)| Some(i))
            .collect()
    }

    fn selected_row(&self, rows: &[Option<usize>]) -> Option<usize> {
        let active = self.tabs.active_id.as_ref();
        rows.iter()
            .position(|i| i.and_then(|i| self.tabs.tabs.get(i)).map(|t| &t.id) == active)
    }

    fn tab(&self, index: Option<usize>) -> Option<Tab<String>> {
        let (id, title, url, active) = if let Some(i) = index {
            let t = self.tabs.tabs.get(i)?;
            (
                t.id.clone(),
                &t.title,
                &t.url,
                self.tabs.active_id.as_ref() == Some(&t.id),
            )
        } else {
            (
                String::new(),
                &self.page_info.title,
                &self.page_info.url,
                true,
            )
        };
        let title = if !title.is_empty() {
            title.as_str()
        } else if url.is_empty() || url.starts_with("data:") {
            "This page"
        } else {
            url.as_str()
        };
        Some(Tab {
            id,
            title: truncate_title(title, 256),
            active,
            drag_id: None,
        })
    }
}

impl Panels<'_> {
    pub(super) fn horizontal(&self, item: Component, cx: &mut Context<ChromeRoot>) -> AnyElement {
        let rows = self.root.rows(item);
        let selected = self.root.selected_row(&rows);
        components::tab_bar(item, rows, selected, ChromeRoot::tab, self.theme, cx)
            .when(self.handle == Some(item), |row| {
                row.child(components::handle(self.theme, cx))
            })
            .into_any_element()
    }

    fn header(&self, item: Component, cx: &mut Context<ChromeRoot>) -> gpui::Div {
        let theme = self.theme;
        let mut header = div()
            .w_full()
            .flex()
            .items_center()
            .h(px(ROW_HEIGHT))
            .flex_shrink_0()
            .px(px(8.))
            .gap(px(4.))
            .text_color(rgb(theme.muted))
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .child(item.label())
            .child(div().flex_1());
        if item == Component::Tabs {
            let key = format!("{}-new", item.id());
            header = header.child(
                components::hint(
                    div().id("new").debug_selector(move || key.clone()),
                    "New tab",
                    theme,
                )
                .role(Role::Button)
                .size(px(26.))
                .rounded(px(7.))
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .hover(move |s| s.bg(rgb(theme.tab_hover)))
                .child(render_icon(Icon::Plus, 16., theme.muted))
                .on_click(cx.listener(|root, _, window, cx| {
                    cx.stop_propagation();
                    root.tab_action(TabAction::New, window, cx);
                })),
            );
        }
        if self.handle == Some(item) {
            header = header.child(components::handle(theme, cx));
        }
        header
    }

    pub(super) fn vertical(&self, item: Component, cx: &mut Context<ChromeRoot>) -> AnyElement {
        let theme = self.theme;
        let rows = self.root.rows(item);
        let count = rows.len();
        let area = components::panel(item, cx)
            .flex()
            .flex_col()
            .w_full()
            .min_h(px(2. * ROW_HEIGHT))
            .px(px(6.))
            .h(px((count.max(1) + 1) as f32 * ROW_HEIGHT))
            .overflow_hidden()
            .when(item == Component::Tabs, |d| d.flex_grow_1())
            .child(self.header(item, cx));
        if count == 0 {
            let label = match item {
                Component::Favorites => "No favorites",
                Component::Pinned => "No pinned tabs",
                _ => "No tabs",
            };
            return area
                .child(
                    div()
                        .px(px(8.))
                        .text_size(px(12.))
                        .text_color(rgb(theme.muted))
                        .child(label),
                )
                .into_any_element();
        }
        let selected = self.root.selected_row(&rows);
        let list = uniform_list(
            "rows",
            count,
            cx.processor(move |root, range: Range<usize>, _, cx| {
                rows[range]
                    .iter()
                    .map(|&i| {
                        div()
                            .w_full()
                            .h(px(ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .when_some(root.tab(i), |row, tab| {
                                row.child(components::tab_item(item, tab, theme, cx).max_w_full())
                            })
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .w_full()
        .min_h(px(0.))
        .flex_1();
        area.child(VisibleRows { list, selected })
            .into_any_element()
    }
}

/// 选中项变化时自动滚入可见区域，其他更新保留用户的滚动位置。
#[derive(IntoElement)]
struct VisibleRows {
    list: UniformList,
    selected: Option<usize>,
}

impl RenderOnce for VisibleRows {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_state(cx, |_, _| (UniformListScrollHandle::new(), Cell::new(None)));
        let (scroll, last) = state.read(cx);
        if last.replace(self.selected) != self.selected
            && let Some(i) = self.selected
        {
            scroll.scroll_to_item(i, ScrollStrategy::Nearest);
        }
        self.list.track_scroll(scroll)
    }
}
