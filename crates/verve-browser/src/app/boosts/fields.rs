//! 按当前分区装配原生编辑控件与页面选取层。
use super::code::CodeEditor;
use super::{BrowserWindow, Section, picker};
use gpui::{AppContext as _, Context};

impl BrowserWindow {
    pub(super) fn boost_section(&mut self, previous: Section, cx: &mut Context<Self>) {
        let Some(edit) = self.boost_panel.edit.as_mut() else {
            return;
        };
        let section = edit.model.section();
        let pick = match section {
            Section::Picker(pick) => Some(pick),
            _ => None,
        };
        if pick.is_some() || matches!(previous, Section::Picker(_)) {
            let layer = pick.map(|pick| picker::overlay(cx.weak_entity(), pick));
            edit.view.update(cx, |view, cx| {
                view.set_picker_overlay(layer);
                cx.notify();
            });
        }
        let focus = self.boost_panel.focus.clone();
        let dark = self.dark;
        edit.code = edit
            .model
            .text()
            .map(|(text, single)| cx.new(|_| CodeEditor::new(focus, &text, single, dark)));
    }
}
