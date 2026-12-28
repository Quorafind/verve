//! Rune 负责焦点、输入控件和页面发布结果。确认与撤销决策由共享模型完成。

mod panel;
mod picker;

use rune::{Ime, KeyEvent, TextEdit, Tx};
use verve_browser::boosts::{Action, BoostEditor, Effect, Section, Submission};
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
    rx: Submission,
}

impl BoostState {
    fn observe(&mut self, tab: &Tab, rx: Submission) {
        self.pending.push(Pending {
            document: Document::of(tab),
            rx,
        });
    }

    // 样式更新会触发页面发布。只向仍在前台的同一文档回报错误。
    fn poll(&mut self, active: Option<Document>) -> Option<String> {
        let mut error = None;
        self.pending.retain(|pending| match pending.rx.try_recv() {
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
            if let Some(rx) = tab
                .boost
                .apply(&tab.session, profile, &self.workspace.boosts)
            {
                self.boosts.observe(tab, rx);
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
        if let Some(rx) = edit.model.preview(&tab.session, profile, &mut tab.boost) {
            self.boosts.observe(tab, rx);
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
                let draft = edit.model.draft();
                edit.field = match edit.model.section() {
                    Section::Custom(field) => Some(TextEdit::new(field.value(draft))),
                    Section::Css => Some(TextEdit::new(draft.css.clone())),
                    Section::Javascript => Some(TextEdit::new(draft.javascript.clone())),
                    _ => None,
                };
                if edit.field.is_some() {
                    tx.focus_when_shown(EDITOR, false);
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
        state.pending.push(Pending { document, rx });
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
