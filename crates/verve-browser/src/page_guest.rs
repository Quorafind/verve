//! Sandboxed web page isolate (`WebPageGuest`) and per-tab navigation controller (`TabSession`).
//!
//! Each tab runs inside its own [`verve::isolate::Isolate`] with zero Node globals, zero
//! filesystem access, zero Electron APIs, and Verve's native HTTP/HTTPS/TLS loader. Navigating to
//! a new document retires the previous isolate and spawns a fresh one so memory from the previous
//! page is reclaimed immediately.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::boa_engine::JsString;
use verve::isolate::{Guest, InterruptHandle, Isolate, Options as IsolateOptions, Outbox};
use verve::{FsAccess, NetworkRule, Permissions, Runtime};
use verve_dom::{AutoplayPolicy, Document, FrameClock, LoadEvent, Options as DomOptions, Request};
use verve_layout::TextMeasurer;
use verve_page::{
    DragInput, MediaBackend, MediaFetchBroker, PageImages, PageInput, PageLayout, PageView,
    PointerKind, VideoFrameTable, default_media_backend, dispatch_person_input, live_node,
    pump_media, split_scrolls,
};

use crate::cookies::BrowserCookies;
use crate::history::{History, fallback_title};
use crate::url_bar::{START_URL, error_page_html, is_allowed_navigation, start_page_html};

/// Standard desktop browser User-Agent sent to web servers.
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Verve/0.1.1";

/// Hidden tabs throttle script timers (`setTimeout`/`setInterval`) to 1 Hz.
const HIDDEN_BEAT: Duration = Duration::from_secs(1);

/// Soft time budget for foreground `run_due` timers per isolate turn so heavy JS timer bursts
/// yield promptly to image loading, parallel decoding, and frame publishing.
const FOREGROUND_TIMER_BUDGET: Duration = Duration::from_millis(12);

/// Quiet tabs run a one-shot GC + detached-DOM sweep + allocator purge after this delay.
const IDLE_SWEEP_DELAY: Duration = Duration::from_secs(2);

/// Active pages with ongoing animations, `rAF`, or media playback still run a periodic GC +
/// detached-DOM sweep at this cadence so transient buffers and detached nodes never accumulate
/// unboundedly without introducing frequent frame hitches.
const ACTIVE_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Hidden background tabs hibernate (release layout tree, decoded images, and transient caches)
/// once idle in the background for this duration.
const HIBERNATE_DELAY: Duration = Duration::from_secs(6);

/// Maximum duration to hold back paint while render-blocking `<head>` stylesheets load (or the
/// document is still being read: `Document::holds_paint`), preventing FOUC while guaranteeing
/// prompt progress when a third-party stylesheet server stalls.
const BLOCKING_SHEET_TIMEOUT: Duration = Duration::from_millis(1500);

/// Per-tab isolate thread stack size (8 MiB; native recursion limit is 4 MiB, well above 1 MiB).
const TAB_STACK_SIZE: usize = 8 * 1024 * 1024;

/// Maximum live JIT-compiled machine code bytes per browser tab isolate (16 MiB).
#[cfg(feature = "jit")]
const TAB_JIT_MAX_LIVE_BYTES: usize = 16 * 1024 * 1024;

/// Maximum cumulative JIT-compiled machine code bytes over a tab's lifetime (64 MiB).
#[cfg(feature = "jit")]
const TAB_JIT_MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// Maximum number of JIT-compiled functions over a tab's lifetime.
#[cfg(feature = "jit")]
const TAB_JIT_MAX_COMPILED_FUNCS: u64 = 4_000;

/// Configuration passed when spawning a fresh [`WebPageGuest`].
#[derive(Clone)]
pub struct PageConfig {
    pub viewport: (f32, f32),
    pub scale: f32,
    pub dark: bool,
    pub visible: bool,
    pub measurer: Arc<dyn TextMeasurer>,
    pub cookies: BrowserCookies,
    /// Whether the page's `@font-face` fonts are loaded. Off in the browser: the faces go into
    /// the process-wide text system, where another site could see them, until a page's fonts
    /// can be let go with it. On for conformance runs (`verve-wpt --web-fonts`).
    pub remote_fonts: bool,
}

/// Low-level events emitted by [`WebPageGuest`] to its owning [`TabSession`].
#[derive(Clone, Debug)]
pub enum TabEvent {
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
    },
    ReloadRequest,
    OpenTab {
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
}

/// High-level actions emitted by [`TabSession::poll`] for the browser UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabAction {
    /// Tab title, URL, loading state, or history buttons changed.
    MetaChanged,
    /// Document switched to a new generation (dismiss open `<select>` popups / typing echo).
    DocumentChanged(u64),
    /// Page called `window.open(url)` — open a new tab.
    OpenTab(String),
    /// Page wrote text to the clipboard.
    WriteClipboard(String),
    /// Active page entered (`true`) or exited (`false`) DOM fullscreen mode.
    FullscreenChanged(bool),
}

