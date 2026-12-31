//! Per-tab navigation session (`TabSession`) and isolate lifecycle controller.

#[path = "../boosts/guest.rs"]
mod boost_guest;
#[cfg(feature = "renderer-process")]
mod boost_pick;
#[cfg(feature = "devtools")]
mod console_eval;
#[cfg(feature = "devtools")]
pub use console_eval::ConsoleEval;
pub use dialog::DialogCall;
pub use files::FileChoice;
#[cfg(all(feature = "devtools", feature = "gpui"))]
mod control_click;
mod dialog;
mod extensions;
mod files;
mod find;
#[cfg(feature = "renderer-process")]
mod frames;
mod freeze;
mod navigation;
mod previous;
mod save;
mod zoom;

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use verve::browser_net::RequestSource;
use verve::isolate::{Isolate, Options as IsolateOptions};
use verve_layout::TextMeasurer;
use verve_page::{LiveVideoFrames, PageInput, PageView, VideoFrameTable};

use self::extensions::ViewportTail;

use self::freeze::BackgroundFreeze;
use super::job::{Evaluation, Job, Renderer, Reply};
use super::{ClipboardCall, Opening, PageConfig, TabAction, TabEvent, WebPageGuest, opening};
use crate::cookies::BrowserCookies;
use crate::history::{History, fallback_title};
use crate::timeline::VisitKind;
use crate::url_bar::{InternalPage, START_URL, is_allowed_navigation};
use crate::workspace::SpaceColor;
use crate::zoom::Step;

/// Per-tab isolate thread stack size (8 MiB; native recursion limit is 4 MiB, well above 1 MiB).
pub(super) const TAB_STACK_SIZE: usize = 8 * 1024 * 1024;

/// 按下粘贴后页面多久内可以来读剪贴板。页面忙时会晚一些，但按键不能一直有效。
const PASTE_WAIT: Duration = Duration::from_secs(10);

/// 同一地址的默认端口、主机名大小写、空路径等规范化不代表发生了重定向。
fn same_address(requested: &str, committed: &str) -> bool {
    requested == committed
        || matches!(
            (url::Url::parse(requested), url::Url::parse(committed)),
            (Ok(a), Ok(b)) if a == b
        )
}

/// 页面给出的一句话。只取开头，不让网页用长文本盖住窗口。
fn notice(text: &str) -> String {
    const MAX: usize = 160;
    let mut words = text.split_whitespace();
    let mut line = words.next().unwrap_or_default().to_owned();
    for word in words.take(MAX) {
        line.push(' ');
        line.push_str(word);
    }
    match line.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}

type Viewport = (f32, f32, f32);

/// 由宿主菜单触发的页面编辑操作，粘贴内容由宿主读取。
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum MenuEdit {
    Undo,
    Redo,
    Delete,
    Copy,
    Cut,
    Paste(Box<verve_dom::ClipboardData>),
    SelectAll,
}

/// Real DOM loading stage reported by a [`TabSession`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadStage {
    #[default]
    Idle,
    /// Navigation started; waiting for the server response to commit.
    Connecting,
    /// Document committed; parsing HTML, stylesheets, and blocking scripts.
    Loading,
    /// `DOMContentLoaded` fired; finishing remaining subresources.
    Finishing,
}

/// Owns one browser tab's navigation history and live [`Isolate<WebPageGuest>`].
pub struct TabSession {
    id: u64,
    /// Profile 内跨导航保持稳定的逻辑窗口句柄（供 `window.open`/`opener`/`postMessage`/`close` 使用）。
    window_id: u64,
    /// 打开本标签的父窗口句柄（仅对未指定 `noopener`/`noreferrer` 的脚本弹窗生效）。
    opener_window: Option<u64>,
    /// 收到宿主授权的 `window.close()` 请求时置位，在下一次 `poll` 中发出 [`TabAction::CloseRequested`]。
    close_requested: Arc<AtomicBool>,
    #[cfg(feature = "devtools")]
    console: std::sync::Weak<crate::diag::LocalConsole>,
    generation: u64,
    /// 已发出的最大代次。回到原页面时恢复旧代次，之后的导航不能重复使用中间的编号。
    issued: u64,
    history: History,
    previous: Option<previous::Previous>,
    /// 当前导航由用户直接触发。
    load_activated: bool,
    /// 当前文档已自行发起过一次下载。
    auto_download: bool,
    pub(crate) committed: bool,
    dom_ready: bool,
    visit: VisitKind,
    loading: bool,
    viewport: Viewport,
    viewport_tail: Option<ViewportTail>,
    /// 当前文档使用的缩放比例，单位为百分比。
    zoom: u16,
    dark: bool,
    start_color: SpaceColor,
    reduce_motion: bool,
    visible: bool,
    measurer: Arc<dyn TextMeasurer>,
    cookies: BrowserCookies,
    remote_fonts: bool,
    wake: Arc<dyn Fn() + Send + Sync>,
    renderer: Option<Renderer>,
    /// 跨进程 `<iframe>` (OOPIF) 宿主权威 FrameTree（随文档换代/关闭自动回收）。
    #[cfg(feature = "renderer-process")]
    frames: std::cell::RefCell<frames::FrameTree>,
    /// Direct UI-thread video frame channel populated when the active media backend supports it.
    live_videos: Arc<Mutex<Option<Arc<LiveVideoFrames>>>>,
    last_live_video_rev: u64,
    /// The page was let go in the background ([`TabSession::discard`]); showing the tab loads
    /// its current history entry again.
    discarded: bool,
    /// 当前标签因渲染子进程异常退出而显示本地崩溃恢复页（Sad Tab），保留原有地址与历史。
    crashed: bool,
    /// 页面打开的标签可以晚些加载。首次显示时仍按当初的来源和表单内容请求。
    waiting: Option<Opening>,
    freeze: BackgroundFreeze,
    /// The person typed into this document: what they typed would be lost with it.
    typed: Cell<bool>,
    /// 主文档收到的最后一次激活输入，不能用渲染进程上报的请求头代替。
    last_activation: Cell<Option<Instant>>,
    /// 正开着文件选择框。
    choosing: Cell<bool>,
    /// 网页打开的同步对话框（`alert`/`confirm`/`prompt`）。
    dialogs: dialog::DialogState,
    /// 粘贴按键的目标帧、尚未消费的次数与最后一次按键时间。
    pastes: Cell<(u64, u32, Option<Instant>)>,
    /// The page says it has work a person would miss (media playing).
    keep_alive: bool,
    pinned: bool,
    pinned_links: bool,
    shift_click: bool,
    /// 正在页内查找，以及最近一次结果。
    finding: bool,
    find_job: u64,
    found: Option<verve_page::FindReport>,
}

/// Initial parameters for creating a [`TabSession`].
pub struct TabInit {
    pub id: u64,
    pub url: String,
    pub viewport: (f32, f32, f32),
    pub dark: bool,
    pub visible: bool,
    pub measurer: Arc<dyn TextMeasurer>,
    pub cookies: BrowserCookies,
    /// [`PageConfig::remote_fonts`] for every page the tab loads.
    pub remote_fonts: bool,
    pub wake: Arc<dyn Fn() + Send + Sync>,
}

