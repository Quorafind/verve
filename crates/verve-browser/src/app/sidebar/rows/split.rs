//! 一组分屏仅占一个虚拟行。成员与网页窗格同序，命中和拖放绑定标签 ID。
use gpui::prelude::*;
use gpui::{Context, Div, DragMoveEvent, FontWeight, Role, Stateful, div, px, rgb, rgba};

use super::{BrowserTheme, BrowserWindow, DraggedTab, ITEM_HEIGHT, clip, drag, hint};
use crate::shell::sidebar::SplitRow;

impl BrowserWindow {
    pub(super) fn split_row(
        &self,
        group: SplitRow,
        row_width: f32,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let active = group.active(&self.tab_scope());
        let mut row = div()
            .debug_selector(|| "split-row".into())
            .flex()
            .flex_1()
            .ml(px(group.indent()))
            .min_w(px(0.))
            .h(px(ITEM_HEIGHT))
            .px(px(2.))
            .items_center()
            .rounded(px(10.))
            .when(active, |r| r.bg(rgb(theme.tab_active)).shadow_sm())
            .when(!active, |r| r.bg(rgba((theme.text << 8) | 0x10)));
        for (at, &index) in group.members().iter().enumerate() {
            if at > 0 {
                row = row.child(
                    div()
                        .flex_shrink_0()
                        .w(px(1.))
                        .h(px(16.))
                        .bg(rgba((theme.muted << 8) | 0x38)),
                );
            }
            row = row.child(self.split_cell(index, group, row_width, theme, cx));
        }
        row
    }

    fn split_cell(
        &self,
        i: usize,
        group: SplitRow,
        row_width: f32,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let tab = &self.tabs[i];
        let id = tab.id;
        let session = tab.session.borrow();
        let title = self.sidebar_title(i, &session);
        let active = self.tab_scope().sidebar_active(i);
        let width = group.cell_width(row_width);
        let icon_only = width < 38.;
        let cell = hint(
            div()
                .id(("tab", id))
                .role(Role::Button)
                .debug_selector(move || format!("tab-{i}")),
            title.clone(),
            theme,
        )
        .w(px(width))
        .h(px(ITEM_HEIGHT - 4.))
        .flex_shrink_0()
        .rounded(px(8.))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(4.))
        .px(px(5.))
        .text_size(px(12.5))
        .when(active, |r| {
            r.bg(rgba((theme.accent << 8) | 0x21))
                .font_weight(FontWeight::MEDIUM)
        })
        .hover(move |s| s.bg(rgba((theme.accent << 8) | 0x2c)))
        .when(icon_only, |r| r.justify_center())
        .when(icon_only || group.show_icon(row_width), |r| {
            r.child(self.site_icon(i, &session, active, theme))
        })
        .when(!icon_only, |r| {
            r.child(
                clip()
                    .text_ellipsis_middle()
                    .debug_selector(move || format!("split-title-{i}"))
                    .child(title.clone()),
            )
        })
        .when_some(
            self.pane_drop.filter(|(host, _)| *host == id),
            |r, (_, left)| {
                r.when(left, |r| r.border_l_2())
                    .when(!left, |r| r.border_r_2())
                    .border_color(rgb(theme.accent))
            },
        );
        let cell = Self::tab_mouse_actions(cell, id, tab.pin.is_some(), cx);
        let cell = drag(cell, id, title, active, theme);
        // 整段均属于窗格。上下边缘也只调整窗格顺序，不改变标签所属的文件夹。
        cell.on_drag_move(
            cx.listener(move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                let pos = event.event.position;
                if !event.bounds.contains(&pos) {
                    return;
                }
                if !this.tab_scope().can_drop_on_pane(id, event.drag(cx).id) {
                    this.set_tab_drop_slot(None, cx);
                } else {
                    this.set_pane_drop(id, pos.x < event.bounds.center().x, cx);
                }
            }),
        )
        .on_drop(cx.listener(move |this, source: &DraggedTab, window, cx| {
            if let Some((host, left)) = this.pane_drop
                && host == id
                && this.workspace.current().split.contains(host)
                && this.tab_scope().can_drop_on_pane(host, source.id)
            {
                this.split_with(host, source.id, left, window, cx);
            }
        }))
    }
}
