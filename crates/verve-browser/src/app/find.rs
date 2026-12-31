//! 页内查找栏的绘制和焦点。文字编辑、查找与计数由共享模型完成。

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, KeyDownEvent, MouseDownEvent, ScrollEvent,
    Window, div, px, rgb, rgba,
};

use super::BrowserWindow;
use crate::shell::commands::Action;
use crate::shell::find::{FindAction, FindBar, PLACEHOLDER, UNAVAILABLE};
use crate::shell::icons::ChromeIcon;
use crate::shell::keys::KeyInput;
use crate::shell::line::{LineEditor, LineUpdate};
use crate::ui::chrome::nav_button;
use crate::ui::line_input::{self, LineHost, LineStyle};
use crate::ui::theme::BrowserTheme;

const WIDTH: f32 = 372.;
const INSET: f32 = 10.;

pub(super) struct Find {
    bar: FindBar,
    focus: FocusHandle,
}

/// 查找栏中正在编辑的一行。
#[derive(Clone, Copy)]
pub(super) struct Query;

impl LineHost<Query> for BrowserWindow {
    fn line(&self, _: Query) -> &LineEditor {
        self.find.bar.line()
    }

    fn edit_line(&mut self, _: Query) -> &mut LineEditor {
        self.find.bar.edit()
    }

    fn line_updated(&mut self, _: Query, _: LineUpdate, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active) {
            self.find.bar.edited(&mut tab.session.borrow_mut());
        }
        cx.notify();
    }
}

impl Find {
    pub(super) fn new(cx: &App) -> Self {
        Self {
            bar: FindBar::default(),
            focus: cx.focus_handle(),
        }
    }
}

