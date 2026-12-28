//! 标签由稳定 ID 寻址。页面休眠、作用域和焦点在改变选择时一起同步。

use std::time::Instant;
use verve_browser::discard::{ExistingTab, InitialLoad, Policy};
use verve_browser::page_guest::TabInit;
use verve_browser::shell::layout::WindowLayout;
use verve_browser::shell::tabs::TabInfo;
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::{Pin, SavedTab, Tier, Workspace, now_ms};

use super::browser::{Browser, Tab};

fn layout(workspace: &Workspace, little: bool, fullscreen: bool) -> WindowLayout {
    WindowLayout {
        sidebar: (!little && workspace.sidebar_open).then_some(workspace.sidebar_width),
        fullscreen,
        tools_height: 0.,
    }
}

impl Browser {
    pub(super) fn window_layout(&self) -> WindowLayout {
        let frame = layout(&self.workspace, self.is_little(), self.fullscreen);
        #[cfg(feature = "devtools")]
        let frame = WindowLayout {
            tools_height: self.console_height(),
            ..frame
        };
        frame
    }

    pub(super) fn allocate_tab_id(&mut self) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    pub(super) fn push_saved(&mut self, tab: SavedTab) -> u64 {
        self.insert_tab(tab, InitialLoad::Deferred, false)
    }

    fn insert_tab(&mut self, tab: SavedTab, load: InitialLoad, user_activated: bool) -> u64 {
        let visible = load == InitialLoad::Foreground;
        let lazy = load == InitialLoad::Deferred;
        self.next_tab_id = self.next_tab_id.max(tab.id.saturating_add(1));
        let layout = self.window_layout();
        let (w, h) = layout.initial_size(self.window_size);
        let viewport = (w, h, self.scale);
        let meta = tab.meta();
        let init = TabInit {
            id: meta.id,
            url: tab.url,
            viewport,
            dark: self.dark,
            visible,
            measurer: self.fonts.clone(),
            cookies: self
                .profiles
                .get(&meta.profile)
                .cloned()
                .unwrap_or_default(),
            remote_fonts: true,
            wake: self.wake.clone(),
        };
        #[cfg(feature = "devtools")]
        let session = init.open_with_console(
            &self.workspace,
            meta.tier,
            tab.title,
            lazy,
            user_activated,
            self.console.log_for(meta.profile),
        );
        #[cfg(not(feature = "devtools"))]
        let session = init.open(&self.workspace, meta.tier, tab.title, lazy, user_activated);
        let mut surface = verve_browser::shell::surface::SoftwareSurface::default();
        let origin = layout.content_origin().into();
        surface.set_window_origin(origin);
        self.tabs.push(Tab {
            meta,
            session,
            surface,
            pin: tab.pin,
            viewport,
            origin,
            settings_site: None,
            return_to: None,
            boost: Default::default(),
            frames: Default::default(),
            mouse: Default::default(),
            hidden_since: (!visible).then(Instant::now),
            pixels: Default::default(),
            live: None,
            paint_needed: visible,
            paint_failed: false,
        });
        meta.id
    }

