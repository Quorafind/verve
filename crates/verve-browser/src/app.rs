//! Root GPUI multi-tab browser window (`BrowserWindow`).

mod boosts;
mod commands;
mod components;
mod context_menu;
#[cfg(feature = "devtools")]
mod control;
mod desk;
mod devtools;
mod journal;
pub mod little;
mod panes;
mod pins;
mod render;
mod resize;
mod settings;
mod sidebar;
mod sidebar_menu;
mod switcher;

use crate::shell::frame::FrameScheduler;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{ClipboardItem, Context, Entity, FocusHandle, KeyDownEvent, Window};
use verve_layout::TextMeasurer;
use verve_page::{HoverNotice, PageInput};
use verve_webview::{DomView, GpuiMeasurer, white};

use crate::address_bar::{AddressKeyOutcome, UrlEditor};
use crate::cookies::BrowserCookies;
use crate::discard::{self, Background, MAX_LIVE_HIDDEN_TABS, Policy, SURFACE_RELEASE_DELAY};
use crate::locations::Locations;
use crate::page_guest::{TabAction, TabInit, TabSession};
use crate::shell::components::{Dock, Edit, Editor};
use crate::shell::keys::KeyInput;
use crate::shell::layout::{self, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, WindowLayout};
#[cfg(test)]
use crate::shell::layout::{DEFAULT_SIDEBAR_WIDTH, FRAME_PAD};
use crate::shell::navigation::{Navigation, NavigationOutcome, window_title};
use crate::shell::tabs::{self, TabInfo, TabMeta, Tabs};
use crate::timeline::TimelineWorker;
use crate::ui::keys::handle_key;
use crate::ui::palette::{Palette, PaletteEvent};
use crate::url_bar::START_URL;
use crate::workspace::{Pin, SavedTab, Tier, Workspace, WorkspaceFile, now_ms};

/// Deferred allocator purge delay after retiring a tab isolate so abandoned mimalloc segments from
/// the exiting thread are reclaimed back to the OS once teardown completes.
const DEFERRED_PURGE_DELAY: Duration = Duration::from_millis(350);

/// Foreground idle delay before returning undrawn/retired sprite-atlas textures and UI allocator
/// pages back to the OS.
const UI_IDLE_TRIM_DELAY: Duration = Duration::from_secs(2);

/// Periodic UI-thread allocator purge cadence during continuous foreground activity (such as live
/// video playback where frames keep arriving faster than [`UI_IDLE_TRIM_DELAY`]).
const UI_ACTIVE_PURGE_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum time to hold back intermediate viewport resizes while the OS window settles into or
/// out of fullscreen (avoids reflowing once for hidden chrome and a second time for monitor size).
const FULLSCREEN_SETTLE_TIMEOUT: Duration = Duration::from_millis(150);

struct BrowserTab {
    id: u64,
    settings: Option<Box<settings::Page>>,
    space: u64,
    profile: u64,
    tier: Tier,
    pin: Option<Arc<Pin>>,
    last_seen: u64,
    boost: boosts::AppliedBoost,
    session: Rc<RefCell<TabSession>>,
    view: Entity<DomView>,
    frames: FrameScheduler,
    hidden_since: Option<Instant>,
    surface_released: bool,
    /// Latest hovered link URL written synchronously by `DomView::on_hover` without borrowing GPUI.
    hover_url: Rc<RefCell<String>>,
    rendered_hover_url: String,
    last_viewport: (f32, f32),
    fullscreen: bool,
}

impl TabInfo for BrowserTab {
    fn meta(&self) -> TabMeta {
        TabMeta {
            id: self.id,
            space: self.space,
            profile: self.profile,
            tier: self.tier,
            last_seen: self.last_seen,
        }
    }
}

/// Top-level GPUI view hosting tabs, navigation chrome, address bar, and the active [`DomView`].
pub struct BrowserWindow {
    workspace: Workspace,
    data_dir: Option<PathBuf>,
    locations: Option<Locations>,
    settings: settings::Settings,
    switcher: switcher::Switcher,
    protections: HashMap<u64, crate::protection::Settings>,
    workspace_file: Option<WorkspaceFile>,
    metadata_due: Option<Instant>,
    profiles: HashMap<u64, BrowserCookies>,
    timeline: Option<TimelineWorker>,
    journal: journal::Journal,
    little: Option<little::Little>,
    boost_panel: boosts::BoostPanel,
    palette: Entity<Palette>,
    commands: commands::CommandBar,
    page_menu: Option<context_menu::PageMenu>,
    component_editor: Editor,
    component_focus: FocusHandle,
    component_return_focus: Option<(u64, gpui::WeakFocusHandle)>,
    sidebar_menu: Option<crate::shell::sidebar::SidebarMenu>,
    sidebar_menu_scroll: gpui::ScrollHandle,
    sidebar_slider: Option<crate::shell::sidebar::Slider>,
    /// 菜单接收的按键即使已关闭菜单，也要拦住对应的 keyup。
    menu_key: Option<String>,
    resizing_pane: Option<resize::PaneDrag>,
    pane_drop: Option<(u64, bool)>,
    swipe: panes::Swipe,
    archive_check: Option<Instant>,
    notice: Option<(String, Instant)>,
    tabs: Vec<BrowserTab>,
    active: usize,
    next_tab_id: u64,
    address_focus: FocusHandle,
    url_editor: UrlEditor,
    measurer: Arc<dyn TextMeasurer>,
    gpui_measurer: Arc<GpuiMeasurer>,
    cookies: BrowserCookies,
    wake_tx: async_channel::Sender<()>,
    dark: bool,
    scale: f32,
    rendered_win_title: String,
    dom_fullscreen: bool,
    /// Whether the left Arc vertical sidebar is currently expanded.
    sidebar_open: bool,
    sidebar_hover: sidebar::Hover,
    sidebar_scroll: [gpui::UniformListScrollHandle; 3],
    address_scroll: gpui::ScrollHandle,
    reveal_address: bool,
    reveal_tab: bool,
    /// Current logical width of the left vertical sidebar in pixels.
    sidebar_width: f32,
    /// 调宽预览不写入工作区，避免网页元数据异步保存把半次拖动落盘。
    resizing_sidebar: Option<resize::SidebarDrag>,
    /// Active insertion slot (`0..=tabs.len()`) highlighted while dragging a tab.
    tab_drop_slot: Option<usize>,
    /// Pending OS fullscreen transition `(target_fullscreen, started_at)`.
    fullscreen_transition: Option<(bool, Instant)>,
    /// When background tabs are discarded, and when a wake-up to look again is already set.
    discard: Policy,
    discard_wake_at: Option<Instant>,
    /// Foreground UI idle trim tracking (releases retired/idle GPU & allocator memory when quiet).
    last_ui_activity: Instant,
    last_ui_purge: Instant,
    ui_idle_trimmed: bool,
    idle_trim_wake_at: Option<Instant>,
    /// Set by deferred timers after closing/discarding/navigating a tab so the UI thread runs an
    /// extra `allocator::purge()` once the retired isolate thread has exited.
    pending_allocator_purge: Arc<AtomicBool>,
    /// Optional loopback CLI control channel receiver attached when `--control` / `--console` is active.
    #[cfg(feature = "devtools")]
    ctl_rx: Option<async_channel::Receiver<crate::ctl::ControlRequest>>,
    /// Embedded bottom-docked `Ctrl+Shift+I` / `F12` DevTools console panel.
    #[cfg(feature = "devtools")]
    devtools: crate::devtools::DevToolsPanel,
}

