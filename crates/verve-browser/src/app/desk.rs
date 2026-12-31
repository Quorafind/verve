//! 工作区与运行态只通过稳定的标签 ID 相互引用。切换空间不移动已有会话。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, Window};

use super::{BrowserTab, BrowserWindow, little};
use crate::cookies::BrowserCookies;
use crate::locations::{Location, Locations};
use crate::page_guest::Opening;
use crate::shell::desk::{self, ArchiveCheck, DeskTab, Entry};
use crate::shell::tabs::{TabInfo, TabMeta};
use crate::timeline::TimelineWorker;
use crate::url_bar::START_URL;
use crate::workspace::{Pin, SavedTab, State, Tier, Workspace, WorkspaceFile, now_ms};

pub(super) struct Launch {
    pub little: Option<little::Little>,
    pub data_dir: Option<PathBuf>,
    pub source: Option<little::Source>,
}

/// 工作区、历史和外部小窗的账号来源必须在恢复首个页面之前确定。
pub(super) struct Opened {
    pub launch: Launch,
    pub workspace: Workspace,
    pub file: Option<WorkspaceFile>,
    pub locations: Option<Locations>,
    pub timeline: Option<TimelineWorker>,
}

impl Launch {
    pub(super) fn open(
        self,
        wake: &async_channel::Sender<()>,
    ) -> (Opened, Vec<SavedTab>, Option<String>) {
        let little = self.little.is_some();
        let (file, mut state, mut warning) = if little && self.source.is_some() {
            // 同进程小窗继承来源的即时设置，避免读到后台保存前的旧内容。
            (None, State::default(), None)
        } else {
            load_workspace(self.data_dir.as_deref(), little, wake.clone())
        };
        if let Some(source) = &self.source {
            source.origin.bind(&mut state.workspace, state.loaded);
        } else if little {
            state.workspace = state.workspace.for_little();
        }
        state.workspace.web_language.apply();
        let locations = self
            .data_dir
            .as_deref()
            .filter(|_| file.is_some() || (little && warning.is_none()))
            .map(Locations::for_root);
        let timeline = locations.as_ref().and_then(|paths| {
            match TimelineWorker::with_dirs(
                paths.path(Location::History),
                paths.path(Location::Snapshots),
                wake.clone(),
            ) {
                Ok(worker) => Some(worker),
                Err(e) => {
                    warning = Some(format!("History unavailable · {e}"));
                    None
                }
            }
        });
        (
            Opened {
                launch: self,
                workspace: state.workspace,
                file,
                locations,
                timeline,
            },
            state.tabs,
            warning,
        )
    }
}

fn load_workspace(
    root: Option<&Path>,
    little: bool,
    wake: async_channel::Sender<()>,
) -> (Option<WorkspaceFile>, State, Option<String>) {
    let Some(root) = root else {
        return (
            None,
            State::default(),
            crate::locations::startup_error().map(str::to_owned),
        );
    };
    let result = if little {
        WorkspaceFile::for_little(root).map(|state| (None, state))
    } else {
        WorkspaceFile::open(root, wake).map(|(file, state)| (Some(file), state))
    };
    match result {
        Ok((file, state)) => (file, state, None),
        Err(error) => (
            None,
            State::default(),
            Some(format!(
                "Workspace unavailable · Using memory only · {error}"
            )),
        ),
    }
}

impl DeskTab for BrowserTab {
    fn with_entry<R>(&self, read: impl FnOnce(Entry<'_>) -> R) -> R {
        read(Entry::new(
            self.meta(),
            self.pin.as_ref(),
            &self.session.borrow(),
        ))
    }

    fn place(&mut self, meta: TabMeta, pin: Option<Arc<Pin>>) {
        self.pin = pin;
        self.space = meta.space;
        self.tier = meta.tier;
        self.last_seen = meta.last_seen;
        self.session.borrow_mut().set_pinned(meta.tier.fixed());
    }
}

impl BrowserTab {
    fn workspace_entry(&self) -> Option<SavedTab> {
        self.with_entry(|entry| entry.workspace_entry())
    }

