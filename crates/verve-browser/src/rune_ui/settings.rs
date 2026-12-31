//! 原生设置标签。页面状态属于发起操作的文档，工作区偏好和规则由两个前端共用。

mod jobs;
mod panel;

use std::collections::HashMap;

use rune::Tx;
use verve_browser::shell::browsing_data::Data;
use verve_browser::shell::default_browser::DefaultBrowser;
use verve_browser::shell::keys::KeyInput;
use verve_browser::shell::preferences::{
    Action, Effect, Experiment, KeyAction, Preferences, notes,
};
use verve_browser::shell::tabs::TabInfo;
use verve_browser::url_bar::InternalPage;

use super::browser::{Browser, Tab};
pub(super) use panel::page;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Document {
    id: u64,
    profile: u64,
    generation: u64,
    section: InternalPage,
    site: Option<String>,
}

impl Document {
    fn for_tab(tab: &Tab, section: InternalPage) -> Self {
        let meta = tab.meta();
        Self {
            id: meta.id,
            profile: meta.profile,
            generation: tab.session.generation(),
            section,
            site: tab.settings_site.clone(),
        }
    }

    fn matches(&self, tab: &Tab) -> bool {
        tab.meta().id == self.id
            && tab.meta().profile == self.profile
            && tab.session.generation() == self.generation
            && tab.session.internal_page() == Some(self.section)
            && tab.settings_site == self.site
    }

    fn row_key(&self, row: usize) -> String {
        format!("settings-row-{}-{}-{row}", self.id, self.generation)
    }
}

#[derive(Default)]
struct Page {
    selected: Option<usize>,
    exceptions_page: usize,
    confirm: Option<Data>,
    note: Option<Result<&'static str, String>>,
}

#[derive(Default)]
pub(super) struct Settings {
    pages: HashMap<u64, (Document, Page)>,
    reveal: Option<(Document, usize)>,
    pending: Option<jobs::Pending>,
}

impl Settings {
    fn page(&self, doc: &Document) -> Option<&Page> {
        let (owner, page) = self.pages.get(&doc.id)?;
        (owner == doc).then_some(page)
    }

    fn invalidate(&mut self, section: InternalPage, profile: Option<u64>) {
        for (owner, page) in self.pages.values_mut() {
            if owner.section == section && profile.is_none_or(|id| owner.profile == id) {
                page.selected = None;
            }
        }
    }
}

impl Browser {
    fn settings_page_mut(&mut self, doc: &Document) -> &mut Page {
        if self.settings.page(doc).is_none() {
            // 仅在新文档首次交互时清理已关闭的标签，不在每次重绘时扫描所有标签。
            self.settings.pages.retain(|id, (owner, _)| {
                *id != doc.id && self.tabs.iter().any(|tab| owner.matches(tab))
            });
        }
        &mut self
            .settings
            .pages
            .entry(doc.id)
            .or_insert_with(|| (doc.clone(), Page::default()))
            .1
    }

    fn preferences<'a>(&'a self, doc: &'a Document) -> Preferences<'a> {
        Preferences {
            workspace: &self.workspace,
            writable: self.workspace_file.is_some(),
            locations: self.locations.as_ref(),
            rules: self.protections.get(&doc.profile),
            extensions: self.cookies.extensions().summaries(),
            counts: self.cookies.protection().counts(),
            site: doc.site.as_deref(),
            exceptions_page: self.settings.page(doc).map_or(0, |p| p.exceptions_page),
            confirm: self.settings.page(doc).and_then(|p| p.confirm),
            default_browser: DefaultBrowser::known(),
        }
    }

    fn focus_settings(&mut self, doc: &Document) -> bool {
        let Some(index) = self.model().tab_index(doc.id) else {
            return false;
        };
        if !self.model().tab_visible(index) || !doc.matches(&self.tabs[index]) {
            return false;
        }
        if self.active != index {
            self.activate(index);
        }
        self.focus_page();
        self.workspace.current().profile == doc.profile
    }

    pub(super) fn show_experiment(&mut self, flag: Experiment) {
        self.open_internal(InternalPage::Flags);
        if self.current().session.internal_page() != Some(InternalPage::Flags) {
            return;
        }
        let doc = Document::for_tab(self.current(), InternalPage::Flags);
        if let Some((index, row)) = self.preferences(&doc).experiment_position(flag) {
            self.settings_page_mut(&doc).selected = Some(index);
            self.settings.reveal = Some((doc, row));
        }
    }

