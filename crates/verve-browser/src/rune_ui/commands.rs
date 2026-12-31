//! 命令栏、标题栏、侧栏和全局快捷键统一使用同一组操作。
use verve_browser::page_guest::Opening;
use verve_browser::protection::Settings as Rules;
use verve_browser::shell::commands::{Action, FEEDBACK_COPIED, Name, Section};
use verve_browser::shell::journal::CopyKind;
use verve_browser::shell::navigation::{Navigation, copy_url};
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::{Tier, clean_name};
use verve_browser::zoom::{Step, notice};

use super::browser::Browser;

impl Browser {
    pub(super) fn command(&mut self, action: Action) {
        self.execute(action, "");
    }

    /// 缩放第 `index` 个标签所在的网站，并让打开同一网站的其他可见标签跟上。
    pub(super) fn zoom_page(&mut self, index: usize, step: Step) {
        let stepped = self.tabs[index].session.step_zoom(step);
        for tab in &mut self.tabs {
            tab.session.sync_zoom();
        }
        self.toast(notice(stepped));
    }

    pub(super) fn execute(&mut self, action: Action, text: &str) {
        match action {
            Action::Go => self.open(self.workspace.search_engine.normalize(text), true),
            Action::Mode(mode) => {
                self.exit_page_fullscreen();
                self.prompt(mode);
            }
            Action::Name(target) => self.apply_name(target, text),
            Action::Space(id) => self.switch_space(id),
            Action::Profile(id) => self.switch_profile(id),
            Action::Color(color) => {
                self.workspace.current_mut().color = color;
                self.refresh_visibility();
                self.persist_workspace();
            }
            Action::Tab(id) => self.select(id),
            Action::Tier(id, tier) => self.set_tier(id, tier),
            Action::MoveFolder(id, parent) => {
                if self.workspace.current_mut().move_folder(id, parent) {
                    self.persist_workspace();
                }
            }
            Action::BackToPin(id) => self.return_to_pin(id),
            Action::ReplacePin(id) => self.replace_pin(id),
            Action::ResetTabName(id) => self.set_pin_name(id, None),
            Action::Favorite(id) => self.favorite_tab(id),
            Action::Launch(id) => self.select_favorite(id),
            Action::Split(id) => self.split_with(self.current().meta.id, id, false),
            Action::NewPane => self.open_new_pane(),
            Action::DetachPane(id) => self.detach_pane(id),
            Action::StopSplit => self.end_split(),
            Action::Balance => {
                self.workspace.current_mut().split.balance();
                self.refresh_visibility();
                self.persist_workspace();
            }
            Action::Close(id) => self.close(id),
            Action::Freeze(id) => self.toggle_freeze(id),
            Action::Restore(id) => self.restore_archived(id),
            Action::Expiry(expiry) => {
                self.workspace.archive_after = expiry;
                self.archive_check = None;
                self.check_archive();
                self.persist_workspace();
            }
            Action::Sidebar => self.toggle_sidebar(),
            Action::Little => self.open_little(START_URL.into()),
            Action::Boosts => self.open_boosts(),
            Action::Save => self.save_snapshot(),
            Action::Elements => self.copy_page(CopyKind::Elements),
            Action::CopyUrl => self.copy_current_url(),
            Action::CopyFeedbackReport => self.copy_feedback_report(),
            Action::Find => self.open_find(),
            Action::FindNext(forward) => self.find_next(forward),
            Action::Zoom(step) => self.zoom_page(self.active, step),
            Action::Settings(section) => self.open_settings(section),
            Action::ShowExperiment(flag) => self.show_experiment(flag),
            Action::ReduceMotion(reduce) => {
                self.workspace.reduce_motion = reduce;
                for tab in &mut self.tabs {
                    tab.session.set_motion_on_next_load(reduce);
                }
                self.persist_workspace();
                self.toast("Motion preference changed. Reload when ready to apply it.");
            }
            Action::Back => self.navigate(Navigation::Back),
            Action::Forward => self.navigate(Navigation::Forward),
            Action::Reload => self.navigate(Navigation::ReloadOrStop),
            Action::Keep => self.keep_peek(),
            Action::Download(action) => self.run_download(action),
        }
    }

    fn copy_current_url(&mut self) {
        self.pending_clipboard =
            copy_url(self.current().session.url()).map(rune::ClipboardContent::new);
        self.toast(if self.pending_clipboard.is_some() {
            "URL copied"
        } else {
            "This address can't be copied."
        });
    }

    fn copy_feedback_report(&mut self) {
        if let Some(tab) = self.tabs.get(self.active) {
            let report = tab.session.feedback_report();
            self.pending_clipboard = Some(rune::ClipboardContent::new(report));
            self.toast(FEEDBACK_COPIED);
        }
    }

    fn apply_name(&mut self, target: Name, text: &str) {
        if let Name::Pinned(id) = target {
            let name = clean_name(text);
            if !name.is_empty() {
                self.set_pin_name(id, Some(name));
            }
            return;
        }
        if let Some(next) = target.apply(&mut self.workspace, text) {
            self.command(next);
        }
        self.persist_workspace();
    }

    pub(super) fn open_settings(&mut self, section: Section) {
        self.show_internal(section, section == Section::Settings);
    }

    pub(super) fn open_internal(&mut self, section: Section) {
        self.show_internal(section, false);
    }

    fn show_internal(&mut self, section: Section, resume: bool) {
        if self.is_little() {
            self.navigate(Navigation::Address(section.url()));
            return;
        }
        self.dismiss_peek();
        self.exit_page_fullscreen();
        let source = self
            .tabs
            .get(self.active)
            .filter(|t| t.hidden_since.is_none() && self.model().tab_in_scope(self.active));
        let source_id = source.map(|t| t.meta.id);
        let returning_to = source.and_then(|t| t.return_to);
        let site = source.and_then(|t| Rules::site(t.session.url()));
        let scope = self.model();
        let in_group = |i: usize| {
            scope.tab_in_scope(i)
                && self.tabs[i]
                    .session
                    .internal_page()
                    .is_some_and(|page| page.is_settings() == section.is_settings())
        };
        let existing = if in_group(self.active) {
            Some(self.active)
        } else {
            (0..self.tabs.len()).find(|&i| in_group(i))
        };
        let index = existing.unwrap_or_else(|| {
            // 原生页没有网页线程，创建后即可按正常标签激活。
            self.push_tab(section.url().to_owned(), Tier::Today, Opening::direct(true));
            self.tabs.len() - 1
        });
        let tab = &mut self.tabs[index];
        if source_id != Some(tab.meta.id) && returning_to != Some(tab.meta.id) {
            tab.return_to = source_id;
            if section.is_settings() {
                tab.settings_site = site;
            }
        }
        let change = !resume && tab.session.internal_page() != Some(section);
        if index != self.active || existing.is_none() || tab.hidden_since.is_some() {
            self.activate(index);
        }
        if change {
            self.navigate(Navigation::Address(section.url()));
        } else {
            self.focus_page();
        }
    }
}

#[cfg(all(test, feature = "renderer-process"))]
#[test]
fn feedback_copies_the_crash_report_without_reload() {
    let mut browser = Browser::new(None, false, None).unwrap();
    browser.open("about:blank".into(), true);
    browser.renderer_exited(browser.active);
    browser.command(Action::CopyFeedbackReport);
    let clipboard = browser.pending_clipboard.take().expect("local report");
    assert_eq!(
        clipboard.text().lines().next(),
        Some("Verve Browser feedback v1")
    );
    assert!(clipboard.text().contains("state=renderer_exited"));
    assert!(browser.current().session.is_crashed());
}
