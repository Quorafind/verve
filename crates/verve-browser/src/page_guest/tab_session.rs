//! Per-tab navigation session (`TabSession`) and isolate lifecycle controller.

#[path = "../boosts/guest.rs"]
mod boost_guest;
#[cfg(feature = "renderer-process")]
mod boost_pick;
#[cfg(feature = "devtools")]
mod console_eval;
#[cfg(feature = "devtools")]
pub use console_eval::ConsoleEval;
#[cfg(all(feature = "devtools", feature = "gpui"))]
mod control_click;

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use verve::browser_net::RequestSource;
use verve::isolate::{Isolate, Options as IsolateOptions};
use verve_layout::TextMeasurer;
use verve_page::{LiveVideoFrames, PageInput, PageView, VideoFrameTable};

use super::job::{Evaluation, Job, Renderer, Reply};
use super::{PageConfig, TabAction, TabEvent, WebPageGuest};
use crate::cookies::BrowserCookies;
use crate::history::{History, fallback_title};
use crate::timeline::VisitKind;
use crate::url_bar::{InternalPage, START_URL, is_allowed_navigation};
use crate::workspace::SpaceColor;

/// Per-tab isolate thread stack size (8 MiB; native recursion limit is 4 MiB, well above 1 MiB).
pub(super) const TAB_STACK_SIZE: usize = 8 * 1024 * 1024;

const DIRECT_NAVIGATION: RequestSource = RequestSource {
    origin: None,
    user_activated: true,
};

// 在替换历史前只取发起文档的源。无法解析的来源也不能被误认成地址栏直达。
fn page_source(url: &str, user_activated: bool) -> RequestSource {
    let origin = url::Url::parse(url)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|_| "null".into());
    RequestSource {
        origin: Some(origin),
        user_activated,
    }
}

// 渲染进程只可报告序列化后的源，不能将缺失或异常的来源解释为宿主手势。
fn renderer_source(source: RequestSource) -> RequestSource {
    if let Some(origin) = source.origin.as_deref()
        && (origin == "null"
            || url::Url::parse(origin)
                .is_ok_and(|url| url.origin().ascii_serialization() == origin))
    {
        return source;
    }
    RequestSource {
        origin: Some("null".into()),
        user_activated: false,
    }
}

/// 同一地址的默认端口、主机名大小写、空路径等规范化不代表发生了重定向。
fn same_address(requested: &str, committed: &str) -> bool {
    requested == committed
        || matches!(
            (url::Url::parse(requested), url::Url::parse(committed)),
            (Ok(a), Ok(b)) if a == b
        )
}

#[derive(Default)]
struct BackgroundFreeze {
    epoch: u64,
    frozen: bool,
    early_requested: bool,
    manual: ManualFreeze,
}

impl BackgroundFreeze {
    /// 切换可见性后可能收到旧请求的回执，只有当前待确认的冻结可以更新状态。
    fn complete_manual(&mut self, epoch: u64, accepted: bool) -> bool {
        if self.epoch != epoch {
            return false;
        }
        let ManualFreeze::Pending { was_held } = self.manual else {
            return false;
        };
        self.manual = if accepted || was_held {
            ManualFreeze::Held
        } else {
            ManualFreeze::Automatic
        };
        true
    }
    fn reset(&mut self) {
        *self = Self {
            epoch: self.epoch.wrapping_add(1),
            ..Self::default()
        };
    }
}

#[derive(Clone, Copy, Default)]
enum ManualFreeze {
    #[default]
    Automatic,
    Pending {
        was_held: bool,
    },
    Held,
}

type Viewport = (f32, f32, f32);

/// 由宿主菜单触发的页面编辑操作，粘贴文本由宿主读取。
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
    Paste(String),
    SelectAll,
}

#[derive(Default)]
struct ViewportTail {
    job: u64,
    slot: Arc<Mutex<Option<Viewport>>>,
}

