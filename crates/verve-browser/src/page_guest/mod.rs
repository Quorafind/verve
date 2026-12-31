//! Sandboxed web page isolate (`WebPageGuest`) and per-tab navigation controller (`TabSession`).
//!
//! Each tab runs inside its own [`verve::isolate::Isolate`] with zero Node globals, zero
//! filesystem access, zero Electron APIs, and Verve's native HTTP/HTTPS/TLS loader. Navigating to
//! a new document retires the previous isolate and spawns a fresh one so memory from the previous
//! page is reclaimed immediately.

mod clipboard;
pub use clipboard::ClipboardCall;
mod extensions;
mod input;
mod job;
mod lifecycle;
mod opening;
pub use opening::Opening;
#[cfg(feature = "renderer-process")]
pub mod process;
#[cfg(feature = "renderer-process")]
pub use process::is_projected_frame;
mod protection;
mod tab_session;

#[cfg(test)]
mod in_page_tests;
#[cfg(test)]
mod peek_tests;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use verve::Runtime;
use verve::browser_net::RequestSource;
#[cfg(test)]
use verve::isolate::Guest;
use verve_dom::{AutoplayPolicy, Document, FrameClock, Options as DomOptions};
use verve_layout::TextMeasurer;
use verve_page::{
    LiveVideoFrames, MediaBackend, MediaFetchBroker, PageImages, PageInput, PageLayout,
    VideoFrameTable, default_media_backend,
};

use self::lifecycle::AUTO_FREEZE_DELAY;
#[cfg(test)]
use self::lifecycle::HIBERNATE_DELAY;
#[cfg(feature = "gpui")]
pub(crate) use self::lifecycle::mem_dump_enabled;
use crate::cookies::BrowserCookies;
use crate::diag::Phase;
use crate::error_page::{self, DISALLOWED_SCHEME};
use crate::url_bar::{START_URL, is_allowed_navigation, start_page_html};

#[cfg(feature = "devtools")]
pub use self::tab_session::ConsoleEval;
pub use self::tab_session::{DialogCall, FileChoice, LoadStage, MenuEdit, TabInit, TabSession};

// 两个窗口各自是独立的可执行程序。在第一个页面线程启动前选择输出，
// 无头运行、CPU 窗口和未注册直通唤醒器的页面仍使用软件帧。
#[cfg(all(windows, feature = "media"))]
static WINDOW_VIDEO: std::sync::OnceLock<verve_page::media::VideoOutput> =
    std::sync::OnceLock::new();

#[cfg(all(windows, feature = "media"))]
pub fn use_window_video() {
    let _ = WINDOW_VIDEO.set(verve_page::media::VideoOutput::Nv12);
}

/// Configuration passed when spawning a fresh [`WebPageGuest`].
#[derive(Clone)]
pub struct PageConfig {
    pub viewport: (f32, f32),
    pub scale: f32,
    pub dark: bool,
    pub visible: bool,
    pub measurer: Arc<dyn TextMeasurer>,
    pub cookies: BrowserCookies,
    /// Whether the page's `@font-face` fonts are loaded into the shared text system. Enabled in
    /// the interactive browser now that `GpuiMeasurer` registers page-scoped fonts under isolated
    /// names and unloads them via reference counting when the page navigates, hibernates, or closes.
    pub remote_fonts: bool,
    /// Optional UI-thread direct waker invoked when a decoded video frame lands, decoupling video
    /// presentation from page JS/Layout congestion.
    pub frame_waker: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Optional shared slot populated with the backend's [`LiveVideoFrames`] handle so the UI
    /// thread can pull fresh video frames directly without round-tripping through the isolate.
    pub live_videos: Option<Arc<Mutex<Option<Arc<LiveVideoFrames>>>>>,
}

/// Low-level events emitted by [`WebPageGuest`] to its owning [`TabSession`].
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
#[derive(Clone, Debug)]
pub enum TabEvent {
    ContextMenu(Box<verve_page::ContextMenuParams>),
    LoadStarted,
    Committed {
        url: String,
    },
    InPageUrl {
        url: String,
    },
    DomContentLoaded,
    LoadFinished,
    LoadFailed {
        url: String,
        code: i32,
        description: String,
    },
    TitleChanged(String),
    NavigateRequest {
        url: String,
        replace: bool,
        opening: Opening,
    },
    ReloadRequest {
        source: RequestSource,
    },
    OpenTab {
        url: String,
        opening: Opening,
    },
    /// 保存文件。`navigation` 为真时，这次导航没有文档可显示，之后不会再有加载事件。
    Download(Box<PageDownload>),
    Peek {
        url: String,
        opening: Opening,
    },
    /// 表单没有提交的原因，例如哪一项没有填好。
    FormProblem(String),
    /// 页面复制的内容，带上它给出的全部格式。
    WriteClipboard(Box<verve_dom::ClipboardData>),
    /// 页面要读剪贴板，用 `call` 认领回答。
    ReadClipboard {
        call: u64,
    },
    /// 用户按了页面里的文件输入框。
    ChooseFiles(verve_dom::FileRequest),
    ZoomDelta {
        zoom_in: bool,
    },
    /// The page has work a person would miss if its tab were discarded (media playing), or no
    /// longer has.
    KeepAlive(bool),
    /// The page entered (`true`) or exited (`false`) DOM fullscreen mode.
    FullscreenChanged(bool),
    FreezeChanged {
        epoch: u64,
        frozen: bool,
    },
    ManualFreezeResult {
        epoch: u64,
        accepted: bool,
    },
    FormDraft {
        epoch: u64,
    },
    /// 页内查找的结果，页面内容变化后可能再次报告。
    Found(verve_page::FindReport),
    /// 仅传已完成的慢阶段。无页面内容，也不需要单独开启控制台。
    SlowPhase {
        phase: Phase,
        elapsed_ms: u32,
    },
}

