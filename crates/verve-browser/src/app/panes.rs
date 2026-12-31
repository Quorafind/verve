//! 分屏与 Peek 复用同一批原生 DomView，只改变可见性、实际视口及键盘焦点。

use std::time::Instant;

use super::BrowserWindow;
use crate::page_guest::TabAction;
use crate::shell::components::{Component, Dock};
use crate::shell::layout::{FRAME_PAD, TOP_FRAME_HEIGHT};
use crate::shell::navigation::{Navigation, StatusPill};
pub(super) use crate::shell::panes::Swipe;
use crate::shell::panes::{PEEK_CONTENT_RADIUS, PEEK_HEADER, PEEK_INSET, PEEK_RADIUS, PeekLayout};
use crate::ui::chrome::{DraggedTab, render_status_pill};
use crate::ui::corners::corner_mask;
use crate::ui::icons::{ChromeIcon, render_icon};
use crate::ui::palette::modal_shield;
use crate::ui::theme::BrowserTheme;
use crate::workspace::{Split, Tier};
use gpui::prelude::*;
use gpui::{
    ClickEvent, Context, CursorStyle, DragMoveEvent, MouseButton, MouseDownEvent, ScrollDelta,
    ScrollEvent, TouchPhase, Window, canvas, div, px, rgb, rgba,
};

#[cfg(test)]
mod peek_tests;

fn window_size(window: &Window) -> (f32, f32) {
    let bounds = window.viewport_size();
    (f32::from(bounds.width), f32::from(bounds.height))
}

