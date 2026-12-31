//! 标签由稳定 ID 寻址。页面休眠、作用域和焦点在改变选择时一起同步。

use std::time::Instant;
use verve_browser::discard::{ExistingTab, InitialLoad, Policy};
use verve_browser::page_guest::{Opening, TabInit};
use verve_browser::shell::components::{Component, Resolved, TOP_ROW_HEIGHT};
#[cfg(feature = "devtools")]
use verve_browser::shell::console::ConsoleDock;
#[cfg(feature = "devtools")]
use verve_browser::shell::layout::FRAME_PAD;
use verve_browser::shell::layout::WindowLayout;
use verve_browser::shell::tabs::TabInfo;
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::{Pin, SavedTab, Tier, now_ms};

use super::browser::{Browser, Tab};

#[cfg(test)]
fn layout(
    components: &Resolved,
    little: bool,
    fullscreen: bool,
    tools_height: f32,
) -> WindowLayout {
    layout_with_tools(components, little, fullscreen, [tools_height, 0., 0., 0.])
}

fn layout_with_tools(
    components: &Resolved,
    little: bool,
    fullscreen: bool,
    [tools_height, tools_top, tools_left, tools_right]: [f32; 4],
) -> WindowLayout {
    if little || fullscreen {
        return WindowLayout {
            fullscreen,
            ..Default::default()
        };
    }
    WindowLayout {
        sidebar: components.left,
        right_sidebar: components.right,
        top_extra: components.top_extra(),
        fullscreen,
        tools_height,
        tools_top,
        tools_left,
        tools_right,
    }
}

impl Browser {
    /// 启动预排、分屏和整窗绘制都用同一份有效尺寸。窄窗暂收的面板不改用户配置。
    pub(super) fn component_layout(&self, size: (f32, f32)) -> (Resolved, WindowLayout) {
        #[cfg(feature = "devtools")]
        let vertical_tools = match self.console_dock() {
            Some(ConsoleDock::Bottom | ConsoleDock::Top) => self.console_height_for(size.1),
            _ => 0.,
        };
        #[cfg(not(feature = "devtools"))]
        let vertical_tools = 0.;
        let mut components = self
            .component_config()
            .resolve((size.0, (size.1 - vertical_tools).max(0.)));
        // 高度不足一行时，滚动也无法看清完整地址。让标题栏接管，避免两个输入框共用焦点。
        if components.top_extra() < TOP_ROW_HEIGHT {
            components.top.retain(|&item| item != Component::Address);
        }
        #[cfg(feature = "devtools")]
        let tools = match self.console_dock() {
            Some(ConsoleDock::Bottom) => [vertical_tools, 0., 0., 0.],
            Some(ConsoleDock::Top) => [0., vertical_tools, 0., 0.],
            Some(ConsoleDock::Left) => {
                let avail_w = (size.0
                    - components.left.unwrap_or_default()
                    - components.right.unwrap_or_default()
                    - 2. * FRAME_PAD
                    - 2.)
                    .max(0.);
                [0., 0., self.console_width_for(avail_w), 0.]
            }
            Some(ConsoleDock::Right) => {
                let avail_w = (size.0
                    - components.left.unwrap_or_default()
                    - components.right.unwrap_or_default()
                    - 2. * FRAME_PAD
                    - 2.)
                    .max(0.);
                [0., 0., 0., self.console_width_for(avail_w)]
            }
            None => [0.; 4],
        };
        #[cfg(not(feature = "devtools"))]
        let tools = [0.; 4];
        let frame = layout_with_tools(&components, self.is_little(), self.fullscreen, tools);
        (components, frame)
    }

    pub(super) fn window_layout(&self) -> WindowLayout {
        self.component_layout(self.window_size).1
    }