/// 常规路径只读单调时钟，复用已有的可选看门狗和批量事件通道。
#[must_use]
struct PhaseTimer {
    phase: Phase,
    start: Instant,
    _watch: Option<crate::diag::PhaseGuard>,
}

impl PhaseTimer {
    #[inline]
    fn finish(self, page: &mut WebPageGuest) -> Duration {
        let elapsed = self.start.elapsed();
        record_slow_phase(&mut page.pending_events, self.phase, elapsed);
        elapsed
    }
}

#[inline]
fn record_slow_phase(events: &mut Vec<TabEvent>, phase: Phase, elapsed: Duration) {
    // 反馈数据不应挤占导航和输入事件的预算。事件积压时只保留本批前几次。
    if elapsed < Duration::from_millis(50) || events.len() >= 64 {
        return;
    }
    events.push(TabEvent::SlowPhase {
        phase,
        elapsed_ms: u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX),
    });
}

/// 渲染进程报告的下载。地址和名称都来自网页，由宿主重新校验。
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct PageDownload {
    pub url: String,
    pub filename: Option<String>,
    /// `blob:` 地址的内容。超过上限或已被撤销时为空，由下载列表说明原因。
    pub file: Option<crate::downloads::PageFile>,
    pub source: RequestSource,
    pub navigation: bool,
}

/// High-level actions emitted by [`TabSession::poll`] for the browser UI.
#[derive(Clone, Debug, PartialEq)]
pub enum TabAction {
    /// 仅限当前文档的渲染进程意外退出。由窗口在本轮遍历结束后处理。
    #[cfg(feature = "renderer-process")]
    RendererExited,
    /// 脚本打开的窗口请求关闭自身或被打开者调用 `popup.close()` 关闭。
    CloseRequested,
    ContextMenu(Box<verve_page::ContextMenuParams>),
    /// 用户点击内置起始页的搜索入口。
    CommandBar,
    /// 独立于后退栈的访问事件。多次同文档跳转不能合并成一次 MetaChanged。
    Visit {
        kind: crate::timeline::VisitKind,
        url: String,
        title: String,
    },
    /// Tab title, URL, loading state, or history buttons changed.
    MetaChanged,
    /// Document switched to a new generation (dismiss open `<select>` popups / typing echo).
    DocumentChanged(u64),
    /// Page called `window.open(url)` — open a new tab (carrying user activation if triggered by input).
    OpenTab {
        url: String,
        opening: Opening,
    },
    /// 用户激活了预览链接，原标签的历史和文档保持不变。
    Peek {
        url: String,
        opening: Opening,
    },
    /// 页面要保存的文件。`abandoned` 表示标签只为这次下载打开，已没有页面可显示。
    Download {
        request: Box<crate::downloads::Request>,
        abandoned: bool,
    },
    /// 用户按住 Ctrl 滚动滚轮，要求缩放页面。
    Zoom(crate::zoom::Step),
    /// 页面复制了内容，写入系统剪贴板。
    WriteClipboard(Box<verve_dom::ClipboardData>),
    /// 用户在页面里按了粘贴。读出剪贴板后交给 [`TabSession::answer_clipboard`]。
    ReadClipboard(ClipboardCall),
    /// 用户按了文件输入框。选好后交给 [`TabSession::answer_files`]，取消时交空列表。
    ChooseFiles(FileChoice),
    /// 页面调用了 `alert`、`confirm` 或 `prompt`。回答后交给 [`TabSession::answer_dialog`]。
    Dialog(DialogCall),
    /// 要告诉用户的一句话，例如哪一项没有填好、表单太大。
    Notice(String),
    /// Active page entered (`true`) or exited (`false`) DOM fullscreen mode.
    FullscreenChanged(bool),
}

/// Media decoder, network range broker, and published video frame state for one page.
struct MediaState {
    backend: Box<dyn MediaBackend>,
    broker: MediaFetchBroker,
    next_due: Option<Duration>,
    published_videos: Arc<VideoFrameTable>,
    /// True when the host UI pulls decoded video frames directly via [`LiveVideoFrames`], so
    /// isolate `publish()` does not need to emit redundant `PageView` snapshots for video ticks.
    direct_video: bool,
    said_keep_alive: bool,
}

impl MediaState {
    fn new(backend: Box<dyn MediaBackend>, direct_video: bool) -> Self {
        Self {
            backend,
            broker: MediaFetchBroker::new(),
            next_due: None,
            published_videos: Arc::new(VideoFrameTable::default()),
            direct_video,
            said_keep_alive: false,
        }
    }
}

/// 重显时优先发布一帧。只有从冻结恢复时，才将同批到达的动画帧留到下次。
#[derive(Default, PartialEq, Eq)]
enum ResumeTurn {
    #[default]
    Normal,
    Shown,
    Thawed,
}

/// 只跟踪本次前台导航。自动堆回收不清理文档，不能充当一次周期清理。
#[derive(Default, PartialEq, Eq)]
enum LoadingSweep {
    #[default]
    Initial,
    AfterPublish,
    Collected,
}

