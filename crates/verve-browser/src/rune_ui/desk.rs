//! Rune 只负责将工作区变更同步到对应的会话、窗口和存储。

use std::sync::Arc;
use std::time::Instant;
use verve_browser::shell::desk::{self, ArchiveCheck, DeskTab, Entry};
use verve_browser::shell::navigation::Navigation;
use verve_browser::shell::tabs::TabMeta;
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::{Pin, SavedTab, Tier, Workspace, now_ms};

use super::browser::{Browser, Tab};

impl DeskTab for Tab {
    fn with_entry<R>(&self, read: impl FnOnce(Entry<'_>) -> R) -> R {
        read(self.entry())
    }

    fn place(&mut self, meta: TabMeta, pin: Option<Arc<Pin>>) {
        self.meta = meta;
        self.pin = pin;
        self.session.set_pinned(meta.tier.fixed());
    }
}

impl Tab {
    fn entry(&self) -> Entry<'_> {
        Entry::new(self.meta, self.pin.as_ref(), &self.session)
    }

    pub(super) fn display_title<'a>(&'a self, workspace: &'a Workspace) -> &'a str {
        self.entry().display_title(workspace)
    }

    pub(super) fn saved(&self) -> Option<SavedTab> {
        self.entry().saved()
    }

    pub(super) fn workspace_entry(&self) -> Option<SavedTab> {
        self.entry().workspace_entry()
    }
}

impl Browser {
    pub(super) fn set_tier(&mut self, id: u64, tier: Tier) {
        let Some(i) = self.model().scoped_index(id) else {
            return;
        };
        match desk::change_tier(&mut self.workspace, &mut self.tabs, i, tier, now_ms()) {
            Ok(true) => self.persist_workspace(),
            Ok(false) => {}
            Err(message) => self.toast(message),
        }
    }

    pub(super) fn favorite_tab(&mut self, id: u64) {
        let Some(i) = self.model().scoped_index(id) else {
            return;
        };
        match desk::favorite_tier(&mut self.workspace, &self.tabs[i]) {
            Ok(tier) => self.set_tier(id, tier),
            Err(message) => self.toast(message),
        }
    }

    pub(super) fn select_favorite(&mut self, id: u64) {
        if let Some(i) = self.model().favorite_index(id) {
            self.select(self.tabs[i].meta.id);
        } else if let Some(f) = self.workspace.favorites.iter().find(|f| f.id == id) {
            let tab = self.push_deferred(f.url.clone(), Tier::Favorite(id));
            self.select(tab);
        }
    }

    pub(super) fn pin_name(&self, id: u64) -> String {
        let Some(i) = self.model().pinned_index(id) else {
            return String::new();
        };
        self.tabs[i].entry().pin_name(&self.workspace)
    }

    pub(super) fn set_pin_name(&mut self, id: u64, name: Option<String>) {
        if let Some(i) = self.model().pinned_index(id)
            && desk::set_pin_name(&mut self.tabs[i].pin, name)
        {
            self.persist_workspace();
        }
    }

    pub(super) fn replace_pin(&mut self, id: u64) {
        let Some(i) = self.model().pinned_index(id) else {
            return;
        };
        let tab = &mut self.tabs[i];
        match desk::replace_pin(&mut tab.pin, tab.session.url()) {
            Ok(true) => {
                self.persist_workspace();
                self.toast("Pinned URL updated");
            }
            Ok(false) => {}
            Err(message) => self.toast(message),
        }
    }

    pub(super) fn return_to_pin(&mut self, id: u64) {
        if self.model().pinned_index(id).is_none() {
            return;
        }
        self.select(id);
        // 选择时可能移除 Peek，重新核对活动标签。
        let tab = self.current();
        if tab.meta.id == id
            && let Some(pin) = tab.pin.clone()
            && tab.session.url() != pin.url
        {
            self.navigate(Navigation::Address(&pin.url));
        }
    }

    pub(super) fn leave_fixed(&mut self, index: usize) {
        let id = self.tabs[index].meta.id;
        let next = self.model().after_leaving_fixed(index);
        self.workspace.current_mut().split.remove(id);
        if index == self.active {
            if let Some(other) = next {
                self.select(self.tabs[other].meta.id);
            } else {
                self.open(START_URL.to_owned(), true);
            }
        } else {
            self.refresh_visibility();
            self.persist_workspace();
        }
        if let Some(i) = self.model().tab_index(id) {
            self.tabs[i].session.request_early_freeze();
        }
    }

    pub(super) fn toggle_freeze(&mut self, id: u64) {
        if let Some(i) = self.model().tab_index(id) {
            self.tabs[i].session.toggle_background_freeze();
        }
    }

    pub(super) fn restore_archived(&mut self, id: u64) {
        let Some(mut tab) = desk::take_archived(&mut self.workspace, id, now_ms()) else {
            return;
        };
        tab.id = self.allocate_tab_id();
        let id = self.push_saved(tab);
        self.select(id);
    }

    pub(super) fn check_archive(&mut self) -> bool {
        if self.is_little() || self.archive_check.is_some_and(|d| d > Instant::now()) {
            return false;
        }
        let Some(mut check) = ArchiveCheck::new(self.workspace.archive_after, now_ms()) else {
            self.archive_check = None;
            return false;
        };
        let mut due = Vec::new();
        for i in 0..self.tabs.len() {
            let hidden = !self.model().tab_visible(i);
            let tab = &mut self.tabs[i];
            if check.due(tab.meta, hidden, move || &mut tab.session) {
                due.push(i);
            }
        }
        let mut changed = false;
        for i in due.into_iter().rev() {
            let tab = &self.tabs[i];
            if check.archive(
                &mut self.workspace,
                tab.saved(),
                tab.session.internal_page().is_some(),
            ) {
                self.remove_tab(i);
                changed = true;
            }
        }
        self.archive_check = Some(Instant::now() + check.delay());
        if changed {
            self.persist_workspace();
        }
        changed
    }
}

#[test]
fn restoring_a_tab_from_peek_closes_the_transient_session() {
    use verve_browser::workspace::Archived;

    let mut browser = Browser::new(None, false, None).unwrap();
    let parent = browser.push_deferred(START_URL.into(), Tier::Today);
    let id = browser.allocate_tab_id();
    let tab = SavedTab {
        id,
        profile: browser.workspace.current().profile,
        space: browser.workspace.active,
        tier: Tier::Today,
        pin: None,
        title: "Settings".into(),
        url: "verve://settings".into(),
        last_seen: now_ms(),
    };
    browser.workspace.archive_mut().push(Archived {
        tab,
        archived_at: now_ms(),
    });
    let peek = browser.push_deferred(START_URL.into(), Tier::Peek { parent });
    browser.active = 1;
    assert_eq!(browser.model().peek_parent(), Some(parent));
    browser.restore_archived(id);
    assert!(browser.workspace.archive.is_empty());
    assert!(browser.model().tab_index(peek).is_none());
    assert_eq!(browser.tabs.len(), 2);
    assert_eq!(browser.current().session.url(), "verve://settings");
    browser.close(browser.current().meta.id);
    assert_eq!(browser.current().meta.id, parent);
}