    pub(super) fn allocate_tab_id(&mut self) -> u64 {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    pub(super) fn push_saved(&mut self, tab: SavedTab) -> u64 {
        self.insert_tab(tab, InitialLoad::Deferred, Opening::default())
    }

    fn insert_tab(&mut self, tab: SavedTab, load: InitialLoad, opening: Opening) -> u64 {
        let load = if self.measured {
            load
        } else {
            InitialLoad::Deferred
        };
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
            dark: self.dark.get(),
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
            opening,
            self.console.log_for(meta.profile),
        );
        #[cfg(not(feature = "devtools"))]
        let session = init.open(&self.workspace, meta.tier, tab.title, lazy, opening);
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
            hover_url: String::new(),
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
    pub(super) fn push_tab(&mut self, url: String, tier: Tier, opening: Opening) -> u64 {
        let tab = self.fresh_tab(url, tier);
        self.insert_tab(tab, InitialLoad::Foreground, opening)
    }

    /// 分屏、收藏先保留位置，由 refresh_visibility 提交最终视口后再加载。
    pub(super) fn push_deferred(&mut self, url: String, tier: Tier) -> u64 {
        let tab = self.fresh_tab(url, tier);
        self.push_saved(tab)
    }

    pub(super) fn push_background(&mut self, url: String, opening: Opening) -> u64 {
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
        self.insert_tab(tab, load, opening)
    }

    pub(super) fn open(&mut self, url: String, user_activated: bool) {
        self.open_from(url, Opening::direct(user_activated));
    }

    /// 打开新标签页，`opening` 说明由哪个网页发起、提交了什么。
    pub(super) fn open_from(&mut self, url: String, opening: Opening) {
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
        self.push_tab(url, Tier::Today, opening);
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
        if self.current().session.url() == START_URL
            && !self.model().split_active()
            && (self.is_little() || self.workspace.components.is_visible(Component::Address))
        {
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
            let corners = self.page_corners(i);
            let tab = &mut self.tabs[i];
            tab.surface.viewport_corners = corners;
            if !self.panes.dragging() && self.sidebar_drag.is_none() {
                tab.set_viewport((w, h, self.scale));
            }
        }
        let now = Instant::now();
        let color = self.workspace.current().color;
        for i in 0..self.tabs.len() {
            let visible = self.measured && self.model().tab_visible(i);
            let tab = &mut self.tabs[i];
            // 唤醒已丢弃的起始页之前确定工作区颜色，避免用旧颜色加载后再排版。
            if visible {
                tab.session.set_start_color(color);
            }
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
                    // 进程页恢复时会重发完整快照，宿主无需保留后台图块。
                    #[cfg(feature = "renderer-process")]
                    if tab
                        .surface
                        .list
                        .as_deref()
                        .is_some_and(verve_browser::page_guest::is_projected_frame)
                    {
                        tab.new_document();
                        continue;
                    }
                    tab.pixels = Default::default();
                    tab.paint_failed = false;
                    tab.paint_needed = false;
                    tab.surface.open_select = None;
                }
                _ => {}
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

    #[cfg(feature = "renderer-process")]
    pub(super) fn renderer_exited(&mut self, index: usize) {
        let id = self.tabs[index].meta.id;
        // 来源页退出不能连带关闭仍在工作的预览。
        if self.model().peek_parent() == Some(id) {
            self.keep_peek();
        }
        if self.tabs[index].meta.tier.fixed() {
            if self.model().tab_in_scope(index) {
                self.close(id);
            } else {
                self.workspace.forget_tab(id);
                self.persist_workspace();
            }
            // 保留固定入口，清空旧文档和画面，选择时再恢复。
            let tab = &mut self.tabs[index];
            tab.session.discard_exited_renderer();
            tab.new_document();
        } else if !self.model().tab_in_scope(index) {
            self.remove_tab(index);
            self.persist_workspace();
        } else if self.tabs.len() == 1 {
            self.remove_tab(index);
            self.open(START_URL.into(), true);
        } else {
            self.close(id);
        }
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
        if self.model().peek_parent() == Some(id) {
            self.dismiss_peek();
        }
        let Some(index) = self.model().scoped_index(id) else {
            return;
        };
        if self.workspace.current().split.contains(id) {
            self.cancel_pane_drag();
        }
        if tier.fixed() {
            self.leave_fixed(index);
            return;
        }
        let return_to = match tier {
            Tier::Peek { parent } => Some(parent),
            _ if self.active == index => self
                .model()
                .active_pane_neighbor(index)
                .map(|i| self.tabs[i].meta.id)
                .or(self.tabs[index].return_to),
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
    let mut workspace = verve_browser::workspace::Workspace::default();
    workspace.sidebar_open = true;
    let size = (720., 620.);
    let components = workspace.component_config().resolve(size);
    let little = layout(&components, true, false, 0.);
    assert_eq!(
        little.initial_size(size),
        WindowLayout::default().content_size(size)
    );
    assert_eq!(
        little.content_origin(),
        WindowLayout::default().content_origin()
    );
    assert_eq!(
        layout(&components, false, false, 0.).sidebar,
        Some(workspace.sidebar_width)
    );
}

#[test]
fn custom_panels_reserve_their_own_space_only_on_the_main_desktop() {
    use verve_browser::shell::components::{Config, Dock};
    let mut config = Config::default();
    config.place(Component::Tabs, Dock::Right, None);
    config.set_visible(Component::TabBar, true);
    let size = (1200., 800.);
    let components = config.resolve(size);
    let desktop = layout(&components, false, false, 150.);
    assert_eq!(desktop.content_origin(), (253., 77.));
    assert_eq!(desktop.content_size(size), (694., 564.));
    let fullscreen = layout(&components, false, true, 150.);
    assert_eq!(fullscreen.content_origin(), (0., 0.));
    assert_eq!(fullscreen.content_size(size), size);
    let little = layout(&components, true, false, 150.);
    assert_eq!(
        little.content_size(size),
        WindowLayout::default().content_size(size)
    );
    let narrow = layout(&config.resolve((480., 360.)), false, false, 0.);
    assert_eq!(narrow.right_sidebar, None);
    assert!(config.right_open);
    assert_eq!(config.dock(Component::Tabs), Dock::Right);
}