/// Timer throttling, idle/periodic GC sweeps, background hibernation, and trace dump state.
struct LifecycleState {
    timers_ran: Instant,
    idle: verve_page::IdleSweep,
    last_scroll_input: Option<Instant>,
    last_heavy_turn: Option<Instant>,
    last_sweep: Instant,
    loading_sweep: LoadingSweep,
    hidden_since: Option<Instant>,
    #[cfg(feature = "renderer-process")]
    release_hidden_early: bool,
    hibernated: bool,
    frozen: bool,
    visibility_epoch: u64,
    freeze_due: Option<Instant>,
    freeze_retry_after: Option<Instant>,
    automatic_freeze_disabled: bool,
    manual_freeze: Option<(bool, u64)>,
    resume_turn: ResumeTurn,
    deferred_inputs: Vec<PageInput>,
    deferred_color_scheme: Option<bool>,
    /// The layout's use count when this guest last looked, and when it last saw it move.
    layout_uses: u64,
    layout_used_at: Instant,
    last_mem_dump: Instant,
    last_webgl_check: Instant,
    load_finished_at: Option<Instant>,
    /// 已经完成的加载后分段清理次数。
    post_load_stage: u8,
    trace_dumped: bool,
}

impl LifecycleState {
    fn new(visible: bool) -> Self {
        let now = Instant::now();
        Self {
            timers_ran: now,
            idle: verve_page::IdleSweep::new(now),
            last_scroll_input: None,
            last_heavy_turn: None,
            last_sweep: now,
            loading_sweep: LoadingSweep::Initial,
            hidden_since: (!visible).then_some(now),
            #[cfg(feature = "renderer-process")]
            release_hidden_early: false,
            hibernated: false,
            frozen: false,
            visibility_epoch: 0,
            freeze_due: (!visible).then_some(now + AUTO_FREEZE_DELAY),
            freeze_retry_after: None,
            automatic_freeze_disabled: false,
            manual_freeze: None,
            resume_turn: ResumeTurn::Normal,
            deferred_inputs: Vec::new(),
            deferred_color_scheme: None,
            layout_uses: 0,
            layout_used_at: now,
            last_mem_dump: now,
            last_webgl_check: now,
            load_finished_at: None,
            post_load_stage: 0,
            trace_dumped: false,
        }
    }
}

/// Frame publishing, FOUC paint-hold budget, coalesced inputs, and image/drag sync state.
struct PublishState {
    said_wants_frame: bool,
    said_fullscreen: bool,
    needs_publish: bool,
    has_published_snapshot: bool,
    synced_images_gen: u64,
    ack_pending: bool,
    pending_pointer_move: Option<PageInput>,
    pending_viewport: Option<(f32, f32, f32)>,
    blocking_since: Option<Instant>,
    drop_effect: Option<verve_dom::DropEffect>,
}

impl PublishState {
    fn new(visible: bool) -> Self {
        Self {
            said_wants_frame: false,
            said_fullscreen: false,
            needs_publish: visible,
            has_published_snapshot: false,
            synced_images_gen: u64::MAX,
            ack_pending: false,
            pending_pointer_move: None,
            pending_viewport: None,
            blocking_since: None,
            drop_effect: None,
        }
    }
}

/// 本地同进程标签页对 Profile 级 `StorageEvent` / `BroadcastChannel` / `WindowEvent` 的订阅与收件队列。
struct LocalProfileEvents {
    cookies: BrowserCookies,
    _storage_sub: crate::cookies::brokers::Subscription<crate::cookies::brokers::StorageNotice>,
    _broadcast_sub: crate::cookies::brokers::Subscription<crate::cookies::brokers::BroadcastNotice>,
    window_att: Option<crate::cookies::windows::WindowAttachment>,
    window_origin: Arc<Mutex<Option<verve::origin::OriginValue>>>,
    storage_queue: Arc<Mutex<VecDeque<crate::cookies::brokers::StorageNotice>>>,
    broadcast_queue: Arc<Mutex<VecDeque<crate::cookies::brokers::BroadcastNotice>>>,
    window_queue: Arc<Mutex<VecDeque<crate::cookies::windows::WindowEvent>>>,
    waker: Arc<Mutex<Option<verve::Waker>>>,
}

impl LocalProfileEvents {
    fn attach(cookies: &BrowserCookies) -> (Self, u64, u64) {
        let storage_queue = Arc::new(Mutex::new(VecDeque::new()));
        let broadcast_queue = Arc::new(Mutex::new(VecDeque::new()));
        let window_queue = Arc::new(Mutex::new(VecDeque::new()));
        let waker: Arc<Mutex<Option<verve::Waker>>> = Arc::default();

        let sq = Arc::clone(&storage_queue);
        let sw = Arc::clone(&waker);
        let storage_sub = cookies.subscribe_storage(Arc::new(move |notice| {
            sq.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(notice);
            if let Some(wake) = sw.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                wake();
            }
        }));
        let storage_id = storage_sub.id();