impl BrowserWindow {
    /// 挂在网页上方的容器，在页面拿到滚轮之前识别切换空间手势。
    pub(super) fn swipe_layer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let root = cx.entity().downgrade();
        canvas(
            |_, _, _| (),
            move |_, (), window, _| {
                window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                    let ScrollDelta::Pixels(delta) = event.delta else {
                        return;
                    };
                    if !phase.capture() || event.modifiers.modified() {
                        return;
                    }
                    let Some(dx) = Swipe::horizontal_delta(delta.x.into(), delta.y.into()) else {
                        return;
                    };
                    let _ = root.update(cx, |this, cx| {
                        if this.workspace.spaces.len() < 2
                            || this.dom_fullscreen
                            || this.interaction_blocked()
                            || this.peek_parent().is_some()
                            || this.little.is_some()
                        {
                            return;
                        }
                        if matches!(
                            event.touch_phase,
                            TouchPhase::Started | TouchPhase::Cancelled
                        ) {
                            this.swipe.reset();
                        }
                        // 横向面板优先消费轨迹板滚动，避免寻找标签时意外切换空间。
                        if let Some(dock) = this.panel_at(event.position, window)
                            && (dock == Dock::Top
                                || this
                                    .workspace
                                    .components
                                    .visible(dock)
                                    .any(|component| component == Component::TabBar))
                        {
                            return;
                        }
                        if event.touch_phase == TouchPhase::Cancelled {
                            cx.stop_propagation();
                            return;
                        }
                        let direction = this.swipe.push(dx, Instant::now());
                        if direction != 0 {
                            let space = this.workspace.adjacent(direction);
                            this.switch_space(space, window, cx);
                        }
                        cx.stop_propagation();
                    });
                });
            },
        )
        .absolute()
        .size_full()
    }

    pub(super) fn render_peek(
        &self,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        self.peek_parent()?;
        if self.dom_fullscreen {
            return None;
        }
        let tab = &self.tabs[self.active];
        let status = {
            let session = tab.session.borrow();
            StatusPill::from_state(&tab.rendered_hover_url, session.url(), session.load_stage())
        };
        let peek = PeekLayout::new(window_size(window));
        let (w, h) = peek.card;
        let header = self.peek_header(w, theme, cx);
        let find = self.render_find(self.active, peek.viewport.0, theme, cx);
        Some(
            div()
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(modal_shield())
                .child(
                    div()
                        .id("peek-scrim")
                        .absolute()
                        .size_full()
                        .bg(rgba(0x11152a66))
                        .occlude()
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.dismiss_peek(window, cx)
                        })),
                )
                .child(
                    div()
                        .id("peek-card")
                        .relative()
                        .occlude()
                        .w(px(w))
                        .h(px(h))
                        .flex()
                        .flex_col()
                        .rounded(px(PEEK_RADIUS))
                        .bg(rgb(theme.toolbar))
                        .border_1()
                        .border_color(rgb(theme.border))
                        .shadow_lg()
                        .overflow_hidden()
                        .child(header)
                        .child(
                            div()
                                .relative()
                                .mx(px(PEEK_INSET))
                                .mb(px(PEEK_INSET))
                                .flex_1()
                                .min_h(px(0.))
                                .flex()
                                .flex_col()
                                .overflow_hidden()
                                .child(self.pane_surface(self.active, peek.viewport.0, theme, cx))
                                .children(find)
                                .child(corner_mask(PEEK_CONTENT_RADIUS, theme.toolbar, None, true)),
                        )
                        .when_some(status, |d, pill| d.child(render_status_pill(&pill, theme))),
                )
                .into_any_element(),
        )
    }

    fn peek_header(&self, width: f32, theme: BrowserTheme, cx: &mut Context<Self>) -> gpui::Div {
        let tab = &self.tabs[self.active];
        let action = |id: &'static str, icon, label: &'static str| {
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .role(gpui::Role::Button)
                .aria_label(label)
                .px(px(8.))
                .h(px(26.))
                .flex_shrink_0()
                .rounded(px(7.))
                .cursor_pointer()
                .bg(rgb(theme.tab_active))
                .text_color(rgb(theme.accent))
                .flex()
                .items_center()
                .gap(px(5.))
                .hover(move |s| s.bg(rgb(theme.tab_hover)))
                .child(render_icon(icon, 13., theme.accent))
                .when(width >= 420., |b| b.child(label))
        };
        div()
            .w_full()
            .h(px(PEEK_HEADER))
            .px(px(12.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(10.))
            .text_xs()
            .text_color(rgb(theme.text))
            .when(width >= 280., |d| {
                d.child(render_icon(ChromeIcon::Eye, 16., theme.accent))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child("Peek"))
            })
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_color(rgb(theme.muted))
                    .child(tab.session.borrow().url().to_owned()),
            )
            .child(
                action("split-peek", ChromeIcon::Split, "Open in split").on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.split_peek(window, cx)),
                ),
            )
            .child(
                action("keep-peek", ChromeIcon::External, "Keep as tab").on_click(
                    cx.listener(|this, _: &ClickEvent, window, cx| this.keep_peek(window, cx)),
                ),
            )
            .child(
                div()
                    .id("close-peek")
                    .debug_selector(|| "close-peek".into())
                    .size(px(26.))
                    .rounded(px(7.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme.tab_hover)))
                    .role(gpui::Role::Button)
                    .aria_label("Close preview")
                    .flex()
                    .justify_center()
                    .items_center()
                    .child(render_icon(ChromeIcon::TabClose, 14., theme.text))
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.dismiss_peek(window, cx)
                    })),
            )
    }

    pub(super) fn peek_parent(&self) -> Option<u64> {
        self.tab_scope().peek_parent()
    }

    pub(super) fn split_active(&self) -> bool {
        self.tab_scope().split_active()
    }

    pub(super) fn tab_visible(&self, index: usize) -> bool {
        self.tab_scope().tab_visible(index)
    }

    pub(super) fn set_pane_drop(&mut self, id: u64, left: bool, cx: &mut Context<Self>) {
        if self.pane_drop != Some((id, left)) {
            self.pane_drop = Some((id, left));
            self.tab_drop_slot = None;
            cx.notify();
        }
    }

    pub(super) fn split_with(
        &mut self,
        host: u64,
        id: u64,
        left: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.tab_drop_slot = None;
        self.pane_drop = None;
        if host == id
            || self.little.is_some()
            || self.dom_fullscreen
            || self.peek_parent().is_some()
        {
            return;
        }
        let Some(index) = self.tab_index(id).filter(|&i| self.tab_in_scope(i)) else {
            return;
        };
        // 侧栏中的目标标签可以尚未激活，但必须属于当前空间和账号。
        if !self.tab_index(host).is_some_and(|i| self.tab_in_scope(i)) {
            return;
        }
        if !self.workspace.current_mut().split.insert(host, id, left) {
            self.toast("Up to four pages fit in one split view.", cx);
            return;
        }
        self.activate(index, window, cx);
    }

    pub(super) fn end_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace.current_mut().split.panes.clear();
        self.resizing_pane = None;
        self.activate(self.active, window, cx);
    }

    pub(super) fn take_out_pane(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tab_scope().after_detaching_pane(id) else {
            return;
        };
        self.resizing_pane = None;
        self.workspace.current_mut().split.remove(id);
        self.activate(index, window, cx);
    }

    pub(super) fn open_from_page(
        &mut self,
        source: u64,
        action: TabAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tab_index(source).filter(|&i| self.tab_visible(i)) else {
            return;
        };
        if self.peek_parent().is_some() && index != self.active {
            return;
        }
        match action {
            TabAction::Zoom(step) => self.zoom_page(index, step, cx),
            TabAction::CommandBar if self.little.is_some() => self.focus_address_bar(window, cx),
            TabAction::CommandBar if !self.interaction_blocked() => self.command_bar(window, cx),
            // 另开的紧凑窗口只接受地址，提交的内容在原窗口打开。
            TabAction::OpenTab { url, opening }
                if self.little.is_some() && opening.body.is_some() =>
            {
                self.navigate(Navigation::Link(&url, &opening), window, cx);
            }
            TabAction::OpenTab { url, .. } | TabAction::Peek { url, .. }
                if self.little.is_some() =>
            {
                self.open_little(url, window, cx);
            }
            TabAction::OpenTab { url, opening } => {
                let activate = !self.interaction_blocked();
                self.open_tab_from(url, activate, opening, window, cx);
            }
            TabAction::Peek { url, opening } if !self.interaction_blocked() => {
                self.exit_active_fullscreen(window, cx);
                if self.peek_parent().is_some() {
                    self.navigate(Navigation::Link(&url, &opening), window, cx);
                } else {
                    if index != self.active {
                        self.activate(index, window, cx);
                    }
                    let peek = self.fresh_tab(url, Tier::Peek { parent: source });
                    let i = self.push_tab(peek, true, opening, false, window, cx);
                    self.activate(i, window, cx);
                }
            }
            _ => {}
        }
    }

    pub(super) fn dismiss_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(parent) = self.peek_parent() {
            self.remove_tab(self.active, window, cx);
            if let Some(index) = self.tab_index(parent) {
                self.activate(index, window, cx);
            } else {
                self.activate_nearby(0, window, cx);
            }
        }
    }

    fn split_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(parent) = self.peek_parent() else {
            return;
        };
        if self.little.is_some()
            || self.dom_fullscreen
            || !self.tab_index(parent).is_some_and(|i| self.tab_visible(i))
        {
            return;
        }
        // 先确认分屏可接纳当前会话。满员时保留预览、原分屏比例和焦点。
        let id = self.tabs[self.active].id;
        if !self.workspace.current_mut().split.insert(parent, id, false) {
            self.toast("Up to four pages fit in one split view.", cx);
            return;
        }
        self.keep_peek(window, cx);
    }

    pub(super) fn keep_peek(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.peek_parent().is_some() {
            self.tabs[self.active].tier = Tier::Today;
            self.activate(self.active, window, cx);
        }
    }

    pub(super) fn pane_viewports(&self, window: &Window) -> Vec<(usize, (f32, f32))> {
        self.tab_scope().pane_viewports(
            window_size(window),
            self.expected_viewport(window),
            window.scale_factor(),
        )
    }

    pub(super) fn page_corners(&self, index: usize) -> [f32; 4] {
        self.tab_scope().page_corners(index)
    }

    pub(super) fn sidebar_backdrop(
        &self,
        window: &Window,
        theme: BrowserTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let mut layer = div()
            .absolute()
            .left_0()
            .top_0()
            .size_full()
            .opacity(1. - theme.glass.opacity);
        // 激活分栏未必在左边。让各页按自己的实际窗口原点裁剪，分隔条和工具栏不采样。
        for (index, _) in self.pane_viewports(window) {
            let tab = &self.tabs[index];
            let session = tab.session.borrow();
            if !session.is_loading()
                && !session.is_discarded()
                && session.internal_page().is_none()
                && !session.url().starts_with("verve:")
                && tab.layout_ready(window.scale_factor(), cx)
            {
                layer = layer.child(tab.view.read(cx).frosted_backdrop());
            }
        }
        layer
    }

    pub(super) fn render_pages(
        &self,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let mut viewport = div()
            .id("browser-viewport")
            .relative()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .bg(rgb(if self.dom_fullscreen { 0 } else { theme.page }));
        let split = self.split_active();
        for (slot, (index, (width, _))) in self.pane_viewports(window).into_iter().enumerate() {
            if !self.dom_fullscreen && matches!(self.tabs[index].tier, Tier::Peek { .. }) {
                continue;
            }
            if slot > 0 {
                viewport = viewport.child(self.divider(slot - 1, theme, cx));
            }
            let id = self.tabs[index].id;
            let mut pane = div()
                .id(("pane", id))
                .debug_selector(move || format!("pane-{id}"))
                .relative()
                .h_full()
                .min_w(px(0.))
                .overflow_hidden()
                .flex()
                .flex_col()
                .bg(rgb(theme.page))
                .when(split, |p| p.w(px(width)).flex_shrink_0())
                .when(!split, |p| p.flex_1());
            pane = self.pane_interactions(pane, id, cx);
            pane = pane.child(if self.tabs[index].settings.is_some() {
                self.render_settings(index, width, theme, cx)
            } else {
                self.pane_surface(index, width, theme, cx)
            });
            pane = pane.children(self.render_find(index, width, theme, cx));
            if split && self.tab_scope().base_id() == Some(id) {
                pane = pane.child(
                    div()
                        .debug_selector(move || format!("pane-active-{id}"))
                        .absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .h(px(2.))
                        .bg(rgb(theme.accent)),
                );
            }
            viewport = viewport.child(self.page_drop_targets(pane, id, theme, window, cx));
        }
        if !self.dom_fullscreen
            && self.peek_parent().is_none()
            && let Some(tab) = self.tabs.get(self.active)
            && tab.settings.is_none()
        {
            let status = {
                let session = tab.session.borrow();
                StatusPill::from_state(&tab.rendered_hover_url, session.url(), session.load_stage())
            };
            if let Some(pill) = status {
                viewport = viewport.child(render_status_pill(&pill, theme));
            }
        }
        viewport
    }

    fn page_drop_targets(
        &self,
        mut pane: gpui::Stateful<gpui::Div>,
        id: u64,
        theme: BrowserTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        if !self.page_drop_enabled() {
            return pane;
        }
        let dragging = cx.has_active_drag();
        let preview = self.pane_drop.filter(|(host, _)| {
            *host == id && dragging && self.panel_at(window.mouse_position(), window).is_none()
        });
        // 放在页面子控件之后。左右两半独立接收松手，避免沿用上一帧的方向。
        for left in [true, false] {
            pane = pane.child(
                div()
                    .absolute()
                    .top_0()
                    .h_full()
                    .w(gpui::relative(0.5))
                    .when(left, |d| d.left_0())
                    .when(!left, |d| d.right_0())
                    .when(dragging, |d| d.occlude())
                    .when(preview == Some((id, left)), |d| {
                        d.child(Self::page_drop_preview(id, theme))
                    })
                    .on_drop(cx.listener(move |this, source: &DraggedTab, window, cx| {
                        this.drop_on_page(id, source.id, left, window, cx);
                    })),
            );
        }
        pane
    }

    fn pane_interactions(
        &self,
        pane: gpui::Stateful<gpui::Div>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let pane = pane.capture_any_mouse_down(cx.listener(
            move |this, _: &MouseDownEvent, window, cx| {
                if !this.interaction_blocked()
                    && this.peek_parent().is_none()
                    && let Some(idx) = this.tab_index(id)
                {
                    if idx != this.active {
                        this.select_tab(idx, window, cx);
                    } else if this.tabs[idx].settings.is_some() {
                        this.focus_active_page(window, cx);
                    }
                }
            },
        ));
        pane.on_drag_move(cx.listener(
            move |this, event: &DragMoveEvent<DraggedTab>, window, cx| {
                let pos = event.event.position;
                if this.panel_at(pos, window).is_some() {
                    return;
                }
                if !event.bounds.contains(&pos) {
                    // 拖过分隔条或工具栏时清理旧落点，不能覆盖相邻窗格刚写入的落点。
                    if this.pane_drop.is_some_and(|(host, _)| host == id) {
                        this.set_tab_drop_slot(None, cx);
                    }
                    return;
                }
                if this.page_drop_enabled()
                    && this.tab_scope().can_drop_on_page(id, event.drag(cx).id)
                {
                    this.set_pane_drop(id, pos.x < event.bounds.center().x, cx);
                } else {
                    this.set_tab_drop_slot(None, cx);
                }
            },
        ))
    }

    fn panel_at(&self, pos: gpui::Point<gpui::Pixels>, window: &Window) -> Option<Dock> {
        // 标签行和网页可使用同一个 host ID。GPUI 给所有监听器发送移动事件，
        // 不能让窗格的移出事件清掉面板刚写入的落点。分隔条不属于面板。
        let size = window.viewport_size();
        let layout = self.window_layout(window);
        if pos.x < px(0.)
            || pos.y < px(0.)
            || pos.x >= size.width
            || pos.y >= size.height - px(layout.tools_height)
        {
            return None;
        }
        if self.over_floating_sidebar(pos, window) || layout.sidebar.is_some_and(|w| pos.x < px(w))
        {
            return Some(Dock::Left);
        }
        let top = px(TOP_FRAME_HEIGHT);
        if pos.y < top {
            return None;
        }
        if layout
            .right_sidebar
            .is_some_and(|w| pos.x >= size.width - px(w))
        {
            return Some(Dock::Right);
        }
        (pos.y < top + px(layout.top_extra)
            && pos.x >= px(layout.sidebar.map_or(0., |w| w + FRAME_PAD))
            && pos.x < size.width - px(layout.right_sidebar.map_or(0., |w| w + FRAME_PAD)))
        .then_some(Dock::Top)
    }

    fn page_drop_enabled(&self) -> bool {
        self.little.is_none()
            && !self.dom_fullscreen
            && self.peek_parent().is_none()
            && !self.interaction_blocked()
    }

    fn drop_on_page(
        &mut self,
        host: u64,
        source: u64,
        left: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_tab_drop_slot(None, cx);
        if !self.page_drop_enabled()
            || self.panel_at(window.mouse_position(), window).is_some()
            || !self.tab_scope().can_drop_on_page(host, source)
        {
            return;
        }
        let width = self.expected_viewport(window).0;
        if let Some(index) = self.tab_index(source)
            && self
                .workspace
                .current_mut()
                .split
                .insert_at_page(host, source, left, width)
        {
            self.activate(index, window, cx);
        }
    }

    fn page_drop_preview(id: u64, theme: BrowserTheme) -> gpui::Div {
        div()
            .debug_selector(move || format!("pane-drop-{id}"))
            .absolute()
            .top(px(5.))
            .bottom(px(5.))
            .left(px(5.))
            .right(px(5.))
            .rounded(px(12.))
            .bg(rgba((theme.accent << 8) | 0x22))
            .border_1()
            .border_color(rgba((theme.accent << 8) | 0xaa))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .size(px(40.))
                    .rounded(px(12.))
                    .shadow_sm()
                    .bg(rgba((theme.tab_active << 8) | 0xee))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(render_icon(ChromeIcon::Split, 22., theme.accent)),
            )
    }

    fn divider(
        &self,
        at: usize,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        div()
            .id(("divider", at))
            .debug_selector(move || format!("divider-{at}"))
            .w(px(Split::GAP))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(theme.chrome))
            .cursor(CursorStyle::ResizeLeftRight)
            .flex()
            .items_center()
            .justify_center()
            .hover(|s| s.bg(rgb(theme.tab_hover)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, window, cx| {
                    this.begin_split_resize(at, e, window, cx);
                    cx.stop_propagation();
                }),
            )
            .child(
                div()
                    .w(px(2.))
                    .h(px(34.))
                    .rounded_full()
                    .bg(rgb(theme.muted)),
            )
    }
}
