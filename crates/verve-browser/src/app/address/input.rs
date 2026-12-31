//! 原生地址栏输入与共享 GPUI 单行编辑器共用同一份选区和草稿。

use super::BrowserWindow;
use crate::shell::line::{LineEditor, LineUpdate};
use crate::ui::address_bar::Address;
use crate::ui::line_input::LineHost;
use gpui::{Context, Window};

impl LineHost<Address> for BrowserWindow {
    fn line(&self, _: Address) -> &LineEditor {
        self.url_editor.line()
    }

    fn edit_line(&mut self, _: Address) -> &mut LineEditor {
        self.url_editor.edit()
    }

    fn line_completion(&self, _: Address) -> &str {
        self.url_editor.completion()
    }

    fn line_typed(&mut self, _: Address) {
        self.url_editor.complete_typed_text();
    }

    fn accepts_paste(&self, _: Address) -> bool {
        self.url_editor.is_editing()
            && !self.interaction_blocked()
            && !self.url_editor.line().is_composing()
    }

    fn line_updated(&mut self, _: Address, _: LineUpdate, _: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
    }
}
