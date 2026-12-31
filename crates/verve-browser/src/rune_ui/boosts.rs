//! Rune 负责焦点、输入控件和页面发布结果。确认与撤销决策由共享模型完成。

mod panel;
mod picker;

use rune::{Ime, KeyEvent, TextEdit, Tx};
use verve_browser::boosts::{Action, BoostEditor, Effect, Submission};
use verve_browser::shell::tabs::TabInfo;

use super::{
    browser::{Browser, Tab},
    input,
};
pub(super) use panel::overlay;
pub(super) use picker::picker;

const EDITOR: &str = "boosts-editor";

#[derive(Default)]
pub(super) struct BoostState {
    edit: Option<Edit>,
    pending: Vec<Pending>,
    field_epoch: u64,
}

struct Edit {
    model: BoostEditor,
    field: Option<TextEdit>,
    pointer: Option<[f32; 2]>,
}

impl Edit {
    /// 按当前分区重建文本框，返回是否为单行取值。
    fn sync_field(&mut self) -> bool {
        let text = self.model.text();
        let single = text.as_ref().is_some_and(|(_, single)| *single);
        self.field = text.map(|(text, _)| TextEdit::new(text));
        single
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Document {
    id: u64,
    profile: u64,
    generation: u64,
}

impl Document {
    fn of(tab: &Tab) -> Self {
        Self {
            id: tab.session.id(),
            profile: tab.meta().profile,
            generation: tab.session.generation(),
        }
    }
}

struct Pending {
    document: Document,
    submission: Submission,
}

impl BoostState {
    fn observe(&mut self, tab: &mut Tab, submission: Submission) {
        // 改动画好之前，页面不算就绪。
        tab.frames.wait_for_input(submission.job);
        self.pending.push(Pending {
            document: Document::of(tab),
            submission,
        });
    }

    // 样式更新会触发页面发布。只向仍在前台的同一文档回报错误。
    fn poll(&mut self, active: Option<Document>) -> Option<String> {
        let mut error = None;
        self.pending
            .retain(|pending| match pending.submission.result.try_recv() {
                Ok(Err(detail)) if Some(pending.document) == active => {
                    let line: String = detail
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(96)
                        .collect();
                    error = Some(format!("Boost error · {line}"));
                    false
                }
                Err(async_channel::TryRecvError::Empty) => true,
                _ => false,
            });
        error
    }
}

impl Browser {
    pub fn boosts_open(&self) -> bool {
        self.boosts.edit.is_some()
    }

    pub fn open_boosts(&mut self) {
        if self.boosts_open() {
            return;
        }
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let Some(model) =
            BoostEditor::open(&tab.session, tab.meta().profile, &self.workspace.boosts)
                .filter(|_| !self.fullscreen)
        else {
            self.toast("Open Boosts on a loaded HTTP or HTTPS page.");
            return;
        };
        self.focus_page();
        self.boosts.edit = Some(Edit {
            model,
            field: None,
            pointer: None,
        });
        self.sync_focus();
    }

    fn current_edit(&self) -> Option<&Edit> {
        let tab = self.tabs.get(self.active)?;
        self.boosts
            .edit
            .as_ref()
            .filter(|edit| !self.fullscreen && edit.model.matches(&tab.session, tab.meta().profile))
    }

    pub fn close_boosts(&mut self) {
        let Some(edit) = self.boosts.edit.take() else {
            return;
        };
        if edit.model.previewed()
            && let Some(index) = self.model().tab_index(edit.model.tab())
        {
            self.tabs[index].boost.invalidate();
        }
        self.sync_focus();
    }

    pub fn pump_boosts(&mut self) -> bool {
        let stale = self.boosts_open() && self.current_edit().is_none();
        if stale {
            self.close_boosts();
        }
        for i in 0..self.tabs.len() {
            if !self.model().tab_visible(i) {
                continue;
            }
            let tab = &mut self.tabs[i];
            let profile = tab.meta().profile;
            if let Some(submission) = tab
                .boost
                .apply(&tab.session, profile, &self.workspace.boosts)
            {
                self.boosts.observe(tab, submission);
            }
        }
        #[cfg(feature = "renderer-process")]
        let stale = stale || self.poll_boost_pick();
        if let Some(error) = self
            .boosts
            .poll(self.tabs.get(self.active).map(Document::of))
        {
            self.toast(error);
            return true;
        }
        stale
    }

    pub fn boost_key(&mut self, e: &KeyEvent, tx: &mut Tx) -> bool {
        let Some(edit) = self.current_edit() else {
            return self.boosts_open();
        };
        if edit.field.as_ref().is_some_and(TextEdit::is_composing) {
            return false;
        }
        if let Some(action) = edit.model.shortcut(input::shell_key(e, tx).as_input()) {
            self.boost_action(action, tx);
            return true;
        }
        // 返回 false 交给 Rune 的 text_input 处理编辑键、选择和剪贴板。
        edit.field.is_none()
    }

    pub fn boost_ime(&self, _: &Ime) -> bool {
        self.boosts_open() && self.current_edit().is_none_or(|edit| edit.field.is_none())
    }

    fn preview_boost(&mut self) {
        let Some(edit) = &mut self.boosts.edit else {
            return;
        };
        let tab = &mut self.tabs[self.active];
        let profile = tab.meta().profile;
        let submission = edit.model.preview(&tab.session, profile, &mut tab.boost);
        if let Some(submission) = submission {
            self.boosts.observe(tab, submission);
        }
    }

    fn boost_action(&mut self, action: Action, tx: &mut Tx) {
        let (Some(edit), Some(tab)) = (&mut self.boosts.edit, self.tabs.get(self.active)) else {
            return;
        };
        let text = edit.field.as_ref().map(|field| field.text.as_str());
        let result = if self.fullscreen {
            Ok(Effect::Cancel)
        } else {
            edit.model.handle(
                action,
                text,
                &tab.session,
                tab.meta().profile,
                &mut self.workspace.boosts,
            )
        };
        match result {
            Err(message) => {
                self.toast(message);
                tx.focus(EDITOR, false);
            }
            Ok(Effect::Section { preview }) => {
                edit.pointer = None;
                self.boosts.field_epoch = self.boosts.field_epoch.wrapping_add(1);
                let single = edit.sync_field();
                if edit.field.is_some() {
                    // 单行取值整体选中，直接输入即可替换。
                    tx.focus_when_shown(EDITOR, single);
                } else {
                    tx.blur();
                }
                if preview {
                    self.preview_boost();
                }
            }
            Ok(Effect::Saved { reload }) => {
                for tab in &mut self.tabs {
                    if edit.model.affects(&tab.session, tab.meta().profile) {
                        tab.boost.invalidate();
                    }
                }
                tx.blur();
                self.close_boosts();
                self.pump_boosts();
                self.persist_workspace();
                self.toast(if reload {
                    "Boost saved. Reload to clear previous script effects."
                } else {
                    "Boost saved for this site and profile."
                });
            }
            Ok(Effect::Cancel) => {
                tx.blur();
                self.close_boosts();
                self.pump_boosts();
            }
            Ok(Effect::ClearField) => {
                if let Some(field) = &mut edit.field {
                    field.replace_text("");
                    tx.focus(EDITOR, false);
                }
            }
            Ok(Effect::Refresh) => {}
            Ok(Effect::Preview) => self.preview_boost(),
        }
    }
}

#[test]
fn submission_errors_belong_only_to_the_same_tab_profile_and_document() {
    let document = Document {
        id: 7,
        profile: 3,
        generation: 9,
    };
    for active in [
        None,
        Some(Document { id: 8, ..document }),
        Some(Document {
            profile: 4,
            ..document
        }),
        Some(Document {
            generation: 10,
            ..document
        }),
        Some(document),
    ] {
        let mut state = BoostState::default();
        let (tx, rx) = async_channel::bounded(1);
        state.pending.push(Pending {
            document,
            submission: Submission { job: 0, result: rx },
        });
        assert_eq!(state.poll(active), None);
        tx.try_send(Err("syntax error\nprivate detail".into()))
            .unwrap();
        assert_eq!(
            state.poll(active).as_deref(),
            (active == Some(document)).then_some("Boost error · syntax error")
        );
        assert!(state.pending.is_empty());
    }
}
