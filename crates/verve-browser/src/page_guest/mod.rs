//! Sandboxed web page isolate (`WebPageGuest`) and per-tab navigation controller (`TabSession`).
//!
//! Each tab runs inside its own [`verve::isolate::Isolate`] with zero Node globals, zero
//! filesystem access, zero Electron APIs, and Verve's native HTTP/HTTPS/TLS loader. Navigating to
//! a new document retires the previous isolate and spawns a fresh one so memory from the previous
//! page is reclaimed immediately.

mod input;
mod lifecycle;
mod protection;
mod tab_session;

#[cfg(test)]
mod in_page_tests;
#[cfg(test)]
mod peek_tests;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use verve::boa_engine::JsString;
#[cfg(test)]
use verve::isolate::Guest;
use verve::{FsAccess, NetworkRule, Permissions, Runtime};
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
use crate::url_bar::{START_URL, error_page_html, is_allowed_navigation, start_page_html};

pub use self::tab_session::{MenuEdit, TabInit, TabSession};

// 两个窗口各自是独立的可执行程序。在第一个页面线程启动前选择输出，
// 无头运行、CPU 窗口和未注册直通唤醒器的页面仍使用软件帧。
#[cfg(windows)]
static WINDOW_VIDEO: std::sync::OnceLock<verve_page::media::VideoOutput> =
    std::sync::OnceLock::new();

#[cfg(windows)]
pub fn use_window_video() {
    let _ = WINDOW_VIDEO.set(verve_page::media::VideoOutput::Nv12);
}

/// Standard desktop browser User-Agent sent to web servers.
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Verve/0.1.1";

/// Maximum live JIT-compiled machine code bytes per browser tab isolate (12 MiB, packed via
/// W^X code slabs; size-scaled T1 admission keeps one-shot init blobs from saturating the budget
/// so hot SPA/video loops compile cleanly while post-load sweeps reclaim startup functions).
#[cfg(feature = "jit")]
const TAB_JIT_MAX_LIVE_BYTES: usize = 12 * 1024 * 1024;

/// Maximum cumulative JIT-compiled machine code bytes over a tab's lifetime (64 MiB).
#[cfg(feature = "jit")]
const TAB_JIT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of JIT-compiled functions over a tab's lifetime.
#[cfg(feature = "jit")]
const TAB_JIT_MAX_COMPILED_FUNCS: u64 = 12_000;

/// T1 baseline compilation threshold for browser tab isolates: filters out one-shot SPA/module
/// init helpers (< 192 calls) so the 12 MiB live code budget stays headroom-rich for late-loading
/// player/UI bundles, while genuine hot loops still tier up within ~0.3 ms via `JumpLoop` ticks.
#[cfg(feature = "jit")]
const TAB_JIT_THRESHOLD: u32 = 192;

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
        user_activated: bool,
    },
    ReloadRequest {
        user_activated: bool,
    },
    OpenTab {
        url: String,
        user_activated: bool,
    },
    Peek {
        url: String,
    },
    WriteClipboard {
        text: String,
    },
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
}

/// High-level actions emitted by [`TabSession::poll`] for the browser UI.
#[derive(Clone, Debug, PartialEq)]
pub enum TabAction {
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
        user_activated: bool,
    },
    /// 用户激活了预览链接，原标签的历史和文档保持不变。
    Peek {
        url: String,
    },
    /// Page wrote text to the clipboard.
    WriteClipboard(String),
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

/// Timer throttling, idle/periodic GC sweeps, background hibernation, and trace dump state.
struct LifecycleState {
    timers_ran: Instant,
    last_activity: Instant,
    last_wheel: Option<Instant>,
    last_sweep: Instant,
    idle_swept: bool,
    hidden_since: Option<Instant>,
    hibernated: bool,
    frozen: bool,
    visibility_epoch: u64,
    freeze_due: Option<Instant>,
    freeze_retry_after: Option<Instant>,
    automatic_freeze_disabled: bool,
    manual_freeze: Option<(bool, u64)>,
    resume_first_frame: bool,
    deferred_inputs: Vec<PageInput>,
    deferred_color_scheme: Option<bool>,
    deferred_scale: Option<f32>,
    /// The layout's use count when this guest last looked, and when it last saw it move.
    layout_uses: u64,
    layout_used_at: Instant,
    last_mem_dump: Instant,
    last_webgl_check: Instant,
    load_finished_at: Option<Instant>,
    /// Post-load progressive cleanup stage (`0`: pending, `1`: +3s sweep done, `2`: +8s sweep done).
    post_load_stage: u8,
    trace_dumped: bool,
}