impl TabInit {
    /// 从工作区启动新标签或恢复休眠标签。会话首次加载前就应用偏好和链接策略。
    pub fn open(
        self,
        workspace: &crate::workspace::Workspace,
        tier: crate::workspace::Tier,
        title: String,
        lazy: bool,
        opening: Opening,
    ) -> TabSession {
        self.open_inner(
            workspace,
            tier,
            title,
            lazy,
            opening,
            #[cfg(feature = "devtools")]
            None,
        )
    }

    /// 首次脚本运行前就绑定宿主选定的面板，避免遗漏页面初始化时的日志。
    #[cfg(feature = "devtools")]
    pub fn open_with_console(
        self,
        workspace: &crate::workspace::Workspace,
        tier: crate::workspace::Tier,
        title: String,
        lazy: bool,
        opening: Opening,
        console: Option<&Arc<crate::diag::LocalConsole>>,
    ) -> TabSession {
        self.open_inner(workspace, tier, title, lazy, opening, console)
    }

    fn open_inner(
        self,
        workspace: &crate::workspace::Workspace,
        tier: crate::workspace::Tier,
        title: String,
        lazy: bool,
        opening: Opening,
        #[cfg(feature = "devtools")] console: Option<&Arc<crate::diag::LocalConsole>>,
    ) -> TabSession {
        let visible = self.visible;
        let mut session = TabSession::new_discarded(self);
        session.adopt_window_opening(&opening);
        session.start_color = workspace.current().color;
        session.set_motion_on_next_load(workspace.reduce_motion);
        #[cfg(feature = "devtools")]
        if let Some(log) = console {
            session.console = Arc::downgrade(log);
        }
        if lazy {
            session.waiting = Some(opening);
        } else {
            session.visible = visible;
            let grant_media = visible && opening.source.user_activated;
            session.spawn_and_load(session.url().to_owned(), grant_media, opening);
        }
        if !title.is_empty() {
            session.restored(title);
        }
        session.set_pinned(tier.fixed());
        let previews = workspace.previews;
        session.set_link_previews(previews.pinned_links, previews.shift_click);
        session
    }
}

impl TabSession {
    /// Creates a new tab session and immediately begins loading `init.url`.
    pub fn new(init: TabInit) -> Self {
        Self::new_with_activation(init, false)
    }

    /// Creates a new tab session, optionally granting sticky media autoplay activation when
    /// opened directly by a user gesture (address bar, startup URL, or clicked link).
    pub fn new_with_activation(init: TabInit, user_activated: bool) -> Self {
        Self::new_with_preferences(init, user_activated, false)
    }

    /// 在启动页面线程之前应用用户偏好，首段脚本和首份样式表能读到一致的值。
    pub fn new_with_preferences(init: TabInit, user_activated: bool, reduce_motion: bool) -> Self {
        let visible = init.visible;
        let mut session = Self::new_discarded(init);
        session.visible = visible;
        session.set_motion_on_next_load(reduce_motion);
        session.spawn_and_load(session.url().to_owned(), user_activated, Opening::default());
        session
    }

