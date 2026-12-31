//! GPUI 地址栏的焦点、候选和按键。草稿与补全行为由共享编辑器处理。

mod input;

use super::BrowserWindow;
use crate::address_bar::AddressKeyOutcome;
use crate::ui::keys::handle_key;
use crate::url_bar::START_URL;
use gpui::{Context, KeyDownEvent, Window};

impl BrowserWindow {
    pub(super) fn active_address(&self) -> String {
        self.tabs
            .get(self.active)
            .map(|tab| tab.session.borrow().url().to_owned())
            .unwrap_or_else(|| START_URL.to_owned())
    }

    pub(super) fn focus_address_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal_address = true;
        if self.dom_fullscreen {
            self.exit_active_fullscreen(window, cx);
        }
        let candidates = self.tab_scope().address_candidates(self.timeline.as_ref());
        self.url_editor
            .focus_address(&self.active_address(), candidates);
        window.focus(&self.address_focus, cx);
        cx.notify();
    }

    pub(super) fn on_address_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match handle_key(&mut self.url_editor, event, cx) {
            AddressKeyOutcome::Handled => {
                window.notify_text_input_changed(&self.address_focus);
                cx.stop_propagation();
                cx.notify();
            }
            AddressKeyOutcome::Submit(text) => {
                cx.stop_propagation();
                self.navigate_active(&text, window, cx);
            }
            AddressKeyOutcome::Cancel => {
                cx.stop_propagation();
                self.url_editor.reset_to(&self.active_address());
                self.focus_active_page(window, cx);
                cx.notify();
            }
            AddressKeyOutcome::Propagate => {}
        }
    }
}
