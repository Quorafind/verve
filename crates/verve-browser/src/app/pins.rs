//! 固定网址与用户命名独立于网页标题和前进后退历史。

use gpui::{Context, Window};

use super::{BrowserTab, BrowserWindow};
use crate::page_guest::TabSession;
use crate::shell::desk::{self, DeskTab, Entry};
use crate::shell::tabs::TabInfo;
use crate::workspace::Workspace;

#[cfg(test)]
use crate::url_bar::START_URL;
#[cfg(test)]
use crate::workspace::Tier;
#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
mod tests;

impl BrowserTab {
    pub(super) fn display_title<'a>(
        &'a self,
        session: &'a TabSession,
        workspace: &'a Workspace,
    ) -> &'a str {
        Entry::new(self.meta(), self.pin.as_ref(), session).display_title(workspace)
    }
}

impl BrowserWindow {
    pub(super) fn pin_name(&self, id: u64) -> String {
        let Some(i) = self.tab_scope().pinned_index(id) else {
            return String::new();
        };
        self.tabs[i].with_entry(|entry| entry.pin_name(&self.workspace))
    }

    pub(super) fn set_pin_name(&mut self, id: u64, name: Option<String>, cx: &mut Context<Self>) {
        if let Some(i) = self.tab_scope().pinned_index(id)
            && desk::set_pin_name(&mut self.tabs[i].pin, name)
        {
            self.persist_workspace();
            cx.notify();
        }
    }

    pub(super) fn replace_pin(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(i) = self.tab_scope().pinned_index(id) else {
            return;
        };
        let tab = &mut self.tabs[i];
        let result = desk::replace_pin(&mut tab.pin, tab.session.borrow().url());
        match result {
            Ok(true) => {
                self.persist_workspace();
                self.toast("Pinned URL updated", cx);
            }
            Ok(false) => {}
            Err(message) => self.toast(message, cx),
        }
    }

    pub(super) fn return_to_pin(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(i) = self.tab_scope().pinned_index(id) else {
            return;
        };
        self.select_tab(i, window, cx);
        // 选中标签可能关闭 Peek 并改变索引。不要对其他标签应用旧菜单的动作。
        let Some(tab) = self.tabs.get(self.active).filter(|tab| tab.id == id) else {
            return;
        };
        let Some(pin) = tab.pin.clone() else { return };
        if tab.session.borrow().url() != pin.url {
            self.navigate_active(&pin.url, window, cx);
        }
    }
}
