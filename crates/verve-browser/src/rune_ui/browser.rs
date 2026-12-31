//! Rune 桌面端状态。每个标签保留各自的会话和显示清单，只有可见的分栏栅格化。

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rune::{Tx, Waker};
use verve_browser::address_bar::UrlEditor;
use verve_browser::boosts::AppliedBoost;
use verve_browser::cookies::BrowserCookies;
use verve_browser::locations::Locations;
use verve_browser::page_guest::TabSession;
use verve_browser::protection;
use verve_browser::shell::components::Editor;
use verve_browser::shell::context_menu::PageMenu;
use verve_browser::shell::frame::FrameScheduler;
use verve_browser::shell::inbox::Inbox;
use verve_browser::shell::navigation::{Navigation, NavigationOutcome};
use verve_browser::shell::surface::SoftwareSurface;
use verve_browser::shell::tabs::{TabInfo, TabMeta, Tabs};
use verve_browser::timeline::{TimelineWorker, Visit};
use verve_browser::workspace::{Pin, SavedTab, Workspace, WorkspaceFile};
use verve_page::{CompositionEvent, PageInput};

use super::{
    SIZE,
    boosts::BoostState,
    fonts::RuneFonts,
    input::{Mouse, PressedKeys},
    journal::Journal,
    little::Little,
    panes::Panes,
    pixels::PagePixels,
    prompt::Prompt,
    settings::Settings,
    sidebar::Sidebar,
    switcher::Switcher,
    video::Videos,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    WindowInactive,
    Address,
    Popup,
    Page,
}

pub(super) struct Toast {
    pub text: String,
    pub until: Instant,
    pub snapshot: Option<(Visit, PathBuf)>,
}

pub(super) struct Tab {
    pub meta: TabMeta,
    pub pin: Option<Arc<Pin>>,
    pub session: TabSession,
    pub surface: SoftwareSurface,
    pub mouse: Mouse,
    pub frames: FrameScheduler,
    pub boost: AppliedBoost,
    pub settings_site: Option<String>,
    pub return_to: Option<u64>,
    pub hidden_since: Option<Instant>,
    pub viewport: (f32, f32, f32),
    pub origin: [f32; 2],
    pub pixels: PagePixels,
    /// 直通通道移交帧后，暂停的视频也要能随页面重绘和保存。
    pub live: Option<Videos>,
    pub hover_url: String,
    pub paint_needed: bool,
    pub paint_failed: bool,
}

impl TabInfo for Tab {
    fn meta(&self) -> TabMeta {
        self.meta
    }
}

impl Tab {
    pub fn new_document(&mut self) {
        self.surface.clear_document();
        self.mouse = Mouse::default();
        self.frames.document_changed();
        #[cfg(feature = "renderer-process")]
        self.pixels.retire_cpu_images();
        self.pixels = Default::default();
        self.live = None;
        self.hover_url.clear();
        self.paint_needed = false;
        self.paint_failed = false;
        // 先释放上一份文档的宿主像素，再让新网页的首帧进入窗口。
        #[cfg(feature = "renderer-process")]
        verve_page::allocator::purge();
    }

    pub fn ready(&self) -> bool {
        let (w, h, _) = self.viewport;
        !self.paint_failed
            && self.pixels.matches(self.viewport)
            && self.surface.published_viewport() == Some((w, h))
    }

    pub(super) fn set_viewport(&mut self, next: (f32, f32, f32)) {
        // 跨屏拖动可能只改变像素比，此时页面布局不变，仍需重绘物理像素。
        self.paint_needed |= self.viewport.2 != next.2;
        self.viewport = next;
        self.session.set_viewport(next.0, next.1, next.2);
    }
    pub(super) fn cancel_drag(&mut self) {
        for input in self
            .mouse
            .cancel(self.surface.snapshot.as_ref().map(|s| s.dom.document))
        {
            self.session.send_input(input);
        }
    }
}