    fn fresh_tab(&mut self, url: String, tier: Tier) -> SavedTab {
        SavedTab {
            id: self.allocate_tab_id(),
            space: self.workspace.active,
            profile: self.workspace.current().profile,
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

    /// 未经用户手势的前台页也立即加载，避免先休眠再唤醒时获得新的用户激活。
    pub(super) fn push_tab(&mut self, url: String, tier: Tier, user_activated: bool) -> u64 {
        let tab = self.fresh_tab(url, tier);
        self.insert_tab(tab, InitialLoad::Foreground, user_activated)
    }

    /// 分屏、收藏先保留位置，由 refresh_visibility 提交最终视口后再加载。
    pub(super) fn push_deferred(&mut self, url: String, tier: Tier) -> u64 {
        let tab = self.fresh_tab(url, tier);
        self.push_saved(tab)
    }

    pub(super) fn push_background(&mut self, url: String, user_activated: bool) -> u64 {
        let tab = self.fresh_tab(url, Tier::Today);
        let existing = self.tabs.iter().map(|other| {
            ExistingTab::compare(
                (tab.profile, &tab.url),
                (other.meta.profile, other.session.url()),
                other.hidden_since.is_some()
                    && other.session.internal_page().is_none()
                    && !other.session.is_discarded(),
            )
        });
        let load = Policy::default().initial_load(false, existing);
        self.insert_tab(tab, load, user_activated)
    }

    pub(super) fn open(&mut self, url: String, user_activated: bool) {
        if self.is_little() {
            if !self.tabs.is_empty() {
                self.navigate(verve_browser::shell::navigation::Navigation::Address(&url));
                return;
            }
        } else if let Some(section) = verve_browser::url_bar::InternalPage::parse(&url) {
            self.open_internal(section);
            return;
        }
        if self.model().peek_parent().is_some() {
            self.dismiss_peek();
        }
        self.push_tab(url, Tier::Today, user_activated);
        self.activate(self.tabs.len() - 1);
    }

    pub(super) fn select(&mut self, id: u64) {
        let Some(index) = self.model().tab_index(id) else {
            return;
        };
        if index == self.active {
            return;
        }
        if !self.model().tab_in_scope(index) {
            self.switch_space(self.tabs[index].meta.space);
        }
        if self.model().peek_parent().is_some() {
            self.dismiss_peek();
        }
        if let Some(index) = self
            .model()
            .tab_index(id)
            .filter(|&i| self.model().tab_in_scope(i))
        {
            self.activate(index);
        }
    }

    pub(super) fn activate(&mut self, index: usize) {
        if !self.model().tab_in_scope(index) {
            return;
        }
        self.dismiss_popups();
        if self.boosts_open() {
            self.close_boosts();
        }
        if index != self.active {
            self.exit_page_fullscreen();
            if let Some(previous) = self.tabs.get_mut(self.active) {
                previous.cancel_drag();
            }
        }
        self.active = index;
        let tab = &mut self.tabs[index];
        tab.meta.last_seen = now_ms();
        self.switcher.activated(tab.meta.id);
        self.workspace.remember_selection(tab.meta);
        self.refresh_visibility();
        if self.current().session.url() == START_URL && !self.model().split_active() {
            self.focus_address();
        } else {
            self.focus_page();
        }
        self.persist_workspace();
    }

    /// 首次唤醒休眠标签前就写入分栏宽度，避免其首段脚本看到整窗尺寸。
    pub(super) fn refresh_visibility(&mut self) {
        let size = self.window_size;
        let content = self.window_layout().content_size(size);
        for (i, (w, h)) in self.model().pane_viewports(size, content, self.scale) {
            let corners = self.model().page_corners(i);
            let tab = &mut self.tabs[i];
            tab.surface.viewport_corners = corners;
            if !self.panes.dragging() {
                tab.set_viewport((w, h, self.scale));
            }
        }
        let now = Instant::now();
        let color = self.workspace.current().color;
        for i in 0..self.tabs.len() {
            let visible = self.model().tab_visible(i);
            let tab = &mut self.tabs[i];
            match (visible, tab.hidden_since.is_some()) {
                (true, true) => {
                    tab.hidden_since = None;
                    tab.meta.last_seen = now_ms();
                    tab.session.set_visible(true);
                    tab.paint_needed = true;
                }
                (false, false) => {
                    tab.hidden_since = Some(now);
                    tab.cancel_drag();
                    tab.session.set_visible(false);
                    tab.pixels = Default::default();
                    tab.paint_failed = false;
                    tab.paint_needed = false;
                    tab.surface.open_select = None;
                }
                _ => {}
            }
            if visible {
                tab.session.set_start_color(color);
            }
        }
        self.archive_check = None;
        self.sync_focus();
    }

    pub(super) fn remove_tab(&mut self, index: usize) {
        if index == self.active {
            self.exit_page_fullscreen();
            self.dismiss_popups();
            if self.boosts_open() {
                self.close_boosts();
            }
        }
        let mut tab = self.tabs.remove(index);
        self.switcher.closed(tab.meta.id);
        self.workspace.forget_tab(tab.meta.id);
        self.active = if self.active == index {
            self.tabs.len()
        } else {
            self.active.saturating_sub(usize::from(index < self.active))
        };
        tab.session.close();
    }

    pub(super) fn close(&mut self, id: u64) {
        let Some(index) = self
            .model()
            .tab_index(id)
            .filter(|&i| self.model().tab_in_scope(i))
        else {
            return;
        };
        let tier = self.tabs[index].meta.tier;
        if tier.fixed() {
            self.leave_fixed(index);
            return;
        }
        if self.model().peek_parent() == Some(id) {
            self.dismiss_peek();
        }
        let Some(index) = self.model().tab_index(id) else {
            return;
        };
        let return_to = match tier {
            Tier::Peek { parent } => Some(parent),
            _ if self.active == index => self.tabs[index].return_to,
            _ => None,
        };
        if self.tabs.len() == 1 && self.workspace.spaces.len() == 1 {
            // Rune 在关闭请求与窗口销毁间仍可能绘制一帧。直到 on_close 再释放最后的会话。
            self.closing = true;
            (self.wake)();
            return;
        }
        self.remove_tab(index);
        let next = return_to
            .and_then(|id| self.model().tab_index(id))
            .filter(|&i| self.model().tab_in_scope(i))
            .or_else(|| self.model().nearby_selection(index));
        match next {
            Some(i) if i == self.active => {
                self.refresh_visibility();
                self.persist_workspace();
            }
            Some(i) => self.activate(i),
            None => self.open(START_URL.into(), true),
        }
    }

    pub(super) fn switch_space(&mut self, id: u64) {
        if self.is_little()
            || id == self.workspace.active
            || !self.workspace.spaces.iter().any(|s| s.id == id)
        {
            return;
        }
        self.dismiss_peek();
        self.exit_page_fullscreen();
        self.workspace.active = id;
        self.change_scope();
    }

    pub(super) fn switch_profile(&mut self, id: u64) {
        if self.is_little()
            || id == self.workspace.current().profile
            || !self.workspace.profiles.iter().any(|p| p.id == id)
        {
            return;
        }
        self.dismiss_peek();
        self.exit_page_fullscreen();
        let space = self.workspace.current_mut();
        space.profile = id;
        space.selected = None;
        space.split.panes.clear();
        self.change_scope();
    }

    fn change_scope(&mut self) {
        self.cancel_pane_drag();
        self.cancel_switcher();
        self.journal = Default::default();
        self.prompt = Default::default();
        self.sidebar = Default::default();
        for tab in &mut self.tabs {
            if matches!(tab.meta.tier, Tier::Favorite(_)) {
                tab.settings_site = None;
                tab.return_to = None;
            }
        }
        self.use_profile(self.workspace.current().profile);
        #[cfg(feature = "devtools")]
        self.sync_console_profile();
        self.show_space();
    }

    pub(super) fn show_space(&mut self) {
        if let Some(i) = self.model().space_selection() {
            self.activate(i);
        } else {
            self.open(START_URL.into(), false);
        }
    }
}

#[test]
fn little_starts_at_the_rendered_width_even_when_the_main_sidebar_is_open() {
    let mut workspace = Workspace::default();
    workspace.sidebar_open = true;
    let size = (720., 620.);
    let little = layout(&workspace, true, false);
    assert_eq!(
        little.initial_size(size),
        WindowLayout::default().content_size(size)
    );
    assert_eq!(
        little.content_origin(),
        WindowLayout::default().content_origin()
    );
    assert_eq!(
        layout(&workspace, false, false).sidebar,
        Some(workspace.sidebar_width)
    );
}