impl ViewportTail {
    fn enqueue(&mut self, isolate: &Isolate<WebPageGuest>, next: Viewport) {
        // 只覆盖队尾。输入、求值和生命周期作业都必须看到其前面的尺寸。
        let reuse = if let Ok(mut pending) = self.slot.try_lock() {
            if pending.is_none() {
                *pending = Some(next);
                true
            } else if self.job == isolate.last_sent() {
                *pending = Some(next);
                return;
            } else {
                false
            }
        } else {
            false
        };
        // 旧作业尚未取走尺寸或正在消费时，让它独占旧槽，发送线程不等锁。
        if !reuse {
            self.slot = Arc::new(Mutex::new(Some(next)));
        }
        let slot = Arc::clone(&self.slot);
        self.job = isolate.send(move |guest, _| {
            let next = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some((width, height, scale)) = next {
                guest.apply_input(PageInput::Viewport {
                    width,
                    height,
                    scale,
                });
            }
        });
    }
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
    #[cfg(feature = "devtools")]
    console: std::sync::Weak<crate::diag::LocalConsole>,
    generation: u64,
    history: History,
    pub(crate) committed: bool,
    dom_ready: bool,
    visit: VisitKind,
    loading: bool,
    viewport: Viewport,
    viewport_tail: Option<ViewportTail>,
    dark: bool,
    start_color: SpaceColor,
    reduce_motion: bool,
    visible: bool,
    measurer: Arc<dyn TextMeasurer>,
    cookies: BrowserCookies,
    remote_fonts: bool,
    wake: Arc<dyn Fn() + Send + Sync>,
    renderer: Option<Renderer>,
    /// Direct UI-thread video frame channel populated when the active media backend supports it.
    live_videos: Arc<Mutex<Option<Arc<LiveVideoFrames>>>>,
    last_live_video_rev: u64,
    /// The page was let go in the background ([`TabSession::discard`]); showing the tab loads
    /// its current history entry again.
    discarded: bool,
    freeze: BackgroundFreeze,
    /// The person typed into this document: what they typed would be lost with it.
    typed: Cell<bool>,
    /// The page says it has work a person would miss (media playing).
    keep_alive: bool,
    pinned: bool,
    pinned_links: bool,
    shift_click: bool,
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
        user_activated: bool,
    ) -> TabSession {
        self.open_inner(
            workspace,
            tier,
            title,
            lazy,
            user_activated,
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
        user_activated: bool,
        console: Option<&Arc<crate::diag::LocalConsole>>,
    ) -> TabSession {
        self.open_inner(workspace, tier, title, lazy, user_activated, console)
    }

    fn open_inner(
        self,
        workspace: &crate::workspace::Workspace,
        tier: crate::workspace::Tier,
        title: String,
        lazy: bool,
        user_activated: bool,
        #[cfg(feature = "devtools")] console: Option<&Arc<crate::diag::LocalConsole>>,
    ) -> TabSession {
        let visible = self.visible;
        let mut session = TabSession::new_discarded(self);
        session.start_color = workspace.current().color;
        session.set_motion_on_next_load(workspace.reduce_motion);
        #[cfg(feature = "devtools")]
        if let Some(log) = console {
            session.console = Arc::downgrade(log);
        }
        if !lazy {
            session.visible = visible;
            session.spawn_and_load(
                session.url().to_owned(),
                visible && user_activated,
                RequestSource::default(),
            );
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
        session.spawn_and_load(
            session.url().to_owned(),
            user_activated,
            RequestSource::default(),
        );
        session
    }

    /// Creates a lazy background tab session that stays discarded (zero isolate/JS memory) until
    /// first shown via [`Self::set_visible(true)`], preserving its URL and fallback title.
    pub fn new_discarded(init: TabInit) -> Self {
        let history = History::new(InternalPage::canonical_url(init.url));
        Self {
            id: init.id,
            #[cfg(feature = "devtools")]
            console: std::sync::Weak::new(),
            generation: 0,
            history,
            committed: false,
            dom_ready: false,
            visit: VisitKind::Open,
            loading: false,
            viewport: init.viewport,
            viewport_tail: None,
            dark: init.dark,
            start_color: SpaceColor::Iris,
            reduce_motion: false,
            visible: false,
            measurer: init.measurer,
            cookies: init.cookies.for_tab(),
            remote_fonts: init.remote_fonts,
            wake: init.wake,
            renderer: None,
            live_videos: Arc::new(Mutex::new(None)),
            last_live_video_rev: 0,
            discarded: true,
            freeze: BackgroundFreeze::default(),
            typed: Cell::new(false),
            keep_alive: false,
            pinned: false,
            pinned_links: true,
            shift_click: true,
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
        self.cookies = profile.clone().for_tab();
        true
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

    /// 宿主直接导航。网页内的链接、脚本和重载保留发起文档的源。
    pub fn navigate_with_activation(&mut self, url: String, replace: bool, user_activated: bool) {
        let source = RequestSource {
            origin: None,
            user_activated,
        };
        self.navigate_from(url, replace, source);
    }

    /// 在当前预览页跟随用户点击的链接，保留原页的源。
    pub(crate) fn navigate_link(&mut self, url: String) {
        self.navigate_from(url, false, page_source(self.url(), true));
    }

    fn navigate_from(&mut self, url: String, replace: bool, source: RequestSource) {
        let url = InternalPage::canonical_url(url);
        if replace {
            self.history.replace(url.clone());
        } else {
            self.history.push(url.clone());
        }
        self.visit = VisitKind::Navigate;
        self.spawn_and_load(url, source.user_activated, source);
    }

    /// Navigates one step backward in history if possible.
    pub fn back(&mut self) -> bool {
        let Some(url) = self.history.back() else {
            return false;
        };
        self.visit = VisitKind::Back;
        self.spawn_and_load(url, true, DIRECT_NAVIGATION);
        true
    }

    /// Navigates one step forward in history if possible.
    pub fn forward(&mut self) -> bool {
        let Some(url) = self.history.forward() else {
            return false;
        };
        self.visit = VisitKind::Forward;
        self.spawn_and_load(url, true, DIRECT_NAVIGATION);
        true
    }

    /// Reloads the current URL in a fresh isolate (user-initiated browser reload).
    pub fn reload(&mut self) {
        self.reload_from(DIRECT_NAVIGATION);
    }

    fn reload_from(&mut self, source: RequestSource) {
        self.visit = VisitKind::Reload;
        let url = self.url().to_owned();
        self.spawn_and_load(url, source.user_activated, source);
    }

    /// Stops an in-flight load and interrupts any running script.
    pub fn stop(&mut self) {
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
                self.viewport_tail
                    .get_or_insert_default()
                    .enqueue(isolate, next);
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
        self.freeze.reset();
        if visible && self.discarded {
            let url = self.url().to_owned();
            // 恢复标签可以继承媒体权限，但未发生新的导航手势。
            self.spawn_and_load(url, true, RequestSource::default());
            return;
        }
        if let Some(renderer) = &self.renderer {
            renderer.send(Job::Visibility {
                visible,
                epoch: self.freeze.epoch,
            });
        }
    }

    /// Whether the renderer confirmed a freeze for the current hidden visit.
    pub fn is_frozen(&self) -> bool {
        self.freeze.frozen
    }

    pub fn can_toggle_background_freeze(&self) -> bool {
        !self.visible
            && self.renderer.is_some()
            && !matches!(self.freeze.manual, ManualFreeze::Pending { .. })
            && (self.freeze.frozen || (!self.loading && !self.keep_alive))
    }

    /// Requests a manual freeze or resume. The renderer can decline; until it answers, the
    /// automatic memory policy leaves this tab alone.
    pub fn toggle_background_freeze(&mut self) -> bool {
        self.request_manual_background_freeze(!self.freeze.frozen)
    }

    pub(crate) fn request_manual_background_freeze(&mut self, frozen: bool) -> bool {
        if !frozen && !self.freeze.frozen {
            return false;
        }
        let Some(renderer) = self
            .renderer
            .as_ref()
            .filter(|_| self.can_toggle_background_freeze())
        else {
            return false;
        };
        self.freeze.manual = ManualFreeze::Pending {
            was_held: matches!(self.freeze.manual, ManualFreeze::Held),
        };
        renderer.send(Job::ManualFreeze(frozen));
        true
    }

    /// Whether the automatic discard policy may rank this background page.
    pub fn can_schedule_auto_discard(&self) -> bool {
        self.can_discard() && !self.loading && matches!(self.freeze.manual, ManualFreeze::Automatic)
    }

    /// A running page can start background work between UI turns. Only an acknowledged,
    /// still-hidden frozen page is stable enough to retire automatically.
    pub fn can_discard_automatically(&self) -> bool {
        self.freeze.frozen && self.can_schedule_auto_discard()
    }

    pub fn request_early_freeze(&mut self) -> bool {
        let Some(renderer) = self.renderer.as_ref().filter(|_| {
            self.can_schedule_auto_discard() && !self.freeze.frozen && !self.freeze.early_requested
        }) else {
            return false;
        };
        self.freeze.early_requested = true;
        renderer.send(Job::EarlyFreeze);
        true
    }

    /// Whether [`TabSession::discard`] would let this tab's page go: it is hidden and live, the
    /// person has not typed into it, and it has no media playing.
    pub fn can_discard(&self) -> bool {
        !self.visible
            && !self.discarded
            && self.renderer.is_some()
            && !self.typed.get()
            && !self.keep_alive
    }

    /// Whether a duplicate background tab sharing the exact URL of a newer/active tab can be
    /// discarded (allows reclaiming duplicate auto-playing video tabs while preserving unique
    /// background audio tabs such as music players).
    pub fn can_discard_duplicate(&self) -> bool {
        !self.visible && !self.discarded && self.renderer.is_some() && !self.typed.get()
    }

    /// Lets a background tab's page go: its isolate, and with it the script state, document,
    /// layout and all the memory they hold, is retired; the tab keeps its history and title.
    /// Showing the tab again loads its current entry afresh. Answers whether it did.
    pub fn discard(&mut self) -> bool {
        if !self.can_discard() {
            return false;
        }
        self.discard_unchecked()
    }

    /// Discards a duplicate background tab sharing the same URL as a newer/active tab.
    pub fn discard_duplicate(&mut self) -> bool {
        if !self.can_discard_duplicate() {
            return false;
        }
        self.discard_unchecked()
    }

    /// 固定项保留入口，已结束的渲染进程无法再响应普通冻结请求。
    #[cfg(feature = "renderer-process")]
    pub fn discard_exited_renderer(&mut self) {
        self.discard_unchecked();
    }

    fn discard_unchecked(&mut self) -> bool {
        self.viewport_tail = None;
        self.visit = VisitKind::Restore;
        self.committed = false;
        self.dom_ready = false;
        self.renderer = None;
        self.live_videos = Arc::new(Mutex::new(None));
        self.last_live_video_rev = 0;
        self.discarded = true;
        self.freeze.reset();
        self.loading = false;
        true
    }

    /// Closes the tab's page now: its isolate is retired, whoever still holds this session.
    pub fn close(&mut self) {
        self.viewport_tail = None;
        self.renderer = None;
        self.live_videos = Arc::new(Mutex::new(None));
        self.last_live_video_rev = 0;
        self.freeze.reset();
        self.loading = false;
        self.dom_ready = false;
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

    /// Whether the tab currently reports active audible media keeping it alive in the background.
    pub fn is_keep_alive(&self) -> bool {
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

    /// Sends one [`PageInput`] to the active isolate and returns its job serial number.
    pub fn send_input(&self, input: PageInput) -> u64 {
        let Some(renderer) = &self.renderer else {
            return 0;
        };
        if matches!(input, PageInput::Text(_) | PageInput::Composition(_)) {
            self.typed.set(true);
        }
        renderer.send(Job::Input(input))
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
        let (view, events, dead) = match &mut self.renderer {
            None => return (None, Vec::new()),
            Some(Renderer::Local(isolate)) => (
                isolate.take_view(),
                isolate.take_events(),
                matches!(isolate.health(), verve::isolate::Health::Dead(_)),
            ),
            #[cfg(feature = "renderer-process")]
            Some(Renderer::Process(process)) => match process.poll() {
                Some((view, events)) => (view, events, false),
                None => {
                    // 退出优先于排队的导航或重载，不能为已被结束的标签重启进程。
                    self.close();
                    return (None, vec![TabAction::RendererExited]);
                }
            },
        };
        let mut actions = Vec::new();
        let mut meta_dirty = false;
        if dead && self.loading {
            self.loading = false;
            meta_dirty = true;
        }
        let mut pending_nav = None;
        let mut pending_reload = None;
        for event in events {
            meta_dirty |=
                self.apply_event(event, &mut actions, &mut pending_nav, &mut pending_reload);
        }
        if let Some((url, replace, source)) = pending_nav {
            self.navigate_from(url, replace, source);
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
        self.committed = true;
        let kind = if same_address(self.url(), &url) {
            self.history.update_url(url.clone());
            self.visit
        } else {
            self.history.replace(url.clone());
            VisitKind::Redirect
        };
        actions.push(self.visit_action(kind, url));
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
        pending_nav: &mut Option<(String, bool, RequestSource)>,
        pending_reload: &mut Option<RequestSource>,
    ) -> bool {
        match event {
            // 防止网页通过重定向、同文档变更或错误地址写入原生路由，
            // 否则后退、刷新或恢复工作区时会把它当成宿主发起的导航。
            TabEvent::Committed { ref url }
            | TabEvent::InPageUrl { ref url }
            | TabEvent::LoadFailed { ref url, .. }
                if InternalPage::parse(url).is_some() =>
            {
                return false;
            }
            TabEvent::ContextMenu(params) => {
                if self.visible {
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
                self.committed = false;
                self.dom_ready = false;
                self.history.update_url(url);
                self.loading = false;
            }
            TabEvent::TitleChanged(title) => self.update_visit_title(title, actions),
            TabEvent::NavigateRequest {
                url,
                replace,
                source,
            } => {
                if is_allowed_navigation(&url) {
                    *pending_nav = Some((url, replace, renderer_source(source)));
                }
                return false;
            }
            TabEvent::ReloadRequest { source } => {
                *pending_reload = Some(renderer_source(source));
                return false;
            }
            TabEvent::OpenTab {
                url,
                user_activated,
            } => {
                if self.url() == START_URL && url.trim_end_matches('/') == "verve://command" {
                    actions.push(TabAction::CommandBar);
                } else if is_allowed_navigation(&url) {
                    actions.push(TabAction::OpenTab {
                        url,
                        user_activated,
                    });
                }
                return false;
            }
            TabEvent::Peek { url } => {
                if is_allowed_navigation(&url) {
                    actions.push(TabAction::Peek { url });
                }
                return false;
            }
            TabEvent::WriteClipboard { text } => {
                actions.push(TabAction::WriteClipboard(text));
                return false;
            }
            TabEvent::ZoomDelta { .. } => return false,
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
            TabEvent::FullscreenChanged(on) => {
                actions.push(TabAction::FullscreenChanged(on));
                return false;
            }
        }
        true
    }

    /// 先断开上一代文档及其视频源。原生页面和两种渲染方式都经过这里。
    fn reset_document(&mut self) {
        self.viewport_tail = None;
        self.committed = false;
        self.dom_ready = false;
        self.renderer = None;
        self.discarded = false;
        self.freeze = BackgroundFreeze::default();
        self.typed.set(false);
        self.keep_alive = false;
        self.generation += 1;
        self.live_videos = Arc::default();
        self.last_live_video_rev = 0;
    }

    fn spawn_and_load(&mut self, url: String, grant_media: bool, source: RequestSource) {
        self.reset_document();
        if self.internal_page().is_some() {
            self.loading = false;
            return;
        }
        crate::net::preconnect_url(&url);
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
            url,
            source,
            grant_media: grant_media && !is_builtin,
            pinned_links: self.pinned && self.pinned_links,
            shift_click: self.shift_click,
            reduce_motion: self.reduce_motion,
            start_color: self.start_color,
        };
        #[cfg(feature = "renderer-process")]
        if !is_builtin && let Some(settings) = super::process::settings() {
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
            return;
        }
        let options = load.options(self.generation);
        let create = move || {
            // 普通站点交给子进程后，打开内置新标签页不必再在宿主启动媒体探针。
            #[cfg(all(feature = "renderer-process", windows))]
            if is_builtin && super::process::settings().is_some() {
                return WebPageGuest::new_with_media(config, super::process::deferred());
            }
            WebPageGuest::new(config)
        };
        if let Ok(isolate) = Isolate::spawn(options, create, move || wake()) {
            let poker = isolate.poker();
            #[cfg(feature = "devtools")]
            let console = self.console.clone();
            let _ = isolate.send(move |guest, _| {
                guest.attach_waker(poker);
                guest.attach_diag(load.tab_id);
                #[cfg(feature = "devtools")]
                if let Some(watch) = &guest.diag {
                    watch.route_to(console);
                }
                load.run(guest);
            });
            self.renderer = Some(Renderer::Local(isolate));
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
    pub(super) url: String,
    source: RequestSource,
    grant_media: bool,
    pinned_links: bool,
    shift_click: bool,
    reduce_motion: bool,
    start_color: SpaceColor,
}

impl Load {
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
        guest.load_url_from(&self.url, self.source);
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
            MenuEdit::Paste(text) => doc.paste(
                &mut self.runtime,
                &verve_dom::ClipboardData {
                    text: Some(text),
                    ..Default::default()
                },
            ),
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
    fn page_navigation_only_carries_the_serialized_origin_and_current_activation() {
        let source = page_source("https://user:pass@Site.test:8443/path?q=value#hash", false);
        assert_eq!(source.origin.as_deref(), Some("https://site.test:8443"));
        assert!(!source.user_activated);
        for url in ["data:text/html,hello", "about:blank", "invalid"] {
            let source = page_source(url, true);
            assert_eq!(source.origin.as_deref(), Some("null"));
            assert!(source.user_activated);
        }
    }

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
            TabEvent::WriteClipboard {
                text: "test".into(),
            },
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
}