    /// Creates a lazy background tab session that stays discarded (zero isolate/JS memory) until
    /// first shown via [`Self::set_visible(true)`], preserving its URL and fallback title.
    pub fn new_discarded(init: TabInit) -> Self {
        let history = History::new(InternalPage::canonical_url(init.url));
        let cookies = init.cookies.for_tab();
        let window_id = cookies.windows().allocate_window();
        let close_requested = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&close_requested);
        let wake_close = Arc::clone(&init.wake);
        cookies.windows().register_close_hook(
            window_id,
            Arc::new(move || {
                flag.store(true, Ordering::Release);
                wake_close();
            }),
        );
        Self {
            id: init.id,
            window_id,
            opener_window: None,
            close_requested,
            #[cfg(feature = "devtools")]
            console: std::sync::Weak::new(),
            generation: 0,
            issued: 0,
            history,
            previous: None,
            load_activated: false,
            auto_download: false,
            committed: false,
            dom_ready: false,
            visit: VisitKind::Open,
            loading: false,
            viewport: init.viewport,
            viewport_tail: None,
            zoom: 100,
            dark: init.dark,
            start_color: SpaceColor::Iris,
            reduce_motion: false,
            visible: false,
            measurer: init.measurer,
            cookies,
            remote_fonts: init.remote_fonts,
            wake: init.wake,
            renderer: None,
            #[cfg(feature = "renderer-process")]
            frames: std::cell::RefCell::default(),
            live_videos: Arc::new(Mutex::new(None)),
            last_live_video_rev: 0,
            discarded: true,
            crashed: false,
            waiting: None,
            freeze: BackgroundFreeze::default(),
            typed: Cell::new(false),
            last_activation: Cell::default(),
            choosing: Cell::new(false),
            dialogs: dialog::DialogState::default(),
            pastes: Cell::default(),
            keep_alive: false,
            pinned: false,
            pinned_links: true,
            shift_click: true,
            finding: false,
            find_job: 0,
            found: None,
        }
    }

    /// 只随下一份新文档生效，避免打断正在编辑的网页，也不唤醒已冻结的后台页。
    pub fn set_motion_on_next_load(&mut self, reduced: bool) {
        self.reduce_motion = reduced;
    }

    /// 空间切换或重新选色时只替换内置起始页的样式，保留焦点和导航历史。
    pub fn set_start_color(&mut self, color: SpaceColor) {
        if self.start_color == color {
            return;
        }
        self.start_color = color;
        if self.url().eq_ignore_ascii_case(START_URL)
            && let Some(isolate) = self.renderer.as_ref().and_then(Renderer::local)
        {
            isolate.send(move |guest, _| guest.apply_start_color(color));
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn has_edited_input(&self) -> bool {
        self.typed.get()
    }

    /// 延迟恢复时保留原有标题，等页面实际显示后再记录访问。
    pub(crate) fn restored(&mut self, title: String) {
        if self.internal_page().is_none() {
            self.history.update_title(title);
        }
        self.visit = VisitKind::Restore;
    }

    /// 尚未加载过的休眠占位页，在用户首次进入对应 Profile 时才关联站点状态。
    /// 已经加载过文档的标签不能换绑，即使后来进入了休眠状态。
    pub fn bind_unused_profile(&mut self, profile: &BrowserCookies) -> bool {
        if self.generation != 0 || !self.discarded {
            return false;
        }
        self.cookies.windows().close_window(self.window_id);
        self.cookies = profile.clone().for_tab();
        self.window_id = self.cookies.windows().allocate_window();
        self.register_window_close_hook();
        true
    }

    fn adopt_window_opening(&mut self, opening: &Opening) {
        if let Some(handle) = opening.window_handle {
            self.cookies.windows().close_window(self.window_id);
            self.window_id = handle;
            self.opener_window = opening.opener_window;
            self.register_window_close_hook();
        }
    }

    fn register_window_close_hook(&self) {
        let flag = Arc::clone(&self.close_requested);
        let wake = Arc::clone(&self.wake);
        self.cookies.windows().register_close_hook(
            self.window_id,
            Arc::new(move || {
                flag.store(true, Ordering::Release);
                wake();
            }),
        );
    }

    /// 固定标签的跨源链接以浮层预览，导航与休眠恢复后继续沿用该策略。
    pub fn set_pinned(&mut self, pinned: bool) {
        if self.pinned == pinned {
            return;
        }
        self.pinned = pinned;
        self.refresh_link_previews();
    }

    /// 预览偏好独立于标签层级。后台页无需唤醒，下一次创建文档时仍沿用。
    pub fn set_link_previews(&mut self, pinned_links: bool, shift_click: bool) {
        if (self.pinned_links, self.shift_click) == (pinned_links, shift_click) {
            return;
        }
        self.pinned_links = pinned_links;
        self.shift_click = shift_click;
        self.refresh_link_previews();
    }

    fn refresh_link_previews(&self) {
        if let Some(renderer) = &self.renderer {
            renderer.send(Job::LinkPreviews {
                pinned: self.pinned && self.pinned_links,
                shift: self.shift_click,
            });
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn url(&self) -> &str {
        self.history
            .current()
            .map_or(START_URL, |entry| entry.url.as_str())
    }

    /// 内部路由仅由宿主写入历史，网页上报的元数据在 apply_event 处过滤。
    pub fn internal_page(&self) -> Option<InternalPage> {
        InternalPage::parse(self.url())
    }

    pub fn title(&self) -> &str {
        self.history
            .current()
            .map_or("New Tab", |entry| entry.title.as_str())
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn load_stage(&self) -> LoadStage {
        if !self.loading {
            LoadStage::Idle
        } else if !self.committed {
            LoadStage::Connecting
        } else if !self.dom_ready {
            LoadStage::Loading
        } else {
            LoadStage::Finishing
        }
    }

    pub fn can_back(&self) -> bool {
        self.history.can_back()
    }

    pub fn can_forward(&self) -> bool {
        self.history.can_forward()
    }

    /// Navigates to `url`, pushing onto the history stack (or replacing when `replace` is true).
    pub fn navigate(&mut self, url: String, replace: bool) {
        self.navigate_with_activation(url, replace, false);
    }

    /// 宿主直接导航。
    pub fn navigate_with_activation(&mut self, url: String, replace: bool, user_activated: bool) {
        self.navigate_from(url, replace, Opening::direct(user_activated));
    }

    /// 由页面里的链接、脚本或表单发起，保留发起文档的源。
    pub fn navigate_from(&mut self, url: String, replace: bool, opening: Opening) {
        self.hold_document();
        let url = InternalPage::canonical_url(url);
        if replace {
            self.history.replace(url.clone());
        } else {
            self.history.push(url.clone());
        }
        self.visit = VisitKind::Navigate;
        self.spawn_and_load(url, opening.source.user_activated, opening);
    }

    /// 重新请求当前的历史记录，见 [`Opening::revisit`]。
    fn revisit(&mut self, user_activated: bool) {
        let url = self.url().to_owned();
        let entry = self.history.current();
        let referrer = entry.and_then(|entry| entry.referrer.clone());
        let opening = Opening::revisit(user_activated, referrer);
        self.spawn_and_load(url, true, opening);
    }

    /// Navigates one step backward in history if possible.
    pub fn back(&mut self) -> bool {
        if self.history.back().is_none() {
            return false;
        }
        self.previous = None;
        self.visit = VisitKind::Back;
        self.revisit(true);
        true
    }

    /// Navigates one step forward in history if possible.
    pub fn forward(&mut self) -> bool {
        if self.history.forward().is_none() {
            return false;
        }
        self.previous = None;
        self.visit = VisitKind::Forward;
        self.revisit(true);
        true
    }

    /// Reloads the current URL in a fresh isolate (user-initiated browser reload).
    pub fn reload(&mut self) {
        self.previous = None;
        self.visit = VisitKind::Reload;
        self.revisit(true);
    }

    /// 页面脚本要求的刷新。来源仍是打开这个页面时的来源，不是它自己。
    fn reload_from(&mut self, mut source: RequestSource) {
        self.previous = None;
        self.visit = VisitKind::Reload;
        let entry = self.history.current();
        source.referrer = entry.and_then(|entry| entry.referrer.clone());
        let url = self.url().to_owned();
        self.spawn_and_load(url, source.user_activated, source.into());
    }

    /// Stops an in-flight load and interrupts any running script.
    pub fn stop(&mut self) {
        self.previous = None;
        self.loading = false;
        self.dom_ready = false;
        if let Some(renderer) = &self.renderer {
            renderer.send(Job::Stop);
        }
    }

    /// Hot-attaches diagnostics and `console.*` forwarding to an already-running tab isolate when
    /// the user opens the embedded `Ctrl+Shift+I` DevTools console mid-session.
    pub fn ensure_diag_attached(&self) {
        if !crate::diag::enabled() {
            return;
        }
        let tab_id = self.id;
        #[cfg(feature = "renderer-process")]
        if let Some(Renderer::Process(process)) = &self.renderer {
            process.attach_diag();
        }
        if let Some(isolate) = self.renderer.as_ref().and_then(Renderer::local) {
            let _ = isolate.send(move |guest, _| {
                guest.attach_diag(tab_id);
            });
        }
    }

    #[cfg(feature = "devtools")]
    pub fn attach_console(&mut self, console: &Arc<crate::diag::LocalConsole>) {
        self.console = Arc::downgrade(console);
        let target = self.console.clone();
        let id = self.id;
        #[cfg(feature = "renderer-process")]
        if let Some(Renderer::Process(process)) = &self.renderer {
            process.route_console(target.clone());
        }
        if let Some(isolate) = self.renderer.as_ref().and_then(Renderer::local) {
            let _ = isolate.send(move |guest, _| {
                guest.attach_diag(id);
                if let Some(watch) = &guest.diag {
                    watch.route_to(target);
                }
            });
        }
    }

    /// Updates the viewport size and scale factor, forwarding to the live isolate if changed.
    pub fn set_viewport(&mut self, width: f32, height: f32, scale: f32) {
        let next = (width, height, scale);
        if self.viewport == next || width <= 0. || height <= 0. {
            return;
        }
        self.viewport = next;
        match &self.renderer {
            Some(Renderer::Local(isolate)) => {
                let guard = isolate.lock().unwrap_or_else(|e| e.into_inner());
                self.viewport_tail
                    .get_or_insert_default()
                    .enqueue(&guard, next);
            }
            #[cfg(feature = "renderer-process")]
            Some(Renderer::Process(process)) => {
                process.submit(
                    Job::Input(PageInput::Viewport {
                        width,
                        height,
                        scale,
                    }),
                    None,
                );
            }
            None => {}
        }
    }

    /// Shows or hides the tab. A frozen page is resumed in place; a discarded one loads again.
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if !visible {
            self.cancel_dialog();
        }
        self.freeze.reset();
        if visible && self.discarded {
            // 恢复标签可以继承媒体权限，但未发生新的导航手势。
            match self.waiting.take() {
                Some(opening) => self.spawn_and_load(self.url().to_owned(), true, opening),
                None => self.revisit(false),
            }
            return;
        }
        if let Some(renderer) = &self.renderer {
            renderer.send(Job::Visibility {
                visible,
                epoch: self.freeze.epoch,
            });
        }
        #[cfg(feature = "renderer-process")]
        self.frames.borrow_mut().set_visible(visible);
        self.sync_zoom();
    }

    /// Closes the tab's page now: its isolate is retired, whoever still holds this session.
    pub fn close(&mut self) {
        self.previous = None;
        self.viewport_tail = None;
        self.dialogs.reset();
        self.unregister_extension_tab();
        #[cfg(feature = "renderer-process")]
        self.frames.borrow_mut().clear();
        self.renderer = None;
        self.live_videos = Arc::new(Mutex::new(None));
        self.last_live_video_rev = 0;
        self.freeze.reset();
        self.loading = false;
        self.dom_ready = false;
        self.crashed = false;
    }

    /// Returns whether the active tab has a direct UI-thread video frame channel.
    pub fn has_live_videos(&self) -> bool {
        self.live_videos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// Returns the shared [`LiveVideoFrames`] handle for this tab, if its media backend supports
    /// direct UI-thread video presentation.
    pub fn live_videos_handle(&self) -> Option<Arc<LiveVideoFrames>> {
        self.live_videos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Pulls a fresh [`VideoFrameTable`] directly from the media backend when its revision changed.
    pub fn poll_live_videos(&mut self) -> Option<Arc<VideoFrameTable>> {
        let live = self
            .live_videos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        live.snapshot_if_changed(&mut self.last_live_video_rev)
            .map(Arc::new)
    }

    /// Pulls and takes ownership of newly arrived direct-channel video frames and removed nodes
    /// (single-consumer UI path), avoiding duplicate multi-megabyte CPU frame copies.
    pub fn poll_live_videos_delta(&mut self) -> Option<(VideoFrameTable, Vec<verve_dom::NodeId>)> {
        let live = self
            .live_videos
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        live.take_if_changed(&mut self.last_live_video_rev)
    }

    /// Forces the next [`Self::poll_live_videos`] call to re-emit the current video frame table
    /// (for example after a background tab released its GPU surface and returned to foreground).
    pub fn reset_live_video_cursor(&mut self) {
        self.last_live_video_rev = u64::MAX;
    }

    /// Whether the tab's page was discarded and has not been loaded again yet.
    pub fn is_discarded(&self) -> bool {
        self.discarded
    }

    /// Whether this tab is currently showing the local Sad Tab crash-recovery page.
    pub fn is_crashed(&self) -> bool {
        self.crashed
    }

    /// Whether this tab is currently marked visible by the host window.
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Whether the tab currently reports active audible media keeping it alive in the background.
    pub fn is_keep_alive(&self) -> bool {
        #[cfg(feature = "renderer-process")]
        if self.frames.borrow().keep_alive() {
            return true;
        }
        self.keep_alive
    }

    /// Updates dark mode preference (`prefers-color-scheme`).
    pub fn set_dark(&mut self, dark: bool) {
        if self.dark == dark {
            return;
        }
        self.dark = dark;
        let _ = self.send_input(PageInput::ColorScheme { dark });
    }

    /// 用于配对按下与松开事件。子帧重新导航时也会更换编号。
    pub fn keyboard_target(&self) -> (u64, u64, u64) {
        #[cfg(feature = "renderer-process")]
        let frame = self.frames.borrow().keyboard_frame();
        #[cfg(not(feature = "renderer-process"))]
        let frame = 0;
        (self.id, self.generation(), frame)
    }

    /// Returns the root serial to wait for, or zero if no root acknowledgement is due.
    pub fn send_input(&self, input: PageInput) -> u64 {
        self.dispatch_input(input).unwrap_or(0)
    }

    /// 成功发给子帧时返回 Some(0)，子帧的序号不能用来等待根文档的回执。
    pub fn dispatch_input(&self, input: PageInput) -> Option<u64> {
        self.renderer.as_ref()?;
        let typed = matches!(input, PageInput::Text(_) | PageInput::Composition(_));
        let paste =
            matches!(&input, PageInput::Key { down: true, key } if verve_dom::is_paste_key(key));
        #[cfg(feature = "renderer-process")]
        let (frame, input) = self.frames.borrow_mut().route_input(input);
        #[cfg(not(feature = "renderer-process"))]
        let frame = 0;
        let activates = frame == 0
            && matches!(
                &input,
                PageInput::Pointer {
                    kind: verve_page::PointerKind::Down | verve_page::PointerKind::Up,
                    ..
                } | PageInput::Key { down: true, .. }
                    | PageInput::Text(_)
            );
        let serial = self.send_to_frame(frame, input);
        if serial == 0 {
            return None;
        }
        if activates {
            self.last_activation.set(Some(Instant::now()));
        }
        if typed {
            self.typed.set(true);
        }
        if paste {
            let (target, waiting, pressed) = self.pastes.get();
            let waiting = if target == frame && pressed.is_some_and(|at| at.elapsed() < PASTE_WAIT)
            {
                waiting.saturating_add(1)
            } else {
                1
            };
            self.pastes.set((frame, waiting, Some(Instant::now())));
        }
        Some(if frame == 0 { serial } else { 0 })
    }

    fn send_to_frame(&self, frame: u64, input: PageInput) -> u64 {
        if frame == 0 {
            return self
                .renderer
                .as_ref()
                .map_or(0, |renderer| renderer.send(Job::Input(input)));
        }
        #[cfg(feature = "renderer-process")]
        return self.frames.borrow().send_input(frame, input);
        #[cfg(not(feature = "renderer-process"))]
        0
    }

    fn ask_clipboard(&self, frame: u64, call: u64, actions: &mut Vec<TabAction>) {
        let (target, waiting, pressed) = self.pastes.get();
        if frame == target && waiting > 0 && pressed.is_some_and(|at| at.elapsed() < PASTE_WAIT) {
            self.pastes.set((frame, waiting - 1, pressed));
            actions.push(TabAction::ReadClipboard(ClipboardCall {
                call,
                frame,
                tab: self.id,
                generation: self.generation(),
            }));
        }
    }

    /// 把剪贴板内容交给来读它的页面。期间换了文档就作废，另一个页面不该收到它。
    pub fn answer_clipboard(&self, asked: ClipboardCall, data: verve_dom::ClipboardData) {
        if asked.tab == self.id && asked.generation == self.generation() {
            let data = super::clipboard::fitting(data);
            self.typed.set(true);
            self.send_to_frame(
                asked.frame,
                PageInput::ClipboardContents {
                    call: asked.call,
                    data,
                },
            );
        }
    }

    /// 菜单打开期间脚本仍会运行。只允许原控件或原编辑区接收剪贴板内容。
    pub fn edit_from_menu(&self, params: Box<verve_page::ContextMenuParams>, edit: MenuEdit) {
        let Some(renderer) = self.renderer.as_ref().filter(|_| params.target.is_some()) else {
            return;
        };
        if !matches!(edit, MenuEdit::Copy | MenuEdit::SelectAll) {
            self.typed.set(true);
        }
        renderer.send(Job::Edit(params, edit));
    }

    /// Exits DOM fullscreen mode in the active isolate if one is open (e.g. on `Escape`).
    pub fn exit_fullscreen(&self) {
        if let Some(renderer) = &self.renderer {
            renderer.send(Job::ExitFullscreen);
        }
    }

    fn request_eval(
        &self,
        script: String,
        deadline: Instant,
        complete: impl FnOnce(Result<String, String>) + Send + 'static,
    ) {
        // 提交时即固定当前文档的渲染器。切页、销毁和超时都不能转交给另一个页面。
        let Some(renderer) = self.renderer.as_ref() else {
            return complete(Err("no active isolate".into()));
        };
        renderer.request(
            Job::Evaluate(Evaluation { script, deadline }),
            move |reply| {
                complete(match reply {
                    Reply::Value(value) => value,
                    _ => Err("unexpected eval reply".into()),
                });
            },
        );
    }

    /// 仅用于无头校验和测试。交互式控制台必须保持窗口线程可用。
    pub fn eval_blocking(&self, script: String, timeout: Duration) -> Result<String, String> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or("invalid eval timeout")?;
        let (tx, rx) = std::sync::mpsc::channel();
        self.request_eval(script, deadline, move |reply| {
            let _ = tx.send(reply);
        });
        rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                std::sync::mpsc::RecvTimeoutError::Timeout => "eval timed out",
                std::sync::mpsc::RecvTimeoutError::Disconnected => "eval renderer disconnected",
            })?
    }

    /// Runs `job` on the active isolate's thread and waits for its answer (diagnostics and tests).
    pub fn with_guest_blocking<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut WebPageGuest) -> R + Send + 'static,
        timeout: Duration,
    ) -> Result<R, String> {
        let isolate = self
            .renderer
            .as_ref()
            .and_then(Renderer::local)
            .ok_or_else(|| "a Rust closure requires an in-process document".to_owned())?;
        let (tx, rx) = std::sync::mpsc::channel();
        isolate.send(move |guest, _| {
            let _ = tx.send(job(guest));
        });
        rx.recv_timeout(timeout)
            .map_err(|_| "guest job timed out".to_owned())
    }

    /// Flushes persistent caches and prints startup trace summaries when enabled.
    pub fn flush_and_trace_blocking(&self, timeout: Duration) {
        if let Some(renderer) = &self.renderer {
            let (tx, rx) = std::sync::mpsc::channel();
            renderer.request(Job::Flush, move |_| {
                let _ = tx.send(());
            });
            let _ = rx.recv_timeout(timeout);
        }
    }

    /// 操作系统实际分配的 PID。内置页、尚未启动或已丢弃的标签没有渲染 PID。
    #[cfg(feature = "renderer-process")]
    pub fn renderer_pid(&self) -> Option<u32> {
        match &self.renderer {
            Some(Renderer::Process(process)) => process.pid(),
            _ => None,
        }
    }

    /// 无窗口检查在本轮 poll 消费的帧信息。桌面窗口直接拿到完整视图。
    #[cfg(feature = "renderer-process")]
    pub fn renderer_observation(&self) -> Option<super::process::Observation> {
        match &self.renderer {
            Some(Renderer::Process(process)) => process.observation(),
            _ => None,
        }
    }

    /// 截取 --check 选定的帧。文件路径始终只在宿主侧使用。
    #[cfg(feature = "renderer-process")]
    pub fn renderer_capture(
        &self,
        frame: super::process::Observation,
        size: (u32, u32),
        timeout: Duration,
    ) -> std::io::Result<Vec<u8>> {
        match &self.renderer {
            Some(Renderer::Process(process)) => process.capture(frame, size, timeout),
            _ => Err(std::io::Error::other("no renderer to capture")),
        }
    }

    /// Drains the newest view and any queued page events from the active isolate.
    pub fn poll(&mut self) -> (Option<PageView>, Vec<TabAction>) {
        if self.close_requested.swap(false, Ordering::AcqRel) {
            return (None, vec![TabAction::CloseRequested]);
        }
        #[cfg(feature = "renderer-process")]
        let (mut root_remote_frames, mut root_frame_events) = (None, Vec::new());
        let (mut view, events, incoming_dialog, dead) = match &mut self.renderer {
            None => return (None, Vec::new()),
            Some(Renderer::Local(isolate)) => {
                let guard = isolate.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.take_view(),
                    guard.take_events(),
                    self.dialogs.take_local(),
                    matches!(guard.health(), verve::isolate::Health::Dead(_)),
                )
            }
            #[cfg(feature = "renderer-process")]
            Some(Renderer::Process(process)) => match process.poll() {
                Some(polled) => {
                    root_remote_frames = polled.remote_frames;
                    root_frame_events = polled.frame_events;
                    (
                        polled.frame,
                        polled.events,
                        polled
                            .dialog
                            .map(|(ticket, req)| dialog::IncomingDialog::Process(ticket, req)),
                        false,
                    )
                }
                None => {
                    // 退出优先于排队的导航或重载，不能为已被结束的标签重启进程。
                    self.close();
                    return (None, vec![TabAction::RendererExited]);
                }
            },
        };
        self.drain_previous();
        let mut actions = Vec::new();
        let mut meta_dirty = false;
        if dead && self.loading {
            self.loading = false;
            meta_dirty = true;
        }
        let mut pending_nav = None;
        let mut pending_reload = None;
        let generation = self.generation;
        for event in events {
            meta_dirty |=
                self.apply_event(event, &mut actions, &mut pending_nav, &mut pending_reload);
        }
        if let Some(incoming) = incoming_dialog {
            self.receive_dialog(incoming, &mut actions);
        }
        #[cfg(feature = "renderer-process")]
        if self.generation == generation
            && matches!(self.renderer, Some(Renderer::Process(_)))
            && let Some(settings) = super::process::settings()
        {
            let mut oopif_dirty = false;
            let previous_keep_alive = self.is_keep_alive();
            let mut oopif_top_nav = None;
            if let Some(overlays) = root_remote_frames {
                oopif_dirty |= self.frames.borrow_mut().update_geometries(
                    0,
                    overlays,
                    self.viewport.2,
                    self.visible,
                );
            }
            let root_url = self.url().to_owned();
            let spawn_ctx = frames::SpawnContext {
                settings,
                tab_id: self.id,
                window_id: self.window_id,
                root_url: &root_url,
                generation: self.generation,
                scale: self.viewport.2,
                zoom: self.zoom,
                dark: self.dark,
                visible: self.visible,
                remote_fonts: self.remote_fonts,
                reduce_motion: self.reduce_motion,
                start_color: self.start_color,
                measurer: &self.measurer,
                cookies: &self.cookies,
                wake: &self.wake,
                #[cfg(feature = "devtools")]
                console: &self.console,
            };
            let root_send = |cmd: super::process::HostToFrame| {
                if let Some(Renderer::Process(process)) = &self.renderer {
                    process.send_frame_command(cmd);
                }
            };
            if !root_frame_events.is_empty() {
                oopif_dirty |= self.frames.borrow_mut().handle_frame_events(
                    0,
                    root_frame_events,
                    &spawn_ctx,
                    &root_send,
                    &mut oopif_top_nav,
                );
            }
            let polled_frames = self.frames.borrow_mut().poll_all(&spawn_ctx, &root_send);
            self.dialogs.prune_subframe(self.frames.get_mut());
            meta_dirty |= previous_keep_alive != self.is_keep_alive();
            oopif_dirty |= polled_frames.composite_dirty;
            if let Some(top) = polled_frames.top_nav {
                oopif_top_nav = Some(top);
            }
            for (frame, child_event) in polled_frames.events {
                match child_event {
                    TabEvent::ReadClipboard { call } => {
                        self.ask_clipboard(frame, call, &mut actions)
                    }
                    TabEvent::ChooseFiles(request) => {
                        actions.extend(self.ask_files(frame, request).map(TabAction::ChooseFiles));
                    }
                    event => {
                        meta_dirty |= self.apply_event(
                            event,
                            &mut actions,
                            &mut pending_nav,
                            &mut pending_reload,
                        );
                    }
                }
            }
            for (frame_tok, ticket, req) in polled_frames.dialogs {
                self.receive_dialog(
                    dialog::IncomingDialog::Subframe(frame_tok, ticket, req),
                    &mut actions,
                );
            }
            if let Some((url, user_activated)) = oopif_top_nav
                && pending_nav.is_none()
            {
                let mut opening = Opening::default();
                opening.source.user_activated = user_activated;
                pending_nav = Some((url, false, opening));
            }
            if view.is_some() || oopif_dirty {
                view = self.frames.get_mut().compose(view);
            }
        }
        if self.generation != generation {
            // 导航变成下载后已回到原页面，这一帧属于被放弃的文档。
            view = None;
        }
        if let Some((url, replace, opening)) = pending_nav {
            self.navigate_from(url, replace, opening);
            actions.push(TabAction::DocumentChanged(self.generation));
            meta_dirty = true;
        } else if let Some(source) = pending_reload {
            self.reload_from(source);
            actions.push(TabAction::DocumentChanged(self.generation));
            meta_dirty = true;
        }
        if meta_dirty {
            actions.push(TabAction::MetaChanged);
        }
        (view, actions)
    }

    fn commit_document(&mut self, url: String, actions: &mut Vec<TabAction>) {
        self.previous = None;
        self.committed = true;
        let kind = if same_address(self.url(), &url) {
            self.history.update_url(url.clone());
            self.visit
        } else {
            self.history.replace(url.clone());
            VisitKind::Redirect
        };
        let redirected = kind == VisitKind::Redirect;
        actions.push(self.visit_action(kind, url.clone()));
        // 重定向后可能换了网站。
        self.sync_zoom();
        self.sync_extensions_on_commit(&url, redirected);
    }

    fn update_in_page_url(&mut self, url: String, actions: &mut Vec<TabAction>) {
        self.history.update_url(url.clone());
        if self.committed {
            actions.push(self.visit_action(VisitKind::SameDocument, url));
        }
    }

    fn visit_action(&self, kind: VisitKind, url: String) -> TabAction {
        TabAction::Visit {
            kind,
            url,
            title: self.title().to_owned(),
        }
    }

    fn update_visit_title(&mut self, title: String, actions: &mut [TabAction]) {
        self.history.update_title(title);
        // 剪贴板等动作可能插在提交与标题事件之间。只给本批最后一次访问回填，
        // 即使 SPA 多次返回相同地址，也不改写先前步骤的标题。
        if self.committed
            && let Some(TabAction::Visit { url, title, .. }) = actions
                .iter_mut()
                .rev()
                .find(|action| matches!(action, TabAction::Visit { .. }))
            && url == self.url()
        {
            *title = self.title().to_owned();
        }
    }

    fn apply_event(
        &mut self,
        event: TabEvent,
        actions: &mut Vec<TabAction>,
        pending_nav: &mut Option<(String, bool, Opening)>,
        pending_reload: &mut Option<RequestSource>,
    ) -> bool {
        match event {
            // 崩溃恢复页只用来展示静态说明与“Reload”按钮，绝不能覆盖原地址、标题或写入历史记录。
            TabEvent::LoadStarted
            | TabEvent::Committed { .. }
            | TabEvent::InPageUrl { .. }
            | TabEvent::DomContentLoaded
            | TabEvent::LoadFinished
            | TabEvent::LoadFailed { .. }
            | TabEvent::TitleChanged(_)
                if self.crashed =>
            {
                return false;
            }
            // 防止网页通过重定向、同文档变更或错误地址写入原生路由，
            // 否则后退、刷新或恢复工作区时会把它当成宿主发起的导航。
            TabEvent::Committed { ref url }
            | TabEvent::InPageUrl { ref url }
            | TabEvent::LoadFailed { ref url, .. }
                if InternalPage::parse(url).is_some() =>
            {
                return false;
            }
            TabEvent::ContextMenu(mut params) => {
                if self.visible {
                    for source in [&mut params.link_source, &mut params.src_source] {
                        *source = opening::reported(std::mem::take(source));
                    }
                    actions.push(TabAction::ContextMenu(params));
                }
                return false;
            }
            TabEvent::LoadStarted => {
                self.loading = true;
                self.dom_ready = false;
            }
            TabEvent::Committed { url } => self.commit_document(url, actions),
            TabEvent::InPageUrl { url } => self.update_in_page_url(url, actions),
            TabEvent::DomContentLoaded => {
                if !self.loading || self.dom_ready {
                    return false;
                }
                self.dom_ready = true;
            }
            TabEvent::LoadFinished => {
                self.loading = false;
                self.dom_ready = false;
            }
            TabEvent::LoadFailed { url, .. } => {
                self.previous = None;
                self.committed = false;
                self.dom_ready = false;
                self.history.update_url(url);
                self.loading = false;
            }
            TabEvent::TitleChanged(title) => self.update_visit_title(title, actions),
            TabEvent::NavigateRequest {
                url,
                replace,
                opening,
            } => {
                if is_allowed_navigation(&url)
                    && let Some(opening) =
                        navigation::reported(self.url(), &url, opening, self.last_activation.get())
                {
                    *pending_nav = Some((url, replace, opening));
                }
                return false;
            }
            TabEvent::ReloadRequest { source } => {
                *pending_reload = Some(opening::reported(source));
                return false;
            }
            TabEvent::OpenTab { url, opening } => {
                if opening.body.is_none()
                    && self.url() == START_URL
                    && url.trim_end_matches('/') == "verve://command"
                {
                    actions.push(TabAction::CommandBar);
                } else if is_allowed_navigation(&url)
                    && let Some(mut opening) =
                        navigation::reported(self.url(), &url, opening, self.last_activation.get())
                {
                    if let Some(handle) = opening.window_handle {
                        if self.cookies.windows().claim_child(self.window_id, handle) {
                            opening.opener_window = Some(self.window_id);
                        } else {
                            opening.window_handle = None;
                            opening.opener_window = None;
                        }
                    }
                    actions.push(TabAction::OpenTab { url, opening });
                }
                return false;
            }
            TabEvent::Download(download) => {
                let navigation = download.navigation;
                self.page_download(*download, actions);
                return navigation;
            }
            TabEvent::Peek { url, opening } => {
                if is_allowed_navigation(&url)
                    && let Some(opening) =
                        navigation::reported(self.url(), &url, opening, self.last_activation.get())
                {
                    actions.push(TabAction::Peek { url, opening });
                }
                return false;
            }
            TabEvent::FormProblem(message) => {
                let message = notice(&message);
                if self.visible && !message.is_empty() {
                    actions.push(TabAction::Notice(message));
                }
                return false;
            }
            TabEvent::WriteClipboard(data) => {
                actions.push(TabAction::WriteClipboard(data));
                return false;
            }
            TabEvent::ReadClipboard { call } => {
                self.ask_clipboard(0, call, actions);
                return false;
            }
            TabEvent::ChooseFiles(request) => {
                actions.extend(self.ask_files(0, request).map(TabAction::ChooseFiles));
                return false;
            }
            TabEvent::ZoomDelta { zoom_in } => {
                actions.push(TabAction::Zoom(if zoom_in { Step::In } else { Step::Out }));
                return false;
            }
            TabEvent::KeepAlive(on) => return std::mem::replace(&mut self.keep_alive, on) != on,
            TabEvent::FormDraft { epoch } => {
                return !self.visible && epoch == self.freeze.epoch && !self.typed.replace(true);
            }
            TabEvent::FreezeChanged { epoch, frozen } => {
                return !self.visible
                    && epoch == self.freeze.epoch
                    && std::mem::replace(&mut self.freeze.frozen, frozen) != frozen;
            }
            TabEvent::ManualFreezeResult { epoch, accepted } => {
                return !self.visible && self.freeze.complete_manual(epoch, accepted);
            }
            TabEvent::Found(report) => return self.note_found(report),
            TabEvent::FullscreenChanged(on) => {
                actions.push(TabAction::FullscreenChanged(on));
                return false;
            }
        }
        true
    }

    /// 先断开上一代文档及其视频源。原生页面和两种渲染方式都经过这里。
    fn reset_document(&mut self) {
        self.last_activation.take();
        self.finding = false;
        self.find_job = 0;
        self.found = None;
        self.viewport_tail = None;
        self.committed = false;
        self.dom_ready = false;
        #[cfg(feature = "renderer-process")]
        self.frames.borrow_mut().clear();
        self.renderer = None;
        self.discarded = false;
        self.crashed = false;
        self.waiting = None;
        self.freeze = BackgroundFreeze::default();
        self.typed.set(false);
        self.choosing.set(false);
        self.dialogs.reset();
        self.keep_alive = false;
        self.issued += 1;
        self.generation = self.issued;
        self.auto_download = false;
        self.live_videos = Arc::default();
        self.last_live_video_rev = 0;
    }

    /// 渲染子进程异常退出时展示本地静态恢复页（Sad Tab），不触碰用户 Profile Cookie/存储，
    /// 保留原有地址和前进/后退历史；点击页面中的 Reload 或触发宿主刷新即可重新启动全新渲染进程。
    #[cfg(feature = "renderer-process")]
    pub fn show_crashed_page(&mut self) {
        self.pastes.take();
        self.previous = None;
        self.unregister_extension_tab();
        self.reset_document();
        self.crashed = true;
        self.loading = false;
        let crashed_url = self.url().to_owned();
        let config = PageConfig {
            viewport: (self.viewport.0, self.viewport.1),
            scale: self.viewport.2,
            dark: self.dark,
            visible: self.visible,
            measurer: Arc::clone(&self.measurer),
            // 崩溃恢复页使用空白临时 Profile，绝不把站点状态暴露给本地恢复文档。
            cookies: BrowserCookies::new(),
            remote_fonts: false,
            frame_waker: Some(Arc::clone(&self.wake)),
            live_videos: Some(Arc::clone(&self.live_videos)),
        };
        let wake = Arc::clone(&self.wake);
        let options = IsolateOptions {
            name: format!("browser-tab-{}-crashed-g{}", self.id, self.generation),
            stack_size: TAB_STACK_SIZE,
            idle: Duration::from_millis(250),
        };
        let create = move || {
            #[cfg(windows)]
            {
                WebPageGuest::new_with_media(config, super::process::deferred())
            }
            #[cfg(not(windows))]
            {
                WebPageGuest::new(config)
            }
        };
        if let Ok(isolate) = Isolate::spawn(options, create, move || wake()) {
            let poker = isolate.poker();
            let _ = isolate.send(move |guest, _| {
                guest.attach_waker(poker);
                guest.load_crashed_page(&crashed_url);
            });
            self.renderer = Some(Renderer::Local(Arc::new(Mutex::new(isolate))));
        }
    }

    fn spawn_and_load(&mut self, url: String, grant_media: bool, opening: Opening) {
        self.pastes.take();
        self.reset_document();
        // 没有发起文档的导航来自地址栏、书签或启动参数。
        let source = &opening.source;
        self.load_activated = source.user_activated || source.origin.is_none();
        self.history.set_referrer(source.referrer.clone());
        if self.internal_page().is_some() {
            self.previous = None;
            self.loading = false;
            return;
        }
        crate::net::preconnect_url(&url);
        self.zoom = self.cookies.zooms().percent(&url);
        let is_builtin = is_builtin(&url);
        self.loading = !is_builtin;
        if let Some(entry) = self.history.current()
            && entry.title.is_empty()
        {
            self.history.update_title(fallback_title(&url));
        }
        let config = PageConfig {
            viewport: (self.viewport.0, self.viewport.1),
            scale: self.viewport.2,
            dark: self.dark,
            visible: self.visible,
            measurer: Arc::clone(&self.measurer),
            cookies: self.cookies.clone(),
            remote_fonts: self.remote_fonts,
            frame_waker: Some(Arc::clone(&self.wake)),
            live_videos: Some(Arc::clone(&self.live_videos)),
        };
        let wake = Arc::clone(&self.wake);
        let load = Load {
            tab_id: self.id,
            window_id: self.window_id,
            opener_window: self.opener_window,
            url,
            opening,
            grant_media: grant_media && !is_builtin,
            pinned_links: self.pinned && self.pinned_links,
            shift_click: self.shift_click,
            reduce_motion: self.reduce_motion,
            start_color: self.start_color,
            #[cfg(feature = "renderer-process")]
            zoom: f32::from(self.zoom) / 100.,
        };
        #[cfg(feature = "renderer-process")]
        if !is_builtin && let Some(settings) = super::process::settings() {
            let initial_url = load.url.clone();
            let process = super::process::RendererProcess::start(
                settings,
                self.generation,
                load,
                config,
                wake,
                #[cfg(feature = "devtools")]
                self.console.clone(),
            );
            self.renderer = Some(Renderer::Process(process));
            self.register_extension_tab(&initial_url);
            return;
        }
        let initial_url = load.url.clone();
        let options = load.options(self.generation);
        let create = move || {
            // 普通站点交给子进程后，打开内置新标签页不必再在宿主启动媒体探针。
            #[cfg(all(feature = "renderer-process", windows))]
            if is_builtin && super::process::settings().is_some() {
                return WebPageGuest::new_with_media(config, super::process::deferred());
            }
            WebPageGuest::new(config)
        };
        let local_dialog = self.dialogs.attach_local(Arc::clone(&wake));
        if let Ok(isolate) = Isolate::spawn(options, create, move || wake()) {
            let poker = isolate.poker();
            #[cfg(feature = "devtools")]
            let console = self.console.clone();
            let _ = isolate.send(move |guest, _| {
                guest.attach_waker(poker);
                guest.attach_diag(load.tab_id);
                guest
                    .document
                    .set_dialog_handler(move |request| local_dialog.ask(request));
                #[cfg(feature = "devtools")]
                if let Some(watch) = &guest.diag {
                    watch.route_to(console);
                }
                load.run(guest);
            });
            self.renderer = Some(Renderer::Local(Arc::new(Mutex::new(isolate))));
            self.register_extension_tab(&initial_url);
        }
    }
}

