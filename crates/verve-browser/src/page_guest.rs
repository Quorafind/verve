//! Sandboxed web page isolate (`WebPageGuest`) and per-tab navigation controller (`TabSession`).
//!
//! Each tab runs inside its own [`verve::isolate::Isolate`] with zero Node globals, zero
//! filesystem access, zero Electron APIs, and Verve's native HTTP/HTTPS/TLS loader. Navigating to
//! a new document retires the previous isolate and spawns a fresh one so memory from the previous
//! page is reclaimed immediately.

use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::boa_engine::JsString;
use verve::isolate::{Guest, InterruptHandle, Isolate, Options as IsolateOptions, Outbox};
use verve::{FsAccess, NetworkRule, Permissions, Runtime};
use verve_dom::{AutoplayPolicy, Document, FrameClock, LoadEvent, Options as DomOptions, Request};
use verve_layout::TextMeasurer;
use verve_page::{
    DragInput, MediaBackend, MediaFetchBroker, PageImages, PageInput, PageLayout, PageView,
    VideoFrameTable, default_media_backend, dispatch_person_input, live_node, pump_media,
    split_scrolls,
};

use crate::cookies::BrowserCookies;
use crate::history::{History, fallback_title};
use crate::url_bar::{START_URL, error_page_html, is_allowed_navigation, start_page_html};

/// Standard desktop browser User-Agent sent to web servers.
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Verve/0.1.0";

/// Hidden tabs throttle script timers (`setTimeout`/`setInterval`) to 1 Hz.
const HIDDEN_BEAT: Duration = Duration::from_secs(1);

/// Quiet tabs run a one-shot GC + detached-DOM sweep + allocator purge after this delay.
const IDLE_SWEEP_DELAY: Duration = Duration::from_secs(2);

/// Hidden background tabs hibernate (release layout tree, decoded images, and transient caches)
/// once idle in the background for this duration.
const HIBERNATE_DELAY: Duration = Duration::from_secs(6);

/// Per-tab Boa GC minimum allocation threshold (8 MiB instead of the 24 MiB desktop-app default).
const TAB_GC_THRESHOLD: usize = 8 * 1024 * 1024;

/// Per-tab isolate thread stack size (8 MiB; native recursion limit is 4 MiB, well above 1 MiB).
const TAB_STACK_SIZE: usize = 8 * 1024 * 1024;

/// Configuration passed when spawning a fresh [`WebPageGuest`].
#[derive(Clone)]
pub struct PageConfig {
    pub viewport: (f32, f32),
    pub scale: f32,
    pub dark: bool,
    pub visible: bool,
    pub measurer: Arc<dyn TextMeasurer>,
    pub cookies: BrowserCookies,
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
    said_wants_frame: bool,
    timers_ran: Instant,
    last_activity: Instant,
    idle_swept: bool,
    hidden_since: Option<Instant>,
    hibernated: bool,
    /// The layout's use count when this guest last looked, and when it last saw it move.
    layout_uses: u64,
    layout_used_at: Instant,
    said_keep_alive: bool,
    needs_publish: bool,
    pending_events: Vec<TabEvent>,
    stopped: bool,
}

impl WebPageGuest {
    /// Constructs a clean, zero-trust web page guest with Node globals stripped and native media enabled.
    pub fn new(config: PageConfig) -> Self {
        Self::new_with_media(config, default_media_backend())
    }

    /// Constructs a web page guest wired to a specific [`MediaBackend`] (e.g. OS decoder or mock).
    pub fn new_with_media(config: PageConfig, mut media: Box<dyn MediaBackend>) -> Self {
        let mut runtime = build_sandbox_runtime();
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
        let layout = PageLayout::install_with_fonts(&document, config.measurer.for_page(), false);
        let mut images = PageImages::new();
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
            said_wants_frame: false,
            timers_ran: Instant::now(),
            last_activity: Instant::now(),
            idle_swept: false,
            hidden_since: (!config.visible).then(Instant::now),
            hibernated: false,
            layout_uses: 0,
            layout_used_at: Instant::now(),
            said_keep_alive: false,
            needs_publish: config.visible,
            pending_events: Vec::new(),
            stopped: false,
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
        self.document.navigate_initial(&mut self.runtime, url);
        self.collect_load_events();
    }

