//! Boosts 的编辑会话绑定文档代次，设计预览可撤销，用户脚本仅在保存并确认后执行。

pub(super) mod code;
mod fields;
#[cfg(test)]
pub(super) mod interaction;
mod panel;
mod picker;

use gpui::{Context, Entity, FocusHandle, KeyDownEvent, Window};
use verve_webview::DomView;

use super::BrowserWindow;
pub(super) use crate::boosts::AppliedBoost;
use crate::boosts::{Action, BoostEditor, Effect, Section, Submission, Typeface};
use crate::page_guest::TabSession;
use code::CodeEditor;

pub(super) struct BoostPanel {
    focus: FocusHandle,
    edit: Option<Edit>,
}

impl BoostPanel {
    pub(super) fn new(focus: FocusHandle) -> Self {
        Self { focus, edit: None }
    }

    pub(super) fn set_dark(&self, dark: bool, cx: &mut Context<BrowserWindow>) {
        if let Some(code) = self.edit.as_ref().and_then(|edit| edit.code.as_ref()) {
            code.update(cx, |code, cx| {
                code.dark = dark;
                cx.notify();
            });
        }
    }
}

struct Edit {
    model: BoostEditor,
    view: Entity<DomView>,
    code: Option<Entity<CodeEditor>>,
}

impl BrowserWindow {
    pub(super) fn boosts_open(&self) -> bool {
        self.boost_panel.edit.is_some()
    }

    pub(super) fn open_boosts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.boosts_open() {
            window.focus(&self.boost_panel.focus, cx);
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let session = tab.session.borrow();
        let Some(model) = BoostEditor::open(&session, tab.profile, &self.workspace.boosts)
            .filter(|_| !self.dom_fullscreen)
        else {
            drop(session);
            self.toast("Open Boosts on a loaded HTTP or HTTPS page.", cx);
            return;
        };
        self.boost_panel.edit = Some(Edit {
            model,
            view: tab.view.clone(),
            code: None,
        });
        window.focus(&self.boost_panel.focus, cx);
        cx.notify();
    }

    fn edit_is_current(&self, edit: &Edit) -> bool {
        !self.dom_fullscreen
            && self
                .tabs
                .get(self.active)
                .is_some_and(|tab| edit.model.matches(&tab.session.borrow(), tab.profile))
    }

    pub(super) fn pump_boosts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let stale = self
            .boost_panel
            .edit
            .as_ref()
            .is_some_and(|edit| !self.edit_is_current(edit));
        if stale {
            self.dismiss_boosts(window, cx);
        }
        for tab in &mut self.tabs {
            if tab.hidden_since.is_some() {
                continue;
            }
            let session = tab.session.borrow();
            if let Some(rx) = tab
                .boost
                .apply(&session, tab.profile, &self.workspace.boosts)
            {
                observe(&session, rx, cx);
            }
        }
        #[cfg(feature = "renderer-process")]
        let stale = stale || self.poll_boost_pick(window, cx);
        stale
    }

    pub(super) fn capture_boost_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.boost_panel.edit.as_ref() else {
            return;
        };
        if edit
            .code
            .as_ref()
            .is_some_and(|editor| editor.read(cx).composing())
        {
            return;
        }
        if let Some(action) = edit.model.shortcut(event.into()) {
            cx.stop_propagation();
            self.boost_action(action, window, cx);
        } else if let Some(code) = &edit.code {
            code.update(cx, |editor, cx| editor.key(event, window, cx));
        } else {
            cx.stop_propagation();
        }
    }

    pub(in crate::app) fn boost_action(
        &mut self,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(edit), Some(tab)) = (self.boost_panel.edit.as_mut(), self.tabs.get(self.active))
        else {
            self.dismiss_boosts(window, cx);
            return;
        };
        if self.dom_fullscreen {
            self.dismiss_boosts(window, cx);
            return;
        }
        let previous = edit.model.section();
        let text = edit.code.as_ref().map(|editor| editor.read(cx).text());
        let result = edit.model.handle(
            action,
            text,
            &tab.session.borrow(),
            tab.profile,
            &mut self.workspace.boosts,
        );
        match result {
            Err(message) => self.toast(message, cx),
            Ok(Effect::Section { preview }) => {
                self.boost_section(previous, cx);
                if preview {
                    self.preview_boost(cx);
                }
            }
            Ok(Effect::Saved { reload }) => {
                for tab in &mut self.tabs {
                    if edit.model.affects(&tab.session.borrow(), tab.profile) {
                        tab.boost.invalidate();
                    }
                }
                self.dismiss_boosts(window, cx);
                self.pump_boosts(window, cx);
                self.persist_workspace();
                if reload {
                    self.toast("Boost saved. Reload to clear previous script effects.", cx);
                } else {
                    self.toast("Boost saved for this site and profile.", cx);
                }
            }
            Ok(Effect::Cancel) => {
                self.dismiss_boosts(window, cx);
                self.pump_boosts(window, cx);
            }
            Ok(Effect::ClearField) => {
                if let Some(editor) = edit.code.as_ref() {
                    editor.update(cx, |editor, cx| editor.clear(window, cx));
                }
            }
            Ok(Effect::Preview) => self.preview_boost(cx),
            Ok(Effect::Refresh) => {}
        }
        cx.notify();
    }

    fn preview_boost(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.boost_panel.edit.as_mut() else {
            return;
        };
        let tab = &mut self.tabs[self.active];
        let session = tab.session.borrow();
        if let Some(rx) = edit.model.preview(&session, tab.profile, &mut tab.boost) {
            observe(&session, rx, cx);
        }
    }

    fn dismiss_boosts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(edit) = self.boost_panel.edit.take() else {
            return;
        };
        if edit.model.picking() {
            edit.view.update(cx, |view, cx| {
                view.set_picker_overlay(None);
                cx.notify();
            });
        }
        if edit.model.previewed()
            && let Some(tab) = self
                .tabs
                .iter_mut()
                .find(|tab| tab.session.borrow().id() == edit.model.tab())
        {
            tab.boost.invalidate();
        }
        if self.boost_panel.focus.is_focused(window) {
            self.focus_active_page(window, cx);
        }
        cx.notify();
    }
}

fn observe(session: &TabSession, submission: Submission, cx: &mut Context<BrowserWindow>) {
    let rx = submission.result;
    let key = (session.id(), session.generation());
    // GPUI 的测试调度器只接受当前线程唤醒。让同一标签队列中的提交先完成，
    // 再注册接收任务，避免测试受线程时序影响。发布版保持异步。
    #[cfg(test)]
    if !rx.is_closed() && rx.is_empty() {
        session
            .with_guest_blocking(|_| (), std::time::Duration::from_secs(3))
            .expect("Boost submission reaches the page queue");
    }
    cx.spawn(async move |this, cx| {
        if let Ok(Err(detail)) = rx.recv().await {
            let _ = this.update(cx, |browser, cx| {
                if browser.tabs.get(browser.active).is_some_and(|tab| {
                    let session = tab.session.borrow();
                    key == (session.id(), session.generation())
                }) {
                    let first_line: String = detail
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(96)
                        .collect();
                    browser.toast(format!("Boost error · {first_line}"), cx);
                }
            });
        }
    })
    .detach();
}
