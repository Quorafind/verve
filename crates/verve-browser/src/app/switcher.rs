//! 最近标签切换器不移动键盘焦点。放开修饰键后，只唤醒确认选中的标签。
use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, KeyDownEvent, ModifiersChangedEvent, Role,
    Subscription, Window, div, px, relative, rgb, rgba,
};

use super::BrowserWindow;
use crate::shell::keys::KeyInput;
use crate::shell::switcher::{Recency, TabCycle};
use crate::ui::icons::{ChromeIcon as Icon, render_icon};
use crate::ui::palette::modal_shield;
use crate::ui::theme::BrowserTheme;
use crate::workspace::Tier;

#[derive(Default)]
pub(super) struct Switcher {
    recent: Recency,
    preview: Option<TabCycle>,
    activation: Option<Subscription>,
}

impl Switcher {
    pub(super) fn is_open(&self) -> bool {
        self.preview.is_some()
    }

    pub(super) fn activated(&mut self, id: u64) {
        self.preview = None;
        self.recent.activated(id);
    }

    pub(super) fn closed(&mut self, id: u64) {
        self.preview = None;
        self.recent.closed(id);
    }
}

impl BrowserWindow {
    fn can_switch(&self, window: &Window, cx: &Context<Self>) -> bool {
        if !self.workspace.experiments.tab_switcher {
            return false;
        }
        #[cfg(feature = "devtools")]
        if self.devtools.focus.is_focused(window) {
            return false;
        }
        #[cfg(not(feature = "devtools"))]
        let _ = window;
        self.little.is_none()
            && !self.dom_fullscreen
            && !self.basic_interaction_blocked()
            && self.peek_parent().is_none()
            && !cx.has_active_drag()
    }

    fn cancel_switcher(&mut self, cx: &mut Context<Self>) {
        if self.switcher.preview.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn capture_switcher_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.workspace.experiments.tab_switcher && self.switcher.preview.is_none() {
            return false;
        }
        let key = KeyInput::from(event);
        if key.key != "tab" || !key.accel() || key.alt {
            if self.switcher.preview.is_none() {
                return false;
            }
            // 高亮页还没有激活。其余按键仅取消预览，不能把 Ctrl+W 等操作传给原页。
            self.cancel_switcher(cx);
        } else if !self.can_switch(window, cx) {
            self.cancel_switcher(cx);
            return false;
        } else {
            if self.switcher.preview.is_none() {
                self.switcher.preview = self.switcher.recent.begin(&self.tab_scope());
                self.switcher.activation.get_or_insert_with(|| {
                    cx.observe_window_activation(window, |this, window, cx| {
                        if !window.is_window_active() {
                            this.cancel_switcher(cx);
                        }
                    })
                });
            }
            if let Some(cycle) = &mut self.switcher.preview {
                cycle.step(key.shift);
                cx.notify();
            }
        }
        cx.stop_propagation();
        true
    }

    pub(super) fn switcher_modifiers(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.modifiers.control || event.modifiers.platform {
            return;
        }
        if let Some(cycle) = self.switcher.preview.take() {
            if self.can_switch(window, cx)
                && let Some(i) = cycle.resolve(&self.tab_scope())
            {
                self.select_tab(i, window, cx);
            }
            cx.notify();
        }
    }