        let bq = Arc::clone(&broadcast_queue);
        let bw = Arc::clone(&waker);
        let broadcast_sub = cookies.subscribe_broadcast(Arc::new(move |notice| {
            bq.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(notice);
            if let Some(wake) = bw.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                wake();
            }
        }));
        let broadcast_id = broadcast_sub.id();

        (
            Self {
                cookies: cookies.clone(),
                _storage_sub: storage_sub,
                _broadcast_sub: broadcast_sub,
                window_att: None,
                window_origin: Arc::default(),
                storage_queue,
                broadcast_queue,
                window_queue,
                waker,
            },
            storage_id,
            broadcast_id,
        )
    }

    fn bind_window(&mut self, window_id: u64) -> Arc<dyn verve_dom::RemoteWindowBridge> {
        let wq = Arc::clone(&self.window_queue);
        let ww = Arc::clone(&self.waker);
        let att = self.cookies.windows().attach(
            window_id,
            Arc::new(move |event| {
                wq.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(event);
                if let Some(wake) = ww.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                    wake();
                }
            }),
        );
        self.window_att = Some(att);
        self.cookies
            .windows()
            .local_bridge(window_id, Arc::clone(&self.window_origin))
    }

    fn set_url(&self, url: &str) {
        let origin = url::Url::parse(url)
            .ok()
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .map(|u| verve::origin::OriginValue::from_url(&u));
        *self.window_origin.lock().unwrap_or_else(|e| e.into_inner()) = origin;
    }
}

/// One sandboxed web page running inside a dedicated Verve isolate thread.
pub struct WebPageGuest {
    runtime: Runtime,
    document: Document,
    layout: PageLayout,
    images: PageImages,
    find: verve_page::Find,
    media: MediaState,
    lifecycle: LifecycleState,
    publish: PublishState,
    url: String,
    /// The site of the top-level document, which the page's requests carry for the HTTP cache.
    partition: crate::net::Partition,
    /// Optional lock-free diagnostics watchdog slot active only when `verve-console` is attached.
    diag: Option<Arc<crate::diag::TabWatch>>,
    diag_tab_id: u64,
    pending_events: Vec<TabEvent>,
    /// 按住 Ctrl 滚动时，还不够缩放一档的位移。
    zoom_scroll: f32,
    stopped: bool,
    extensions: crate::extensions::BrowserExtensions,
    content_scripts: Option<verve_extensions::ContentScriptHost>,
    remote_ext_apis: Option<extensions::RemoteExtensionApis>,
    preloaded_extensions: Option<crate::extensions::InitialExtensions>,
    content_scripts_url: Option<String>,
    local_profile_events: Option<LocalProfileEvents>,
}

impl Drop for WebPageGuest {
    fn drop(&mut self) {
        if let Some(diag) = &self.diag {
            diag.retire();
        }
    }
}

impl WebPageGuest {
    fn create_images(scale: f32, visible: bool) -> PageImages {
        let mut images = PageImages::new();
        images.set_scale(scale);
        if !visible {
            images.set_hidden(true, Instant::now());
        }
        images
    }

    #[inline]
    fn begin_phase(&self, phase: Phase) -> PhaseTimer {
        PhaseTimer {
            phase,
            start: Instant::now(),
            _watch: crate::diag::enter(&self.diag, phase),
        }
    }

    /// Constructs a clean, zero-trust web page guest with Node globals stripped and native media enabled.
    pub fn new(config: PageConfig) -> Self {
        Self::new_with_media(config, default_media_backend())
    }

    /// Constructs a web page guest wired to a specific [`MediaBackend`] (e.g. OS decoder or mock).
    pub fn new_with_media(config: PageConfig, media: Box<dyn MediaBackend>) -> Self {
        let partition = config.cookies.partition();
        let mut runtime = build_sandbox_runtime(&partition);
        protection::install(
            &mut runtime,
            config.cookies.protection().clone(),
            config.cookies.extensions().dnr(),
        );
        runtime.set_cookie_jar(Some(Arc::new(config.cookies.clone())));
        let (local_events, storage_id, broadcast_id) = LocalProfileEvents::attach(&config.cookies);
        runtime.set_broadcast_relay(Some(config.cookies.local_broadcast_relay(broadcast_id)));
        runtime.set_idb_backend(Some(config.cookies.idb_backend()));
        let storage = config.cookies.document_storage_for(storage_id);
        let cookies = Box::new(config.cookies.clone());
        let mut guest = Self::install(config, media, partition, runtime, storage, cookies);
        guest.local_profile_events = Some(local_events);
        guest
    }