/// One sandboxed web page running inside a dedicated Verve isolate thread.
pub struct WebPageGuest {
    runtime: Runtime,
    document: Document,
    layout: PageLayout,
    images: PageImages,
    media: Box<dyn MediaBackend>,
    media_broker: MediaFetchBroker,
    media_next_due: Option<Duration>,
    published_videos: Arc<VideoFrameTable>,
    drop_effect: Option<verve_dom::DropEffect>,
    url: String,
    /// The site of the top-level document, which the page's requests carry for the HTTP cache.
    partition: crate::net::Partition,
    said_wants_frame: bool,
    timers_ran: Instant,
    last_activity: Instant,
    last_sweep: Instant,
    idle_swept: bool,
    hidden_since: Option<Instant>,
    hibernated: bool,
    /// The layout's use count when this guest last looked, and when it last saw it move.
    layout_uses: u64,
    layout_used_at: Instant,
    said_keep_alive: bool,
    said_fullscreen: bool,
    needs_publish: bool,
    has_published_snapshot: bool,
    synced_images_gen: u64,
    ack_pending: bool,
    pending_pointer_move: Option<PageInput>,
    pending_viewport: Option<(f32, f32)>,
    blocking_since: Option<Instant>,
    pending_events: Vec<TabEvent>,
    stopped: bool,
    trace_dumped: bool,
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
        }
        let partition = crate::net::Partition::default();
        let mut runtime = build_sandbox_runtime(&partition);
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
                cookies: Some(Box::new(config.cookies)),
                permissions: None,
                workers_node: false,
                autoplay_policy: AutoplayPolicy::AllowMuted,
                media_can_play: Some(media.capability_checker()),
                ..DomOptions::default()
            },
        )
        .expect("web document installs");
        if !config.visible {
            document.set_visibility(&mut runtime, true);
            media.set_hidden(true);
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
            media,
            media_broker: MediaFetchBroker::new(),
            media_next_due: None,
            published_videos: Arc::new(VideoFrameTable::default()),
            drop_effect: None,
            url: String::new(),
            partition,
            said_wants_frame: false,
            timers_ran: Instant::now(),
            last_activity: Instant::now(),
            last_sweep: Instant::now(),
            idle_swept: false,
            hidden_since: (!config.visible).then(Instant::now),
            hibernated: false,
            layout_uses: 0,
            layout_used_at: Instant::now(),
            said_keep_alive: false,
            said_fullscreen: false,
            needs_publish: config.visible,
            has_published_snapshot: false,
            synced_images_gen: u64::MAX,
            ack_pending: false,
            pending_pointer_move: None,
            pending_viewport: None,
            blocking_since: None,
            pending_events: Vec::new(),
            stopped: false,
            trace_dumped: false,
        }
    }

    /// Attaches the isolate poker so async network/image/media completions wake this thread immediately.
    pub fn attach_waker(&mut self, waker: verve::Waker) {
        self.runtime.set_waker(Some(waker.clone()));
        self.images.set_waker(waker.clone());
        self.media_broker.set_waker(Some(waker.clone()));
        self.media.set_waker(Some(waker));
    }

    /// Starts loading `url` (built-in `verve://start`, `about:blank`, or HTTP/HTTPS/data).
    pub fn load_url(&mut self, url: &str) {
        self.note_activity();
        self.stopped = false;
        self.blocking_since = None;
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
        self.partition.set(url);
        self.document.navigate_initial(&mut self.runtime, url);
        self.collect_load_events();
    }

    /// Evaluates a snippet inside the page (primarily for headless tests and diagnostics).
    pub fn eval_string(&mut self, script: &str) -> Result<String, String> {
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
            ("gc_allocated", gc.allocated_bytes as u64),
            ("gc_collections", gc.collections),
            ("gc_reclaimed", gc.reclaimed_bytes as u64),
            ("gc_moved", gc.moved_objects),
            ("hibernated", u64::from(self.hibernated)),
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

    /// Flushes persistent code-cache entries and prints `[trace]` diagnostics when enabled.
    pub fn flush_and_trace(&mut self) {
        self.runtime.flush_code_cache();
        if verve::timing::enabled() && !self.trace_dumped {
            self.trace_dumped = true;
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

    /// Applies one shell input message to this page.
    pub fn apply_input(&mut self, input: PageInput) {
        if !matches!(input, PageInput::Visibility(false)) {
            self.note_activity();
        }
        // Coalesce consecutive pointer moves and viewport resizes within one isolate turn so
        // high-rate mice or rapid fullscreen/resize transitions never run redundant reflows.
        if matches!(
            input,
            PageInput::Pointer {
                kind: PointerKind::Move,
                ..
            }
        ) {
            self.pending_pointer_move = Some(input);
            return;
        }
        if let PageInput::Viewport {
            width,
            height,
            scale,
        } = input
        {
            self.images.set_scale(scale);
            self.pending_viewport = Some((width, height));
            self.ack_pending = true;
            return;
        }
        self.flush_viewport();
        self.flush_pointer_move();
        self.ack_pending = true;
        match input {
            PageInput::Viewport { .. } => {}
            PageInput::ColorScheme { dark } => {
                self.document.set_color_scheme(&mut self.runtime, dark);
            }
            PageInput::Layout(_) | PageInput::ScrollOffsets(_) => {}
            PageInput::Wheel {
                pointer,
                dx,
                dy,
                target,
                smooth,
            } => self.handle_wheel(&pointer, (dx, dy), target, smooth),
            PageInput::Focus(on) => self.document.set_window_focus(&mut self.runtime, on),
            PageInput::Visibility(drawn) => {
                let hidden = !drawn;
                self.document.set_visibility(&mut self.runtime, hidden);
                self.images.set_hidden(hidden, Instant::now());
                self.media.set_hidden(hidden);
                if hidden {
                    self.hidden_since.get_or_insert_with(Instant::now);
                } else {
                    self.hidden_since = None;
                    self.hibernated = false;
                    self.needs_publish = true;
                }
            }
            PageInput::Frame { .. } => self.handle_frame(),
            PageInput::Drag(drag) => self.handle_drag(drag),
            PageInput::ClipboardContents { call, data } => {
                self.document
                    .settle_clipboard(&mut self.runtime, call, &data);
            }
            other => self.handle_person_input(other),
        }
    }

    fn flush_viewport(&mut self) {
        if let Some((width, height)) = self.pending_viewport.take() {
            self.document.set_viewport(&mut self.runtime, width, height);
        }
    }

    fn flush_pointer_move(&mut self) {
        if let Some(input) = self.pending_pointer_move.take() {
            self.handle_person_input(input);
        }
    }

    fn handle_wheel(
        &mut self,
        pointer: &verve_dom::Pointer,
        (dx, dy): (f32, f32),
        target: Option<verve_dom::NodeId>,
        smooth: Option<Instant>,
    ) {
        let node = live_node(&self.document, target);
        let allowed = match node {
            Some(node) => self
                .document
                .wheel_on(&mut self.runtime, node, pointer, (dx, dy)),
            None => self.document.wheel(&mut self.runtime, pointer, dx, dy),
        };
        if !allowed {
            return;
        }
        if pointer.modifiers.ctrl && dy != 0. {
            self.pending_events
                .push(TabEvent::ZoomDelta { zoom_in: dy < 0. });
            return;
        }
        let at = [pointer.x, pointer.y];
        let by = if pointer.modifiers.shift && dx == 0. {
            [dy, 0.]
        } else {
            [dx, dy]
        };
        match smooth {
            Some(stamp) => self.layout.wheel_smoothly(&self.document, at, by, stamp),
            None => self.layout.wheel(&mut self.runtime, &self.document, at, by),
        }
    }

    fn handle_frame(&mut self) {
        if !self.document.is_hidden() {
            self.layout
                .glide(&mut self.runtime, &self.document, Instant::now());
            let now = verve::now(self.runtime.context());
            self.document.frame(&mut self.runtime, now);
        }
    }

    fn handle_drag(&mut self, drag: DragInput) {
        let (runtime, document) = (&mut self.runtime, &self.document);
        self.drop_effect = match drag {
            DragInput::Enter { data, pointer } => {
                Some(document.drag_enter(runtime, data, &pointer))
            }
            DragInput::Over { pointer } => Some(document.drag_over(runtime, &pointer)),
            DragInput::Leave => {
                document.drag_leave(runtime);
                None
            }
            DragInput::Drop { pointer } => {
                document.drop(runtime, &pointer);
                None
            }
        };
    }

    fn handle_person_input(&mut self, input: PageInput) {
        let moves_caret = matches!(
            input,
            PageInput::Key { down: true, .. }
                | PageInput::Text(_)
                | PageInput::Composition(_)
                | PageInput::Pointer { .. }
        );
        let before = moves_caret.then(|| self.document.field_mark());
        let _ = dispatch_person_input(&mut self.runtime, &self.document, input);
        if before.is_some_and(|before| before != self.document.field_mark()) {
            self.layout.follow_caret(&mut self.runtime, &self.document);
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

    fn note_activity(&mut self) {
        self.last_activity = Instant::now();
        self.idle_swept = false;
    }

    fn can_idle_sweep(&self) -> bool {
        !self.idle_swept
            && !self.document.is_loading()
            && !self.document.wants_frame()
            && self.layout.gliding().is_empty()
            && self.media_next_due.is_none()
    }

    /// Notes whether the layout was used (laid out, or asked for geometry) since the last look.
    fn note_layout_use(&mut self) {
        let uses = self.layout.uses();
        if uses != self.layout_uses {
            self.layout_uses = uses;
            self.layout_used_at = Instant::now();
        }
    }

    /// How long until this hidden page hibernates: [`HIBERNATE_DELAY`] after it was hidden, and,
    /// once hibernated, again when a script has laid it out since (by reading geometry) and the
    /// layout has then gone unused for as long. `None` when there is nothing to release.
    fn hibernate_due(&self) -> Option<Duration> {
        if !self.document.is_hidden() || self.document.is_loading() {
            return None;
        }
        let hidden = self.hidden_since.map_or(HIBERNATE_DELAY, |since| {
            HIBERNATE_DELAY.saturating_sub(since.elapsed())
        });
        if !self.hibernated {
            return Some(hidden);
        }
        self.layout
            .holds_layout()
            .then(|| hidden.max(HIBERNATE_DELAY.saturating_sub(self.layout_used_at.elapsed())))
    }

    fn periodic_sweep_due(&self) -> Option<Duration> {
        if self.document.is_loading() || self.can_idle_sweep() || self.idle_swept {
            return None;
        }
        Some(ACTIVE_SWEEP_INTERVAL.saturating_sub(self.last_sweep.elapsed()))
    }

    fn maybe_idle_sweep(&mut self) {
        if self.hibernate_due().is_some_and(|due| due.is_zero()) {
            self.layout.hibernate(&self.document);
            if !self.hibernated {
                self.images.purge_hidden();
                self.synced_images_gen = u64::MAX;
                self.document.release_transient_caches(&mut self.runtime);
                self.hibernated = true;
            }
            verve_page::allocator::purge();
            self.last_sweep = Instant::now();
            self.idle_swept = true;
            return;
        }
        if self.can_idle_sweep() {
            if !self.document.is_hidden() && self.last_activity.elapsed() < IDLE_SWEEP_DELAY {
                return;
            }
            self.document.sweep(&mut self.runtime);
            verve_page::allocator::purge();
            self.last_sweep = Instant::now();
            self.idle_swept = true;
            return;
        }
        if !self.document.is_loading() && self.last_sweep.elapsed() >= ACTIVE_SWEEP_INTERVAL {
            self.document.sweep(&mut self.runtime);
            verve_page::allocator::purge();
            self.last_sweep = Instant::now();
        }
    }

    fn holds_paint_budget(&mut self) -> bool {
        if self.stopped {
            self.blocking_since = None;
            return false;
        }
        if self.document.awaiting_commit() {
            self.needs_publish = true;
            return true;
        }
        if self.document.holds_paint() {
            let since = *self.blocking_since.get_or_insert_with(Instant::now);
            if since.elapsed() < BLOCKING_SHEET_TIMEOUT {
                self.needs_publish = true;
                return true;
            }
        } else {
            self.blocking_since = None;
        }
        false
    }

    fn collect_load_events(&mut self) {
        let mut failed: Option<(String, i32, String)> = None;
        for event in self.document.take_load_events() {
            match event {
                LoadEvent::Started => self.pending_events.push(TabEvent::LoadStarted),
                LoadEvent::Committed(url) => {
                    self.partition.set(&url);
                    self.url.clone_from(&url);
                    self.pending_events.push(TabEvent::Committed { url });
                }
                LoadEvent::Loaded => self.pending_events.push(TabEvent::LoadFinished),
                LoadEvent::Failed {
                    code,
                    description,
                    url,
                } => {
                    if !self.stopped {
                        failed = Some((url, code, description));
                    }
                }
                LoadEvent::Title(title) => {
                    self.pending_events.push(TabEvent::TitleChanged(title));
                }
                LoadEvent::DomContentLoaded
                | LoadEvent::Icons(_)
                | LoadEvent::FirstPaintable
                | LoadEvent::Frame(_) => {}
            }
        }
        if let Some((url, code, description)) = failed {
            self.pending_events.push(TabEvent::LoadFailed {
                url: url.clone(),
                code,
                description: description.clone(),
            });
            let html = error_page_html(&url, code, &description);
            self.document.load_html(&mut self.runtime, &url, &html);
            let _ = self.document.take_load_events();
            self.pending_events.push(TabEvent::LoadFinished);
        }
        let now = self.document.url();
        if !self.url.is_empty() && now != self.url {
            self.url.clone_from(&now);
            self.pending_events.push(TabEvent::InPageUrl { url: now });
        }
    }

    fn serve_media(&mut self) {
        self.media_next_due = self.media.tick(Instant::now());
        let (activity, _) = pump_media(
            &self.document,
            &mut self.runtime,
            &self.media_broker,
            self.media.as_mut(),
        );
        if activity {
            self.document.pump_loads(&mut self.runtime);
            self.media_next_due = Some(
                self.media
                    .tick(Instant::now())
                    .map_or(Duration::from_millis(2), |d| {
                        d.min(Duration::from_millis(2))
                    }),
            );
        }
        let keep_alive = self.document.media_audible();
        if keep_alive != self.said_keep_alive {
            self.said_keep_alive = keep_alive;
            self.pending_events.push(TabEvent::KeepAlive(keep_alive));
        }
    }

    fn collect_requests(&mut self) {
        let (scrolls, rest) = split_scrolls(self.document.take_requests());
        for req in rest {
            match req {
                Request::Navigate { url, replace } => {
                    self.pending_events
                        .push(TabEvent::NavigateRequest { url, replace });
                }
                Request::Reload => self.pending_events.push(TabEvent::ReloadRequest),
                Request::Open { url, .. } => {
                    self.pending_events.push(TabEvent::OpenTab { url });
                }
                Request::WriteClipboard {
                    text: Some(text), ..
                } => {
                    self.pending_events.push(TabEvent::WriteClipboard { text });
                }
                Request::Title(title) => {
                    self.pending_events.push(TabEvent::TitleChanged(title));
                }
                Request::Fullscreen(_) => {
                    self.needs_publish = true;
                }
                _ => {}
            }
        }
        let fullscreen = self.document.is_fullscreen();
        if fullscreen != self.said_fullscreen {
            self.said_fullscreen = fullscreen;
            self.needs_publish = true;
            self.pending_events
                .push(TabEvent::FullscreenChanged(fullscreen));
        }
        self.layout
            .reveal(&mut self.runtime, &self.document, scrolls);
    }

    fn sync_publish_update(
        &mut self,
        doc_changed: bool,
        list: Option<&verve_layout::DisplayList>,
    ) -> (Option<verve_dom::Update>, f64, f64) {
        let trace_on = verve_dom::img_trace::enabled();
        if doc_changed {
            let t0 = trace_on.then(Instant::now);
            let mut update = self.document.update();
            let upd_ms = t0.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
            self.has_published_snapshot = true;
            self.synced_images_gen = self.document.images_generation();
            let t1 = trace_on.then(Instant::now);
            self.images.sync(
                &update.snapshot.images,
                &update.snapshot.canvases,
                (list, update.snapshot.viewport),
            );
            let sync_ms = t1.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
            update.snapshot = update.snapshot.without_media_payloads();
            return (Some(update), upd_ms, sync_ms);
        }
        let t1 = trace_on.then(Instant::now);
        self.sync_images_incremental();
        let sync_ms = t1.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        (None, 0.0, sync_ms)
    }

    fn sync_images_incremental(&mut self) {
        let images_gen = self.document.images_generation();
        if images_gen != self.synced_images_gen {
            let (images, canvases, viewport) = self.document.media_state();
            self.synced_images_gen = images_gen;
            self.images.sync(&images, &canvases, (None, viewport));
        } else if self.images.pending() > 0 || self.images.release_due() {
            self.images.poll_decoded();
        }
    }
}

impl Guest for WebPageGuest {
    type View = PageView;
    type Event = TabEvent;

    fn tick(&mut self) {
        self.flush_viewport();
        self.flush_pointer_move();
        if self.document.is_hidden() && self.timers_ran.elapsed() < HIDDEN_BEAT {
            self.runtime.run_due_free();
            self.runtime.run_workers();
            self.runtime.run_microtasks();
        } else {
            self.runtime
                .run_due_until(Some(Instant::now() + FOREGROUND_TIMER_BUDGET));
            self.runtime.run_workers();
            self.runtime.run_microtasks();
            self.timers_ran = Instant::now();
        }
        self.document.pump_loads(&mut self.runtime);
        self.serve_media();
        self.collect_load_events();
        // A hidden document skips the rendering steps, as in a browser: its resize and
        // intersection observers hear of changes once it is shown, rather than laying the page
        // out again every beat in the background (which also undid hibernation).
        if !self.document.is_hidden() {
            self.document.deliver_layout(&mut self.runtime);
        }
        self.note_layout_use();
        self.maybe_idle_sweep();
    }

    fn next_due(&self) -> Option<Duration> {
        let held = self
            .document
            .is_hidden()
            .then(|| HIDDEN_BEAT.saturating_sub(self.timers_ran.elapsed()));
        let until = held.map(|h| self.runtime.now() + h.as_secs_f64() * 1000.);
        let due = self
            .runtime
            .next_due_held(until)
            .map(|t| Duration::from_secs_f64(((t - self.runtime.now()) / 1000.).max(0.)));
        let loading_poll = if self.document.needs_resume() {
            Some(Duration::ZERO)
        } else {
            (self.document.pending_loads() > 0).then_some(Duration::from_millis(5))
        };
        let decoding =
            (self.images.pending() > 0 && !self.images.wakes()).then_some(Duration::from_millis(5));
        let frame = self.images.next_frame(Instant::now());
        let release = self.images.next_release();
        let idle_sweep = self.can_idle_sweep().then(|| {
            if self.document.is_hidden() {
                Duration::ZERO
            } else {
                IDLE_SWEEP_DELAY.saturating_sub(self.last_activity.elapsed())
            }
        });
        let active_sweep = self.periodic_sweep_due();
        let hibernate = self.hibernate_due();
        let blocking_release = self
            .blocking_since
            .and_then(|since| BLOCKING_SHEET_TIMEOUT.checked_sub(since.elapsed()));
        let arriving_release = self.document.holds_paint_remaining();
        due.into_iter()
            .chain(loading_poll)
            .chain(decoding)
            .chain(frame)
            .chain(self.media_next_due)
            .chain(release)
            .chain(idle_sweep)
            .chain(active_sweep)
            .chain(hibernate)
            .chain(blocking_release)
            .chain(arriving_release)
            .min()
    }

    fn drain(&mut self, out: &mut Outbox<TabEvent>) {
        self.collect_load_events();
        self.collect_requests();
        for event in self.pending_events.drain(..) {
            out.push(event);
        }
    }

    fn publish(&mut self, applied: u64, _ran: bool) -> Option<PageView> {
        self.flush_viewport();
        self.flush_pointer_move();
        if self.document.is_hidden() {
            self.said_wants_frame = false;
            return None;
        }
        if self.holds_paint_budget() {
            self.sync_images_incremental();
            return None;
        }
        let forced = std::mem::take(&mut self.needs_publish) || !self.has_published_snapshot;
        let ack = std::mem::take(&mut self.ack_pending);
        let t_lay = verve_dom::img_trace::enabled().then(Instant::now);
        self.document.commit_canvases();
        self.document.ensure_layout();
        self.document.route_load_requests(&mut self.runtime);
        let lay_ms = t_lay.map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        self.layout.follow_focus(&mut self.runtime, &self.document);
        self.layout
            .show_selection(&mut self.runtime, &self.document);
        let (list, new_list) = self.layout.list();
        let doc_changed = forced || new_list || self.document.has_pending_update();
        let (update, upd_ms, sync_ms) =
            self.sync_publish_update(doc_changed, new_list.then_some(&*list));
        self.document.wake_frames(&mut self.runtime);
        let changed = update.as_ref().is_some_and(|u| !u.changes.is_empty());
        let (images, new_images) = self.images.table();
        if verve_dom::img_trace::enabled() && (doc_changed || new_images || lay_ms >= 1.0) {
            verve_dom::img_trace::log(
                "PUBLISH",
                format_args!(
                    "lay_ms={lay_ms:.1} upd_ms={upd_ms:.1} img_sync_ms={sync_ms:.1} doc_chg={doc_changed:?} new_list={new_list:?} new_imgs={new_images:?} pend_dec={} dec_n={} rev={}",
                    self.images.pending(),
                    images.len(),
                    list.revision,
                ),
            );
        }
        let (list, moved) = self.images.animate(&list, Instant::now());
        let latest_videos = self.media.snapshot_frames();
        let new_videos = !self.published_videos.same_seqs(&latest_videos);
        if new_videos {
            self.published_videos = Arc::new(latest_videos);
        }
        let open_select = self.document.take_open_select();
        let gliding = self.layout.gliding();
        let wants_frame = self.document.wants_frame() || !gliding.is_empty();
        let flipped = std::mem::replace(&mut self.said_wants_frame, wants_frame) != wants_frame;
        let list_changed = forced || new_list || moved;
        let wanted = forced
            || ack
            || changed
            || list_changed
            || new_images
            || new_videos
            || open_select.is_some()
            || flipped;
        let ime_rect = update
            .is_some()
            .then(|| {
                self.document
                    .focused()
                    .and_then(|field| list.caret_of(field))
                    .or_else(|| self.document.caret_rect())
            })
            .flatten();
        wanted.then(|| PageView {
            applied,
            update,
            wants_frame,
            gliding,
            cursor: None,
            ime_rect,
            drop_effect: self.drop_effect,
            display_list: Some(list),
            images,
            videos: Arc::clone(&self.published_videos),
            open_select,
        })
    }

    fn interrupt_handle(&mut self) -> Option<InterruptHandle> {
        Some(self.runtime.interrupt_handle())
    }

    fn shutdown(&mut self) {
        self.flush_and_trace();
    }
}

/// Builds a strictly sandboxed browser [`Runtime`]: outbound network allowed (to its workers
/// too), zero filesystem access, web-standard ESM resolution, and all Node globals removed from
/// the global object.
fn build_sandbox_runtime(partition: &crate::net::Partition) -> Runtime {
    let mut runtime = Runtime::new();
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
        std::env::var_os("VERVE_CODE_CACHE").map(PathBuf::from),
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

/// Owns one browser tab's navigation history and live [`Isolate<WebPageGuest>`].
pub struct TabSession {
    id: u64,
    generation: u64,
    history: History,
    loading: bool,
    viewport: (f32, f32, f32),
    dark: bool,
    visible: bool,
    measurer: Arc<dyn TextMeasurer>,
    cookies: BrowserCookies,
    remote_fonts: bool,
    wake: Arc<dyn Fn() + Send + Sync>,
    isolate: Option<Isolate<WebPageGuest>>,
    /// The page was let go in the background ([`TabSession::discard`]); showing the tab loads
    /// its current history entry again.
    discarded: bool,
    /// The person typed into this document: what they typed would be lost with it.
    typed: Cell<bool>,
    /// The page says it has work a person would miss (media playing).
    keep_alive: bool,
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

impl TabSession {
    /// Creates a new tab session and immediately begins loading `init.url`.
    pub fn new(init: TabInit) -> Self {
        let initial_url = init.url;
        let mut session = Self {
            id: init.id,
            generation: 0,
            history: History::new(initial_url.clone()),
            loading: false,
            viewport: init.viewport,
            dark: init.dark,
            visible: init.visible,
            measurer: init.measurer,
            cookies: init.cookies,
            remote_fonts: init.remote_fonts,
            wake: init.wake,
            isolate: None,
            discarded: false,
            typed: Cell::new(false),
            keep_alive: false,
        };
        session.spawn_and_load(initial_url);
        session
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn url(&self) -> &str {
        self.history
            .current()
            .map_or(START_URL, |entry| entry.url.as_str())
    }

    pub fn title(&self) -> &str {
        self.history
            .current()
            .map_or("New Tab", |entry| entry.title.as_str())
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn can_back(&self) -> bool {
        self.history.can_back()
    }

    pub fn can_forward(&self) -> bool {
        self.history.can_forward()
    }

    /// Navigates to `url`, pushing onto the history stack (or replacing when `replace` is true).
    pub fn navigate(&mut self, url: String, replace: bool) {
        if replace {
            self.history.replace(url.clone());
        } else {
            self.history.push(url.clone());
        }
        self.spawn_and_load(url);
    }

    /// Navigates one step backward in history if possible.
    pub fn back(&mut self) -> bool {
        let Some(url) = self.history.back() else {
            return false;
        };
        self.spawn_and_load(url);
        true
    }

    /// Navigates one step forward in history if possible.
    pub fn forward(&mut self) -> bool {
        let Some(url) = self.history.forward() else {
            return false;
        };
        self.spawn_and_load(url);
        true
    }

    /// Reloads the current URL in a fresh isolate.
    pub fn reload(&mut self) {
        let url = self.url().to_owned();
        self.spawn_and_load(url);
    }

    /// Stops an in-flight load and interrupts any running script.
    pub fn stop(&mut self) {
        self.loading = false;
        if let Some(isolate) = &self.isolate {
            isolate.interrupt();
            let _ = isolate.send(|guest, _| {
                guest.stopped = true;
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
        let _ = self.send_input(PageInput::Viewport {
            width,
            height,
            scale,
        });
    }

    /// Updates tab visibility (background tabs throttle timers to 1 Hz and reclaim idle memory).
    /// Showing a discarded tab loads its current history entry again, in a new generation.
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible && self.discarded {
            let url = self.url().to_owned();
            self.spawn_and_load(url);
            return;
        }
        let _ = self.send_input(PageInput::Visibility(visible));
    }

    /// Whether [`TabSession::discard`] would let this tab's page go: it is hidden and live, the
    /// person has not typed into it, and it has no media playing.
    pub fn can_discard(&self) -> bool {
        !self.visible
            && !self.discarded
            && self.isolate.is_some()
            && !self.typed.get()
            && !self.keep_alive
    }

    /// Lets a background tab's page go: its isolate, and with it the script state, document,
    /// layout and all the memory they hold, is retired; the tab keeps its history and title.
    /// Showing the tab again loads its current entry afresh. Answers whether it did.
    pub fn discard(&mut self) -> bool {
        if !self.can_discard() {
            return false;
        }
        if let Some(old) = self.isolate.take() {
            old.retire();
        }
        self.discarded = true;
        self.loading = false;
        true
    }

    /// Closes the tab's page now: its isolate is retired, whoever still holds this session.
    pub fn close(&mut self) {
        if let Some(old) = self.isolate.take() {
            old.retire();
        }
        self.loading = false;
    }

    /// Whether the tab's page was discarded and has not been loaded again yet.
    pub fn is_discarded(&self) -> bool {
        self.discarded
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
        let Some(isolate) = &self.isolate else {
            return 0;
        };
        if matches!(input, PageInput::Text(_) | PageInput::Composition(_)) {
            self.typed.set(true);
        }
        isolate.send(move |guest, _| guest.apply_input(input))
    }

    /// Exits DOM fullscreen mode in the active isolate if one is open (e.g. on `Escape`).
    pub fn exit_fullscreen(&self) {
        if let Some(isolate) = &self.isolate {
            let _ = isolate.send(|guest, _| {
                if guest.document.exit_fullscreen(&mut guest.runtime) {
                    guest.needs_publish = true;
                }
            });
        }
    }

    /// Sends an evaluation closure to the active isolate (used in tests and CLI verification).
    pub fn eval_blocking(&self, script: String, timeout: Duration) -> Result<String, String> {
        let isolate = self
            .isolate
            .as_ref()
            .ok_or_else(|| "no active isolate".to_owned())?;
        let (tx, rx) = std::sync::mpsc::channel();
        isolate.send(move |guest, _| {
            let _ = tx.send(guest.eval_string(&script));
        });
        rx.recv_timeout(timeout)
            .map_err(|_| "eval timed out".to_owned())?
    }

    /// Runs `job` on the active isolate's thread and waits for its answer (diagnostics and tests).
    pub fn with_guest_blocking<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut WebPageGuest) -> R + Send + 'static,
        timeout: Duration,
    ) -> Result<R, String> {
        let isolate = self
            .isolate
            .as_ref()
            .ok_or_else(|| "no active isolate".to_owned())?;
        let (tx, rx) = std::sync::mpsc::channel();
        isolate.send(move |guest, _| {
            let _ = tx.send(job(guest));
        });
        rx.recv_timeout(timeout)
            .map_err(|_| "guest job timed out".to_owned())
    }

    /// Flushes persistent caches and prints startup trace summaries when enabled.
    pub fn flush_and_trace_blocking(&self, timeout: Duration) {
        let _ = self.with_guest_blocking(
            |guest| {
                guest.flush_and_trace();
            },
            timeout,
        );
    }

    /// Drains the newest view and any queued page events from the active isolate.
    pub fn poll(&mut self) -> (Option<PageView>, Vec<TabAction>) {
        let Some(isolate) = &self.isolate else {
            return (None, Vec::new());
        };
        let view = isolate.take_view();
        let events = isolate.take_events();
        let dead = matches!(isolate.health(), verve::isolate::Health::Dead(_));
        let mut actions = Vec::new();
        let mut meta_dirty = false;
        if dead && self.loading {
            self.loading = false;
            meta_dirty = true;
        }
        let mut pending_nav: Option<(String, bool)> = None;
        let mut pending_reload = false;
        for event in events {
            match event {
                TabEvent::LoadStarted => {
                    self.loading = true;
                    meta_dirty = true;
                }
                TabEvent::Committed { url } => {
                    self.history.update_url(url);
                    meta_dirty = true;
                }
                TabEvent::InPageUrl { url } => {
                    self.history.update_url(url);
                    meta_dirty = true;
                }
                TabEvent::LoadFinished => {
                    self.loading = false;
                    meta_dirty = true;
                }
                TabEvent::LoadFailed { url, .. } => {
                    self.history.update_url(url);
                    self.loading = false;
                    meta_dirty = true;
                }
                TabEvent::TitleChanged(title) => {
                    self.history.update_title(title);
                    meta_dirty = true;
                }
                TabEvent::NavigateRequest { url, replace } => {
                    if is_allowed_navigation(&url) {
                        pending_nav = Some((url, replace));
                    }
                }
                TabEvent::ReloadRequest => pending_reload = true,
                TabEvent::OpenTab { url } => {
                    if is_allowed_navigation(&url) {
                        actions.push(TabAction::OpenTab(url));
                    }
                }
                TabEvent::WriteClipboard { text } => {
                    actions.push(TabAction::WriteClipboard(text));
                }
                TabEvent::ZoomDelta { .. } => {}
                TabEvent::KeepAlive(on) => self.keep_alive = on,
                TabEvent::FullscreenChanged(on) => {
                    actions.push(TabAction::FullscreenChanged(on));
                }
            }
        }
        if let Some((url, replace)) = pending_nav {
            self.navigate(url, replace);
            actions.push(TabAction::DocumentChanged(self.generation));
            meta_dirty = true;
        } else if pending_reload {
            self.reload();
            actions.push(TabAction::DocumentChanged(self.generation));
            meta_dirty = true;
        }
        if meta_dirty {
            actions.push(TabAction::MetaChanged);
        }
        (view, actions)
    }

    fn spawn_and_load(&mut self, url: String) {
        if let Some(old) = self.isolate.take() {
            old.retire();
        }
        self.discarded = false;
        self.typed.set(false);
        self.keep_alive = false;
        self.generation += 1;
        self.loading =
            !url.eq_ignore_ascii_case(START_URL) && !url.eq_ignore_ascii_case("about:blank");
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
        };
        let wake = Arc::clone(&self.wake);
        let options = IsolateOptions {
            name: format!("browser-tab-{}-g{}", self.id, self.generation),
            stack_size: TAB_STACK_SIZE,
            idle: Duration::from_millis(250),
        };
        if let Ok(isolate) =
            Isolate::spawn(options, move || WebPageGuest::new(config), move || wake())
        {
            let poker = isolate.poker();
            let _ = isolate.send(move |guest, _| {
                guest.attach_waker(poker);
                guest.load_url(&url);
            });
            self.isolate = Some(isolate);
        }
    }
}

impl Drop for TabSession {
    fn drop(&mut self) {
        if let Some(old) = self.isolate.take() {
            old.retire();
        }
    }
}

#[cfg(test)]
mod tests;