pub(super) fn is_builtin(url: &str) -> bool {
    url.eq_ignore_ascii_case(START_URL) || url.eq_ignore_ascii_case("about:blank")
}

/// 两种运行方式在执行第一个脚本前应用同样的页面策略。
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub(super) struct Load {
    pub(super) tab_id: u64,
    pub(super) window_id: u64,
    pub(super) opener_window: Option<u64>,
    pub(super) url: String,
    opening: Opening,
    grant_media: bool,
    pinned_links: bool,
    shift_click: bool,
    reduce_motion: bool,
    start_color: SpaceColor,
    #[cfg(feature = "renderer-process")]
    pub(super) zoom: f32,
}

impl Load {
    #[cfg(feature = "renderer-process")]
    pub(super) fn form_source(&self) -> Option<&RequestSource> {
        self.opening.body.as_ref().map(|_| &self.opening.source)
    }

    pub(super) fn options(&self, generation: u64) -> IsolateOptions {
        IsolateOptions {
            name: format!("browser-tab-{}-g{generation}", self.tab_id),
            stack_size: TAB_STACK_SIZE,
            idle: Duration::from_millis(250),
        }
    }

    pub(super) fn run(self, guest: &mut WebPageGuest) {
        if self.reduce_motion {
            guest.document.set_reduced_motion(&mut guest.runtime, true);
        }
        if self.pinned_links || !self.shift_click {
            super::input::configure_link_previews(
                &guest.document,
                self.pinned_links,
                self.shift_click,
            );
        }
        if self.grant_media {
            guest.grant_media_activation();
        }
        guest.bind_window_handle(self.window_id, self.opener_window);
        guest.load_url_from(&self.url, self.opening);
        if self.start_color != SpaceColor::Iris && self.url.eq_ignore_ascii_case(START_URL) {
            guest.apply_start_color(self.start_color);
        }
    }
}

