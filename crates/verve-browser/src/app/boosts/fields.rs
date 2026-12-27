//! 按当前分区装配原生编辑控件与页面选取层。
use super::{BrowserWindow, CodeEditor, Section, picker};
use gpui::{AppContext as _, Context};

impl BrowserWindow {
    pub(super) fn boost_section(&mut self, previous: Section, cx: &mut Context<Self>) {
        let Some(edit) = self.boost_panel.edit.as_mut() else {
            return;
        };
        let section = edit.model.section();
        if previous == Section::Picker || section == Section::Picker {
            let layer = (section == Section::Picker).then(|| picker::overlay(cx.weak_entity()));
            edit.view.update(cx, |view, cx| {
                view.set_picker_overlay(layer);
                cx.notify();
            });
        }
        let focus = self.boost_panel.focus.clone();
        let draft = edit.model.draft();
        edit.code = match section {
            Section::Custom(field) => {
                Some(cx.new(|_| CodeEditor::new(focus, &field.value(draft), true)))
            }
            Section::Css => Some(cx.new(|_| CodeEditor::new(focus, &draft.css, false))),
            Section::Javascript => {
                Some(cx.new(|_| CodeEditor::new(focus, &draft.javascript, false)))
            }
            _ => None,
        };
    }
}
