//! 分屏与 Peek 复用同一批原生 DomView，只改变可见性、实际视口及键盘焦点。

use std::time::Instant;

use super::BrowserWindow;
use crate::page_guest::TabAction;
pub(super) use crate::shell::panes::Swipe;
use crate::shell::panes::{
    PANE_HEADER, PEEK_CONTENT_RADIUS, PEEK_HEADER, PEEK_INSET, PEEK_RADIUS, PeekLayout,
};
use crate::ui::chrome::{DraggedTab, render_hover_pill};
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
        let peek = PeekLayout::new(window_size(window));
        let (w, h) = peek.card;
        let header = self.peek_header(w, theme, cx);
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
                                .child(corner_mask(PEEK_CONTENT_RADIUS, theme.toolbar, None, true)),
                        )
                        .when(!tab.rendered_hover_url.is_empty(), |d| {
                            d.child(render_hover_pill(&tab.rendered_hover_url, theme))
                        }),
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

    fn take_out_pane(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let panes = &self.workspace.current().split.panes;
        let Some(other) = panes.iter().find(|p| p.id != id).map(|p| p.id) else {
            return;
        };
        self.workspace.current_mut().split.remove(id);
        let index = if self.tabs[self.active].id == id {
            self.tab_index(other).unwrap_or(self.active)
        } else {
            self.active
        };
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
            TabAction::CommandBar if self.little.is_some() => self.focus_address_bar(window, cx),
            TabAction::CommandBar if !self.interaction_blocked() => self.command_bar(window, cx),
            TabAction::OpenTab { url, .. } | TabAction::Peek { url } if self.little.is_some() => {
                self.open_little(url, window, cx);
            }
            TabAction::OpenTab {
                url,
                user_activated,
            } => {
                self.open_tab_with_activation(
                    url,
                    !self.interaction_blocked(),
                    user_activated,
                    window,
                    cx,
                );
            }
            TabAction::Peek { url } if !self.interaction_blocked() => {
                if self.peek_parent().is_some() {
                    self.navigate_active(&url, window, cx);
                } else {
                    self.exit_active_fullscreen(window, cx);
                    if index != self.active {
                        self.activate(index, window, cx);
                    }
                    let peek = self.fresh_tab(url, Tier::Peek { parent: source });
                    let i = self.push_tab(peek, true, true, false, window, cx);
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
            if split {
                pane = pane.child(self.pane_header(index, theme, cx));
            }
            pane = pane.child(if self.tabs[index].settings.is_some() {
                self.render_settings(index, width, theme, cx)
            } else {
                self.pane_surface(index, width, theme, cx)
            });
            if let Some((host, left)) = self.pane_drop
                && host == id
                && cx.has_active_drag()
            {
                pane = pane.child(
                    div()
                        .absolute()
                        .top(px(0.))
                        .h_full()
                        .w(gpui::relative(0.5))
                        .when(left, |d| d.left(px(0.)))
                        .when(!left, |d| d.right(px(0.)))
                        .bg(rgba((theme.accent << 8) | 0x24))
                        .border_2()
                        .border_color(rgb(theme.accent))
                        .rounded(px(12.)),
                );
            }
            viewport = viewport.child(pane);
        }
        if !self.dom_fullscreen
            && let Some(tab) = self.tabs.get(self.active)
            && !tab.rendered_hover_url.is_empty()
            && self.peek_parent().is_none()
        {
            viewport = viewport.child(render_hover_pill(&tab.rendered_hover_url, theme));
        }
        viewport
    }

    fn pane_interactions(
        &self,
        pane: gpui::Stateful<gpui::Div>,
        id: u64,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let mut pane = pane.capture_any_mouse_down(cx.listener(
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
        if !self.dom_fullscreen && self.little.is_none() {
            pane = pane
                .on_drag_move(
                    cx.listener(move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                        if !event.bounds.contains(&event.event.position)
                            || (this.sidebar_hover.visible
                                && event.event.position.x < px(this.sidebar_width))
                        {
                            return;
                        }
                        let left = event.event.position.x < event.bounds.center().x;
                        this.set_pane_drop(id, left, cx);
                    }),
                )
                .on_drop(cx.listener(move |this, dragged: &DraggedTab, window, cx| {
                    let left = this.pane_drop == Some((id, true));
                    this.split_with(id, dragged.id, left, window, cx);
                }));
        }
        pane
    }

    fn pane_header(&self, i: usize, theme: BrowserTheme, cx: &mut Context<Self>) -> gpui::Div {
        let tab = &self.tabs[i];
        let id = tab.id;
        let selected = self.tab_scope().base_id() == Some(id);
        div()
            .w_full()
            .h(px(PANE_HEADER))
            .flex_shrink_0()
            .px(px(9.))
            .bg(rgb(if selected {
                theme.tab_active
            } else {
                theme.chrome
            }))
            .border_b_1()
            .border_color(rgb(if selected { theme.accent } else { theme.border }))
            .flex()
            .items_center()
            .gap(px(8.))
            .text_xs()
            .text_color(rgb(theme.text))
            .child(render_icon(
                tab.settings
                    .as_ref()
                    .map_or(ChromeIcon::Globe, |page| page.icon()),
                13.,
                if selected { theme.accent } else { theme.muted },
            ))
            .child(
                div().flex_1().min_w(px(0.)).truncate().child(
                    tab.display_title(&tab.session.borrow(), &self.workspace)
                        .to_owned(),
                ),
            )
            .child(
                div()
                    .id(("detach", id))
                    .role(gpui::Role::Button)
                    .aria_label("Remove from split")
                    .size(px(21.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme.tab_hover)))
                    .child(render_icon(ChromeIcon::ClosePane, 14., theme.muted))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.take_out_pane(id, window, cx)
                    })),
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