impl BrowserWindow {
    /// 打开查找栏并选中上次的内容，已打开时只移动焦点。
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opened = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| self.find.bar.open(&mut tab.session.borrow_mut()));
        if !opened {
            self.toast(UNAVAILABLE, cx);
            return;
        }
        window.focus(&self.find.focus, cx);
        line_input::notify(LineUpdate::Changed, &self.find.focus, window);
        cx.notify();
    }

    pub(super) fn find_next(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.find.bar.is_open() && self.find.bar.query().is_empty() {
            self.open_find(window, cx);
            return;
        }
        let action = if forward {
            FindAction::Next
        } else {
            FindAction::Previous
        };
        self.perform_find(action, window, cx);
    }

    fn perform_find(&mut self, action: FindAction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        self.find.bar.perform(action, &mut tab.session.borrow_mut());
        if action == FindAction::Close {
            self.focus_active_page(window, cx);
        }
        cx.notify();
    }

    /// 切换标签或导航后关闭查找栏。
    pub(super) fn pump_find(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let current = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| self.find.bar.is_open_on(&tab.session.borrow()));
        if !self.find.bar.is_open() || current {
            return false;
        }
        let old = self.find.bar.tab().and_then(|id| self.tab_index(id));
        let mut session = old.map(|index| self.tabs[index].session.borrow_mut());
        self.find.bar.close(session.as_deref_mut());
        drop(session);
        if self.find.focus.is_focused(window) {
            self.focus_active_page(window, cx);
        }
        true
    }

    /// 输入框有焦点时，在网页和全局快捷键之前处理编辑键。
    pub(super) fn capture_find_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.find.bar.is_open() || !self.find.focus.is_focused(window) {
            return false;
        }
        // 拼写期间的按键属于输入法。
        if self.find.bar.line().is_composing() {
            return true;
        }
        let key = KeyInput::from(event);
        if let Some(action) = key.find_field_shortcut() {
            self.perform_find(action, window, cx);
            cx.stop_propagation();
            return true;
        }
        let desk = self.little.is_none() && self.tab_scope().desk_shortcut(key).is_some();
        if desk || key.global_shortcut().is_some() || key.window_shortcut(false).is_some() {
            return false;
        }
        // 普通字符留给平台的文字输入。
        let update = self.find.bar.edit().key(key, cx);
        if update != LineUpdate::Propagate {
            line_input::notify(update, &self.find.focus, window);
            self.line_updated(Query, update, window, cx);
            cx.stop_propagation();
        }
        true
    }

    /// 悬浮在网页右上角，不改变网页的尺寸。
    pub(super) fn render_find(
        &self,
        index: usize,
        width: f32,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let tab = self.tabs.get(index).filter(|_| index == self.active)?;
        let session = tab.session.borrow();
        let bar = &self.find.bar;
        if !bar.is_open_on(&session) {
            return None;
        }
        let any = session.found().is_some_and(|found| found.total > 0);
        let count = bar.count(&session);
        let ink = if bar.is_missing(&session) {
            theme.accent
        } else {
            theme.muted
        };
        let mut card = self.find_input_card(width, theme, cx);
        if !count.is_empty() {
            card = card.child(
                div()
                    .id("find-count")
                    .flex_shrink_0()
                    .px(px(4.))
                    .text_size(px(12.))
                    .text_color(rgb(ink))
                    .child(count),
            );
        }
        let card = card
            .child(Self::match_case_button(bar.match_case(), theme, cx))
            .child(nav_button(
                "find-previous",
                ChromeIcon::ChevronUp,
                any,
                theme,
                |this: &mut Self, _, window, cx| {
                    this.run_action(Action::FindNext(false), "", window, cx);
                },
                cx,
            ))
            .child(nav_button(
                "find-next",
                ChromeIcon::ChevronDown,
                any,
                theme,
                |this: &mut Self, _, window, cx| {
                    this.run_action(Action::FindNext(true), "", window, cx);
                },
                cx,
            ))
            .child(nav_button(
                "find-close",
                ChromeIcon::Stop,
                true,
                theme,
                |this: &mut Self, _, window, cx| {
                    this.perform_find(FindAction::Close, window, cx);
                },
                cx,
            ));
        Some(card.into_any_element())
    }

    fn find_input_card(
        &self,
        width: f32,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let style = LineStyle {
            size: 13.,
            height: 18.,
            text: theme.text,
            muted: theme.muted,
            accent: theme.accent,
            placeholder: PLACEHOLDER.into(),
        };
        div()
            .id("find-bar")
            .debug_selector(|| "find-bar".into())
            .role(gpui::Role::Search)
            .aria_label(PLACEHOLDER)
            .absolute()
            .top(px(INSET))
            .right(px(INSET))
            .w(px(WIDTH.min(width - 2. * INSET).max(1.)))
            .h(px(42.))
            .pl(px(14.))
            .pr(px(6.))
            .gap(px(2.))
            .flex()
            .flex_row()
            .items_center()
            .text_size(px(13.))
            .text_color(rgb(theme.text))
            .bg(rgb(theme.toolbar))
            .border_1()
            .border_color(rgb(theme.border))
            .rounded(px(12.))
            .shadow_md()
            .occlude()
            .track_focus(&self.find.focus)
            .on_scroll(|_: &ScrollEvent, _, cx| cx.stop_propagation())
            // 先取得焦点，同一次点击就能放好光标。
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                window.focus(&this.find.focus, cx);
            }))
            .child(line_input::render(
                "find-input",
                Query,
                &self.find.focus,
                style,
                cx,
            ))
    }

    fn match_case_button(
        case: bool,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id("find-case")
            .debug_selector(|| "find-case".into())
            .role(gpui::Role::Button)
            .aria_label(FindAction::MatchCase.label())
            .aria_selected(case)
            .size(px(28.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(7.))
            .text_size(px(12.))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(rgb(if case { theme.accent } else { theme.muted }))
            .when(case, |d| d.bg(rgba((theme.accent << 8) | 0x21)))
            .cursor_pointer()
            .hover(|d| d.bg(rgb(theme.tab_hover)))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.perform_find(FindAction::MatchCase, window, cx);
            }))
            .child("Aa")
    }
}

#[cfg(test)]
mod tests;
