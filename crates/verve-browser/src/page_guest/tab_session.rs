//! Per-tab navigation session (`TabSession`) and isolate lifecycle controller.

use std::cell::Cell;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use verve::isolate::{Isolate, Options as IsolateOptions};
use verve_layout::TextMeasurer;
use verve_page::{LiveVideoFrames, PageInput, PageView, VideoFrameTable};

use super::{PageConfig, TabAction, TabEvent, WebPageGuest};
use crate::cookies::BrowserCookies;
use crate::history::{History, fallback_title};
use crate::url_bar::{START_URL, is_allowed_navigation};

/// Per-tab isolate thread stack size (8 MiB; native recursion limit is 4 MiB, well above 1 MiB).
const TAB_STACK_SIZE: usize = 8 * 1024 * 1024;

#[derive(Default)]
struct BackgroundFreeze {
    epoch: u64,
    frozen: bool,
    early_requested: bool,
    manual: ManualFreeze,
}

impl BackgroundFreeze {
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
        Self::new_with_activation(init, false)
    }

    /// Creates a new tab session, optionally granting sticky media autoplay activation when
    /// opened directly by a user gesture (address bar, startup URL, or clicked link).
    pub fn new_with_activation(init: TabInit, user_activated: bool) -> Self {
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
            live_videos: Arc::new(Mutex::new(None)),
            last_live_video_rev: 0,
            discarded: false,
            freeze: BackgroundFreeze::default(),
            typed: Cell::new(false),
            keep_alive: false,
        };
        session.spawn_and_load(initial_url, user_activated);
        session
    }

    /// Creates a lazy background tab session that stays discarded (zero isolate/JS memory) until
    /// first shown via [`Self::set_visible(true)`], preserving its URL and fallback title.
    pub fn new_discarded(init: TabInit) -> Self {
        let initial_url = init.url;
        let mut history = History::new(initial_url.clone());
        history.update_title(fallback_title(&initial_url));
        Self {
            id: init.id,
            generation: 0,
            history,
            loading: false,
            viewport: init.viewport,
            dark: init.dark,
            visible: false,
            measurer: init.measurer,
            cookies: init.cookies,
            remote_fonts: init.remote_fonts,
            wake: init.wake,
            isolate: None,
            live_videos: Arc::new(Mutex::new(None)),
            last_live_video_rev: 0,
            discarded: true,
            freeze: BackgroundFreeze::default(),
            typed: Cell::new(false),
            keep_alive: false,
        }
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
        self.navigate_with_activation(url, replace, false);
    }

    /// Navigates to `url`, optionally inheriting sticky media autoplay activation for
    /// user-initiated navigations (address bar submission or clicked links).
    pub fn navigate_with_activation(&mut self, url: String, replace: bool, user_activated: bool) {
        if replace {
            self.history.replace(url.clone());
        } else {
            self.history.push(url.clone());
        }
        self.spawn_and_load(url, user_activated);
    }

    /// Navigates one step backward in history if possible.
    pub fn back(&mut self) -> bool {
        let Some(url) = self.history.back() else {
            return false;
        };
        self.spawn_and_load(url, true);
        true
    }

    /// Navigates one step forward in history if possible.
    pub fn forward(&mut self) -> bool {
        let Some(url) = self.history.forward() else {
            return false;
        };
        self.spawn_and_load(url, true);
        true
    }

    /// Reloads the current URL in a fresh isolate (user-initiated browser reload).
    pub fn reload(&mut self) {
        self.reload_with_activation(true);
    }

    fn reload_with_activation(&mut self, user_activated: bool) {
        let url = self.url().to_owned();
        self.spawn_and_load(url, user_activated);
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

    /// Hot-attaches diagnostics and `console.*` forwarding to an already-running tab isolate when
    /// the user opens the embedded `Ctrl+Shift+I` DevTools console mid-session.
    pub fn ensure_diag_attached(&self) {
        if !crate::diag::enabled() {
            return;
        }
        let tab_id = self.id;
        if let Some(isolate) = &self.isolate {
            let _ = isolate.send(move |guest, _| {
                guest.attach_diag(tab_id);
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

    /// Shows or hides the tab. A frozen page is resumed in place; a discarded one loads again.
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        self.freeze.reset();
        if visible && self.discarded {
            let url = self.url().to_owned();
            self.spawn_and_load(url, true);
            return;
        }
        if let Some(isolate) = &self.isolate {
            let epoch = self.freeze.epoch;
            isolate.send(move |guest, _| guest.set_tab_visibility(visible, epoch));
        }
    }

    /// Whether the renderer confirmed a freeze for the current hidden visit.
    pub fn is_frozen(&self) -> bool {
        self.freeze.frozen
    }

    pub fn can_toggle_background_freeze(&self) -> bool {
        !self.visible
            && self.isolate.is_some()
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
        let Some(isolate) = self
            .isolate
            .as_ref()
            .filter(|_| self.can_toggle_background_freeze())
        else {
            return false;
        };
        self.freeze.manual = ManualFreeze::Pending {
            was_held: matches!(self.freeze.manual, ManualFreeze::Held),
        };
        isolate.send(move |guest, _| guest.set_manual_freeze(frozen));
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
        let Some(isolate) = self.isolate.as_ref().filter(|_| {
            self.can_schedule_auto_discard() && !self.freeze.frozen && !self.freeze.early_requested
        }) else {
            return false;
        };
        self.freeze.early_requested = true;
        isolate.send(|guest, _| guest.request_early_freeze());
        true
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

    /// Whether a duplicate background tab sharing the exact URL of a newer/active tab can be
    /// discarded (allows reclaiming duplicate auto-playing video tabs while preserving unique
    /// background audio tabs such as music players).
    pub fn can_discard_duplicate(&self) -> bool {
        !self.visible && !self.discarded && self.isolate.is_some() && !self.typed.get()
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

    fn discard_unchecked(&mut self) -> bool {
        if let Some(old) = self.isolate.take() {
            old.retire();
        }
        self.live_videos = Arc::new(Mutex::new(None));
        self.last_live_video_rev = 0;
        self.discarded = true;
        self.freeze.reset();
        self.loading = false;
        true
    }

    /// Closes the tab's page now: its isolate is retired, whoever still holds this session.
    pub fn close(&mut self) {
        if let Some(old) = self.isolate.take() {
            old.retire();
        }
        self.live_videos = Arc::new(Mutex::new(None));
        self.last_live_video_rev = 0;
        self.freeze.reset();
        self.loading = false;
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
                    guest.publish.needs_publish = true;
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
        let mut pending_nav: Option<(String, bool, bool)> = None;
        let mut pending_reload: Option<bool> = None;
        for event in events {
            meta_dirty |=
                self.apply_event(event, &mut actions, &mut pending_nav, &mut pending_reload);
        }
        if let Some((url, replace, user_activated)) = pending_nav {
            self.navigate_with_activation(url, replace, user_activated);
            actions.push(TabAction::DocumentChanged(self.generation));
            meta_dirty = true;
        } else if let Some(user_activated) = pending_reload {
            self.reload_with_activation(user_activated);
            actions.push(TabAction::DocumentChanged(self.generation));
            meta_dirty = true;
        }
        if meta_dirty {
            actions.push(TabAction::MetaChanged);
        }
        (view, actions)
    }

    fn apply_event(
        &mut self,
        event: TabEvent,
        actions: &mut Vec<TabAction>,
        pending_nav: &mut Option<(String, bool, bool)>,
        pending_reload: &mut Option<bool>,
    ) -> bool {
        match event {
            TabEvent::LoadStarted => {
                self.loading = true;
                true
            }
            TabEvent::Committed { url } | TabEvent::InPageUrl { url } => {
                self.history.update_url(url);
                true
            }
            TabEvent::LoadFinished => {
                self.loading = false;
                true
            }
            TabEvent::LoadFailed { url, .. } => {
                self.history.update_url(url);
                self.loading = false;
                true
            }
            TabEvent::TitleChanged(title) => {
                self.history.update_title(title);
                true
            }
            TabEvent::NavigateRequest {
                url,
                replace,
                user_activated,
            } => {
                if is_allowed_navigation(&url) {
                    *pending_nav = Some((url, replace, user_activated));
                }
                false
            }
            TabEvent::ReloadRequest { user_activated } => {
                *pending_reload = Some(user_activated);
                false
            }
            TabEvent::OpenTab {
                url,
                user_activated,
            } => {
                if is_allowed_navigation(&url) {
                    actions.push(TabAction::OpenTab {
                        url,
                        user_activated,
                    });
                }
                false
            }
            TabEvent::WriteClipboard { text } => {
                actions.push(TabAction::WriteClipboard(text));
                false
            }
            TabEvent::ZoomDelta { .. } => false,
            TabEvent::KeepAlive(on) => std::mem::replace(&mut self.keep_alive, on) != on,
            TabEvent::FreezeChanged { epoch, frozen } => {
                !self.visible
                    && epoch == self.freeze.epoch
                    && std::mem::replace(&mut self.freeze.frozen, frozen) != frozen
            }
            TabEvent::ManualFreezeResult { epoch, accepted } => {
                if self.visible || epoch != self.freeze.epoch {
                    return false;
                }
                let ManualFreeze::Pending { was_held } = self.freeze.manual else {
                    return false;
                };
                self.freeze.manual = if accepted || was_held {
                    ManualFreeze::Held
                } else {
                    ManualFreeze::Automatic
                };
                true
            }
            TabEvent::FullscreenChanged(on) => {
                actions.push(TabAction::FullscreenChanged(on));
                false
            }
        }
    }

    fn spawn_and_load(&mut self, url: String, user_activated: bool) {
        crate::net::preconnect_url(&url);
        if let Some(old) = self.isolate.take() {
            old.retire();
        }
        self.discarded = false;
        self.freeze = BackgroundFreeze::default();
        self.typed.set(false);
        self.keep_alive = false;
        self.generation += 1;
        let is_builtin =
            url.eq_ignore_ascii_case(START_URL) || url.eq_ignore_ascii_case("about:blank");
        self.loading = !is_builtin;
        if let Some(entry) = self.history.current()
            && entry.title.is_empty()
        {
            self.history.update_title(fallback_title(&url));
        }
        let live_videos = Arc::new(Mutex::new(None));
        self.live_videos = Arc::clone(&live_videos);
        self.last_live_video_rev = 0;
        let config = PageConfig {
            viewport: (self.viewport.0, self.viewport.1),
            scale: self.viewport.2,
            dark: self.dark,
            visible: self.visible,
            measurer: Arc::clone(&self.measurer),
            cookies: self.cookies.clone(),
            remote_fonts: self.remote_fonts,
            frame_waker: Some(Arc::clone(&self.wake)),
            live_videos: Some(live_videos),
        };
        let wake = Arc::clone(&self.wake);
        let options = IsolateOptions {
            name: format!("browser-tab-{}-g{}", self.id, self.generation),
            stack_size: TAB_STACK_SIZE,
            idle: Duration::from_millis(250),
        };
        let grant_media = user_activated && !is_builtin;
        let tab_id = self.id;
        if let Ok(isolate) =
            Isolate::spawn(options, move || WebPageGuest::new(config), move || wake())
        {
            let poker = isolate.poker();
            let _ = isolate.send(move |guest, _| {
                guest.attach_waker(poker);
                guest.attach_diag(tab_id);
                if grant_media {
                    guest.grant_media_activation();
                }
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