pub(super) struct Browser {
    pub startup: Option<String>,
    pub cpu_only: bool,
    pub gpu: Cell<bool>,
    pub fonts: Arc<RuneFonts>,
    pub wake: Waker,
    pub wake_tx: async_channel::Sender<()>,
    wake_rx: Option<async_channel::Receiver<()>>,
    pub workspace: Workspace,
    pub workspace_file: Option<WorkspaceFile>,
    pub locations: Option<Locations>,
    pub timeline: Option<TimelineWorker>,
    pub inbox: Option<Inbox>,
    pub inbox_due: Instant,
    pub restored: Vec<SavedTab>,
    pub cookies: BrowserCookies,
    pub profiles: HashMap<u64, BrowserCookies>,
    pub protections: HashMap<u64, protection::Settings>,
    pub tabs: Vec<Tab>,
    pub active: usize,
    pub next_tab_id: u64,
    pub dark: bool,
    #[cfg(feature = "devtools")]
    pub console: super::console::Console,
    pub fullscreen: bool,
    pub applied_fullscreen: bool,
    pub window_active: bool,
    pub loader: super::icons::Loader,
    pub window_size: (f32, f32),
    pub scale: f32,
    pub keys: PressedKeys,
    pub focus_epoch: u64,
    last_focus: Option<(u64, u64, Focus)>,
    pub address: UrlEditor,
    pub editing: bool,
    pub preedit: String,
    pub page_menu: Option<PageMenu>,
    pub select: Option<verve_webview::popup::Popup>,
    pub window_title: String,
    pub capture: super::capture::Capture,
    pub closing: bool,
    pub prompt: Prompt,
    pub switcher: Switcher,
    pub little: Little,
    pub boosts: BoostState,
    pub journal: Journal,
    pub settings: Settings,
    pub sidebar: Sidebar,
    pub sidebar_menu: Option<verve_browser::shell::sidebar::SidebarMenu>,
    pub layout_editor: Editor,
    pub layout_ui: super::customize::State,
    pub panes: Panes,
    pub pending_clipboard: Option<String>,
    pub message: Option<Toast>,
    pub archive_check: Option<Instant>,
    pub purge_deadline: [Option<Instant>; 2],
    pub metadata_due: Option<Instant>,
    pub sidebar_drag: Option<super::sidebar_layout::Resize>,
    pub sidebar_hover: bool,
    pub hover_due: Option<f64>,
    pub swipe: verve_browser::shell::panes::Swipe,
}

impl Browser {
    pub fn new(startup: Option<String>, dark: bool, root: Option<PathBuf>) -> Result<Self, String> {
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        let mut browser = Self {
            address: UrlEditor::default(),
            startup,
            cpu_only: false,
            gpu: Cell::new(false),
            fonts: Arc::new(RuneFonts::new()?),
            wake: Arc::new(|| {}),
            wake_tx,
            wake_rx: Some(wake_rx),
            workspace: Workspace::default(),
            workspace_file: None,
            locations: None,
            timeline: None,
            inbox: None,
            inbox_due: Instant::now(),
            restored: Vec::new(),
            cookies: BrowserCookies::new(),
            profiles: HashMap::new(),
            protections: HashMap::new(),
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            dark,
            #[cfg(feature = "devtools")]
            console: Default::default(),
            fullscreen: false,
            applied_fullscreen: false,
            window_active: true,
            loader: Default::default(),
            window_size: SIZE,
            scale: 1.,
            keys: PressedKeys::default(),
            focus_epoch: 0,
            last_focus: None,
            editing: false,
            preedit: String::new(),
            page_menu: None,
            select: None,
            window_title: String::new(),
            capture: Default::default(),
            closing: false,
            prompt: Default::default(),
            switcher: Default::default(),
            little: Default::default(),
            boosts: Default::default(),
            journal: Default::default(),
            settings: Default::default(),
            sidebar: Default::default(),
            sidebar_menu: None,
            layout_editor: Default::default(),
            layout_ui: Default::default(),
            panes: Default::default(),
            pending_clipboard: None,
            message: None,
            archive_check: None,
            purge_deadline: [None; 2],
            metadata_due: None,
            sidebar_drag: None,
            sidebar_hover: false,
            hover_due: None,
            swipe: Default::default(),
        };
        if let Some(root) = root {
            browser.load_workspace(&root);
        }
        Ok(browser)
    }