impl WebPageGuest {
    pub(super) fn edit_from_menu(
        &mut self,
        params: &verve_page::ContextMenuParams,
        edit: MenuEdit,
    ) {
        let Some(target) = params.target else { return };
        let doc = &self.document;
        if self.lifecycle.frozen || doc.is_hidden() || !doc.dom().is_connected(target) {
            return;
        }
        let focus = doc.focused();
        if params.is_editable {
            let host = doc.dom().editing_host(target);
            if !(doc.is_text_field(target) && focus == Some(target)
                || host.is_some() && host == focus)
            {
                return;
            }
        } else if !matches!(edit, MenuEdit::Copy | MenuEdit::SelectAll)
            || focus.is_some_and(|id| doc.is_text_field(id) && id != target)
        {
            return;
        }
        if matches!(edit, MenuEdit::Copy | MenuEdit::Cut | MenuEdit::Delete)
            && (params.selection_text.is_empty()
                || doc.context_selection(target) != params.selection_text)
        {
            return;
        }
        match edit {
            MenuEdit::Undo => {
                doc.exec_command(&mut self.runtime, "undo", "");
            }
            MenuEdit::Redo => {
                doc.exec_command(&mut self.runtime, "redo", "");
            }
            MenuEdit::Delete => {
                doc.exec_command(&mut self.runtime, "delete", "");
            }
            MenuEdit::Copy => {
                doc.copy(&mut self.runtime);
            }
            MenuEdit::Cut => {
                doc.cut(&mut self.runtime);
            }
            MenuEdit::Paste(data) => doc.paste(&mut self.runtime, &data),
            MenuEdit::SelectAll => {
                doc.exec_command(&mut self.runtime, "selectAll", "");
            }
        }
        self.publish.ack_pending = true;
        self.layout.follow_caret(&mut self.runtime, doc);
        self.note_activity();
    }

