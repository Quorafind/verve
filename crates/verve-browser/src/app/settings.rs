//! 浏览器的原生设置与实验页。滚动和选择属于标签，后台任务绑定发起它的文档。

mod model;
mod panel;
#[cfg(test)]
mod tests;

#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use gpui::{
    ClipboardItem, Context, FocusHandle, KeyDownEvent, PathPromptOptions, ScrollHandle, Window,
};

use super::{BrowserTab, BrowserWindow};
use crate::extensions::ExtensionChange;
use crate::locations::{Location, Locations};
use crate::page_guest::Opening;
use crate::protection::Settings as Rules;
#[cfg(test)]
use crate::protection::{Plugin, Protection};
use crate::shell::browsing_data::{Data, Source, Task};
use crate::shell::default_browser::DefaultBrowser;
use crate::shell::keys::KeyInput;
use crate::shell::preferences::{
    Action, Change, Effect, Experiment, KeyAction, Pick, apply_rules, notes,
};
use crate::ui::icons::ChromeIcon;
#[cfg(test)]
use crate::url_bar::SearchEngine;
#[cfg(test)]
use crate::workspace::Expiry;
use crate::workspace::Tier;

pub(super) use crate::shell::commands::Section;

#[derive(Default)]
pub(super) struct Settings {
    // 目录配置和规则包只有一个写入者。切换页面不取消已提交的更改。
    pending: Option<(u64, u64)>,
}

impl Settings {
    fn busy(&self) -> bool {
        self.pending.is_some()
    }
}

pub(super) struct Page {
    pub(super) focus: FocusHandle,
    section: Section,
    scroll: ScrollHandle,
    selected: Option<usize>,
    exceptions_page: usize,
    confirm: Option<Data>,
    note: Option<(String, bool)>,
    // 仅保留明确打开设置的网页主机，不写入工作区或地址栏。
    site: Option<String>,
    pub(super) return_to: Option<u64>,
}

impl Page {
    pub(super) fn icon(&self) -> ChromeIcon {
        if self.section == Section::Flags {
            ChromeIcon::Sparkles
        } else {
            ChromeIcon::Settings
        }
    }

    pub(super) fn forget_source(&mut self) {
        self.return_to = None;
        if self.site.take().is_some() {
            self.reset();
        }
    }

    pub(super) fn new(section: Section, focus: FocusHandle) -> Self {
        Self {
            focus,
            section,
            scroll: ScrollHandle::new(),
            selected: None,
            exceptions_page: 0,
            confirm: None,
            note: None,
            site: None,
            return_to: None,
        }
    }

    fn reset(&mut self) {
        self.selected = None;
        self.exceptions_page = 0;
        self.confirm = None;
        self.scroll.scroll_to_top_of_item(0);
        self.note = None;
    }
}

impl BrowserTab {
    /// 前进、后退和刷新也可能跨越原生页边界。只在进入时分配该标签的控件状态。
    pub(super) fn sync_internal_page(&mut self, cx: &mut Context<BrowserWindow>) {
        let section = self.session.borrow().internal_page();
        match (section, self.settings.as_mut()) {
            (Some(next), Some(page)) => {
                if !next.is_settings() {
                    page.site = None;
                }
                page.section = next;
                page.reset();
            }
            (Some(next), None) => {
                self.settings = Some(Box::new(Page::new(next, cx.focus_handle())));
            }
            (None, _) => self.settings = None,
        }
    }
}

impl BrowserWindow {
    fn active_settings(&self) -> Option<&Page> {
        self.tabs.get(self.active)?.settings.as_deref()
    }

    fn active_settings_mut(&mut self) -> Option<&mut Page> {
        self.tabs.get_mut(self.active)?.settings.as_deref_mut()
    }

    /// 通用入口唤回上次分区。完整地址和页内导航则始终打开指定分区。
    pub(super) fn open_settings(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_internal(section, section == Section::Settings, window, cx);
    }

    pub(super) fn open_internal(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_internal(section, false, window, cx);
    }