impl BrowserWindow {
    fn tab_scope(&self) -> Tabs<'_, BrowserTab> {
        Tabs {
            workspace: &self.workspace,
            tabs: &self.tabs,
            active: self.active,
            fullscreen: self.dom_fullscreen,
        }
    }

    /// 测试和嵌入场景默认不读写桌面用户的工作区。
    pub fn new(
        initial_urls: Vec<String>,
        measurer: Arc<GpuiMeasurer>,
        cookies: BrowserCookies,
        wake_tx: async_channel::Sender<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_data_dir(initial_urls, measurer, cookies, wake_tx, window, cx, None)
    }

    pub fn with_data_dir(
        initial_urls: Vec<String>,
        measurer: Arc<GpuiMeasurer>,
        cookies: BrowserCookies,
        wake_tx: async_channel::Sender<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
        data_dir: Option<PathBuf>,
    ) -> Self {
        Self::new_inner(
            initial_urls,
            measurer,
            cookies,
            wake_tx,
            window,
            cx,
            None,
            data_dir,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_inner(
        initial_urls: Vec<String>,
        measurer: Arc<GpuiMeasurer>,
        cookies: BrowserCookies,
        wake_tx: async_channel::Sender<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
        little: Option<little::Little>,
        data_dir: Option<PathBuf>,
    ) -> Self {
        let source = little.as_ref().and_then(|l| l.source.clone());
        Self::build(
            initial_urls,
            measurer,
            cookies,
            wake_tx,
            window,
            cx,
            desk::Launch {
                little,
                data_dir,
                source,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_for_transfer(
        initial_urls: Vec<String>,
        measurer: Arc<GpuiMeasurer>,
        cookies: BrowserCookies,
        wake_tx: async_channel::Sender<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
        data_dir: Option<PathBuf>,
        source: little::Source,
    ) -> Self {
        Self::build(
            initial_urls,
            measurer,
            cookies,
            wake_tx,
            window,
            cx,
            desk::Launch {
                little: None,
                data_dir,
                source: Some(source),
            },
        )
    }

    fn build(
        initial_urls: Vec<String>,
        measurer: Arc<GpuiMeasurer>,
        cookies: BrowserCookies,
        wake_tx: async_channel::Sender<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
        launch: desk::Launch,
    ) -> Self {
        #[cfg(all(windows, feature = "gpu-video"))]
        crate::page_guest::use_window_video();
        let (opened, saved, warning) = launch.open(&wake_tx);
        let palette = cx.new(Palette::new);
        cx.subscribe_in(
            &palette,
            window,
            |this, _, event: &PaletteEvent, window, cx| {
                this.on_palette(event, window, cx);
            },
        )
        .detach();
        let mut browser =
            Self::window_shell(opened, measurer, cookies, wake_tx, window, cx, palette);
        browser.use_profile(browser.active_profile(), window, cx);
        browser.restore_session(saved, initial_urls, window, cx);
        if let Some(warning) = warning {
            browser.toast(warning, cx);
        }
        browser.sync_window_meta(window);
        // 原生窗口已更新尺寸和 DPI。此时立即投递，网页可与本帧宿主绘制并行。
        // render 继续处理侧栏、分屏和全屏切换，TabSession 自动过滤同尺寸通知。
        cx.observe_window_bounds(window, |this, window, cx| {
            this.sync_active_viewport(window, cx);
        })
        .detach();
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.menu_key = None;
                this.dismiss_component_menu(window, cx);
                this.dismiss_sidebar_menu(cx);
                if this.page_menu.take().is_some() {
                    cx.notify();
                }
                this.finish_resize(None, false, window, cx);
            }
        })
        .detach();
        browser
    }

    fn window_shell(
        opened: desk::Opened,
        measurer: Arc<GpuiMeasurer>,
        cookies: BrowserCookies,
        wake_tx: async_channel::Sender<()>,
        window: &Window,
        cx: &mut Context<Self>,
        palette: Entity<Palette>,
    ) -> Self {
        let desk::Launch {
            little,
            data_dir,
            source,
        } = opened.launch;
        let profile = opened.workspace.current().profile;
        let sidebar_open = little.is_none() && opened.workspace.sidebar_open;
        let sidebar_width = opened
            .workspace
            .sidebar_width
            .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
        let dark = matches!(
            window.appearance(),
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        );
        let scale = window.scale_factor();
        let address_focus = cx.focus_handle();
        #[cfg(feature = "devtools")]
        let ctl_rx = little
            .is_none()
            .then(|| crate::ctl::attach_window(wake_tx.clone()))
            .flatten();
        #[cfg(feature = "devtools")]
        let devtools = crate::devtools::DevToolsPanel::new(cx.focus_handle());
        Self {
            profiles: if source.is_some() {
                HashMap::from([(profile, cookies.clone())])
            } else {
                HashMap::new()
            },
            locations: opened.locations,
            settings: settings::Settings::default(),
            switcher: switcher::Switcher::default(),
            protections: HashMap::new(),
            workspace: opened.workspace,
            data_dir,
            workspace_file: opened.file,
            metadata_due: None,
            timeline: opened.timeline,
            little,
            palette,
            commands: Default::default(),
            page_menu: None,
            component_editor: Editor::default(),
            component_focus: cx.focus_handle(),
            component_return_focus: None,
            sidebar_menu: None,
            sidebar_menu_scroll: Default::default(),
            sidebar_slider: None,
            menu_key: None,
            journal: Default::default(),
            boost_panel: boosts::BoostPanel::new(cx.focus_handle()),
            resizing_pane: None,
            pane_drop: None,
            swipe: Default::default(),
            archive_check: None,
            notice: None,
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            address_focus,
            url_editor: UrlEditor::new(START_URL),
            gpui_measurer: Arc::clone(&measurer),
            measurer: measurer as Arc<dyn TextMeasurer>,
            cookies,
            wake_tx,
            dark,
            scale,
            rendered_win_title: String::new(),
            dom_fullscreen: false,
            sidebar_open,
            sidebar_hover: Default::default(),
            sidebar_scroll: Default::default(),
            address_scroll: gpui::ScrollHandle::new(),
            reveal_address: false,
            reveal_tab: true,
            sidebar_width,
            resizing_sidebar: None,
            tab_drop_slot: None,
            fullscreen_transition: None,
            discard: Policy::default(),
            discard_wake_at: None,
            last_ui_activity: Instant::now(),
            last_ui_purge: Instant::now(),
            ui_idle_trimmed: false,
            idle_trim_wake_at: None,
            pending_allocator_purge: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "devtools")]
            ctl_rx,
            #[cfg(feature = "devtools")]
            devtools,
        }
    }
    /// Pumps views, hover URL updates, and events from every live tab isolate onto GPUI.
    pub fn pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = self.pump_devtools();
        if self.tabs.is_empty() {
            return;
        }
        let mut pending = Vec::new();
        #[cfg(feature = "renderer-process")]
        let mut exited = Vec::new();
        let mut save = false;
        for idx in 0..self.tabs.len() {
            let visible = self.tab_visible(idx);
            let is_active = idx == self.active;
            if visible {
                let tab = &mut self.tabs[idx];
                let current = tab.hover_url.borrow();
                if tab.rendered_hover_url != *current {
                    tab.rendered_hover_url.clone_from(&current);
                    changed = true;
                }
            }
            #[cfg(feature = "renderer-process")]
            let source = (
                self.tabs[idx].id,
                self.tabs[idx].session.borrow().generation(),
            );
            let (view_opt, actions) = self.tabs[idx].session.borrow_mut().poll();
            #[cfg(feature = "renderer-process")]
            if matches!(actions.as_slice(), [TabAction::RendererExited]) {
                exited.push(source);
                continue;
            }
            if let Some(page_view) = view_opt
                && visible
            {
                self.tabs[idx].surface_released = false;
                self.note_ui_activity(cx);
                self.apply_page_view(idx, page_view, window, cx);
            }
            for action in actions {
                match action {
                    TabAction::OpenTab { .. } | TabAction::Peek { .. } | TabAction::CommandBar => {
                        if visible {
                            pending.push((self.tabs[idx].id, action));
                        }
                    }
                    other => {
                        save |= matches!(other, TabAction::Visit { .. } | TabAction::MetaChanged);
                        changed |= self.apply_tab_action(idx, is_active, other, window, cx);
                    }
                }
            }
            self.pump_surface(idx, visible, window, cx);
        }
        // 删除会重排标签，待整批收完后按原文档身份处理，后台页也不能漏掉。
        #[cfg(feature = "renderer-process")]
        for (id, generation) in exited {
            self.renderer_exited(id, generation, window, cx);
            changed = true;
        }
        self.persist_metadata(save, Instant::now(), cx);
        for (source, action) in pending {
            self.open_from_page(source, action, window, cx);
            changed = true;
        }
        changed |= self.pump_boosts(window, cx);
        changed |= self.pump_journal(cx);
        changed |= self.check_archive(window, cx);
        changed |= self.drain_control_requests(window, cx);
        if self.tabs.is_empty() {
            return;
        }
        if self.pending_allocator_purge.swap(false, Ordering::AcqRel) {
            verve_page::allocator::purge();
        }
        changed |= self.discard_background_tabs(window, cx);
        self.trim_ui_if_idle(window, cx);
        if self.fullscreen_transition.is_some_and(|(want, since)| {
            window.is_fullscreen() == want || since.elapsed() >= FULLSCREEN_SETTLE_TIMEOUT
        }) {
            self.sync_active_viewport(window, cx);
            changed = true;
        }
        if changed {
            self.sync_window_meta(window);
            cx.notify();
        }
    }

    fn pump_surface(
        &mut self,
        idx: usize,
        visible: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let live_sink = visible
            .then(|| self.tabs[idx].session.borrow().live_videos_handle())
            .flatten();
        if live_sink.is_some() {
            self.tabs[idx].view.update(cx, |dom, _| {
                dom.set_live_video_sink(live_sink);
            });
        }
        let live_videos = (visible && !self.tabs[idx].view.read(cx).waiting_for_document())
            .then(|| self.tabs[idx].session.borrow_mut().poll_live_videos_delta())
            .flatten();
        if let Some((videos, removed)) = live_videos {
            self.note_ui_activity(cx);
            self.tabs[idx].view.update(cx, |dom, cx| {
                if dom.show_live_videos(videos, &removed) {
                    cx.notify();
                }
            });
        }
        if visible {
            self.schedule_frame_if_needed(idx, window, cx);
        } else if !self.tabs[idx].surface_released
            && (self.tabs[idx].session.borrow().is_frozen()
                || self.tabs[idx]
                    .hidden_since
                    .is_some_and(|since| since.elapsed() >= SURFACE_RELEASE_DELAY))
        {
            self.tabs[idx].surface_released = true;
            let view = self.tabs[idx].view.read(cx);
            if !view.waiting_for_document()
                && let Some(sink) = self.tabs[idx].session.borrow().live_videos_handle()
            {
                sink.restore_taken(|| view.videos());
            }
            self.tabs[idx]
                .view
                .update(cx, |v, _| v.release_surface(window));
            verve_page::allocator::purge();
        }
    }
    fn apply_tab_action(
        &mut self,
        idx: usize,
        is_active: bool,
        action: TabAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match action {
            #[cfg(feature = "renderer-process")]
            TabAction::RendererExited => unreachable!("renderer exits are handled after polling"),
            TabAction::ContextMenu(params) => is_active && self.open_page_menu(params, window, cx),
            TabAction::MetaChanged => true,
            TabAction::DocumentChanged(generation) => {
                if is_active {
                    self.page_menu = None;
                }
                self.tabs[idx].frames.document_changed();
                self.tabs[idx].fullscreen = false;
                self.tabs[idx].hover_url.borrow_mut().clear();
                self.tabs[idx].rendered_hover_url.clear();
                if is_active && self.dom_fullscreen {
                    self.sync_fullscreen(false, window, cx);
                }
                // Keep the previous page painted until the new document's first frame arrives,
                // avoiding an immediate white flash on in-page navigations.
                self.tabs[idx].view.update(cx, |v, cx| {
                    if v.note_document(generation) {
                        cx.notify();
                    }
                });
                self.schedule_deferred_purge(cx);
                true
            }
            TabAction::Visit { kind, url, title } => {
                self.record_visit(idx, kind, &url, &title, cx);
                false
            }
            TabAction::OpenTab { .. } | TabAction::Peek { .. } | TabAction::CommandBar => {
                unreachable!("page openings are handled after polling all tabs")
            }
            TabAction::WriteClipboard(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                false
            }
            TabAction::FullscreenChanged(on) => {
                self.tabs[idx].fullscreen = on;
                if is_active {
                    self.sync_fullscreen(on, window, cx);
                    true
                } else {
                    false
                }
            }
        }
    }

    fn sync_fullscreen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.dom_fullscreen == on {
            return;
        }
        self.finish_resize(None, true, window, cx);
        self.dom_fullscreen = on;
        if on && self.component_overlay_open() {
            cx.stop_active_drag(window);
            self.component_editor = Editor::default();
            self.component_return_focus = None;
        }
        self.sync_visibility(window, cx);
        if on {
            self.focus_active_page(window, cx);
        }
        if window.is_fullscreen() != on {
            self.fullscreen_transition = Some((on, Instant::now()));
            window.toggle_fullscreen();
            let wake = self.wake_tx.clone();
            let timer = cx
                .background_executor()
                .timer(FULLSCREEN_SETTLE_TIMEOUT + Duration::from_millis(10));
            cx.background_executor()
                .spawn(async move {
                    timer.await;
                    let _ = wake.try_send(());
                })
                .detach();
        } else {
            self.fullscreen_transition = None;
        }
    }

    fn exit_active_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get_mut(self.active)
            && tab.fullscreen
        {
            tab.fullscreen = false;
            tab.session.borrow().exit_fullscreen();
        }
        self.sync_fullscreen(false, window, cx);
    }

    fn collect_discard_candidates(&self, now: Instant) -> Vec<(Background, bool)> {
        let sessions: Vec<_> = self.tabs.iter().map(|tab| tab.session.borrow()).collect();
        let tabs = self
            .tabs
            .iter()
            .zip(&sessions)
            .map(|(tab, session)| discard::Candidate::new(session, tab.hidden_since));
        discard::candidates(now, self.active, tabs)
    }

    /// Discards the background tabs the [`Policy`] picks, and sets a wake-up for when the next
    /// one is due. Answers whether it discarded any.
    fn discard_background_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let now = Instant::now();
        let background = self.collect_discard_candidates(now);
        let to_discard = self
            .discard
            .pick_duplicates_capped(&background, MAX_LIVE_HIDDEN_TABS);
        let mut discarded = false;
        for index in to_discard {
            let tab = &mut self.tabs[index];
            if discard::freeze_or_discard(&mut tab.session.borrow_mut()) {
                tab.surface_released = true;
                tab.view.update(cx, |v, _| v.release_surface(window));
                discarded = true;
            }
        }
        if discarded {
            verve_page::allocator::purge();
            self.schedule_deferred_purge(cx);
        }
        let rest: Vec<_> = background
            .into_iter()
            .filter(|(tab, _)| !self.tabs[tab.index].session.borrow().is_discarded())
            .collect();
        if let Some(due) = self
            .discard
            .next_duplicates_due(&rest, MAX_LIVE_HIDDEN_TABS)
        {
            self.wake_discard_after(due, cx);
        }
        discarded
    }

    /// Records foreground UI activity and schedules a debounced idle cache trim.
    fn note_ui_activity(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.last_ui_activity = now;
        self.ui_idle_trimmed = false;
        let delay = UI_IDLE_TRIM_DELAY + Duration::from_millis(50);
        let target = now + delay;
        if self
            .idle_trim_wake_at
            .is_some_and(|armed| armed > now && armed <= target)
        {
            return;
        }
        self.idle_trim_wake_at = Some(target);
        let wake = self.wake_tx.clone();
        let timer = cx.background_executor().timer(delay);
        cx.background_executor()
            .spawn(async move {
                timer.await;
                let _ = wake.try_send(());
            })
            .detach();
    }

    /// Reclaims undrawn/retired sprite textures and UI-thread allocator pages once foreground
    /// activity has been quiet for [`UI_IDLE_TRIM_DELAY`], and still purges UI-thread allocator
    /// pages periodically during continuous media/animation playback.
    fn trim_ui_if_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui_idle_trimmed {
            return;
        }
        if self.last_ui_activity.elapsed() < UI_IDLE_TRIM_DELAY {
            if self.last_ui_purge.elapsed() >= UI_ACTIVE_PURGE_INTERVAL {
                verve_page::allocator::purge();
                self.dump_ui_memory_if_enabled(cx);
                self.last_ui_purge = Instant::now();
            }
            return;
        }
        if let Some(tab) = self.tabs.get(self.active) {
            tab.view.update(cx, |v, _| v.trim_idle_caches(window));
        }
        verve_page::allocator::purge();
        self.dump_ui_memory_if_enabled(cx);
        self.last_ui_purge = Instant::now();
        self.ui_idle_trimmed = true;
    }

    /// Wakes the window `due` from now to look at the background tabs again, unless an earlier
    /// wake-up is already set.
    fn wake_discard_after(&mut self, due: Duration, cx: &mut Context<Self>) {
        let delay = due + Duration::from_millis(50);
        let now = Instant::now();
        let at = now + delay;
        if self
            .discard_wake_at
            .is_some_and(|armed| armed > now && armed <= at)
        {
            return;
        }
        self.discard_wake_at = Some(at);
        let wake = self.wake_tx.clone();
        let timer = cx.background_executor().timer(delay);
        cx.background_executor()
            .spawn(async move {
                timer.await;
                let _ = wake.try_send(());
            })
            .detach();
    }

    /// Shows the tab at `index`: its viewport, visibility and address. A discarded tab loads its
    /// page again, in a new document generation its view hears of.
    fn show_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[index];
        let was_released = tab.surface_released;
        tab.hidden_since = None;
        tab.surface_released = false;
        let reloaded = {
            let mut session = tab.session.borrow_mut();
            let before = session.generation();
            session.set_visible(true);
            if was_released {
                session.reset_live_video_cursor();
                let _ = self.wake_tx.try_send(());
            }
            let generation = session.generation();
            (generation != before).then_some(generation)
        };
        if let Some(generation) = reloaded {
            tab.frames.document_changed();
            tab.hover_url.borrow_mut().clear();
            tab.rendered_hover_url.clear();
            tab.view.update(cx, |v, cx| {
                v.release_surface(window);
                if v.note_document(generation) {
                    cx.notify();
                }
            });
        }
    }

    fn apply_page_view(
        &mut self,
        idx: usize,
        page_view: verve_page::PageView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[idx];
        let direct_videos = tab.session.borrow().has_live_videos();
        tab.frames.observe(&page_view);
        let viewport_changed = tab.view.update(cx, |dom, cx| {
            let result = crate::shell::surface::present(dom, page_view, direct_videos);
            if result.ime_changed {
                window.invalidate_character_coordinates();
            }
            if result.redraw {
                cx.notify();
            }
            result.viewport_changed
        });
        // 视口来自布局快照。静态页面未必有新绘制列表或下一帧动画，
        // 外层仍须及时移除按旧尺寸裁剪的预览，恢复网页输入。
        if viewport_changed {
            cx.notify();
        }
    }

    fn schedule_frame_if_needed(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get_mut(idx) else {
            return;
        };
        if !tab.frames.request(Instant::now()) {
            return;
        }
        let tab_id = tab.id;
        let generation = tab.session.borrow().generation();
        let entity = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            let _ = entity.update(cx, |this, _cx| {
                if let Some(tab) = this.tabs.iter_mut().find(|t| t.id == tab_id)
                    && tab.session.borrow().generation() == generation
                {
                    tab.frames.dispatch(&tab.session.borrow());
                }
            });
        });
    }

    /// Opens a new tab at `url`, optionally making it the active tab.
    pub fn open_tab(
        &mut self,
        url: String,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_tab_with_activation(url, activate, false, window, cx);
    }

    fn open_tab_with_activation(
        &mut self,
        url: String,
        activate: bool,
        user_activated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.little.is_some() && !self.tabs.is_empty() {
            self.navigate_active(&url, window, cx);
            return;
        }
        if activate {
            if self.little.is_none()
                && let Some(page) = crate::url_bar::InternalPage::parse(&url)
            {
                self.open_internal(page, window, cx);
                return;
            }
            self.dismiss_peek(window, cx);
            self.exit_active_fullscreen(window, cx);
        }
        let profile = self.active_profile();
        let existing = self.tabs.iter().map(|tab| {
            let session = tab.session.borrow();
            discard::ExistingTab::compare(
                (profile, &url),
                (tab.profile, session.url()),
                tab.hidden_since.is_some() && tab.settings.is_none() && !session.is_discarded(),
            )
        });
        let lazy = self.discard.initial_load(activate, existing) == discard::InitialLoad::Deferred;
        let tab = self.fresh_tab(url, Tier::Today);
        let index = self.push_tab(tab, activate, user_activated, lazy, window, cx);
        if activate {
            self.activate(index, window, cx);
        } else {
            self.persist_workspace();
            cx.notify();
        }
    }

    fn push_tab(
        &mut self,
        tab: SavedTab,
        active: bool,
        user_activated: bool,
        lazy: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> usize {
        self.next_tab_id = self.next_tab_id.max(tab.id + 1);
        let vp = self.current_viewport(window);
        let wake_tx = self.wake_tx.clone();
        let init = TabInit {
            id: tab.id,
            url: tab.url,
            viewport: (vp.0, vp.1, self.scale),
            dark: self.dark,
            visible: active,
            measurer: Arc::clone(&self.measurer),
            cookies: self.profiles.get(&tab.profile).cloned().unwrap_or_default(),
            remote_fonts: true,
            wake: Arc::new(move || {
                let _ = wake_tx.try_send(());
            }),
        };
        let session = init.open(&self.workspace, tab.tier, tab.title, lazy, user_activated);
        let settings = session
            .internal_page()
            .map(|section| Box::new(settings::Page::new(section, cx.focus_handle())));
        let session = Rc::new(RefCell::new(session));
        let hover_url = Rc::new(RefCell::new(String::new()));
        let view = self.make_dom_view(
            Rc::clone(&session),
            Rc::clone(&hover_url),
            Rc::new(Cell::new(0)),
            cx,
        );
        self.tabs.push(BrowserTab {
            id: tab.id,
            settings,
            profile: tab.profile,
            space: tab.space,
            tier: tab.tier,
            pin: tab.pin,
            last_seen: tab.last_seen,
            boost: Default::default(),
            session,
            view,
            frames: FrameScheduler::default(),
            hidden_since: (!active).then(Instant::now),
            surface_released: !active,
            hover_url,
            rendered_hover_url: String::new(),
            last_viewport: vp,
            fullscreen: false,
        });
        self.tabs.len() - 1
    }
    /// Wires a tab's [`DomView`] callbacks directly to its `TabSession` / hover slot without
    /// touching GPUI's `App` cell synchronously (preventing `RefCell` re-entrancy panics during
    /// mouse and keyboard event dispatch).
    fn make_dom_view(
        &self,
        session: Rc<RefCell<TabSession>>,
        hover_url: Rc<RefCell<String>>,
        jobs: Rc<Cell<u64>>,
        cx: &mut Context<Self>,
    ) -> Entity<DomView> {
        let measurer = Arc::clone(&self.measurer);
        let wake = self.wake_tx.clone();
        let session_in = Rc::clone(&session);
        let session_keys = Rc::clone(&session);
        let jobs_in = Rc::clone(&jobs);
        let jobs_keys = Rc::clone(&jobs);
        cx.new(move |cx| {
            let mut view = DomView::new(Some(white()));
            view.attach(cx);
            view.set_echo(measurer, jobs);
            view.on_input(Rc::new(move |input| {
                jobs_in.set(session_in.borrow().send_input(input));
            }));
            view.on_keys(Rc::new(move |down, key| {
                jobs_keys.set(
                    session_keys
                        .borrow()
                        .send_input(PageInput::Key { down, key }),
                );
            }));
            view.on_hover(Rc::new(move |notice| {
                if let HoverNotice::UpdateTargetUrl(url) = notice {
                    let mut slot = hover_url.borrow_mut();
                    if *slot != url {
                        *slot = url;
                        let _ = wake.try_send(());
                    }
                }
            }));
            view
        })
    }

    fn current_viewport(&self, window: &Window) -> (f32, f32) {
        if let Some(tab) = self.tabs.get(self.active) {
            let (w, h) = tab.last_viewport;
            if w > 0. && h > 0. {
                return (w, h);
            }
        }
        let bounds = window.viewport_size();
        self.window_layout(window)
            .initial_size((bounds.width.into(), bounds.height.into()))
    }

    /// Toggles the collapsible Arc vertical sidebar (`Ctrl+S` / sidebar icon).
    pub fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = self.component_config();
        let dock = if config.visible(Dock::Left).next().is_none()
            && config.visible(Dock::Right).next().is_some()
        {
            Dock::Right
        } else {
            Dock::Left
        };
        self.apply_layout_edit(Edit::Toggle(dock), window, cx);
    }

    /// Clamps and updates the left sidebar width while resyncing the active tab viewport.
    pub fn set_sidebar_width(&mut self, width: f32, window: &mut Window, cx: &mut Context<Self>) {
        if !layout::resize_sidebar(&mut self.sidebar_width, width) {
            return;
        }
        self.sync_active_viewport(window, cx);
        cx.notify();
    }

    /// Updates the hovered insertion slot while a tab drag gesture is active.
    pub(crate) fn set_tab_drop_slot(&mut self, slot: Option<usize>, cx: &mut Context<Self>) {
        if self.pane_drop.take().is_some() || self.tab_drop_slot != slot {
            self.tab_drop_slot = slot;
            cx.notify();
        }
    }

    /// Reorders the tab at `from` into insertion `slot` (`0..=tabs.len()`) while preserving the
    /// active tab identity and every live tab session.
    pub fn move_tab_to_slot(
        &mut self,
        from: usize,
        slot: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.tab_drop_slot = None;
        if !tabs::move_tab_to_slot(&mut self.tabs, &mut self.active, from, slot) {
            cx.notify();
            return false;
        }
        self.persist_workspace();
        self.sync_window_meta(window);
        cx.notify();
        true
    }

    /// Drops `from` onto `target_index`, honoring the live half-row `tab_drop_slot` when present.
    pub(crate) fn drop_tab_on_item(
        &mut self,
        from: usize,
        target_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let fallback = if from < target_index {
            target_index + 1
        } else {
            target_index
        };
        let slot = self.tab_drop_slot.unwrap_or(fallback);
        self.move_tab_to_slot(from, slot, window, cx)
    }

    fn mark_tab_hidden(&mut self, index: usize, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        tab.session.borrow_mut().set_visible(false);
        tab.last_seen = now_ms();
        tab.hidden_since = Some(Instant::now());
        // 仅在可见性切换时同步释放，避免迟到的隐藏通知清掉已恢复的画面。
        #[cfg(feature = "renderer-process")]
        if tab
            .view
            .read(cx)
            .list()
            .as_deref()
            .is_some_and(crate::page_guest::is_projected_frame)
        {
            tab.surface_released = true;
            tab.frames.document_changed();
            tab.view.update(cx, |v, _| v.release_surface(_window));
            verve_page::allocator::purge();
            return;
        }
        tab.surface_released = false;
        let wake = self.wake_tx.clone();
        let timer = cx
            .background_executor()
            .timer(SURFACE_RELEASE_DELAY + Duration::from_millis(50));
        cx.background_executor()
            .spawn(async move {
                timer.await;
                let _ = wake.try_send(());
            })
            .detach();
    }

    fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tab_in_scope(index) || index == self.active {
            return;
        }
        let id = self.tabs[index].id;
        self.dismiss_peek(window, cx);
        if let Some(index) = self.tab_index(id) {
            self.exit_active_fullscreen(window, cx);
            self.activate(index, window, cx);
        }
    }
    /// Schedules delayed allocator purges after retiring a tab isolate so abandoned mimalloc
    /// segments from the exiting isolate and its media/GPU worker threads return promptly to the OS.
    fn schedule_deferred_purge(&self, cx: &mut Context<Self>) {
        for delay in [DEFERRED_PURGE_DELAY, Duration::from_millis(1200)] {
            let flag = Arc::clone(&self.pending_allocator_purge);
            let wake = self.wake_tx.clone();
            let timer = cx.background_executor().timer(delay);
            cx.background_executor()
                .spawn(async move {
                    timer.await;
                    verve_page::allocator::purge();
                    flag.store(true, Ordering::Release);
                    let _ = wake.try_send(());
                })
                .detach();
        }
    }

    #[cfg(feature = "renderer-process")]
    fn renderer_exited(
        &mut self,
        id: u64,
        generation: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if self.tabs[index].session.borrow().generation() != generation {
            return;
        }
        // 来源页退出不能连带关闭仍在工作的预览。
        if self.peek_parent() == Some(id) {
            self.keep_peek(window, cx);
        }
        if self.tabs[index].tier.fixed() {
            if self.tab_in_scope(index) {
                self.close_tab(index, window, cx);
            } else {
                self.workspace.forget_tab(id);
                self.persist_workspace();
            }
            // 固定入口继续保留，下次选择时重新加载，不能复用已死亡的页面。
            let tab = &mut self.tabs[index];
            tab.session.borrow_mut().discard_exited_renderer();
            tab.view.update(cx, |v, _| v.release_surface(window));
            tab.surface_released = true;
        } else if !self.tab_in_scope(index) {
            self.remove_tab(index, window, cx);
            self.persist_workspace();
        } else if self.tabs.len() == 1 {
            self.remove_tab(index, window, cx);
            self.open_tab(START_URL.into(), true, window, cx);
        } else {
            self.close_tab(index, window, cx);
        }
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tab_in_scope(index) {
            return;
        }
        if matches!(self.tabs[index].tier, Tier::Peek { .. }) {
            self.dismiss_peek(window, cx);
            return;
        }
        let id = self.tabs[index].id;
        let index = if self.peek_parent() == Some(id) {
            self.dismiss_peek(window, cx);
            let Some(i) = self.tab_scope().scoped_index(id) else {
                return;
            };
            i
        } else {
            index
        };
        if self.workspace.current().split.contains(id) {
            self.resizing_pane = None;
        }
        if self.tabs[index].tier.fixed() {
            self.leave_fixed(index, window, cx);
            return;
        }
        // 删除会重排标签，同时双栏会解散，先记下要恢复的稳定 ID。
        let return_to = self
            .tab_scope()
            .active_pane_neighbor(index)
            .map(|i| self.tabs[i].id)
            .or_else(|| {
                self.tabs[index]
                    .settings
                    .as_ref()
                    .filter(|_| self.active == index)
                    .and_then(|page| page.return_to)
            });
        self.remove_tab(index, window, cx);
        if let Some(i) = return_to
            .and_then(|id| self.tab_index(id))
            .filter(|&i| self.tab_in_scope(i))
        {
            self.activate(i, window, cx);
            return;
        }
        if self.tabs.is_empty() && self.workspace.spaces.len() == 1 {
            self.persist_workspace();
            window.remove_window();
            return;
        }
        self.activate_nearby(index, window, cx);
    }

    fn remove_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index == self.active && self.dom_fullscreen {
            self.sync_fullscreen(false, window, cx);
        }
        let closing = self.tabs.remove(index);
        self.switcher.closed(closing.id);
        self.workspace.forget_tab(closing.id);
        self.active = if self.active == index {
            self.tabs.len()
        } else {
            self.active.saturating_sub(usize::from(index < self.active))
        };
        closing.session.borrow_mut().close();
        closing.view.update(cx, |v, _| v.release_surface(window));
        crate::diag::emit_lifecycle(
            closing.id,
            closing.session.borrow().url(),
            "tab_closed",
            "tab closed and isolate retired",
        );
        self.schedule_deferred_purge(cx);
    }
    fn navigate_active(&mut self, raw: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Navigation::Address(raw), window, cx);
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Navigation::Back, window, cx);
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Navigation::Forward, window, cx);
    }

    fn reload_or_stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Navigation::ReloadOrStop, window, cx);
    }

    fn navigate(
        &mut self,
        navigation: Navigation<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Navigation::Address(raw) = navigation {
            if self.dom_fullscreen {
                self.sync_fullscreen(false, window, cx);
            }
            // Peek 只绘制网页。地址栏与控制接口进入原生页面前都先保留标签。
            if self.peek_parent().is_some()
                && crate::url_bar::InternalPage::parse(raw.trim()).is_some()
            {
                self.keep_peek(window, cx);
            }
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let outcome = navigation.apply(
            &mut tab.session.borrow_mut(),
            &mut self.url_editor,
            self.workspace.search_engine,
        );
        match outcome {
            NavigationOutcome::Unchanged => return,
            NavigationOutcome::Stopped => {}
            NavigationOutcome::Document {
                generation,
                focus_page,
            } => {
                tab.frames.document_changed();
                let was_internal = tab.settings.is_some();
                tab.sync_internal_page(cx);
                let internal = tab.settings.is_some();
                if internal {
                    // 内部页没有新网页帧来覆盖旧画布。
                    tab.view.update(cx, |v, _| v.release_surface(window));
                }
                tab.fullscreen = false;
                tab.hover_url.borrow_mut().clear();
                tab.rendered_hover_url.clear();
                tab.view.update(cx, |view, cx| {
                    if view.note_document(generation) && focus_page {
                        cx.notify();
                    }
                });
                if self.dom_fullscreen {
                    self.sync_fullscreen(false, window, cx);
                }
                if focus_page || was_internal != internal {
                    self.focus_active_page(window, cx);
                }
                if !was_internal {
                    self.schedule_deferred_purge(cx);
                }
                if was_internal || internal {
                    self.persist_workspace();
                }
            }
        }
        self.sync_window_meta(window);
        cx.notify();
    }

    fn focus_address_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal_address = true;
        if self.dom_fullscreen {
            self.exit_active_fullscreen(window, cx);
        }
        let cur = self
            .tabs
            .get(self.active)
            .map(|t| t.session.borrow().url().to_owned())
            .unwrap_or_else(|| START_URL.to_owned());
        self.url_editor.focus_select_all(&cur);
        window.focus(&self.address_focus, cx);
        cx.notify();
    }

    fn focus_active_page(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active)
            && let Some(handle) = tab
                .settings
                .as_ref()
                .map(|p| p.focus.clone())
                .or_else(|| tab.view.read(cx).focus_handle())
        {
            window.focus(&handle, cx);
        }
    }

    fn sync_window_meta(&mut self, window: &mut Window) {
        if let Some(tab) = self.tabs.get(self.active) {
            let win_title = {
                let session = tab.session.borrow();
                self.url_editor.sync_from_navigation(session.url());
                window_title(session.title())
            };
            if self.rendered_win_title != win_title {
                self.rendered_win_title = win_title;
                window.set_window_title(&self.rendered_win_title);
            }
        }
    }

    fn capture_fullscreen_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.capture_devtools_key(event, window, cx) {
            return;
        }
        let shortcut = KeyInput::from(event).window_shortcut(self.dom_fullscreen);
        self.apply_shortcut(shortcut, window, cx);
    }

    fn handle_global_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_shortcut(KeyInput::from(event).global_shortcut(), window, cx);
    }

    fn on_address_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match handle_key(&mut self.url_editor, event, cx) {
            AddressKeyOutcome::Handled => {
                cx.stop_propagation();
                cx.notify();
            }
            AddressKeyOutcome::Submit(text) => {
                cx.stop_propagation();
                self.navigate_active(&text, window, cx);
            }
            AddressKeyOutcome::Cancel => {
                cx.stop_propagation();
                let cur = self
                    .tabs
                    .get(self.active)
                    .map(|t| t.session.borrow().url().to_owned())
                    .unwrap_or_else(|| START_URL.to_owned());
                self.url_editor.reset_to(&cur);
                self.focus_active_page(window, cx);
                cx.notify();
            }
            AddressKeyOutcome::Propagate => {}
        }
    }

    fn expected_viewport(&self, window: &Window) -> (f32, f32) {
        let bounds = window.viewport_size();
        self.window_layout(window)
            .content_size((bounds.width.into(), bounds.height.into()))
    }

    fn sync_active_viewport(&mut self, window: &Window, cx: &Context<Self>) {
        self.scale = window.scale_factor();
        // 分屏或侧栏拖动时只更新宿主裁剪。页面布局、脚本和纹理沿用上次提交的尺寸。
        if self.dragging_resize() {
            return;
        }
        if let Some((want_fs, since)) = self.fullscreen_transition {
            if window.is_fullscreen() == want_fs || since.elapsed() >= FULLSCREEN_SETTLE_TIMEOUT {
                self.fullscreen_transition = None;
            } else {
                return;
            }
        }
        for (idx, (w, h)) in self.pane_viewports(window) {
            let corners = self.page_corners(idx);
            let tab = &mut self.tabs[idx];
            tab.view.read(cx).set_viewport_corners(corners);
            if w > 0. && h > 0. {
                tab.last_viewport = (w, h);
                tab.session.borrow_mut().set_viewport(w, h, self.scale);
            }
        }
    }
}

impl Drop for BrowserWindow {
    fn drop(&mut self) {
        if self.little.is_none() {
            self.persist_workspace();
            crate::ctl::cleanup();
        }
        for tab in self.tabs.drain(..) {
            tab.session.borrow_mut().close();
        }
        for profile in self.profiles.values() {
            if let Err(error) = profile.flush() {
                eprintln!("verve-browser: profile flush failed: {error}");
            }
        }
        verve_page::allocator::purge();
    }
}

#[cfg(test)]
mod tests;