    fn apply_start_color(&mut self, color: SpaceColor) {
        const SHEET: &str = "verve-start-theme";
        if self.document.awaiting_commit() || self.document.url() != START_URL {
            return;
        }
        if color == SpaceColor::Iris {
            verve_dom::remove_stylesheet(self.runtime.context(), SHEET);
        } else {
            let css = crate::url_bar::start_page::palette_css(color);
            verve_dom::insert_stylesheet(self.runtime.context(), SHEET, &css, false);
        }
        self.publish.needs_publish = true;
    }
}

#[cfg(test)]
mod viewport_tests;

#[cfg(test)]
mod internal_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn motion_preference_applies_to_first_document_and_after_reload_only() {
        let init = TabInit {
            id: 17,
            url: "about:blank".into(),
            viewport: (640., 480., 1.),
            dark: false,
            visible: true,
            measurer: Arc::new(verve_layout::HeadlessMeasurer),
            cookies: BrowserCookies::new(),
            remote_fonts: false,
            wake: Arc::new(|| {}),
        };
        let mut tab = TabSession::new_with_preferences(init, false, true);
        let query = |tab: &TabSession| {
            tab.eval_blocking(
                "String(matchMedia('(prefers-reduced-motion: reduce)').matches)".into(),
                Duration::from_secs(3),
            )
            .expect("motion preference")
        };
        assert_eq!(query(&tab), "true");
        tab.set_motion_on_next_load(false);
        assert_eq!(query(&tab), "true");
        tab.reload();
        assert_eq!(query(&tab), "false");
        tab.close();
    }

    #[test]
    fn normalized_commit_is_not_a_redirect_and_title_belongs_to_the_latest_step() {
        assert!(!same_address("invalid", "also invalid"));
        assert!(!same_address(
            "https://site.test/a?q=1",
            "https://site.test/a?q=2"
        ));
        assert!(!same_address(
            "https://site.test/#a",
            "https://site.test/#b"
        ));
        let mut session = TabSession::new_discarded(TabInit {
            id: 1,
            url: "HTTPS://Site.TEST:443".into(),
            viewport: (640., 480., 1.),
            dark: false,
            visible: false,
            measurer: Arc::new(verve_layout::HeadlessMeasurer),
            cookies: BrowserCookies::new(),
            remote_fonts: false,
            wake: Arc::new(|| {}),
        });
        let mut actions = Vec::new();
        let url = "https://site.test/";
        for event in [
            TabEvent::Committed { url: url.into() },
            TabEvent::TitleChanged("Home".into()),
            TabEvent::InPageUrl { url: url.into() },
            TabEvent::WriteClipboard(Box::default()),
            TabEvent::TitleChanged("Chapter".into()),
            TabEvent::Committed {
                url: "https://another.test/".into(),
            },
        ] {
            session.apply_event(event, &mut actions, &mut None, &mut None);
        }
        let visits = actions
            .into_iter()
            .filter_map(|action| match action {
                TabAction::Visit { kind, title, .. } => Some((kind, title)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            visits,
            [
                (VisitKind::Open, "Home".to_owned()),
                (VisitKind::SameDocument, "Chapter".to_owned()),
                (VisitKind::Redirect, "another.test".to_owned()),
            ]
        );
    }

    /// 渲染进程不可信。没有按过粘贴、按键已用掉或换了文档时，都读不到剪贴板。
    #[test]
    fn a_page_reads_the_clipboard_once_for_each_paste_key() {
        let mut session = TabSession::new(TabInit {
            id: 1,
            url: "about:blank".into(),
            viewport: (640., 480., 1.),
            dark: false,
            visible: true,
            measurer: Arc::new(verve_layout::HeadlessMeasurer),
            cookies: BrowserCookies::new(),
            remote_fonts: false,
            wake: Arc::new(|| {}),
        });
        let asks = |session: &mut TabSession| {
            let mut actions = Vec::new();
            let event = TabEvent::ReadClipboard { call: 7 };
            session.apply_event(event, &mut actions, &mut None, &mut None);
            matches!(actions.as_slice(), [TabAction::ReadClipboard(asked)] if asked.call == 7)
        };
        let press = |session: &TabSession, name: &str| {
            session.send_input(PageInput::Key {
                down: true,
                key: verve_dom::Key {
                    key: name.into(),
                    modifiers: verve_dom::Modifiers {
                        ctrl: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            });
        };
        assert!(!asks(&mut session));
        press(&session, "b");
        assert!(!asks(&mut session));
        press(&session, "v");
        assert!(asks(&mut session));
        assert!(!asks(&mut session));
        press(&session, "v");
        session.reload();
        assert!(!asks(&mut session));
        session.close();
    }
}