    /// 命令栏只定位开关，打开搜索结果不会更改工作区偏好。
    pub(super) fn show_experiment(
        &mut self,
        flag: Experiment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_internal(Section::Flags, window, cx);
        if let Some((index, row)) = self.preferences(self.active).experiment_position(flag)
            && let Some(page) = self.active_settings_mut()
        {
            page.selected = Some(index);
            page.scroll.scroll_to_item(row);
            cx.notify();
        }
    }

    fn show_internal(
        &mut self,
        section: Section,
        resume: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.little.is_some() {
            self.navigate_active(section.url(), window, cx);
            return;
        }
        self.dismiss_peek(window, cx);
        self.exit_active_fullscreen(window, cx);
        let source = self
            .tabs
            .get(self.active)
            .filter(|tab| tab.hidden_since.is_none() && self.tab_in_scope(self.active));
        let source_id = source.map(|tab| tab.id);
        let returning_to = source.and_then(|tab| tab.settings.as_ref()?.return_to);
        let site = source.and_then(|tab| Rules::site(tab.session.borrow().url()));
        let in_group = |i: usize| {
            self.tab_in_scope(i)
                && self.tabs[i]
                    .settings
                    .as_ref()
                    .is_some_and(|page| page.section.is_settings() == section.is_settings())
        };
        let existing = if in_group(self.active) {
            Some(self.active)
        } else {
            (0..self.tabs.len()).find(|&i| in_group(i))
        };
        let index = existing.unwrap_or_else(|| {
            let saved = self.fresh_tab(section.url().to_owned(), Tier::Today);
            self.push_tab(saved, true, Opening::default(), false, window, cx)
        });
        let id = self.tabs[index].id;
        let page = self.tabs[index].settings.as_mut().expect("internal page");
        // 设置与实验页来回切换时保留最初的来源，避免关闭后互相指向。
        if source_id != Some(id) && returning_to != Some(id) {
            page.return_to = source_id;
            if section.is_settings() && page.site != site {
                page.site = site;
                page.reset();
            }
        }
        let change = !resume && page.section != section;
        if self.active != index || existing.is_none() || self.tabs[index].hidden_since.is_some() {
            self.activate(index, window, cx);
        }
        if change {
            self.navigate_active(section.url(), window, cx);
        } else {
            self.focus_active_page(window, cx);
            cx.notify();
        }
    }

    fn focus_setting(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(i) = self.tab_index(id).filter(|&i| self.tab_visible(i)) else {
            return false;
        };
        if self.tabs[i].settings.is_none() || self.interaction_blocked() {
            return false;
        }
        self.select_tab(i, window, cx);
        self.focus_active_page(window, cx);
        true
    }

    fn click_section(
        &mut self,
        id: u64,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_setting(id, window, cx) {
            self.open_internal(section, window, cx);
        }
    }

    fn click_setting(
        &mut self,
        id: u64,
        action: Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.focus_setting(id, window, cx) {
            if let Some(page) = self.active_settings_mut() {
                page.selected = None;
            }
            self.settings_action(action, window, cx);
        }
    }

