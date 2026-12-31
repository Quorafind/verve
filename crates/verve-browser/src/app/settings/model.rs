//! 从当前标签收集只读数据，页面布局和焦点仍由 GPUI 管理。

use super::{BrowserWindow, Section};
use crate::shell::default_browser::DefaultBrowser;
use crate::shell::preferences::Preferences;

pub(super) use crate::shell::preferences::{Control, ControlKind, Row};

impl BrowserWindow {
    pub(super) fn preferences(&self, index: usize) -> Preferences<'_> {
        let page = self.tabs[index].settings.as_deref().expect("settings page");
        Preferences {
            workspace: &self.workspace,
            writable: self.workspace_file.is_some(),
            locations: self.locations.as_ref(),
            rules: self.protections.get(&self.active_profile()),
            extensions: self.cookies.extensions().summaries(),
            counts: self.cookies.protection().counts(),
            site: page.site.as_deref(),
            exceptions_page: page.exceptions_page,
            confirm: page.confirm,
            default_browser: DefaultBrowser::known(),
        }
    }

    pub(super) fn settings_rows(&self, index: usize, section: Section) -> Vec<Row> {
        self.preferences(index).rows(section)
    }
}
