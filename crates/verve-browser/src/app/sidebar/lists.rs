//! 相邻的侧栏区段共用一张虚拟列表。移到顶部后只把视口附近的行转成横向控件。
use std::ops::Range;

use gpui::prelude::*;
use gpui::{
    AnyElement, Context, MouseButton, MouseDownEvent, ScrollStrategy, div, point, px, uniform_list,
};

use super::{BrowserTheme, BrowserWindow, Component, Dock};
use crate::shell::components::{MIN_SIDEBAR_WIDTH, TOP_ROW_HEIGHT};
use crate::shell::sidebar::{Row, component_rows};
use crate::ui::components::{LayoutHost, horizontal_range, panel, panel_row};

impl BrowserWindow {
    // 分组可能分散在两个侧栏和顶部。只有包含活动标签的列表才能消费滚动请求。
    fn reveal_component_row(&mut self, rows: &[(Component, Row)]) -> Option<usize> {
        if !self.reveal_tab {
            return None;
        }
        let scope = self.tab_scope();
        let index = rows.iter().position(|(_, row)| row.is_active(&scope))?;
        self.reveal_tab = false;
        Some(index)
    }

    pub(in crate::app) fn component_rows(
        &mut self,
        rows: &[Row],
        sections: &[Component],
        dock: Dock,
        width: f32,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // 每个组件只出现一次，以首个区段索引滚动状态。标签在左右栏间移动时不会
        // 带着另一个列表一起滚动，合并回相邻组时仍然只需一次虚拟列表布局。
        let index = match sections.first() {
            Some(Component::Favorites) => 0,
            Some(Component::Pinned) => 1,
            Some(Component::Tabs) => 2,
            _ => return div().into_any_element(),
        };
        let rows = component_rows(rows, sections);
        let reveal = self.reveal_component_row(&rows);
        let scroll = &self.sidebar_scroll[index];
        let offset = scroll.0.borrow().base_handle.clone();
        if dock == Dock::Top {
            let (left, visible) = horizontal_range(
                rows.len(),
                width,
                -f32::from(offset.offset().x),
                reveal,
                MIN_SIDEBAR_WIDTH,
            );
            offset.set_offset(point(px(-left), px(0.)));
            let spacer = |count| {
                div()
                    .w(px(count as f32 * MIN_SIDEBAR_WIDTH))
                    .flex_shrink_0()
            };
            return panel(sections[0], cx)
                .w_full()
                .h(px(TOP_ROW_HEIGHT))
                .flex_shrink_0()
                .flex()
                .overflow_x_scroll()
                .track_scroll(&offset)
                .child(spacer(visible.start))
                .children(rows[visible.clone()].iter().map(|&(_, row)| {
                    div()
                        .w(px(MIN_SIDEBAR_WIDTH))
                        .flex_shrink_0()
                        .child(self.sidebar_row(row, MIN_SIDEBAR_WIDTH, true, theme, cx))
                }))
                .child(spacer(rows.len() - visible.end))
                .into_any_element();
        }
        // 顶部拖回侧栏时，旧横向偏移不能把整个竖直列表推到窗口外。
        let position = offset.offset();
        if position.x != px(0.) {
            offset.set_offset(point(px(0.), position.y));
        }
        if let Some(i) = reveal {
            scroll.scroll_to_item(i, ScrollStrategy::Nearest);
        }
        let blank = sections.last().copied();
        let key = ["workspace-tabs", "workspace-pins", "workspace-today"][index];
        uniform_list(
            key,
            rows.len(),
            cx.processor(move |this, range: Range<usize>, _, cx| {
                range
                    .map(|i| {
                        let (component, row) = rows[i];
                        let first = i == 0 || rows[i - 1].0 != component;
                        panel_row(component, if first { 0 } else { i }, cx)
                            .w_full()
                            .child(this.sidebar_row(row, width, false, theme, cx))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(scroll)
        .w_full()
        .flex_1()
        .min_h(px(0.))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                let position = (event.position.x.into(), event.position.y.into());
                this.layout_menu(blank, position, window, cx);
                cx.stop_propagation();
            }),
        )
        .into_any_element()
    }
}