    pub(super) fn saved(&self) -> Option<SavedTab> {
        self.with_entry(|entry| entry.saved())
    }
}

impl BrowserWindow {
    /// 同一页在一轮加载中可能连续修改标题、网址与图标。合并恢复点的构造，
    /// 访问日志仍逐条记录。主动切换、用户操作和关闭窗口始终立即保存。
    pub(super) fn persist_metadata(&mut self, changed: bool, now: Instant, cx: &Context<Self>) {
        if self.workspace_file.is_none() || self.dragging_resize() {
            return;
        }
        if let Some(due) = self.metadata_due {
            if now >= due {
                self.persist_workspace();
            }
        } else if changed {
            let delay = Duration::from_millis(300);
            self.metadata_due = Some(now + delay);
            let wake = self.wake_tx.clone();
            let timer = cx.background_executor().timer(delay);
            cx.background_executor()
                .spawn(async move {
                    timer.await;
                    let _ = wake.try_send(());
                })
                .detach();
        }
    }

    pub(super) fn persist_workspace(&mut self) {
        self.metadata_due = None;
        if let Some(file) = &self.workspace_file {
            let mut workspace = self.workspace.clone();
            if let Some(drag) = &self.resizing_pane {
                workspace.current_mut().split.clone_from(drag.original());
            }
            workspace.set_component_config(self.saved_component_config());
            file.save(
                workspace,
                self.tabs
                    .iter()
                    .filter_map(BrowserTab::workspace_entry)
                    .collect(),
            );
        }
    }

    pub(super) fn active_profile(&self) -> u64 {
        self.workspace.current().profile
    }

    pub(super) fn profile_dir(&self, id: u64) -> Option<PathBuf> {
        crate::shell::profiles::profile_dir(&self.workspace, self.locations.as_ref(), id)
    }

    pub(super) fn use_profile(&mut self, id: u64, _window: &Window, cx: &mut Context<Self>) {
        let result = crate::shell::profiles::Profiles {
            workspace: &self.workspace,
            locations: self.locations.as_ref(),
            timeline: self.timeline.as_ref(),
            wake_tx: &self.wake_tx,
            profiles: &mut self.profiles,
            cookies: &mut self.cookies,
            protections: &mut self.protections,
            downloads: &self.downloads.list,
            little: self.little.is_some(),
        }
        .activate(id);
        for warning in result.warnings {
            self.toast(warning, cx);
        }
        if result.bind_unused {
            for tab in self.tabs.iter().filter(|t| t.profile == id) {
                tab.session.borrow_mut().bind_unused_profile(&self.cookies);
            }
        }
    }

    pub(super) fn fresh_tab(&mut self, url: String, tier: Tier) -> SavedTab {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        SavedTab {
            id,
            space: self.workspace.active,
            profile: self.active_profile(),
            tier,
            pin: if matches!(tier, Tier::Pinned(_)) {
                Pin::new(&url)
            } else {
                None
            },
            url,
            title: String::new(),
            last_seen: now_ms(),
        }
    }

    pub(super) fn restore_session(
        &mut self,
        tabs: Vec<SavedTab>,
        initial_urls: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.little.is_none() {
            for tab in tabs {
                self.push_tab(tab, false, Opening::default(), true, window, cx);
            }
            self.next_tab_id = self.next_tab_id.max(
                self.workspace
                    .archive
                    .iter()
                    .map(|entry| entry.tab.id.saturating_add(1))
                    .max()
                    .unwrap_or(1),
            );
        }
        if initial_urls.is_empty() {
            self.show_space(window, cx);
        } else {
            for (index, url) in initial_urls.into_iter().enumerate() {
                let first = index == 0;
                self.open_tab_from(url, first, Opening::direct(first), window, cx);
            }
        }
        self.check_archive(window, cx);
    }