    pub(super) fn capture_settings_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(page) = self
            .active_settings()
            .filter(|page| page.focus.is_focused(window))
        else {
            return false;
        };
        let Some(action) = self.preferences(self.active).key(
            page.section,
            page.selected,
            self.settings.busy(),
            KeyInput::from(event),
        ) else {
            return false;
        };
        match action {
            KeyAction::Consume => {}
            KeyAction::Open(section) => self.open_internal(section, window, cx),
            KeyAction::Trigger(action) => self.settings_action(action, window, cx),
            KeyAction::Select { index, row } => {
                if let Some(page) = self.active_settings_mut() {
                    page.selected = Some(index);
                    page.scroll.scroll_to_item(row);
                    cx.notify();
                }
            }
            KeyAction::Clear => {
                if let Some(page) = self.active_settings_mut() {
                    page.selected = None;
                    cx.notify();
                }
            }
        }
        cx.stop_propagation();
        true
    }

    fn settings_action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.busy() {
            return;
        }
        let Some(page) = self.active_settings_mut() else {
            return;
        };
        page.note = None;
        let section = page.section;
        let asked = std::mem::replace(&mut page.confirm, action.asks());
        if page.selected.is_some() && (asked.is_some() || page.confirm.is_some()) {
            let index = (self.preferences(self.active)).selection_after(section, &action, asked);
            if let Some(page) = self.active_settings_mut() {
                page.selected = index;
            }
        }
        let profile = self.active_profile();
        match action.apply(&mut self.workspace) {
            Effect::Persist => self.persist_workspace(),
            Effect::Command(command) => self.run_action(command, "", window, cx),
            Effect::SyncPreviews => {
                let prefs = self.workspace.previews;
                for tab in &self.tabs {
                    tab.session
                        .borrow_mut()
                        .set_link_previews(prefs.pinned_links, prefs.shift_click);
                }
                self.persist_workspace();
            }
            Effect::Appearance => {
                super::render::apply_appearance(self.workspace.appearance, cx);
                self.follow_appearance(window, cx);
                self.persist_workspace();
            }
            Effect::RefreshExperiments => {
                self.reveal_tab = true;
                self.persist_workspace();
            }
            Effect::ExceptionsPage(index) => {
                if let Some(page) = self.active_settings_mut() {
                    page.reset();
                    page.exceptions_page = index;
                    page.scroll.scroll_to_top_of_item(4);
                }
            }
            Effect::Rule(change) => self.submit_rule_change(profile, change, cx),
            Effect::Extension(change) => self.submit_extension_change(profile, change, cx),
            Effect::Confirm => {}
            Effect::DefaultBrowser => {
                let wake = self.wake_tx.clone();
                DefaultBrowser::request(move || {
                    let _ = wake.try_send(());
                });
            }
            Effect::Data(task) => {
                self.persist_workspace();
                self.run_data_task(profile, task, cx);
            }
            Effect::Copy(kind) => {
                if let Some(paths) = &self.locations {
                    let path = paths.pending_path(kind);
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        path.to_string_lossy().into_owned(),
                    ));
                    self.settings_result(Ok(notes::PATH_COPIED), cx);
                }
            }
            Effect::Reset(kind) => self.change_location(kind, None, cx),
            Effect::Pick(kind) => self.choose_path(kind, cx),
        }
        cx.notify();
    }

    fn settings_document(&self) -> Option<(u64, u64)> {
        let tab = self.tabs.get(self.active)?;
        tab.settings.as_ref()?;
        Some((tab.id, tab.session.borrow().generation()))
    }

    fn choose_path(&mut self, kind: Pick, cx: &mut Context<Self>) {
        let profile = self.active_profile();
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: !kind.is_folder(),
            directories: kind.is_folder(),
            multiple: false,
            prompt: Some(kind.title().into()),
        });
        self.settings.pending = self.settings_document();
        cx.spawn(async move |this, cx| {
            let selection = picker.await;
            let _ = this.update(cx, |browser, cx| {
                let origin = browser.settings.pending.take();
                if origin != browser.settings_document() || browser.active_profile() != profile {
                    cx.notify();
                    return;
                }
                match selection {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            match kind {
                                Pick::Location(kind) => {
                                    browser.change_location(kind, Some(path), cx)
                                }
                                Pick::Downloads => {
                                    let outcome = browser.workspace.choose_download_folder(&path);
                                    browser.persist_workspace();
                                    browser.settings_result(outcome.map_err(Into::into), cx);
                                }
                                Pick::Rules => {
                                    browser.submit_rule_change(profile, Change::Load(path), cx)
                                }
                                Pick::UnpackedExtension => browser.submit_extension_change(
                                    profile,
                                    ExtensionChange::LoadUnpacked(path),
                                    cx,
                                ),
                                Pick::ExtensionPackage => browser.submit_extension_change(
                                    profile,
                                    ExtensionChange::LoadPackage(path),
                                    cx,
                                ),
                            }
                        }
                    }
                    Ok(Err(error)) => browser.settings_result(Err(error.to_string()), cx),
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn change_location(&mut self, kind: Location, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(mut locations) = self.locations.clone() else {
            return;
        };
        self.settings.pending = self.settings_document();
        let task = cx.background_executor().spawn(async move {
            locations.set(kind, path)?;
            Ok::<Locations, std::io::Error>(locations)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |browser, cx| {
                let outcome = result
                    .map(|locations| {
                        browser.locations = Some(locations);
                        for page in browser.tabs.iter_mut().filter_map(|t| t.settings.as_mut()) {
                            if page.section == Section::Storage {
                                page.selected = None;
                            }
                        }
                        notes::FOLDER_SAVED
                    })
                    .map_err(|e| notes::folder_failed(&e));
                browser.settings_result(outcome, cx);
            });
        })
        .detach();
    }

    /// 清除数据或切换保存方式。任务只持有自己的状态，关闭设置页也会执行完。
    fn run_data_task(&mut self, profile: u64, task: Task, cx: &mut Context<Self>) {
        let work = task.prepare(
            profile,
            &Source {
                workspace: &self.workspace,
                locations: self.locations.as_ref(),
                timeline: self.timeline.as_ref(),
                cookies: &self.cookies,
            },
        );
        self.settings.pending = self.settings_document();
        let task = cx.background_executor().spawn(async move { work() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |browser, cx| browser.settings_result(result, cx));
        })
        .detach();
    }

    fn submit_rule_change(&mut self, id: u64, change: Change, cx: &mut Context<Self>) {
        let Some(rules) = self.protections.get(&id).cloned() else {
            return;
        };
        let engine = self.cookies.protection().clone();
        let invalidate = change.invalidates();
        let dir = self
            .workspace_file
            .as_ref()
            .and_then(|_| self.profile_dir(id));
        self.settings.pending = self.settings_document();
        let message = change.success_message();
        // 读取、验证、预编译和写入均不占用 GPUI 线程。失败时保留此前的规则。
        let task = cx
            .background_executor()
            .spawn(async move { apply_rules(change, rules, &engine, dir.as_deref()) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |browser, cx| {
                let outcome = result.and_then(|applied| {
                    browser.protections.insert(id, applied.rules);
                    // 删除或重排后，其他分屏和空间的同账号页面也不能沿用旧行号。
                    if let Some(section) = invalidate {
                        for tab in browser.tabs.iter_mut().filter(|tab| tab.profile == id) {
                            if let Some(page) = &mut tab.settings
                                && page.section == section
                            {
                                page.selected = None;
                            }
                        }
                    }
                    applied.error.map_or(Ok(message), Err)
                });
                browser.settings_result(outcome, cx);
            });
        })
        .detach();
    }

    fn submit_extension_change(
        &mut self,
        id: u64,
        change: ExtensionChange,
        cx: &mut Context<Self>,
    ) {
        let extensions = self.cookies.extensions().clone();
        let invalidate = matches!(
            change,
            ExtensionChange::LoadUnpacked(_)
                | ExtensionChange::LoadPackage(_)
                | ExtensionChange::Remove(_)
        );
        self.settings.pending = self.settings_document();
        let task = cx
            .background_executor()
            .spawn(async move { change.apply(&extensions) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |browser, cx| {
                if result.is_ok() && invalidate {
                    for tab in browser.tabs.iter_mut().filter(|tab| tab.profile == id) {
                        if let Some(page) = &mut tab.settings
                            && page.section == Section::Extensions
                        {
                            page.selected = None;
                        }
                    }
                }
                browser.settings_result(result, cx);
            });
        })
        .detach();
    }

    fn settings_result(&mut self, result: Result<&str, String>, cx: &mut Context<Self>) {
        let origin = self
            .settings
            .pending
            .take()
            .or_else(|| self.settings_document());
        let error = result.is_err();
        let text = result.map(str::to_owned).unwrap_or_else(|e| e);
        if let Some((id, generation)) = origin
            && let Some(i) = self.tab_index(id)
            && self.tabs[i].session.borrow().generation() == generation
            && let Some(page) = &mut self.tabs[i].settings
        {
            page.note = Some((text, error));
        } else if error {
            self.toast(notes::NOT_SAVED, cx);
        }
        cx.notify();
    }
}