    pub(super) fn render_switcher(
        &mut self,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let cycle = self.switcher.preview.as_ref()?;
        if !self.can_switch(window, cx) || cycle.resolve(&self.tab_scope()).is_none() {
            self.switcher.preview = None;
            return None;
        }
        let total = cycle.ids().len();
        let selected = cycle.selected();
        let count = (((f32::from(window.viewport_size().height) - 84.) / 42.).clamp(1., 6.)
            as usize)
            .min(total);
        let start = selected.saturating_sub(count / 2).min(total - count);
        let mut panel = div()
            .id("recent-tabs")
            .debug_selector(|| "recent-tabs".into())
            .role(Role::Dialog)
            .aria_label("Recent tabs")
            .occlude()
            .w(px(416.))
            .max_w(relative(0.91))
            .p(px(8.))
            .rounded(px(16.))
            .bg(rgb(theme.toolbar))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_2xl()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(10.))
                    .h(px(32.))
                    .text_xs()
                    .text_color(rgb(theme.muted))
                    .child("Recent tabs")
                    .child(format!("{} / {total}", selected + 1)),
            );
        for at in start..start + count {
            panel = panel.child(self.switcher_row(cycle.ids()[at], at == selected, theme, cx)?);
        }
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(modal_shield())
                .child(
                    div()
                        .id("recent-scrim")
                        .absolute()
                        .size_full()
                        .occlude()
                        .bg(rgba(0x0a0b_2038))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.cancel_switcher(cx);
                            cx.stop_propagation();
                        })),
                )
                .child(panel)
                .into_any_element(),
        )
    }

    fn switcher_row(
        &self,
        id: u64,
        active: bool,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let index = self.tab_index(id)?;
        let tab = &self.tabs[index];
        let session = tab.session.borrow();
        let icon = if let Some(page) = &tab.settings {
            page.icon()
        } else {
            match tab.tier {
                Tier::Favorite(_) => Icon::Star,
                Tier::Pinned(_) => Icon::Pin,
                _ => Icon::Globe,
            }
        };
        let title = tab.display_title(&session, &self.workspace);
        let title = title[..title.floor_char_boundary(512)].to_owned();
        Some(
            div()
                .id(("recent-tab", id))
                .role(Role::Button)
                .aria_label(title.clone())
                .aria_selected(active)
                .h(px(40.))
                .px(px(10.))
                .rounded(px(10.))
                .flex()
                .items_center()
                .gap(px(10.))
                .text_size(px(13.))
                .cursor_pointer()
                .when(active, |s| {
                    s.bg(rgb(theme.address)).font_weight(FontWeight::SEMIBOLD)
                })
                .when(!active, |s| s.hover(|s| s.bg(rgb(theme.tab_hover))))
                .child(render_icon(
                    icon,
                    16.,
                    if active { theme.accent } else { theme.muted },
                ))
                .child(div().flex_1().min_w(px(0.)).truncate().child(title))
                .when(active, |s| {
                    s.child(render_icon(Icon::ArrowRight, 15., theme.accent))
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    if let Some(cycle) = this.switcher.preview.take()
                        && cycle.resolve(&this.tab_scope()).is_some()
                        && this.can_switch(window, cx)
                        && let Some(i) = this.tab_index(id)
                    {
                        this.select_tab(i, window, cx);
                    }
                    cx.notify();
                    cx.stop_propagation();
                }))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use crate::app::tests::open_test_browser;
    use gpui::{Modifiers, TestAppContext};

    #[gpui::test]
    fn preview_blocks_other_actions_and_cancels_pending_sidebar(cx: &mut TestAppContext) {
        let (view, cx) = open_test_browser(vec!["about:blank".into(); 2], cx);
        view.update_in(cx, |b, w, cx| {
            b.workspace.experiments.tab_switcher = true;
            b.workspace.experiments.hover_sidebar = true;
            if b.sidebar_open {
                b.toggle_sidebar(w, cx);
            }
            assert!(b.can_reveal_sidebar());
            b.hover_sidebar(&true, w, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-tab");
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(200));
        cx.run_until_parked();
        view.read_with(cx, |b, _| {
            assert!(b.switcher.is_open() && b.interaction_blocked());
            assert!(!b.can_reveal_sidebar() && !b.sidebar_hover.visible);
        });
        cx.simulate_keystrokes("ctrl-w");
        cx.simulate_modifiers_change(Modifiers::default());
        view.read_with(cx, |b, _| {
            assert_eq!(b.tabs.len(), 2);
            assert_eq!(b.active, 0);
            assert!(!b.switcher.is_open() && !b.interaction_blocked());
            assert!(b.can_reveal_sidebar());
        });
    }

    #[gpui::test]
    fn closing_candidate_does_not_select_replacement_index(cx: &mut TestAppContext) {
        let (view, cx) = open_test_browser(vec!["about:blank".into(); 3], cx);
        view.update_in(cx, |b, w, cx| {
            b.workspace.experiments.tab_switcher = true;
            b.select_tab(1, w, cx);
            b.select_tab(0, w, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-tab");
        view.update_in(cx, |b, w, cx| {
            assert!(b.switcher.preview.is_some());
            b.close_tab(1, w, cx);
        });
        cx.simulate_modifiers_change(Modifiers::default());
        view.read_with(cx, |b, _| {
            assert_eq!(b.active, 0);
            assert_eq!(b.tabs.len(), 2);
            assert!(b.switcher.preview.is_none());
        });
    }

    #[gpui::test]
    fn release_commits_once_and_escape_cancels(cx: &mut TestAppContext) {
        let (view, cx) = open_test_browser(vec!["about:blank".into(); 3], cx);
        view.update_in(cx, |b, w, cx| {
            b.workspace.experiments.tab_switcher = true;
            b.select_tab(2, w, cx);
            b.select_tab(0, w, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-tab");
        view.read_with(cx, |b, _| {
            assert_eq!(b.active, 0);
            assert_eq!(
                b.switcher.preview.as_ref().unwrap().resolve(&b.tab_scope()),
                Some(2)
            );
        });
        cx.simulate_keystrokes("ctrl-tab ctrl-shift-tab");
        cx.simulate_modifiers_change(Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |b, _| assert_eq!(b.active, 2));
        cx.simulate_keystrokes("ctrl-tab escape");
        cx.simulate_modifiers_change(Modifiers::default());
        view.read_with(cx, |b, _| {
            assert_eq!(b.active, 2);
            assert!(b.switcher.preview.is_none());
        });
        view.update_in(cx, |b, _, _| b.workspace.experiments.tab_switcher = false);
        cx.simulate_keystrokes("ctrl-tab");
        view.read_with(cx, |b, _| assert_eq!(b.active, 0));
    }
}