    pub fn setup(&mut self, wake: Waker) {
        self.wake = wake.clone();
        // 持久化和历史线程共用容量为 1 的通知通道，页面线程直接唤醒 Rune。
        if let Some(rx) = self.wake_rx.take()
            && let Err(e) = std::thread::Builder::new()
                .name("rune-browser-wake".into())
                .spawn(move || {
                    while rx.recv_blocking().is_ok() {
                        wake();
                    }
                })
        {
            self.toast(format!("Background notifications unavailable · {e}"));
        }
        self.use_profile(self.workspace.current().profile);
        if !self.is_little() {
            for tab in std::mem::take(&mut self.restored) {
                self.push_saved(tab);
            }
            for item in self.workspace.archive.iter() {
                self.next_tab_id = self.next_tab_id.max(item.tab.id.saturating_add(1));
            }
        } else {
            self.window_size = (720., 620.);
        }
        if let Some(url) = self.startup.take() {
            self.open(url, true);
        } else {
            self.show_space();
        }
    }

    pub fn model(&self) -> Tabs<'_, Tab> {
        Tabs {
            workspace: &self.workspace,
            tabs: &self.tabs,
            active: self.active,
            fullscreen: self.fullscreen,
        }
    }

    pub fn current(&self) -> &Tab {
        &self.tabs[self.active]
    }

    pub fn navigate(&mut self, action: Navigation<'_>) {
        if let Navigation::Address(raw) = action
            && self.model().peek_parent().is_some()
            && verve_browser::url_bar::InternalPage::parse(raw.trim()).is_some()
        {
            self.keep_peek();
        }
        let tab = &mut self.tabs[self.active];
        let result = action.apply(
            &mut tab.session,
            &mut self.address,
            self.workspace.search_engine,
        );
        if let NavigationOutcome::Document { focus_page, .. } = result {
            tab.new_document();
            if tab.session.internal_page().is_none() {
                tab.settings_site = None;
                tab.return_to = None;
            }
            self.fullscreen = false;
            self.dismiss_popups();
            if focus_page {
                self.focus_page();
            }
            self.persist_workspace();
        }
    }

    pub fn exit_page_fullscreen(&mut self) {
        if self.fullscreen {
            if let Some(tab) = self.tabs.get(self.active) {
                tab.session.exit_fullscreen();
            }
            self.fullscreen = false;
        }
    }

    pub fn page_ready(&self) -> bool {
        self.tabs.get(self.active).is_some_and(Tab::ready)
    }

    pub fn window_ready(&self) -> bool {
        self.tabs.iter().enumerate().all(|(i, tab)| {
            !self.model().tab_visible(i)
                || tab.session.internal_page().is_some()
                || (tab.ready() && !tab.session.is_loading() && !tab.frames.input_pending())
        })
    }

    pub fn basic_interaction_blocked(&self) -> bool {
        self.layout_open()
            || self.sidebar_menu.is_some()
            || self.page_menu.is_some()
            || self.select.is_some()
            || self.prompt_open()
            || self.boosts_open()
            || self.snapshot_open()
            || self.panes.dragging()
            || self.sidebar_drag.is_some()
    }

    #[cfg(not(feature = "devtools"))]
    pub fn console_focused(&self) -> bool {
        false
    }

    pub fn sync_focus(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let target = if !self.window_active {
            Focus::WindowInactive
        } else if self.layout_open() {
            Focus::Popup
        } else if self.editing {
            Focus::Address
        } else if self.basic_interaction_blocked()
            || self.console_focused()
            || self.switcher_open()
            || tab.session.internal_page().is_some()
        {
            Focus::Popup
        } else {
            Focus::Page
        };
        let next = (tab.session.id(), tab.session.generation(), target);
        if self.last_focus == Some(next) {
            return;
        }
        self.keys.clear();
        self.focus_epoch = self.focus_epoch.wrapping_add(1);
        if let Some((old_id, generation, Focus::Page)) = self.last_focus
            && let Some(previous) = self
                .tabs
                .iter()
                .find(|t| t.session.id() == old_id && t.session.generation() == generation)
        {
            if previous.surface.ime_rect.is_some() {
                previous
                    .session
                    .send_input(PageInput::Composition(CompositionEvent::Cancel));
            }
            previous.session.send_input(PageInput::Focus(false));
        }
        if target == Focus::Page {
            tab.session.send_input(PageInput::Focus(true));
        } else if !matches!(self.last_focus, Some((id, generation, _)) if (id, generation) == (next.0, next.1))
        {
            tab.session.send_input(PageInput::Focus(false));
        }
        self.last_focus = Some(next);
    }

    pub fn focus_page(&mut self) {
        #[cfg(feature = "devtools")]
        self.blur_console();
        self.editing = false;
        self.preedit.clear();
        self.address.reset_to(self.tabs[self.active].session.url());
        self.sync_focus();
    }

    pub fn focus_address(&mut self) {
        #[cfg(feature = "devtools")]
        self.blur_console();
        self.dismiss_popups();
        self.editing = true;
        self.preedit.clear();
        let candidates = self.model().address_candidates(self.timeline.as_ref());
        self.address
            .focus_address(self.tabs[self.active].session.url(), candidates);
        self.sync_focus();
    }

    pub fn toggle_dark(&mut self) {
        self.dark = !self.dark;
        for tab in &mut self.tabs {
            tab.session.set_dark(self.dark);
            tab.paint_needed = tab.hidden_since.is_none();
        }
    }

    pub fn toast(&mut self, message: impl Into<String>) {
        self.message = Some(Toast {
            text: message.into(),
            until: Instant::now() + Duration::from_secs(3),
            snapshot: None,
        });
        (self.wake)();
    }

    pub fn toast_snapshot_saved(&mut self, visit: Visit, path: PathBuf) {
        self.message = Some(Toast {
            text: format!("Snapshot saved · {}", path.display()),
            until: Instant::now() + Duration::from_secs(6),
            snapshot: Some((visit, path)),
        });
        (self.wake)();
    }

    pub fn dismiss_popups(&mut self) {
        self.close_sidebar_menu();
        self.page_menu = None;
        self.close_select();
    }

    pub fn resize_window(&mut self, [_, _, w, h]: [f32; 4], tx: &mut Tx) {
        if w < 1. || h < 1. {
            return;
        }
        self.window_size = (w, h);
        self.scale = tx.scale();
    }

    pub fn resize(&mut self, id: u64, [x, y, w, h]: [f32; 4], tx: &mut Tx) {
        if w < 1. || h < 1. {
            return;
        }
        let Some(i) = self.model().tab_index(id) else {
            return;
        };
        let next = (w, h, tx.scale());
        if self.tabs[i].viewport != next || self.tabs[i].origin != [x, y] {
            self.tabs[i].cancel_drag();
            if self.active == i {
                self.dismiss_popups();
            }
        }
        let corners = self.model().page_corners(i);
        let tab = &mut self.tabs[i];
        tab.origin = [x, y];
        tab.surface.set_window_origin(tab.origin);
        tab.surface.viewport_corners = corners;
        if !self.panes.dragging() && self.sidebar_drag.is_none() {
            tab.set_viewport(next);
        }
    }
}