    fn install(
        config: PageConfig,
        media: Box<dyn MediaBackend>,
        partition: crate::net::Partition,
        runtime: Runtime,
        storage: Box<dyn verve_dom::StorageBackend>,
        cookies: Box<dyn verve_dom::CookieBackend>,
    ) -> Self {
        Self::install_with_extensions(
            config, media, partition, runtime, storage, cookies, None, None, None, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn install_with_extensions(
        config: PageConfig,
        mut media: Box<dyn MediaBackend>,
        partition: crate::net::Partition,
        mut runtime: Runtime,
        storage: Box<dyn verve_dom::StorageBackend>,
        cookies: Box<dyn verve_dom::CookieBackend>,
        ext_loader: Option<Box<dyn verve_dom::Loader>>,
        remote_ext_apis: Option<extensions::RemoteExtensionApis>,
        preloaded_extensions: Option<crate::extensions::InitialExtensions>,
        remote_frame: Option<verve_dom::RemoteFrameContext>,
    ) -> Self {
        maybe_start_js_profile(&mut runtime);
        let styles = config.cookies.styles.clone();
        let extensions = config.cookies.extensions().clone();
        let loader =
            ext_loader.or_else(|| (!extensions.is_empty()).then(|| extensions.dom_loader()));
        let sandbox_flags = remote_frame
            .as_ref()
            .map_or(verve_dom::SandboxFlags::NONE, |ctx| ctx.sandbox);
        let document = verve_dom::install(
            &mut runtime,
            DomOptions {
                url: "about:blank".into(),
                viewport: config.viewport,
                device_pixel_ratio: config.scale,
                dark: config.dark,
                sandbox_flags,
                remote_frame,
                frames: FrameClock::Host,
                loader,
                storage: Some(storage),
                cookies: Some(cookies),
                permissions: None,
                workers_node: false,
                autoplay_policy: AutoplayPolicy::AllowMuted,
                media_can_play: Some(media.capability_checker()),
                ..DomOptions::default()
            },
        )
        .expect("web document installs");
        document.set_link_sheet_cache(styles);
        input::configure_link_previews(&document, false, true);
        document.save_what_is_not_shown();
        document.track_in_page_urls();
        if !config.visible {
            document.set_visibility(&mut runtime, true);
            media.set_hidden(true);
        }
        let live_frames = media.live_video_frames();
        let direct_video = config.frame_waker.is_some() && live_frames.is_some();
        #[cfg(all(windows, feature = "media"))]
        if direct_video && let (Some(live), Some(output)) = (&live_frames, WINDOW_VIDEO.get()) {
            live.request_textures(*output);
        }
        if let Some(frame_waker) = config.frame_waker {
            media.set_frame_waker(Some(frame_waker));
        }
        if let Some(slot) = config.live_videos {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = live_frames;
        }
        // Keep remote `@font-face` binaries out of GPUI's process-global TextSystem until
        // per-page font unloading exists, avoiding cross-site leakage across tabs.
        let layout = PageLayout::install_with_fonts(
            &document,
            config.measurer.for_page(),
            config.remote_fonts,
        );
        let images = Self::create_images(config.scale, config.visible);
        Self {
            runtime,
            document,
            layout,
            images,
            find: Default::default(),
            media: MediaState::new(media, direct_video),
            lifecycle: LifecycleState::new(config.visible),
            publish: PublishState::new(config.visible),
            url: String::new(),
            partition,
            diag: None,
            diag_tab_id: 0,
            pending_events: Vec::new(),
            zoom_scroll: 0.,
            stopped: false,
            extensions,
            content_scripts: None,
            remote_ext_apis,
            preloaded_extensions,
            content_scripts_url: None,
            local_profile_events: None,
        }
    }

    /// Attaches this isolate to the opt-in `verve-console` / DevTools diagnostics watchdog and
    /// forwards page `console.*` / uncaught error lines when diagnostics are enabled. Idempotent.
    pub fn attach_diag(&mut self, tab_id: u64) {
        self.diag_tab_id = tab_id;
        if self.diag.is_some() {
            return;
        }
        if let Some(watch) = crate::diag::register_tab(tab_id, &self.url, &mut self.runtime) {
            let watch_for_sink = Arc::clone(&watch);
            self.runtime
                .set_console_sink(Some(Box::new(move |level, message, pos| {
                    let url = watch_for_sink.url_snapshot_public();
                    #[cfg(feature = "devtools")]
                    crate::diag::emit_console_to(
                        watch_for_sink.local().as_deref(),
                        tab_id,
                        &url,
                        level,
                        message,
                        pos,
                    );
                    #[cfg(not(feature = "devtools"))]
                    crate::diag::emit_console(tab_id, &url, level, message, pos);
                })));
            self.diag = Some(watch);
        }
    }

    /// Attaches the isolate poker so async network/image/media completions wake this thread immediately.
    pub fn attach_waker(&mut self, waker: verve::Waker) {
        if let Some(events) = &self.local_profile_events {
            *events.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker.clone());
        }
        self.runtime.set_waker(Some(waker.clone()));
        self.images.set_waker(waker.clone());
        self.media.broker.set_waker(Some(waker.clone()));
        self.media.backend.set_waker(Some(waker));
    }

    pub(crate) fn dispatch_storage_event(
        &mut self,
        origin: &verve::origin::OriginValue,
        delta: &verve_dom::StorageDelta,
        url: &str,
    ) {
        if self.lifecycle.frozen {
            return;
        }
        self.note_activity();
        self.document
            .dispatch_storage_event(&mut self.runtime, origin, delta, url);
        self.collect_requests();
    }

    pub(crate) fn deliver_broadcast(
        &mut self,
        origin: verve::origin::OriginValue,
        name: &str,
        payload: &[u8],
    ) {
        if !self.runtime.deliver_broadcast(origin, name, payload) || self.lifecycle.frozen {
            return;
        }
        self.note_activity();
        self.runtime.run_workers();
        self.runtime.run_microtasks();
        self.collect_requests();
    }

    pub(super) fn drain_local_profile_events(&mut self) {
        let Some(events) = &self.local_profile_events else {
            return;
        };
        let storage_batch: Vec<_> = events
            .storage_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        let broadcast_batch: Vec<_> = events
            .broadcast_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        let window_batch: Vec<_> = events
            .window_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for notice in storage_batch {
            self.dispatch_storage_event(&notice.origin, &notice.delta, &notice.url);
        }
        for notice in broadcast_batch {
            self.deliver_broadcast(notice.origin, &notice.name, &notice.payload);
        }
        for event in window_batch {
            match event {
                crate::cookies::windows::WindowEvent::Message(msg) => {
                    self.dispatch_remote_window_message(
                        msg.source,
                        &msg.source_origin,
                        msg.target_origin.as_deref(),
                        &msg.payload,
                    );
                }
                crate::cookies::windows::WindowEvent::Closed(id) => {
                    self.mark_remote_window_closed(id);
                }
            }
        }
    }

    pub(super) fn bind_window_handle(&mut self, window_id: u64, opener_window: Option<u64>) {
        if let Some(events) = self.local_profile_events.as_mut() {
            let bridge = events.bind_window(window_id);
            self.document.set_window_bridge(Some(bridge));
        }
        if opener_window.is_some() {
            self.document
                .set_opener_window(&mut self.runtime, opener_window);
        }
    }

    pub(crate) fn dispatch_remote_window_message(
        &mut self,
        source: u64,
        source_origin: &verve::origin::OriginValue,
        target_origin: Option<&str>,
        payload: &[u8],
    ) {
        if self.lifecycle.frozen {
            return;
        }
        self.note_activity();
        self.document.dispatch_remote_window_message(
            &mut self.runtime,
            source,
            source_origin,
            target_origin,
            payload,
        );
        self.collect_requests();
    }

    pub(crate) fn mark_remote_window_closed(&mut self, id: u64) {
        self.document.mark_remote_window_closed(id);
    }

    #[cfg(feature = "renderer-process")]
    pub(crate) fn dispatch_remote_frame_message(
        &mut self,
        source: verve_dom::RemoteFrameSource,
        source_origin: &verve::origin::OriginValue,
        target_origin: Option<&str>,
        payload: &[u8],
    ) {
        if self.lifecycle.frozen {
            return;
        }
        self.note_activity();
        self.document.dispatch_remote_frame_message(
            &mut self.runtime,
            source,
            source_origin,
            target_origin,
            payload,
        );
        self.collect_requests();
    }

    #[cfg(feature = "renderer-process")]
    pub(crate) fn notify_remote_frame_loaded(&mut self, owner_node: verve_dom::NodeId) {
        if self.lifecycle.frozen {
            return;
        }
        self.note_activity();
        self.document
            .notify_remote_frame_loaded(&mut self.runtime, owner_node);
        self.collect_requests();
    }

    #[cfg(feature = "renderer-process")]
    pub(crate) fn mark_remote_frame_closed(&mut self, frame_id: verve_dom::FrameToken) {
        self.document.mark_remote_frame_closed(frame_id);
    }

    /// Grants sticky media autoplay activation for a user-initiated navigation without granting
    /// transient activation (clipboard/popup/file-picker restrictions remain enforced).
    pub fn grant_media_activation(&mut self) {
        self.document.grant_media_activation();
    }

    /// Starts loading `url` (built-in `verve://start`, `about:blank`, or HTTP/HTTPS/data).
    pub fn load_url(&mut self, url: &str) {
        self.load_url_from(url, Default::default());
    }

    fn load_url_from(&mut self, url: &str, opening: Opening) {
        self.note_activity();
        self.lifecycle.loading_sweep = LoadingSweep::Initial;
        self.lifecycle.load_finished_at = None;
        self.lifecycle.post_load_stage = 0;
        self.stopped = false;
        self.publish.blocking_since = None;
        if url.eq_ignore_ascii_case(START_URL) {
            self.url = START_URL.to_owned();
            self.document
                .load_html(&mut self.runtime, START_URL, &start_page_html());
            self.collect_load_events();
            return;
        }
        if url.eq_ignore_ascii_case("about:blank") {
            self.url = "about:blank".to_owned();
            self.document.load_html(
                &mut self.runtime,
                "about:blank",
                "<!DOCTYPE html><html><head><title>New Tab</title></head><body></body></html>",
            );
            self.collect_load_events();
            return;
        }
        if !is_allowed_navigation(url) {
            self.show_error_page(url, DISALLOWED_SCHEME, "ERR_DISALLOWED_URL_SCHEME");
            return;
        }
        if crate::url_bar::is_extension_url(url) && !self.allows_extension_url(url) {
            self.show_error_page(url, -6, "ERR_FILE_NOT_FOUND");
            return;
        }
        if let Some(diag) = &self.diag {
            diag.set_url(url);
        }
        self.partition.set(url);
        let phase = self.begin_phase(Phase::JsLoad);
        if let Some(events) = &self.local_profile_events {
            events.set_url(url);
        }
        let Opening { source, body, .. } = opening;
        let navigation = verve_dom::Navigation {
            source,
            body,
            headers: Vec::new(),
        };
        if crate::url_bar::is_extension_url(url) {
            self.prepare_extensions_for_url(url);
            (self.document).navigate_initial_as(&mut self.runtime, url, navigation, |_| {});
        } else {
            (self.document).navigate_initial_as(&mut self.runtime, url, navigation, |_| {});
        }
        self.collect_load_events();
        phase.finish(self);
    }

    #[cfg(test)]
    pub(crate) fn load_test_html(&mut self, url: &str, html: &str) {
        self.document.load_html(&mut self.runtime, url, html);
    }

    /// Evaluates a snippet inside the page (primarily for headless tests and diagnostics).
    pub fn eval_string(&mut self, script: &str) -> Result<String, String> {
        if self.lifecycle.frozen {
            return Err("page is frozen".into());
        }
        self.note_activity();
        self.flush_viewport();
        let value = self.runtime.eval(script).map_err(|err| err.to_string())?;
        let text = verve::native::text_of(&value, self.runtime.context())
            .map_err(|err| err.to_string())?;
        Ok(text)
    }

    /// What this page holds, for memory diagnostics: this isolate thread's collector, the layout
    /// engine, decoded pictures and the code cache. Runs on the isolate thread.
    pub fn memory_fields(&self) -> Vec<(&'static str, u64)> {
        let gc = self.runtime.heap_stats();
        let mut out = vec![
            ("gc_bytes", gc.live_bytes as u64),
            ("gc_old_bytes", gc.old_live_bytes as u64),
            ("gc_allocated", gc.allocated_bytes as u64),
            ("gc_collections", gc.collections),
            ("gc_minor", gc.minor_collections),
            ("gc_full", gc.full_collections),
            ("gc_reclaimed", gc.reclaimed_bytes as u64),
            ("gc_moved", gc.moved_objects),
            ("gc_immix_blocks", gc.immix_blocks as u64),
            ("is_loading", u64::from(self.document.is_loading())),
            ("hibernated", u64::from(self.lifecycle.hibernated)),
            ("frozen", u64::from(self.lifecycle.frozen)),
            (
                "canvas_font_cache_bytes",
                self.document.canvas_cached_system_font_bytes() as u64,
            ),
        ];
        out.extend(self.layout.memory());
        out.extend(self.images.memory());
        if let Some(cc) = self.runtime.code_cache_memory() {
            out.extend([
                ("cc_index_entries", cc.index_entries),
                ("cc_pending_entries", cc.pending_entries),
                ("cc_pending_bytes", cc.pending_bytes),
            ]);
        }
        out
    }

    /// Runs a full document GC sweep and returns the live JS heap cell histogram by kind.
    pub fn sweep_and_heap_histogram(&mut self) -> Vec<(&'static str, usize, usize)> {
        self.document.sweep(&mut self.runtime);
        verve_page::allocator::purge();
        self.runtime.context().heap().live_cell_histogram()
    }

    /// Flushes persistent code-cache entries and prints `[trace]` diagnostics when enabled.
    pub fn flush_and_trace(&mut self) {
        self.runtime.flush_code_cache();
        if verve::timing::enabled() && !self.lifecycle.trace_dumped {
            self.lifecycle.trace_dumped = true;
            let acc = verve::timing::snapshot();
            let mut parts = Vec::new();
            for (i, name) in verve::timing::NAMES.iter().enumerate() {
                if acc.us[i] > 0 || acc.n[i] > 0 {
                    parts.push(format!(
                        "{name}={:.1}ms({})",
                        acc.us[i] as f64 / 1000.0,
                        acc.n[i]
                    ));
                }
            }
            let mut counts = Vec::new();
            for (i, name) in verve::timing::COUNTERS.iter().enumerate() {
                if acc.counts[i] > 0 {
                    counts.push(format!("{name}={}", acc.counts[i]));
                }
            }
            let heap = self.runtime.context().heap().stats();
            let cc = self.runtime.code_cache_stats();
            crate::shell::frame::write_timing(format_args!(
                "[trace] wall={:.1}ms host_calls={} gc={} (minor={} full={} alloc={}MB live={}MB moved={})",
                acc.wall_us as f64 / 1000.0,
                acc.host_calls,
                acc.gc,
                heap.minor_collections,
                heap.full_collections,
                heap.allocated_bytes / (1024 * 1024),
                heap.live_bytes / (1024 * 1024),
                heap.moved_objects,
            ));
            // 收集器暂停包含在页面各阶段的墙钟内，单列以免和脚本时间重复相加。
            crate::shell::frame::write_timing(format_args!(
                "[trace] heap_pause: total_us={} last_us={} reclaimed_bytes={} moved_bytes={}",
                heap.total_pause.as_micros(),
                heap.last_pause.as_micros(),
                heap.reclaimed_bytes,
                heap.moved_bytes,
            ));
            crate::shell::frame::write_timing(format_args!(
                "[trace] accounts: {}",
                parts.join(" ")
            ));
            crate::shell::frame::write_timing(format_args!(
                "[trace] counters: {}",
                counts.join(" ")
            ));
            print_style_passes("full", &acc.full_style);
            print_style_passes("incremental", &acc.incremental_style);
            // The runtime has JIT statistics only when it is built with the JIT.
            #[cfg(feature = "jit")]
            {
                let jit = self.runtime.jit_stats();
                crate::shell::frame::write_timing(format_args!(
                    "[trace] jit: compiled={} rejected={} entries={} compile_ms={:.1} code_kb={} live_kb={}",
                    jit.compiled,
                    jit.rejected,
                    jit.entries,
                    jit.compile_time.as_secs_f64() * 1000.0,
                    jit.code_bytes / 1024,
                    jit.live_code_bytes / 1024,
                ));
            }
            if let Some(cc) = cc {
                crate::shell::frame::write_timing(format_args!("[trace] code_cache: {cc:?}"));
            }
            let mut forced = acc.forced;
            forced.sort_by(|a, b| b.1[1].cmp(&a.1[1]));
            for (cause, [n, us]) in forced.into_iter().take(12) {
                crate::shell::frame::write_timing(format_args!(
                    "[trace] forced: {:.1}ms ({n}x) <- {cause}",
                    us as f64 / 1000.0
                ));
            }
        }
        if verve::timing::enabled() {
            crate::shell::frame::flush_timing();
        }
    }

    fn show_error_page(&mut self, url: &str, code: i32, description: &str) {
        self.pending_events.push(TabEvent::LoadFailed {
            url: url.to_owned(),
            code,
            description: description.to_owned(),
        });
        let html = error_page::render(url, code, description);
        self.document.load_html(&mut self.runtime, url, &html);
        self.collect_load_events();
    }

    #[cfg(feature = "renderer-process")]
    pub(super) fn load_crashed_page(&mut self, url: &str) {
        self.note_activity();
        self.stopped = false;
        self.url = "about:blank".to_owned();
        let html = error_page::render_crashed(url);
        self.document
            .load_html(&mut self.runtime, "about:blank", &html);
        self.collect_load_events();
    }
}

fn maybe_start_js_profile(runtime: &mut Runtime) {
    // `VERVE_JS_PROFILE=<dir>` samples each page's JavaScript, as Electron renderers do;
    // every page gets its own role so two pages of the process never share a file.
    if verve::js_profile::Settings::from_env().is_some() {
        static PAGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let page = PAGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        runtime.start_js_profile_from_env(&format!("page{page}"));
    }
}

fn print_style_passes(kind: &str, samples: &verve::timing::StylePasses) {
    if samples.passes > 0 {
        crate::shell::frame::write_timing(format_args!(
            "[trace] style_{kind}: passes={} dirty={} visited={} changed={} refresh_ms={:.1} diff_ms={:.1} animation_ms={:.1}",
            samples.passes,
            samples.dirty,
            samples.visited,
            samples.changed,
            samples.refresh_us as f64 / 1000.,
            samples.diff_us as f64 / 1000.,
            samples.animations_us as f64 / 1000.,
        ));
    }
}

/// Builds a strictly sandboxed browser [`Runtime`]: outbound network allowed (to its workers
/// too), zero filesystem access, web-standard ESM resolution, and all Node globals removed from
/// the global object.
fn build_sandbox_runtime(partition: &crate::net::Partition) -> Runtime {
    sandbox_runtime(crate::net::transport(partition), crate::proxy::detect())
}

fn sandbox_runtime(
    transport: Option<Arc<dyn verve::transport::Transport>>,
    proxy: Option<verve::ProxyEnv>,
) -> Runtime {
    let mut runtime = crate::sandbox::sandbox_runtime(transport, proxy);
    if let Some(dir) = browser_code_cache_dir() {
        let _ = runtime.set_code_cache_dir_with_user_secret(&dir);
    }
    runtime
}

/// Resolves the persistent JS bytecode cache directory (`VERVE_CODE_CACHE=0|off|false|no`
/// disables it; an absolute path overrides it; unit tests stay off disk unless overridden).
fn browser_code_cache_dir() -> Option<PathBuf> {
    browser_code_cache_dir_from(
        crate::locations::cache_override("VERVE_CODE_CACHE", "browser-code-cache"),
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
        cfg!(windows),
        cfg!(test),
    )
}

/// 删除编译过的脚本。运行中的页面不受影响，之后访问时重新编译。
pub(crate) fn clear_code_cache() -> std::io::Result<()> {
    browser_code_cache_dir().map_or(Ok(()), |dir| remove_compiled(&dir))
}

fn remove_compiled(dir: &std::path::Path) -> std::io::Result<()> {
    let listing = match std::fs::read_dir(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        listing => listing?,
    };
    let mut result = Ok(());
    for path in listing.flatten().map(|item| item.path()) {
        // 目录可由用户指定，只删除引擎自己写入的文件。
        if !matches!(path.extension(), Some(ext) if ext == "pack" || ext == "seen") {
            continue;
        }
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound && result.is_ok() => {
                result = Err(error);
            }
            _ => {}
        }
    }
    result
}