    pub(super) fn tab_index(&self, id: u64) -> Option<usize> {
        self.tab_scope().tab_index(id)
    }

    pub(super) fn tab_in_scope(&self, index: usize) -> bool {
        self.tab_scope().tab_in_scope(index)
    }

    #[cfg(test)]
    pub(super) fn current_indices(&self) -> Vec<usize> {
        self.tab_scope().current_indices()
    }

    pub(super) fn switch_space(&mut self, space: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.active == space
            || self.little.is_some()
            || !self.workspace.spaces.iter().any(|s| s.id == space)
        {
            return;
        }
        self.dismiss_peek(window, cx);
        self.exit_active_fullscreen(window, cx);
        self.workspace.active = space;
        self.change_scope(window, cx);
    }

    pub(super) fn switch_profile(
        &mut self,
        profile: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if profile == self.active_profile()
            || !self.workspace.profiles.iter().any(|p| p.id == profile)
        {
            return;
        }
        self.dismiss_peek(window, cx);
        self.exit_active_fullscreen(window, cx);
        let current = self.workspace.current_mut();
        current.profile = profile;
        current.selected = None;
        current.split.panes.clear();
        self.change_scope(window, cx);
    }

    fn change_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 同账号共享收藏 ID，切换后不能把旧空间的拖动落到新空间。
        cx.stop_active_drag(window);
        self.set_tab_drop_slot(None, cx);
        // 同账号的收藏会跨空间复用标签，网站防护的来源仅属于打开它的空间。
        for tab in &mut self.tabs {
            if matches!(tab.tier, Tier::Favorite(_))
                && let Some(page) = &mut tab.settings
            {
                page.forget_source();
            }
        }
        self.resizing_pane = None;
        self.journal = Default::default();
        self.commands = Default::default();
        self.use_profile(self.active_profile(), window, cx);
        self.show_space(window, cx);
    }

    fn show_space(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.tab_scope().space_selection() {
            self.activate(index, window, cx);
        } else {
            self.open_tab(START_URL.to_owned(), true, window, cx);
        }
    }

    pub(super) fn activate_nearby(
        &mut self,
        old: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.tab_scope().nearby_selection(old) {
            Some(index) if index == self.active => {
                self.sync_visibility(window, cx);
                self.persist_workspace();
                cx.notify();
            }
            Some(index) => self.activate(index, window, cx),
            None => self.open_tab(START_URL.to_owned(), true, window, cx),
        }
    }

