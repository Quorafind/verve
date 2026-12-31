//! 按需借用页面会话。模型筛选及排序时无需读取 GPUI 视图。

use super::{Action, BrowserWindow, Mode};
use crate::app::BrowserTab;
use crate::shell::commands::{CommandTab, TabDetails};
use crate::shell::palette::Row;

impl CommandTab for BrowserTab {
    fn with_details(&self, visit: impl FnOnce(TabDetails<'_>)) {
        let session = self.session.borrow();
        visit(TabDetails {
            pin: self.pin.as_deref(),
            title: session.title(),
            url: session.url(),
            frozen: session
                .can_toggle_background_freeze()
                .then(|| session.is_frozen()),
        });
    }
}

impl BrowserWindow {
    pub(in crate::app) fn results(&self, mode: Mode, input: &str) -> (Vec<Row>, Vec<Action>) {
        if mode.is_downloads() {
            return crate::shell::downloads::results(
                &self.downloads.list,
                &self.workspace.downloads,
                mode,
                input,
            );
        }
        self.tab_scope().results(mode, input)
    }
}