fn browser_code_cache_dir_from(
    override_env: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
    xdg_cache_home: Option<PathBuf>,
    home: Option<PathBuf>,
    windows: bool,
    in_test: bool,
) -> Option<PathBuf> {
    if let Some(val) = override_env {
        let disabled = val.to_str().is_some_and(|s| {
            let t = s.trim();
            t.is_empty()
                || t.eq_ignore_ascii_case("0")
                || t.eq_ignore_ascii_case("off")
                || t.eq_ignore_ascii_case("false")
                || t.eq_ignore_ascii_case("no")
        });
        return (!disabled && val.is_absolute()).then_some(val);
    }
    if in_test {
        return None;
    }
    let abs = |p: Option<PathBuf>| p.filter(|path| path.is_absolute());
    let base = if windows {
        abs(local_app_data)?.join("Verve")
    } else {
        abs(xdg_cache_home)
            .map(|c| c.join("verve"))
            .or_else(|| abs(home).map(|h| h.join(".cache/verve")))?
    };
    Some(base.join("browser-code-cache"))
}

#[cfg(test)]
mod slow_phase_tests {
    use super::*;

    #[test]
    fn slow_phase_threshold_and_bounds() {
        let mut events = Vec::new();
        record_slow_phase(&mut events, Phase::Input, Duration::from_micros(49_999));
        assert_eq!(events.capacity(), 0);
        record_slow_phase(&mut events, Phase::JsTimer, Duration::from_millis(50));
        record_slow_phase(&mut events, Phase::BrowserLayout, Duration::MAX);
        assert!(matches!(
            events.as_slice(),
            [
                TabEvent::SlowPhase {
                    phase: Phase::JsTimer,
                    elapsed_ms: 50,
                },
                TabEvent::SlowPhase {
                    phase: Phase::BrowserLayout,
                    elapsed_ms: u32::MAX,
                }
            ]
        ));
        events.resize(64, TabEvent::LoadStarted);
        record_slow_phase(&mut events, Phase::Frame, Duration::from_millis(100));
        assert_eq!(events.len(), 64);
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn slow_phase_round_trips_without_text() {
        let event = TabEvent::SlowPhase {
            phase: Phase::BrowserPublish,
            elapsed_ms: 84,
        };
        let bytes = postcard::to_allocvec(&event).unwrap();
        assert!(bytes.len() <= 7);
        assert!(matches!(
            postcard::from_bytes::<TabEvent>(&bytes).unwrap(),
            TabEvent::SlowPhase {
                phase: Phase::BrowserPublish,
                elapsed_ms: 84,
            }
        ));
    }
}