    pub(super) fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.switcher.state.activated(self.tabs[index].id);
        self.reveal_tab = true;
        self.active = index;
        let tab = &mut self.tabs[index];
        tab.last_seen = now_ms();
        self.workspace.remember_selection(tab.meta());
        self.sync_visibility(window, cx);
        let url = self.tabs[index].session.borrow().url().to_owned();
        self.url_editor.reset_to(&url);
        if url == START_URL && !self.split_active() && self.address_available(window) {
            self.focus_address_bar(window, cx);
        } else {
            self.focus_active_page(window, cx);
        }
        self.sync_window_meta(window);
        self.discard_background_tabs(window, cx);
        self.persist_workspace();
        cx.notify();
    }

    pub(super) fn sync_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 先确定每栏尺寸，再唤醒休眠标签，首帧媒体查询就能读到对应分栏宽度。
        self.sync_active_viewport(window, cx);
        let color = self.workspace.current().color;
        for i in 0..self.tabs.len() {
            let visible = self.tab_visible(i);
            match (visible, self.tabs[i].hidden_since.is_some()) {
                (true, true) => {
                    self.show_tab(i, window, cx);
                    self.tabs[i].last_seen = now_ms();
                    self.schedule_frame_if_needed(i, window, cx);
                }
                (false, false) => self.mark_tab_hidden(i, window, cx),
                _ => {}
            }
            if visible {
                self.tabs[i].session.borrow_mut().set_start_color(color);
            }
        }
    }

    /// 关闭固定项时保留入口；只有显式取消固定才会将它改成 Today。
    pub(super) fn leave_fixed(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = self.tabs[index].id;
        let next = self.tab_scope().after_leaving_fixed(index);
        self.workspace.current_mut().split.remove(id);
        if index == self.active {
            if let Some(other) = next {
                self.select_tab(other, window, cx);
            } else {
                self.open_tab(START_URL.to_owned(), true, window, cx);
            }
        } else {
            self.sync_visibility(window, cx);
            self.persist_workspace();
        }
        let _ = self.tabs[index].session.borrow_mut().request_early_freeze();
        cx.notify();
    }

    pub(super) fn change_tier(&mut self, id: u64, tier: Tier, cx: &mut Context<Self>) {
        let Some(index) = self.tab_scope().scoped_index(id) else {
            return;
        };
        match desk::change_tier(&mut self.workspace, &mut self.tabs, index, tier, now_ms()) {
            Ok(true) => {
                // 任一成员移入文件夹都可能改变整组在虚拟列表中的位置。
                self.reveal_tab |= index == self.active
                    || (self.split_active() && self.workspace.current().split.contains(id));
                self.persist_workspace();
                cx.notify();
            }
            Ok(false) => {}
            Err(message) => self.toast(message, cx),
        }
    }

    pub(super) fn favorite_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(index) = self.tab_scope().scoped_index(id) else {
            return;
        };
        match desk::favorite_tier(&mut self.workspace, &self.tabs[index]) {
            Ok(tier) => self.change_tier(id, tier, cx),
            Err(message) => self.toast(message, cx),
        }
    }

    pub(super) fn favorite_index(&self, id: u64) -> Option<usize> {
        self.tab_scope().favorite_index(id)
    }

    pub(super) fn select_favorite(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.favorite_index(id) {
            self.select_tab(index, window, cx);
        } else if let Some(f) = self.workspace.favorites.iter().find(|f| f.id == id) {
            let tab = self.fresh_tab(f.url.clone(), Tier::Favorite(id));
            let index = self.push_tab(tab, false, Opening::default(), true, window, cx);
            self.select_tab(index, window, cx);
        }
    }

    pub(super) fn check_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(message) = self.workspace_file.as_ref().and_then(WorkspaceFile::error) {
            self.toast(message, cx);
        }
        if let Some(error) = self
            .profiles
            .values()
            .find_map(BrowserCookies::persistence_error)
        {
            self.toast(error, cx);
        }
        if self.little.is_some() || self.archive_check.is_some_and(|d| d > Instant::now()) {
            return false;
        }
        let Some(mut check) = ArchiveCheck::new(self.workspace.archive_after, now_ms()) else {
            return false;
        };
        let mut due = Vec::new();
        for (i, tab) in self.tabs.iter().enumerate() {
            if check.due(tab.meta(), tab.hidden_since.is_some(), || {
                tab.session.borrow_mut()
            }) {
                due.push(i);
            }
        }
        let mut changed = false;
        for i in due.into_iter().rev() {
            if check.archive(
                &mut self.workspace,
                self.tabs[i].saved(),
                self.tabs[i].settings.is_some(),
            ) {
                self.remove_tab(i, window, cx);
                changed = true;
            }
        }
        let delay = check.delay();
        self.archive_check = Some(Instant::now() + delay);
        let wake = self.wake_tx.clone();
        let timer = cx.background_executor().timer(delay);
        cx.background_executor()
            .spawn(async move {
                timer.await;
                let _ = wake.try_send(());
            })
            .detach();
        if changed {
            self.persist_workspace();
        }
        changed
    }

    pub(super) fn restore_archived(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mut tab) = desk::take_archived(&mut self.workspace, id, now_ms()) else {
            return;
        };
        tab.id = self.next_tab_id;
        let index = self.push_tab(tab, false, Opening::default(), true, window, cx);
        self.select_tab(index, window, cx);
    }
}