    /// Evaluates a snippet inside the page (primarily for headless tests and diagnostics).
    pub fn eval_string(&mut self, script: &str) -> Result<String, String> {
        self.note_activity();
        let value = self.runtime.eval(script).map_err(|err| err.to_string())?;
        let text = verve::native::text_of(&value, self.runtime.context())
            .map_err(|err| err.to_string())?;
        Ok(text)
    }

    /// What this page holds, for memory diagnostics: this isolate thread's collector, the layout
    /// engine, decoded pictures and the code cache. Runs on the isolate thread.
    pub fn memory_fields(&self) -> Vec<(&'static str, u64)> {
        let gc = verve::boa_gc::stats();
        let mut out = vec![
            ("gc_bytes", gc.bytes_allocated as u64),
            ("gc_threshold", gc.threshold as u64),
            ("gc_collections", gc.collections as u64),
            ("gc_nodes", gc.nodes as u64),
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

    /// Applies one shell input message to this page.
    pub fn apply_input(&mut self, input: PageInput) {
        if !matches!(input, PageInput::Visibility(false)) {
            self.note_activity();
        }
        match input {
            PageInput::Viewport { width, height, .. } => {
                self.document.set_viewport(&mut self.runtime, width, height);
            }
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

    fn maybe_idle_sweep(&mut self) {
        if self.hibernate_due().is_some_and(|due| due.is_zero()) {
            self.layout.hibernate(&self.document);
            if !self.hibernated {
                self.images.purge_hidden();
                self.document.release_transient_caches(&mut self.runtime);
                self.hibernated = true;
            }
            verve_page::allocator::purge();
            self.idle_swept = true;
            return;
        }
        if !self.can_idle_sweep() {
            return;
        }
        if !self.document.is_hidden() && self.last_activity.elapsed() < IDLE_SWEEP_DELAY {
            return;
        }
        self.document.sweep(&mut self.runtime);
        verve_page::allocator::purge();
        self.idle_swept = true;
    }

    fn collect_load_events(&mut self) {
        let mut failed: Option<(String, i32, String)> = None;
        for event in self.document.take_load_events() {
            match event {
                LoadEvent::Started => self.pending_events.push(TabEvent::LoadStarted),
                LoadEvent::Committed(url) => {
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
                LoadEvent::DomContentLoaded | LoadEvent::Icons(_) | LoadEvent::FirstPaintable => {}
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
            self.media_next_due = self.media.tick(Instant::now());
        }
        let keep_alive = self.media_next_due.is_some();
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
                _ => {}
            }
        }
        self.layout
            .reveal(&mut self.runtime, &self.document, scrolls);
    }
}

impl Guest for WebPageGuest {
    type View = PageView;
    type Event = TabEvent;

    fn tick(&mut self) {
        if self.document.is_hidden() && self.timers_ran.elapsed() < HIDDEN_BEAT {
            self.runtime.run_due_free();
            self.runtime.run_workers();
            self.runtime.run_microtasks();
        } else {
            self.runtime.run_due();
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
        let loading_poll = (self.document.pending_loads() > 0).then_some(Duration::from_millis(5));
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
        let hibernate = self.hibernate_due();
        due.into_iter()
            .chain(loading_poll)
            .chain(decoding)
            .chain(frame)
            .chain(self.media_next_due)
            .chain(release)
            .chain(idle_sweep)
            .chain(hibernate)
            .min()
    }

    fn drain(&mut self, out: &mut Outbox<TabEvent>) {
        self.serve_media();
        self.collect_load_events();
        self.collect_requests();
        for event in self.pending_events.drain(..) {
            out.push(event);
        }
    }

    fn publish(&mut self, applied: u64, ran: bool) -> Option<PageView> {
        if self.document.is_hidden() {
            self.said_wants_frame = false;
            return None;
        }
        let forced = std::mem::take(&mut self.needs_publish);
        self.document.commit_canvases();
        self.document.ensure_layout();
        self.layout.follow_focus(&mut self.runtime, &self.document);
        self.layout
            .show_selection(&mut self.runtime, &self.document);
        let update = self.document.update();
        self.document.wake_frames(&mut self.runtime);
        let changed = !update.changes.is_empty();
        let (list, new_list) = self.layout.list();
        self.images.sync(
            &update.snapshot.images,
            &update.snapshot.canvases,
            (new_list.then_some(&*list), update.snapshot.viewport),
        );
        let (images, new_images) = self.images.table();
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
        let wanted = forced
            || ran
            || changed
            || new_list
            || new_images
            || new_videos
            || moved
            || open_select.is_some()
            || wants_frame
            || flipped;
        wanted.then(|| PageView {
            applied,
            update: Some(update),
            wants_frame,
            gliding,
            cursor: None,
            ime_rect: self
                .document
                .focused()
                .and_then(|field| list.caret_of(field))
                .or_else(|| self.document.caret_rect()),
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
        self.runtime.flush_code_cache();
    }
}

/// Builds a strictly sandboxed browser [`Runtime`]: outbound network allowed, zero filesystem
/// access, web-standard ESM resolution, and all Node globals removed from the global object.
fn build_sandbox_runtime() -> Runtime {
    let mut runtime = Runtime::new();
    verve::boa_gc::set_threshold(TAB_GC_THRESHOLD);
    runtime.set_permissions(Permissions {
        outbound: vec![NetworkRule {
            host: None,
            port: None,
        }],
        fs_read: FsAccess::Only(Vec::new()),
        fs_write: FsAccess::Only(Vec::new()),
        ..Permissions::default()
    });
    runtime.set_web_modules(true);
    let context = runtime.context();
    let global = context.global_object();
    for name in verve::NODE_GLOBALS {
        let _ = global.delete_property_or_throw(JsString::from(name), context);
    }
    runtime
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

    /// Drains the newest view and any queued page events from the active isolate.
    pub fn poll(&mut self) -> (Option<PageView>, Vec<TabAction>) {
        let Some(isolate) = &self.isolate else {
            return (None, Vec::new());
        };
        let view = isolate.take_view();
        let events = isolate.take_events();
        let mut actions = Vec::new();
        let mut meta_dirty = false;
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
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    use verve_layout::HeadlessMeasurer;

    use super::*;

    fn start_test_server() -> (String, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local addr");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let body = match path {
                            "/page2" => {
                                "<!DOCTYPE html><html><head><title>Page Two</title></head><body><h1>Second</h1></body></html>"
                            }
                            _ => {
                                "<!DOCTYPE html><html><head><title>Page One</title></head><body><a id='go' href='/page2'>Next</a><script>window.__ok = (typeof process === 'undefined' && typeof require === 'undefined' && typeof Buffer === 'undefined'); document.title = window.__ok ? 'Sandbox OK' : 'Sandbox FAIL';</script></body></html>"
                            }
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), stop)
    }

    fn wait_until_loaded(tab: &mut TabSession, timeout: Duration) -> Vec<TabAction> {
        let start = Instant::now();
        let mut all_actions = Vec::new();
        while start.elapsed() < timeout {
            let (_view, actions) = tab.poll();
            all_actions.extend(actions);
            if !tab.is_loading() && tab.title() != "127.0.0.1" && !tab.title().is_empty() {
                return all_actions;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        all_actions
    }

    #[test]
    fn loads_http_enforces_zero_trust_sandbox_and_navigates_history() {
        let (base, stop) = start_test_server();
        let mut tab = TabSession::new(TabInit {
            id: 1,
            url: format!("{base}/"),
            viewport: (1024., 720., 1.),
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: BrowserCookies::new(),
            wake: Arc::new(|| {}),
        });

        wait_until_loaded(&mut tab, Duration::from_secs(5));
        assert_eq!(tab.title(), "Sandbox OK");
        assert!(!tab.can_back());
        assert!(!tab.can_forward());

        // Navigate to page 2 and verify back/forward history.
        tab.navigate(format!("{base}/page2"), false);
        wait_until_loaded(&mut tab, Duration::from_secs(5));
        assert_eq!(tab.title(), "Page Two");
        assert!(tab.can_back());
        assert!(!tab.can_forward());

        assert!(tab.back());
        wait_until_loaded(&mut tab, Duration::from_secs(5));
        assert_eq!(tab.title(), "Sandbox OK");
        assert!(tab.can_forward());

        assert!(tab.forward());
        wait_until_loaded(&mut tab, Duration::from_secs(5));
        assert_eq!(tab.title(), "Page Two");

        // Trigger window.open from page script and confirm TabAction::OpenTab arrives.
        let _ = tab.eval_blocking(
            "window.open('https://example.com', '_blank'); 'ok'".into(),
            Duration::from_secs(2),
        );
        let mut opened = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && opened.is_none() {
            let (_, actions) = tab.poll();
            for action in actions {
                if let TabAction::OpenTab(url) = action {
                    opened = Some(url);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(opened.as_deref(), Some("https://example.com/"));

        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn background_hibernation_releases_layout_and_preserves_js_state() {
        let mut guest = WebPageGuest::new(PageConfig {
            viewport: (800., 600.),
            scale: 1.,
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: BrowserCookies::new(),
        });
        guest.load_url(START_URL);
        guest.tick();
        assert!(
            guest.publish(1, true).is_some(),
            "foreground tab publishes a painted view"
        );
        assert_eq!(
            guest
                .eval_string("window.__kept = 'alive'; window.__kept")
                .expect("js runs"),
            "alive"
        );

        // Background the tab: no frames are published while hidden.
        guest.apply_input(PageInput::Visibility(false));
        assert!(guest.publish(2, true).is_none());

        // Fast-forward past the hibernation threshold and tick.
        guest.hidden_since = Some(Instant::now() - HIBERNATE_DELAY - Duration::from_secs(1));
        guest.tick();
        assert!(guest.hibernated, "background tab should hibernate when due");

        // JS heap state stays intact across hibernation.
        assert_eq!(
            guest.eval_string("window.__kept").expect("js state intact"),
            "alive"
        );

        // Returning to foreground clears hibernation and republishes a fresh view.
        guest.apply_input(PageInput::Visibility(true));
        assert!(!guest.hibernated);
        let restored = guest.publish(3, false);
        assert!(
            restored
                .as_ref()
                .and_then(|v| v.display_list.as_ref())
                .is_some_and(|list| !list.items.is_empty()),
            "foreground tab rebuilds its display list after hibernation"
        );
    }

    fn test_config(viewport: (f32, f32)) -> PageConfig {
        PageConfig {
            viewport,
            scale: 1.,
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: BrowserCookies::new(),
        }
    }

    #[test]
    fn unsupported_media_backend_settles_video_errors_instead_of_hanging() {
        let mut guest = WebPageGuest::new_with_media(
            test_config((800., 600.)),
            Box::new(verve_page::UnsupportedMedia::new()),
        );
        guest.load_url(START_URL);
        guest
            .eval_string(
                r#"
                window.__res = 'pending';
                window.__v = document.createElement('video');
                __v.src = 'https://example.com/movie.mp4';
                document.body.append(__v);
                __v.play().then(() => window.__res = 'ok', e => window.__res = e.name);
                'started'
                "#,
            )
            .expect("evals");
        guest.tick();
        let status = guest
            .eval_string(
                "[window.__res, __v.networkState, __v.error ? __v.error.code : 0].join('|')",
            )
            .expect("reads status");
        assert_eq!(status, "NotSupportedError|3|4");
    }

    #[test]
    fn mock_media_backend_drives_autoplay_and_source_fallback_in_browser_guest() {
        let mock = verve_page::MockMediaBackend::new().with_source(
            "https://media.test/clip.mp4",
            verve_page::MockSource::Ready {
                duration: 5.0,
                width: 64,
                height: 36,
                seekable: true,
                bgra: [0, 0, 255, 255],
            },
        );
        let mut guest = WebPageGuest::new_with_media(test_config((800., 600.)), Box::new(mock));
        guest.load_url(START_URL);
        guest
            .eval_string(
                r#"
                window.__v = document.createElement('video');
                __v.muted = true;
                __v.autoplay = true;
                const s = document.createElement('source');
                s.src = 'https://media.test/clip.mp4';
                s.type = 'video/mp4';
                __v.append(s);
                document.body.append(__v);
                'ok'
                "#,
            )
            .expect("evals");
        guest.tick();
        let status = guest
            .eval_string("[__v.paused, __v.readyState, __v.videoWidth, __v.videoHeight].join('|')")
            .expect("reads status");
        assert_eq!(status, "false|3|64|36");
    }

    #[test]
    fn mock_video_frames_update_independently_of_display_list_revision() {
        let mock = verve_page::MockMediaBackend::new().with_source(
            "https://media.test/clip.mp4",
            verve_page::MockSource::Ready {
                duration: 5.0,
                width: 40,
                height: 20,
                seekable: true,
                bgra: [255, 0, 0, 255],
            },
        );
        let mut guest = WebPageGuest::new_with_media(test_config((200., 100.)), Box::new(mock));
        guest.document.load_html(
            &mut guest.runtime,
            "https://media.test/",
            r#"<!doctype html><style>html,body{margin:0}video{display:block}</style><video id="v" width="80" height="40" src="https://media.test/clip.mp4"></video>"#,
        );
        guest.tick();
        let view1 = guest.publish(1, true).expect("initial view");
        let list1 = view1.display_list.as_ref().expect("display list");
        let (&node, frame1) = view1.videos.iter().next().expect("initial video frame");
        assert_eq!(frame1.seq, 1);
        let shot1 = verve_webview::screenshot::render_with_videos(
            list1,
            &view1.images,
            &view1.videos,
            (100, 60),
            Some([1.; 4]),
            &|_| None,
        )
        .expect("shot1");
        let p1 = shot1.pixel(10, 10).expect("pixel");
        assert_eq!(
            [p1.red(), p1.green(), p1.blue(), p1.alpha()],
            [0, 0, 255, 255]
        );

        // Seeking produces a newer video frame without bumping DisplayList::revision.
        guest
            .eval_string("document.getElementById('v').currentTime = 2.0; 'ok'")
            .expect("seek");
        guest.tick();
        let view2 = guest.publish(2, false).expect("updated video view");
        let list2 = view2.display_list.as_ref().expect("display list");
        let frame2 = view2.videos.get(node).expect("updated frame");
        assert!(frame2.seq > frame1.seq);
        assert_eq!(
            list2.revision, list1.revision,
            "video frame change must not rebuild DisplayList"
        );
        assert_ne!(frame2.pixels.as_ref(), frame1.pixels.as_ref());
    }

    #[cfg(windows)]
    #[test]
    fn native_media_backend_decodes_data_wav_in_browser_guest() {
        let mut guest = WebPageGuest::new(PageConfig {
            viewport: (400., 200.),
            scale: 1.,
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: BrowserCookies::new(),
        });
        let can_mp4 = guest
            .eval_string("document.createElement('video').canPlayType('video/mp4')")
            .expect("canPlayType");
        if can_mp4.is_empty() {
            return;
        }
        // Build a valid 200ms 16kHz 16-bit mono PCM WAV in JS and load it via data: URL.
        guest.document.load_html(
            &mut guest.runtime,
            "https://media.test/",
            r#"<!doctype html><audio id="a" muted></audio>"#,
        );
        guest
            .eval_string(
                r#"
                const sr = 16000, n = 3200, dataBytes = n * 2;
                const buf = new ArrayBuffer(44 + dataBytes);
                const v = new DataView(buf);
                const w = (o, s) => { for (let i = 0; i < s.length; i++) v.setUint8(o + i, s.charCodeAt(i)); };
                w(0, 'RIFF'); v.setUint32(4, 36 + dataBytes, true); w(8, 'WAVE');
                w(12, 'fmt '); v.setUint32(16, 16, true); v.setUint16(20, 1, true);
                v.setUint16(22, 1, true); v.setUint32(24, sr, true);
                v.setUint32(28, sr * 2, true); v.setUint16(32, 2, true); v.setUint16(34, 16, true);
                w(36, 'data'); v.setUint32(40, dataBytes, true);
                let bin = '';
                const bytes = new Uint8Array(buf);
                for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
                const a = document.getElementById('a');
                a.src = 'data:audio/wav;base64,' + btoa(bin);
                'ok'
                "#,
            )
            .expect("creates wav");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready = false;
        while Instant::now() < deadline {
            guest.tick();
            if guest
                .eval_string("document.getElementById('a').readyState >= 2")
                .as_deref()
                == Ok("true")
            {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            ready,
            "native Windows MF backend should decode data:audio/wav"
        );
        let dur: f64 = guest
            .eval_string("document.getElementById('a').duration")
            .expect("duration")
            .parse()
            .expect("f64");
        assert!(dur > 0.1 && dur < 0.5, "duration={dur}");
    }

    fn click_node(g: &mut WebPageGuest, node: verve_dom::NodeId, x: f32, y: f32) {
        let p = verve_dom::Pointer {
            x,
            y,
            button: 0,
            buttons: 1,
            ..Default::default()
        };
        g.apply_input(PageInput::Pointer {
            kind: verve_page::PointerKind::Down,
            pointer: p,
            target: Some(node),
        });
        g.apply_input(PageInput::Pointer {
            kind: verve_page::PointerKind::Up,
            pointer: verve_dom::Pointer { buttons: 0, ..p },
            target: Some(node),
        });
        g.tick();
    }

    fn press_key_once(g: &mut WebPageGuest, key: &str) {
        g.apply_input(PageInput::Key {
            down: true,
            key: verve_dom::Key {
                key: key.into(),
                code: key.into(),
                ..Default::default()
            },
        });
        g.tick();
    }

    fn drag_node(g: &mut WebPageGuest, node: verve_dom::NodeId, from: (f32, f32), to_x: f32) {
        let p = verve_dom::Pointer {
            x: from.0,
            y: from.1,
            button: 0,
            buttons: 1,
            ..Default::default()
        };
        g.apply_input(PageInput::Pointer {
            kind: verve_page::PointerKind::Down,
            pointer: p,
            target: Some(node),
        });
        g.apply_input(PageInput::Pointer {
            kind: verve_page::PointerKind::Move,
            pointer: verve_dom::Pointer { x: to_x, ..p },
            target: Some(node),
        });
        g.apply_input(PageInput::Pointer {
            kind: verve_page::PointerKind::Up,
            pointer: verve_dom::Pointer {
                x: to_x,
                buttons: 0,
                ..p
            },
            target: Some(node),
        });
        g.tick();
    }

    #[test]
    fn built_in_media_controls_play_seek_drag_mute_and_keyboard_work_end_to_end() {
        let mock = verve_page::MockMediaBackend::new().with_source(
            "https://media.test/movie.mp4",
            verve_page::MockSource::Ready {
                duration: 10.0,
                width: 300,
                height: 150,
                seekable: true,
                bgra: [255, 0, 0, 255],
            },
        );
        let mut guest = WebPageGuest::new_with_media(test_config((400., 300.)), Box::new(mock));
        guest.document.load_html(
            &mut guest.runtime,
            "https://media.test/",
            r#"<!doctype html><style>html,body{margin:0}video{display:block}</style><video id="v" controls width="300" height="150" src="https://media.test/movie.mp4"></video><script>window.v = document.getElementById('v');</script>"#,
        );
        guest.tick();
        let view = guest.publish(1, true).expect("initial view");
        let list = view.display_list.as_ref().expect("list");
        let (&node, _) = view.videos.iter().next().expect("video frame");
        let bar =
            verve_dom::MediaBarLayout::compute(verve_dom::Rect::new(0., 0., 300., 150.), true);

        click_node(&mut guest, node, bar.play_btn.x + 6., bar.play_btn.y + 6.);
        assert_eq!(guest.eval_string("v.paused").as_deref(), Ok("false"));

        let mid_x = bar.seek_track.x + bar.seek_track.width * 0.5;
        let mid_y = bar.seek_track.y + bar.seek_track.height * 0.5;
        drag_node(&mut guest, node, (bar.seek_track.x + 12., mid_y), mid_x);
        let t: f64 = guest
            .eval_string("v.currentTime")
            .expect("t")
            .parse()
            .expect("f64");
        assert!((4.0..=6.0).contains(&t), "seeked time={t}");

        click_node(&mut guest, node, bar.mute_btn.x + 6., bar.mute_btn.y + 6.);
        assert_eq!(guest.eval_string("v.muted").as_deref(), Ok("true"));
        press_key_once(&mut guest, " ");
        assert_eq!(guest.eval_string("v.paused").as_deref(), Ok("true"));
        press_key_once(&mut guest, "m");
        assert_eq!(guest.eval_string("v.muted").as_deref(), Ok("false"));

        let shot = verve_webview::screenshot::render_with_videos(
            list,
            &view.images,
            &view.videos,
            (300, 150),
            Some([1.; 4]),
            &|_| None,
        )
        .expect("screenshot");
        let top = shot.pixel(150, 20).expect("top");
        assert_eq!([top.red(), top.green(), top.blue()], [0, 0, 255]);
        let bottom = shot.pixel(150, 145).expect("bottom bar");
        assert!(
            bottom.blue() < 80,
            "control bar should darken bottom: {bottom:?}"
        );
    }

    fn headless_guest(visible: bool) -> WebPageGuest {
        WebPageGuest::new(PageConfig {
            visible,
            ..test_config((800., 600.))
        })
    }

    fn eval(guest: &mut WebPageGuest, script: &str) -> String {
        guest.eval_string(script).expect("script runs")
    }

    #[test]
    fn hidden_pages_hold_resize_observations_until_shown() {
        let mut guest = headless_guest(true);
        guest.document.load_html(
            &mut guest.runtime,
            "https://page.test/",
            "<!doctype html><div id=box style='width:100px;height:20px'></div><script>             window.__calls = 0;             new ResizeObserver(() => { window.__calls++; })               .observe(document.getElementById('box'));</script>",
        );
        guest.tick();
        assert!(guest.publish(1, true).is_some());
        guest.tick();
        assert_eq!(
            eval(&mut guest, "String(__calls)"),
            "1",
            "first observation"
        );

        guest.apply_input(PageInput::Visibility(false));
        eval(
            &mut guest,
            "document.getElementById('box').style.width = '200px'; 'ok'",
        );
        let uses = guest.layout.uses();
        for _ in 0..3 {
            guest.tick();
        }
        assert_eq!(
            eval(&mut guest, "String(__calls)"),
            "1",
            "held while hidden"
        );
        assert_eq!(
            guest.layout.uses(),
            uses,
            "a hidden tab is not laid out every beat"
        );

        guest.apply_input(PageInput::Visibility(true));
        assert!(guest.publish(2, true).is_some());
        guest.tick();
        assert_eq!(
            eval(&mut guest, "String(__calls)"),
            "2",
            "delivered once shown"
        );
    }

    #[test]
    fn a_layout_a_hidden_script_brings_back_is_released_again_once_quiet() {
        let mut guest = headless_guest(true);
        guest.document.load_html(
            &mut guest.runtime,
            "https://page.test/",
            "<!doctype html><div id=box style='width:100px;height:20px'></div>",
        );
        guest.tick();
        assert!(guest.publish(1, true).is_some());
        guest.apply_input(PageInput::Visibility(false));
        guest.hidden_since = Some(Instant::now() - HIBERNATE_DELAY - Duration::from_secs(1));
        guest.tick();
        assert!(guest.hibernated);
        assert!(!guest.layout.holds_layout());
        assert_eq!(guest.hibernate_due(), None, "nothing left to release");

        // A background script reads geometry: the page is laid out again to answer it.
        let width = "String(document.getElementById('box').offsetWidth)";
        assert_eq!(eval(&mut guest, width), "100");
        assert!(guest.layout.holds_layout());
        guest.tick();
        assert!(guest.layout.holds_layout(), "kept while it is being used");
        assert!(guest.hibernate_due().is_some_and(|due| !due.is_zero()));

        // Unused for the hibernation delay: let go again; geometry still answers after.
        guest.layout_used_at = Instant::now() - HIBERNATE_DELAY - Duration::from_secs(1);
        guest.tick();
        assert!(!guest.layout.holds_layout());
        assert_eq!(eval(&mut guest, width), "100");
    }

    #[test]
    fn a_discarded_tab_loads_again_when_shown_and_typed_tabs_are_kept() {
        let mut tab = TabSession::new(TabInit {
            id: 7,
            url: START_URL.to_owned(),
            viewport: (800., 600., 1.),
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: BrowserCookies::new(),
            wake: Arc::new(|| {}),
        });
        let wait = Duration::from_secs(10);
        let mark = "window.__mark = 'kept'; window.__mark";
        assert_eq!(tab.eval_blocking(mark.into(), wait).as_deref(), Ok("kept"));
        assert!(!tab.can_discard(), "a shown tab stays");

        tab.set_visible(false);
        assert!(tab.can_discard());
        let generation = tab.generation();
        assert!(tab.discard());
        assert!(tab.is_discarded());
        assert!(!tab.discard(), "already discarded");
        assert!(tab.eval_blocking("1".into(), wait).is_err(), "no page left");
        assert_eq!(tab.url(), START_URL);

        tab.set_visible(true);
        assert!(!tab.is_discarded());
        assert_eq!(tab.generation(), generation + 1, "a new document");
        assert_eq!(tab.url(), START_URL);
        let fresh = tab.eval_blocking("String(window.__mark)".into(), wait);
        assert_eq!(fresh.as_deref(), Ok("undefined"), "loaded afresh");

        // What the person typed would be lost with the page: such a tab is kept.
        tab.send_input(PageInput::Text("x".into()));
        tab.set_visible(false);
        assert!(!tab.can_discard());
        assert!(!tab.discard());
    }
}