impl LifecycleState {
    fn new(visible: bool) -> Self {
        let now = Instant::now();
        Self {
            timers_ran: now,
            last_activity: now,
            last_wheel: None,
            last_sweep: now,
            idle_swept: false,
            hidden_since: (!visible).then_some(now),
            hibernated: false,
            frozen: false,
            visibility_epoch: 0,
            freeze_due: (!visible).then_some(now + AUTO_FREEZE_DELAY),
            freeze_retry_after: None,
            automatic_freeze_disabled: false,
            manual_freeze: None,
            resume_first_frame: false,
            deferred_inputs: Vec::new(),
            deferred_color_scheme: None,
            deferred_scale: None,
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
    pending_viewport: Option<(f32, f32)>,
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

/// One sandboxed web page running inside a dedicated Verve isolate thread.
pub struct WebPageGuest {
    runtime: Runtime,
    document: Document,
    layout: PageLayout,
    images: PageImages,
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
    stopped: bool,
}

impl Drop for WebPageGuest {
    fn drop(&mut self) {
        if let Some(diag) = &self.diag {
            diag.retire();
        }
    }
}

impl WebPageGuest {
    /// Constructs a clean, zero-trust web page guest with Node globals stripped and native media enabled.
    pub fn new(config: PageConfig) -> Self {
        Self::new_with_media(config, default_media_backend())
    }

    /// Constructs a web page guest wired to a specific [`MediaBackend`] (e.g. OS decoder or mock).
    pub fn new_with_media(config: PageConfig, mut media: Box<dyn MediaBackend>) -> Self {
        if verve::timing::enabled() {
            verve::timing::reset();
            verve::timing::tick_at(Instant::now() + Duration::from_millis(500));
        }
        let partition = config.cookies.partition();
        let mut runtime = build_sandbox_runtime(&partition);
        protection::install(&mut runtime, config.cookies.protection().clone());
        // `VERVE_JS_PROFILE=<dir>` samples each page's JavaScript, as Electron renderers do;
        // every page gets its own role so two pages of the process never share a file.
        if verve::js_profile::Settings::from_env().is_some() {
            static PAGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let page = PAGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            runtime.start_js_profile_from_env(&format!("page{page}"));
        }
        // The page's requests carry the jar's cookies, as `document.cookie` reads them.
        runtime.set_cookie_jar(Some(Arc::new(config.cookies.clone())));
        let document = verve_dom::install(
            &mut runtime,
            DomOptions {
                url: "about:blank".into(),
                user_agent: Some(USER_AGENT.into()),
                viewport: config.viewport,
                device_pixel_ratio: config.scale,
                dark: config.dark,
                frames: FrameClock::Host,
                loader: None,
                storage: Some(config.cookies.document_storage()),
                cookies: Some(Box::new(config.cookies)),
                permissions: None,
                workers_node: false,
                autoplay_policy: AutoplayPolicy::AllowMuted,
                media_can_play: Some(media.capability_checker()),
                ..DomOptions::default()
            },
        )
        .expect("web document installs");
        input::configure_link_previews(&document, false, true);
        document.track_in_page_urls();
        if !config.visible {
            document.set_visibility(&mut runtime, true);
            media.set_hidden(true);
        }
        let live_frames = media.live_video_frames();
        let direct_video = config.frame_waker.is_some() && live_frames.is_some();
        #[cfg(windows)]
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
        let mut images = PageImages::new();
        images.set_scale(config.scale);
        if !config.visible {
            images.set_hidden(true, Instant::now());
        }
        Self {
            runtime,
            document,
            layout,
            images,
            media: MediaState::new(media, direct_video),
            lifecycle: LifecycleState::new(config.visible),
            publish: PublishState::new(config.visible),
            url: String::new(),
            partition,
            diag: None,
            diag_tab_id: 0,
            pending_events: Vec::new(),
            stopped: false,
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
        self.runtime.set_waker(Some(waker.clone()));
        self.images.set_waker(waker.clone());
        self.media.broker.set_waker(Some(waker.clone()));
        self.media.backend.set_waker(Some(waker));
    }

    /// Grants sticky media autoplay activation for a user-initiated navigation without granting
    /// transient activation (clipboard/popup/file-picker restrictions remain enforced).
    pub fn grant_media_activation(&mut self) {
        self.document.grant_media_activation();
    }

    /// Starts loading `url` (built-in `verve://start`, `about:blank`, or HTTP/HTTPS/data).
    pub fn load_url(&mut self, url: &str) {
        self.note_activity();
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
            self.show_error_page(url, -301, "ERR_DISALLOWED_URL_SCHEME");
            return;
        }
        if let Some(diag) = &self.diag {
            diag.set_url(url);
        }
        self.partition.set(url);
        let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::JsLoad);
        self.document.navigate_initial(&mut self.runtime, url);
        self.collect_load_events();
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
            eprintln!(
                "[trace] wall={:.1}ms host_calls={} gc={} (minor={} full={} alloc={}MB live={}MB moved={})",
                acc.wall_us as f64 / 1000.0,
                acc.host_calls,
                acc.gc,
                heap.minor_collections,
                heap.full_collections,
                heap.allocated_bytes / (1024 * 1024),
                heap.live_bytes / (1024 * 1024),
                heap.moved_objects,
            );
            eprintln!("[trace] accounts: {}", parts.join(" "));
            eprintln!("[trace] counters: {}", counts.join(" "));
            print_style_passes("full", &acc.full_style);
            print_style_passes("incremental", &acc.incremental_style);
            // The runtime has JIT statistics only when it is built with the JIT.
            #[cfg(feature = "jit")]
            {
                let jit = self.runtime.jit_stats();
                eprintln!(
                    "[trace] jit: compiled={} rejected={} entries={} compile_ms={:.1} code_kb={} live_kb={}",
                    jit.compiled,
                    jit.rejected,
                    jit.entries,
                    jit.compile_time.as_secs_f64() * 1000.0,
                    jit.code_bytes / 1024,
                    jit.live_code_bytes / 1024,
                );
            }
            if let Some(cc) = cc {
                eprintln!("[trace] code_cache: {cc:?}");
            }
            let mut forced = acc.forced;
            forced.sort_by(|a, b| b.1[1].cmp(&a.1[1]));
            for (cause, [n, us]) in forced.into_iter().take(12) {
                eprintln!(
                    "[trace] forced: {:.1}ms ({n}x) <- {cause}",
                    us as f64 / 1000.0
                );
            }
        }
    }

    fn show_error_page(&mut self, url: &str, code: i32, description: &str) {
        self.pending_events.push(TabEvent::LoadFailed {
            url: url.to_owned(),
            code,
            description: description.to_owned(),
        });
        let html = error_page_html(url, code, description);
        self.document.load_html(&mut self.runtime, url, &html);
        self.collect_load_events();
    }
}

fn print_style_passes(kind: &str, samples: &verve::timing::StylePasses) {
    if samples.passes > 0 {
        eprintln!(
            "[trace] style_{kind}: passes={} dirty={} visited={} changed={} refresh_ms={:.1} diff_ms={:.1} animation_ms={:.1}",
            samples.passes,
            samples.dirty,
            samples.visited,
            samples.changed,
            samples.refresh_us as f64 / 1000.,
            samples.diff_us as f64 / 1000.,
            samples.animations_us as f64 / 1000.,
        );
    }
}

/// Builds a strictly sandboxed browser [`Runtime`]: outbound network allowed (to its workers
/// too), zero filesystem access, web-standard ESM resolution, and all Node globals removed from
/// the global object.
fn build_sandbox_runtime(partition: &crate::net::Partition) -> Runtime {
    let mut runtime = Runtime::new();
    // Balance GC responsiveness and memory compactness for browser tabs: 10 MiB initial budget,
    // 130% heap growth factor, and 10 MiB external off-heap budget avoid startup GC churn while
    // keeping discarded DASH `ArrayBuffer`s compact so single-video RAM stays well under 500 MB.
    runtime
        .context()
        .heap_mut()
        .configure_memory_tuning(10 * 1024 * 1024, 130, 10 * 1024 * 1024);
    // Discard unconsumed page `console.*` lines so noisy sites/players cannot grow `Shared.console`
    // without bound inside `verve-browser`.
    runtime.set_console_sink(Some(Box::new(|_, _, _| {})));
    #[cfg(feature = "jit")]
    {
        let opts = runtime.jit_options_mut();
        // Clamp per-tab executable code budgets so untrusted web pages cannot exhaust JIT memory.
        opts.max_live_code_bytes = opts.max_live_code_bytes.min(TAB_JIT_MAX_LIVE_BYTES);
        opts.max_total_code_bytes = opts.max_total_code_bytes.min(TAB_JIT_MAX_TOTAL_BYTES);
        opts.max_compiled_functions = opts.max_compiled_functions.min(TAB_JIT_MAX_COMPILED_FUNCS);
        if opts.threshold > 0 {
            opts.threshold = opts.threshold.max(TAB_JIT_THRESHOLD);
        }
    }
    let permissions = Permissions {
        outbound: vec![NetworkRule {
            host: None,
            port: None,
        }],
        fs_read: FsAccess::Only(Vec::new()),
        fs_write: FsAccess::Only(Vec::new()),
        ..Permissions::default()
    };
    // A page's workers reach the network as the page does (their `XMLHttpRequest`, `fetch`).
    runtime.set_worker_permissions(permissions.clone());
    runtime.set_permissions(permissions);
    if let Some(proxy) = crate::proxy::detect() {
        runtime.set_proxy_env(Some(proxy));
    }
    // Every tab's requests, its frames' and its workers' too, go over the process's connections.
    runtime.set_transport(crate::net::transport(partition));
    runtime.set_web_modules(true);
    let context = runtime.context();
    let global = context.global_object();
    for name in verve::NODE_GLOBALS {
        let _ = global.delete_property_or_throw(JsString::from(name), context);
    }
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