    pub(super) fn settings_key(&mut self, key: KeyInput<'_>, tx: &mut Tx) -> bool {
        if self.editing {
            return false;
        }
        let Some(section) = self.current().session.internal_page() else {
            return false;
        };
        let doc = Document::for_tab(self.current(), section);
        let selected = self.settings.page(&doc).and_then(|p| p.selected);
        let busy = self.settings.pending.is_some();
        match self.preferences(&doc).key(section, selected, busy, key) {
            Some(KeyAction::Consume) => {}
            Some(KeyAction::Clear) => self.settings_page_mut(&doc).selected = None,
            Some(KeyAction::Open(section)) => self.open_internal(section),
            Some(KeyAction::Select { index, row }) => {
                self.settings_page_mut(&doc).selected = Some(index);
                tx.scroll_into_view(doc.row_key(row));
            }
            Some(KeyAction::Trigger(action)) => self.settings_action(&doc, action, tx),
            None => return false,
        }
        true
    }

    fn settings_action(&mut self, doc: &Document, action: Action, tx: &mut Tx) {
        if self.settings.pending.is_some()
            || !doc.matches(self.current())
            || self.workspace.current().profile != doc.profile
        {
            return;
        }
        let page = self.settings_page_mut(doc);
        page.note = None;
        let asked = std::mem::replace(&mut page.confirm, action.asks());
        if page.selected.is_some() && (asked.is_some() || page.confirm.is_some()) {
            let index = (self.preferences(doc)).selection_after(doc.section, &action, asked);
            self.settings_page_mut(doc).selected = index;
        }
        match action.apply(&mut self.workspace) {
            // 外观在下一次 poll 中应用。
            Effect::Persist | Effect::Appearance | Effect::RefreshExperiments => {
                self.persist_workspace();
            }
            Effect::Command(command) => self.command(command),
            Effect::SyncPreviews => {
                let prefs = self.workspace.previews;
                for tab in &mut self.tabs {
                    tab.session
                        .set_link_previews(prefs.pinned_links, prefs.shift_click);
                }
                self.persist_workspace();
            }
            Effect::Confirm => {}
            Effect::DefaultBrowser => {
                let wake = self.wake.clone();
                DefaultBrowser::request(move || wake());
            }
            Effect::Data(task) => {
                self.persist_workspace();
                self.run_data_task(doc, task, tx);
            }
            Effect::ExceptionsPage(index) => {
                let page = self.settings_page_mut(doc);
                page.selected = None;
                page.exceptions_page = index;
                tx.scroll_into_view(doc.row_key(4));
            }
            Effect::Copy(kind) => {
                if let Some(paths) = &self.locations {
                    tx.copy(paths.pending_path(kind).to_string_lossy().into_owned());
                    self.settings_page_mut(doc).note = Some(Ok(notes::PATH_COPIED));
                }
            }
            Effect::Rule(change) => self.change_rules(doc, change, tx),
            Effect::Extension(change) => self.change_extension(doc, change, tx),
            Effect::Pick(kind) => self.choose_path(doc, kind, tx),
            Effect::Reset(kind) => self.change_location(doc, kind, None, tx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selections_belong_to_one_document_and_reordering_only_affects_its_profile() {
        let mut settings = Settings::default();
        let first = Document {
            id: 1,
            profile: 4,
            generation: 0,
            section: InternalPage::Protection,
            site: Some("example.org".into()),
        };
        let other = Document {
            id: 2,
            profile: 5,
            ..first.clone()
        };
        let storage = Document {
            id: 3,
            section: InternalPage::Storage,
            ..first.clone()
        };
        for doc in [&first, &other, &storage] {
            settings.pages.insert(
                doc.id,
                (
                    doc.clone(),
                    Page {
                        selected: Some(2),
                        ..Page::default()
                    },
                ),
            );
        }
        assert!(
            settings
                .page(&Document {
                    site: None,
                    ..first.clone()
                })
                .is_none()
        );
        assert!(
            settings
                .page(&Document {
                    generation: 1,
                    ..first.clone()
                })
                .is_none()
        );
        settings.invalidate(InternalPage::Protection, Some(4));
        let selected = |doc: &Document| settings.page(doc).and_then(|page| page.selected);
        assert_eq!(selected(&first), None);
        assert_eq!(selected(&other), Some(2));
        assert_eq!(selected(&storage), Some(2));
    }
}
