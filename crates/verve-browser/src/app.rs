//! Root GPUI multi-tab browser window (`BrowserWindow`).

mod control;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{ClipboardItem, Context, Entity, FocusHandle, KeyDownEvent, Window, div, px, rgb};
use verve_layout::TextMeasurer;
use verve_page::{HoverNotice, PageInput};
use verve_webview::{DomView, GpuiMeasurer, Shown, white};

use crate::address_bar::{AddressKeyOutcome, UrlEditor, handle_key, render_address_bar};
use crate::chrome::{
    TabStripActions, TabStripItem, nav_button, render_hover_pill, render_loading_bar,
    render_tab_strip,
};
use crate::cookies::BrowserCookies;
use crate::discard::{Background, MAX_BACKGROUND_AUDIBLE_TABS, MAX_LIVE_HIDDEN_TABS, Policy};
use crate::page_guest::{TabAction, TabInit, TabSession};
use crate::url_bar::{START_URL, normalize_input};

/// Background tabs release their GPUI sprite-atlas textures and cached paint/snapshot trees after
/// this duration; returning to foreground rebuilds them on the next frame.
const SURFACE_RELEASE_DELAY: Duration = Duration::from_secs(3);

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

/// Height of the top tab strip (`36px`) plus navigation toolbar (`42px`).
const CHROME_BASE_HEIGHT: f32 = 78.;

struct BrowserTab {
    session: Rc<RefCell<TabSession>>,
    view: Entity<DomView>,
    wants_frame: bool,
    frame_scheduled: bool,
    in_flight_frame: Option<(u64, Instant)>,
    hidden_since: Option<Instant>,
    surface_released: bool,
    /// Latest hovered link URL written synchronously by `DomView::on_hover` without borrowing GPUI.
    hover_url: Rc<RefCell<String>>,
    rendered_hover_url: String,
    last_viewport: (f32, f32),
    fullscreen: bool,
}

/// Top-level GPUI view hosting tabs, navigation chrome, address bar, and the active [`DomView`].
pub struct BrowserWindow {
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
    ctl_rx: Option<async_channel::Receiver<crate::ctl::ControlRequest>>,
}

impl BrowserWindow {
    /// Creates a browser window initialized with one or more starting URLs.
    pub fn new(
        initial_urls: Vec<String>,
        measurer: Arc<GpuiMeasurer>,
        cookies: BrowserCookies,
        wake_tx: async_channel::Sender<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dark = matches!(
            window.appearance(),
            gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
        );
        let scale = window.scale_factor();
        let address_focus = cx.focus_handle();
        let ctl_rx = crate::ctl::attach_window(wake_tx.clone());
        let mut browser = Self {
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
            fullscreen_transition: None,
            discard: Policy::default(),
            discard_wake_at: None,
            last_ui_activity: Instant::now(),
            last_ui_purge: Instant::now(),
            ui_idle_trimmed: false,
            idle_trim_wake_at: None,
            pending_allocator_purge: Arc::new(AtomicBool::new(false)),
            ctl_rx,
        };
        let urls = if initial_urls.is_empty() {
            vec![START_URL.to_owned()]
        } else {
            initial_urls
        };
        for (i, url) in urls.into_iter().enumerate() {
            let activate = i == 0;
            browser.open_tab_with_activation(url, activate, activate, window, cx);
        }
        browser.sync_window_meta(window);
        browser
    }

    /// Pumps views, hover URL updates, and events from every live tab isolate onto GPUI.
    pub fn pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = self.drain_control_requests(window, cx);
        if self.tabs.is_empty() {
            return;
        }
        let mut to_open: Vec<(String, bool)> = Vec::new();
        for idx in 0..self.tabs.len() {
            let is_active = idx == self.active;
            let current_hover = self.tabs[idx].hover_url.borrow().clone();
            if self.tabs[idx].rendered_hover_url != current_hover {
                self.tabs[idx].rendered_hover_url = current_hover;
                changed = true;
            }
            let (view_opt, actions) = self.tabs[idx].session.borrow_mut().poll();
            if let Some(page_view) = view_opt
                && is_active
            {
                self.tabs[idx].surface_released = false;
                self.note_ui_activity(cx);
                self.apply_page_view(idx, page_view, window, cx);
            }
            let live_sink = is_active
                .then(|| self.tabs[idx].session.borrow().live_videos_handle())
                .flatten();
            if live_sink.is_some() {
                self.tabs[idx].view.update(cx, |dom, _| {
                    dom.set_live_video_sink(live_sink);
                });
            }
            let live_videos = is_active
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
            for action in actions {
                changed |= self.apply_tab_action(idx, is_active, action, &mut to_open, window, cx);
            }
            if is_active {
                self.schedule_frame_if_needed(idx, window, cx);
            } else if !self.tabs[idx].surface_released
                && self.tabs[idx]
                    .hidden_since
                    .is_some_and(|since| since.elapsed() >= SURFACE_RELEASE_DELAY)
            {
                self.tabs[idx].surface_released = true;
                self.tabs[idx]
                    .view
                    .update(cx, |v, _| v.release_surface(window));
                verve_page::allocator::purge();
            }
        }
        for (url, user_activated) in to_open {
            self.open_tab_with_activation(url, true, user_activated, window, cx);
            changed = true;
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

    fn apply_tab_action(
        &mut self,
        idx: usize,
        is_active: bool,
        action: TabAction,
        to_open: &mut Vec<(String, bool)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match action {
            TabAction::MetaChanged => true,
            TabAction::DocumentChanged(generation) => {
                self.tabs[idx].in_flight_frame = None;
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
            TabAction::OpenTab {
                url,
                user_activated,
            } => {
                to_open.push((url, user_activated));
                false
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
        self.dom_fullscreen = on;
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

    fn is_duplicate_background_url(
        &self,
        index: usize,
        hidden_for: Duration,
        url: &str,
        active_url: Option<&str>,
        now: Instant,
    ) -> bool {
        if active_url == Some(url) {
            return true;
        }
        self.tabs.iter().enumerate().any(|(other_idx, other)| {
            other_idx != index
                && other_idx != self.active
                && !other.session.borrow().is_discarded()
                && other.session.borrow().url() == url
                && other.hidden_since.is_some_and(|s| {
                    let other_hidden = now.saturating_duration_since(s);
                    other_hidden < hidden_for || (other_hidden == hidden_for && other_idx > index)
                })
        })
    }

    fn collect_discard_candidates(&self, now: Instant) -> Vec<(Background, bool)> {
        let active_url = self
            .tabs
            .get(self.active)
            .map(|t| t.session.borrow().url().to_owned());
        // Cap distinct background audible tabs to `MAX_BACKGROUND_AUDIBLE_TABS` so auto-playing
        // media tabs left in the background cannot pin gigabytes of RAM/GPU contexts indefinitely.
        let mut audible_bg: Vec<(usize, Duration)> = self
            .tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| {
                if index == self.active {
                    return None;
                }
                let since = tab.hidden_since?;
                let session = tab.session.borrow();
                if !session.is_discarded() && session.is_keep_alive() {
                    let hidden_for = now.saturating_duration_since(since);
                    if !self.is_duplicate_background_url(
                        index,
                        hidden_for,
                        session.url(),
                        active_url.as_deref(),
                        now,
                    ) {
                        return Some((index, hidden_for));
                    }
                }
                None
            })
            .collect();
        audible_bg.sort_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)));
        let excess_audible: Vec<usize> = audible_bg
            .into_iter()
            .skip(MAX_BACKGROUND_AUDIBLE_TABS)
            .map(|(index, _)| index)
            .collect();

        self.tabs
            .iter()
            .enumerate()
            .filter_map(|(index, tab)| {
                if index == self.active {
                    return None;
                }
                let since = tab.hidden_since?;
                let hidden_for = now.saturating_duration_since(since);
                let session = tab.session.borrow();
                let dup_or_excess_media = self.is_duplicate_background_url(
                    index,
                    hidden_for,
                    session.url(),
                    active_url.as_deref(),
                    now,
                ) || excess_audible.contains(&index);
                let eligible = if dup_or_excess_media {
                    session.can_discard_duplicate()
                } else {
                    session.can_discard()
                };
                eligible.then_some((Background { index, hidden_for }, dup_or_excess_media))
            })
            .collect()
    }

    /// Discards the background tabs the [`Policy`] picks, and sets a wake-up for when the next
    /// one is due. Answers whether it discarded any.
    fn discard_background_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let now = Instant::now();
        let background = self.collect_discard_candidates(now);
        let policy_tabs: Vec<Background> = background.iter().map(|(bg, _)| *bg).collect();
        let mut to_discard = self.discard.pick_capped(&policy_tabs, MAX_LIVE_HIDDEN_TABS);
        // Duplicate URL and excess background audible tabs do not consume the `LIVE_HIDDEN_TABS`
        // allowance; discard them once the grace period elapses.
        let dup_grace = self.discard.grace.min(self.discard.idle);
        for &(bg, force_media) in &background {
            if force_media && bg.hidden_for >= dup_grace && !to_discard.contains(&bg.index) {
                to_discard.push(bg.index);
            }
        }
        let mut discarded = false;
        for index in to_discard {
            let force_media = background
                .iter()
                .find_map(|(bg, force)| (bg.index == index).then_some(*force))
                .unwrap_or(false);
            let tab = &mut self.tabs[index];
            let did = if force_media {
                tab.session.borrow_mut().discard_duplicate()
            } else {
                tab.session.borrow_mut().discard()
            };
            if did {
                let (tab_id, tab_url) = {
                    let s = tab.session.borrow();
                    (s.id(), s.url().to_owned())
                };
                crate::diag::emit_lifecycle(
                    tab_id,
                    &tab_url,
                    "tab_discarded",
                    if force_media {
                        "discarded duplicate/excess background media tab"
                    } else {
                        "discarded background tab to bound memory"
                    },
                );
                tab.surface_released = true;
                tab.view.update(cx, |v, _| v.release_surface(window));
                discarded = true;
            }
        }
        if discarded {
            verve_page::allocator::purge();
            self.schedule_deferred_purge(cx);
        }
        let rest: Vec<Background> = policy_tabs
            .into_iter()
            .filter(|tab| !self.tabs[tab.index].session.borrow().is_discarded())
            .collect();
        let dup_due = background
            .iter()
            .filter(|(bg, dup)| *dup && !self.tabs[bg.index].session.borrow().is_discarded())
            .map(|(bg, _)| dup_grace.saturating_sub(bg.hidden_for))
            .min();
        if let Some(due) = match (self.discard.next_due(&rest), dup_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        } {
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

    fn dump_ui_memory_if_enabled(&self, cx: &Context<Self>) {
        if !crate::page_guest::mem_dump_enabled() {
            return;
        }
        let pic = self
            .tabs
            .get(self.active)
            .map(|t| t.view.read(cx).memory())
            .unwrap_or_default();
        let txt = self.gpui_measurer.memory();
        let get = |list: &[(&str, u64)], key: &str| -> u64 {
            list.iter()
                .find_map(|(k, v)| (*k == key).then_some(*v))
                .unwrap_or(0)
        };
        let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        eprintln!(
            "[mem-ui] tabs={} pic_page={:.1}MB({}) pic_video={:.1}MB({}) pic_mask={:.1}MB({}) pic_vec={:.1}MB retired={:.1}MB txt_runs={:.1}MB txt_shaped={:.1}MB fonts={}/{}",
            self.tabs.len(),
            mb(get(&pic, "page_bytes")),
            get(&pic, "pages"),
            mb(get(&pic, "video_bytes")),
            get(&pic, "videos"),
            mb(get(&pic, "mask_bytes")),
            get(&pic, "masks"),
            mb(get(&pic, "vector_bytes")),
            mb(get(&pic, "retired_bytes")),
            mb(get(&txt, "run_bytes")),
            mb(get(&txt, "shaped_bytes")),
            get(&txt, "fonts"),
            get(&txt, "added_fonts"),
        );
        #[cfg(all(
            feature = "alloc-trace",
            any(target_os = "windows", target_os = "macos")
        ))]
        crate::alloc_trace::dump_summary();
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
    fn show_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> String {
        let vp = self.current_viewport(window);
        let scale = window.scale_factor();
        let tab = &mut self.tabs[index];
        let was_released = tab.surface_released;
        tab.hidden_since = None;
        tab.surface_released = false;
        let (url, reloaded) = {
            let mut session = tab.session.borrow_mut();
            let before = session.generation();
            session.set_viewport(vp.0, vp.1, scale);
            session.set_visible(true);
            if was_released {
                session.reset_live_video_cursor();
                let _ = self.wake_tx.try_send(());
            }
            let generation = session.generation();
            (
                session.url().to_owned(),
                (generation != before).then_some(generation),
            )
        };
        if let Some(generation) = reloaded {
            tab.in_flight_frame = None;
            tab.hover_url.borrow_mut().clear();
            tab.rendered_hover_url.clear();
            tab.view.update(cx, |v, cx| {
                v.release_surface(window);
                if v.note_document(generation) {
                    cx.notify();
                }
            });
        }
        url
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
        tab.wants_frame = page_view.wants_frame;
        if tab
            .in_flight_frame
            .is_some_and(|(job, _)| page_view.applied >= job)
        {
            tab.in_flight_frame = None;
        }
        tab.view.update(cx, |dom, cx| {
            let trace_on = verve_dom::img_trace::enabled();
            let t0 = trace_on.then(Instant::now);
            let mut redraw = false;
            let has_upd = page_view.update.is_some();
            if let Some(update) = page_view.update {
                if dom.set_page(
                    update.snapshot,
                    (page_view.ime_rect, page_view.applied, &page_view.gliding),
                ) {
                    window.invalidate_character_coordinates();
                    redraw = true;
                }
            } else if dom.ack_frame(page_view.applied, &page_view.gliding) {
                redraw = true;
            }
            let t1 = trace_on.then(Instant::now);
            let mut list_shown = false;
            if let Some(list) = page_view.display_list
                && dom.show(list) != Shown::Unchanged
            {
                list_shown = true;
                redraw = true;
            }
            let t2 = trace_on.then(Instant::now);
            let imgs_n = page_view.images.len();
            let imgs_chg = dom.show_images(page_view.images);
            if imgs_chg {
                redraw = true;
            }
            if !direct_videos && dom.show_videos(page_view.videos) {
                redraw = true;
            }
            if let Some(select) = page_view.open_select
                && dom.open_popup(select)
            {
                redraw = true;
            }
            if let (Some(t0), Some(t1), Some(t2)) = (t0, t1, t2)
                && (has_upd || list_shown || imgs_chg)
            {
                verve_dom::img_trace::log(
                    "VIEW",
                    format_args!(
                        "page_ms={:.2} list_ms={:.2} imgs_ms={:.2} upd={} list={} imgs_chg={} imgs_n={} redraw={}",
                        (t1 - t0).as_secs_f64() * 1000.0,
                        (t2 - t1).as_secs_f64() * 1000.0,
                        t2.elapsed().as_secs_f64() * 1000.0,
                        u8::from(has_upd),
                        u8::from(list_shown),
                        u8::from(imgs_chg),
                        imgs_n,
                        u8::from(redraw),
                    ),
                );
            }
            if redraw {
                cx.notify();
            }
        });
    }

    fn schedule_frame_if_needed(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        const FRAME_STALL_TIMEOUT: Duration = Duration::from_millis(250);
        let Some(tab) = self.tabs.get_mut(idx) else {
            return;
        };
        if tab
            .in_flight_frame
            .is_some_and(|(_, sent)| sent.elapsed() >= FRAME_STALL_TIMEOUT)
        {
            tab.in_flight_frame = None;
        }
        if !tab.wants_frame || tab.frame_scheduled || tab.in_flight_frame.is_some() {
            return;
        }
        tab.frame_scheduled = true;
        let tab_id = tab.session.borrow().id();
        let entity = cx.entity().downgrade();
        window.on_next_frame(move |_window, cx| {
            let _ = entity.update(cx, |this, _cx| {
                if let Some(tab) = this
                    .tabs
                    .iter_mut()
                    .find(|t| t.session.borrow().id() == tab_id)
                {
                    tab.frame_scheduled = false;
                    if tab.wants_frame {
                        let job = tab
                            .session
                            .borrow()
                            .send_input(PageInput::Frame { now: 0. });
                        if job != 0 {
                            tab.in_flight_frame = Some((job, Instant::now()));
                        }
                    }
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
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let vp = self.current_viewport(window);
        let wake_tx = self.wake_tx.clone();
        // When opening background tabs beyond `discard.live` or duplicating an already-open URL
        // (e.g. opening multiple copies of the same heavy video page), create a lightweight
        // discarded placeholder that loads on demand when the user selects it.
        let defer_background = !activate && {
            let live_hidden = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(i, t)| *i != self.active && !t.session.borrow().is_discarded())
                .count();
            let duplicate_url = self.tabs.iter().any(|t| t.session.borrow().url() == url);
            live_hidden >= self.discard.live || duplicate_url
        };
        let init = TabInit {
            id,
            url,
            viewport: (vp.0, vp.1, self.scale),
            dark: self.dark,
            visible: activate,
            measurer: Arc::clone(&self.measurer),
            cookies: self.cookies.clone(),
            remote_fonts: true,
            wake: Arc::new(move || {
                let _ = wake_tx.try_send(());
            }),
        };
        let session = Rc::new(RefCell::new(if defer_background {
            TabSession::new_discarded(init)
        } else {
            TabSession::new_with_activation(init, activate && user_activated)
        }));
        let hover_url = Rc::new(RefCell::new(String::new()));
        let jobs = Rc::new(Cell::new(0u64));
        let view = self.make_dom_view(Rc::clone(&session), Rc::clone(&hover_url), jobs, cx);
        if activate && self.active < self.tabs.len() {
            self.exit_active_fullscreen(window, cx);
            self.mark_tab_hidden(self.active, cx);
        }
        self.tabs.push(BrowserTab {
            session,
            view,
            wants_frame: false,
            frame_scheduled: false,
            in_flight_frame: None,
            hidden_since: (!activate).then(Instant::now),
            surface_released: !activate,
            hover_url,
            rendered_hover_url: String::new(),
            last_viewport: vp,
            fullscreen: false,
        });
        if activate {
            self.active = self.tabs.len() - 1;
            let cur_url = self.tabs[self.active].session.borrow().url().to_owned();
            self.url_editor.reset_to(&cur_url);
            if cur_url.eq_ignore_ascii_case(START_URL) {
                self.focus_address_bar(window, cx);
            } else {
                self.focus_active_page(window, cx);
            }
            self.sync_window_meta(window);
        }
        cx.notify();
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
        let w = f32::from(bounds.width).max(320.);
        let chrome_h = if self.dom_fullscreen { 0. } else { 80. };
        let h = (f32::from(bounds.height) - chrome_h).max(240.);
        (w, h)
    }

    fn mark_tab_hidden(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        tab.session.borrow_mut().set_visible(false);
        tab.hidden_since = Some(Instant::now());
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
        if index >= self.tabs.len() || index == self.active {
            return;
        }
        self.exit_active_fullscreen(window, cx);
        self.mark_tab_hidden(self.active, cx);
        self.active = index;
        let url = self.show_tab(self.active, window, cx);
        if let Some(tab) = self.tabs.get(self.active) {
            tab.view.update(cx, |v, _| v.trim_idle_caches(window));
        }
        self.url_editor.reset_to(&url);
        self.focus_active_page(window, cx);
        self.sync_window_meta(window);
        self.schedule_frame_if_needed(self.active, window, cx);
        // Enforce `MAX_LIVE_HIDDEN_TABS` immediately on tab switch so rapidly flipping across
        // 10+ tabs never lets excess hidden isolates pile up for `DISCARD_GRACE`.
        self.discard_background_tabs(window, cx);
        cx.notify();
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

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if index == self.active && self.dom_fullscreen {
            self.sync_fullscreen(false, window, cx);
        }
        let closing = self.tabs.remove(index);
        let (closed_id, closed_url) = {
            let s = closing.session.borrow();
            (s.id(), s.url().to_owned())
        };
        closing.session.borrow_mut().close();
        closing.view.update(cx, |v, _| v.release_surface(window));
        drop(closing);
        verve_page::allocator::purge();
        crate::diag::emit_lifecycle(
            closed_id,
            &closed_url,
            "tab_closed",
            "tab closed and isolate retired",
        );
        if self.tabs.is_empty() {
            window.remove_window();
            cx.quit();
            return;
        }
        self.schedule_deferred_purge(cx);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if index < self.active {
            self.active -= 1;
        }
        let url = self.show_tab(self.active, window, cx);
        if let Some(tab) = self.tabs.get(self.active) {
            tab.view.update(cx, |v, _| v.trim_idle_caches(window));
        }
        self.url_editor.reset_to(&url);
        self.focus_active_page(window, cx);
        self.sync_window_meta(window);
        cx.notify();
    }

    fn navigate_active(&mut self, raw: &str, window: &mut Window, cx: &mut Context<Self>) {
        let target = normalize_input(raw);
        if self.dom_fullscreen {
            self.sync_fullscreen(false, window, cx);
        }
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        tab.fullscreen = false;
        tab.hover_url.borrow_mut().clear();
        tab.rendered_hover_url.clear();
        let generation = {
            let mut session = tab.session.borrow_mut();
            session.navigate_with_activation(target.clone(), false, true);
            session.generation()
        };
        tab.view.update(cx, |v, cx| {
            if v.note_document(generation) {
                cx.notify();
            }
        });
        self.url_editor.reset_to(&target);
        self.focus_active_page(window, cx);
        self.sync_window_meta(window);
        self.schedule_deferred_purge(cx);
        cx.notify();
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let moved = {
            let mut session = tab.session.borrow_mut();
            session
                .back()
                .then(|| (session.generation(), session.url().to_owned()))
        };
        if let Some((generation, url)) = moved {
            tab.fullscreen = false;
            tab.hover_url.borrow_mut().clear();
            tab.rendered_hover_url.clear();
            tab.view.update(cx, |v, _| {
                v.note_document(generation);
            });
            if self.dom_fullscreen {
                self.sync_fullscreen(false, window, cx);
            }
            self.url_editor.reset_to(&url);
            self.sync_window_meta(window);
            self.schedule_deferred_purge(cx);
            cx.notify();
        }
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let moved = {
            let mut session = tab.session.borrow_mut();
            session
                .forward()
                .then(|| (session.generation(), session.url().to_owned()))
        };
        if let Some((generation, url)) = moved {
            tab.fullscreen = false;
            tab.hover_url.borrow_mut().clear();
            tab.rendered_hover_url.clear();
            tab.view.update(cx, |v, _| {
                v.note_document(generation);
            });
            if self.dom_fullscreen {
                self.sync_fullscreen(false, window, cx);
            }
            self.url_editor.reset_to(&url);
            self.sync_window_meta(window);
            self.schedule_deferred_purge(cx);
            cx.notify();
        }
    }

    fn reload_or_stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let reloaded_gen = {
            let mut session = tab.session.borrow_mut();
            if session.is_loading() {
                session.stop();
                None
            } else {
                session.reload();
                Some(session.generation())
            }
        };
        if let Some(generation) = reloaded_gen {
            tab.fullscreen = false;
            tab.hover_url.borrow_mut().clear();
            tab.rendered_hover_url.clear();
            tab.view.update(cx, |v, _| {
                v.note_document(generation);
            });
            if self.dom_fullscreen {
                self.sync_fullscreen(false, window, cx);
            }
            self.schedule_deferred_purge(cx);
        }
        self.sync_window_meta(window);
        cx.notify();
    }

    fn focus_address_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            && let Some(handle) = tab.view.read(cx).focus_handle()
        {
            window.focus(&handle, cx);
        }
    }

    fn sync_window_meta(&mut self, window: &mut Window) {
        if let Some(tab) = self.tabs.get(self.active) {
            let (url, title) = {
                let session = tab.session.borrow();
                (session.url().to_owned(), session.title().to_owned())
            };
            self.url_editor.sync_from_navigation(&url);
            let win_title = if title.is_empty() || title == "Verve Browser" {
                "Verve Browser".to_owned()
            } else {
                format!("{title} — Verve Browser")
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
        let ks = &event.keystroke;
        if ks.key == "escape" && self.dom_fullscreen {
            self.exit_active_fullscreen(window, cx);
            cx.stop_propagation();
            cx.notify();
        } else if ks.key == "f11"
            && !ks.modifiers.control
            && !ks.modifiers.platform
            && !ks.modifiers.alt
        {
            if self.dom_fullscreen {
                self.exit_active_fullscreen(window, cx);
            } else {
                window.toggle_fullscreen();
            }
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn handle_global_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ks = &event.keystroke;
        let accel = ks.modifiers.control || ks.modifiers.platform;
        if accel && !ks.modifiers.alt {
            match ks.key.as_str() {
                "t" => {
                    self.open_tab(START_URL.to_owned(), true, window, cx);
                    cx.stop_propagation();
                    return;
                }
                "w" => {
                    self.close_tab(self.active, window, cx);
                    cx.stop_propagation();
                    return;
                }
                "l" => {
                    self.focus_address_bar(window, cx);
                    cx.stop_propagation();
                    return;
                }
                "r" => {
                    self.reload_or_stop(window, cx);
                    cx.stop_propagation();
                    return;
                }
                "tab" if self.tabs.len() > 1 => {
                    let next = if ks.modifiers.shift {
                        (self.active + self.tabs.len() - 1) % self.tabs.len()
                    } else {
                        (self.active + 1) % self.tabs.len()
                    };
                    self.select_tab(next, window, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if ks.modifiers.alt && !accel {
            match ks.key.as_str() {
                "left" => {
                    self.go_back(window, cx);
                    cx.stop_propagation();
                    return;
                }
                "right" => {
                    self.go_forward(window, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if ks.key == "f5" {
            self.reload_or_stop(window, cx);
            cx.stop_propagation();
        } else if ks.key == "escape"
            && let Some(tab) = self.tabs.get(self.active)
        {
            let mut session = tab.session.borrow_mut();
            if session.is_loading() {
                session.stop();
                cx.notify();
            }
        }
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
        let w = f32::from(bounds.width);
        let chrome_h = if self.dom_fullscreen {
            0.
        } else {
            CHROME_BASE_HEIGHT + 2.
        };
        let h = (f32::from(bounds.height) - chrome_h).max(0.);
        (w, h)
    }

    fn sync_active_viewport(&mut self, window: &Window, cx: &Context<Self>) {
        self.scale = window.scale_factor();
        if let Some((want_fs, since)) = self.fullscreen_transition {
            if window.is_fullscreen() == want_fs || since.elapsed() >= FULLSCREEN_SETTLE_TIMEOUT {
                self.fullscreen_transition = None;
            } else {
                return;
            }
        }
        let expected = self.expected_viewport(window);
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let (w, h) = if expected.0 > 0. && expected.1 > 0. {
            expected
        } else {
            tab.view.read(cx).viewport()
        };
        if w > 0. && h > 0. && (w, h) != tab.last_viewport {
            tab.last_viewport = (w, h);
            tab.session.borrow_mut().set_viewport(w, h, self.scale);
        }
    }

    fn render_toolbar(
        &self,
        can_back: bool,
        can_forward: bool,
        loading: bool,
        active_url: &str,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let address = render_address_bar(
            &self.url_editor,
            active_url,
            &self.address_focus,
            window,
            |this: &mut Self, _, window, cx| this.focus_address_bar(window, cx),
            |this: &mut Self, event, window, cx| this.on_address_key(event, window, cx),
            cx,
        );
        div()
            .id("nav-toolbar")
            .h(px(42.))
            .w_full()
            .px(px(10.))
            .bg(rgb(0x00ff_ffff))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .child(nav_button(
                "nav-back",
                "←",
                can_back,
                |this: &mut Self, _, window, cx| this.go_back(window, cx),
                cx,
            ))
            .child(nav_button(
                "nav-forward",
                "→",
                can_forward,
                |this: &mut Self, _, window, cx| this.go_forward(window, cx),
                cx,
            ))
            .child(nav_button(
                "nav-reload",
                if loading { "✕" } else { "↻" },
                true,
                |this: &mut Self, _, window, cx| this.reload_or_stop(window, cx),
                cx,
            ))
            .child(nav_button(
                "nav-home",
                "⌂",
                true,
                |this: &mut Self, _, window, cx| this.navigate_active(START_URL, window, cx),
                cx,
            ))
            .child(address)
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let strip_items: Vec<TabStripItem> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let session = tab.session.borrow();
                TabStripItem {
                    index,
                    title: session.title().to_owned(),
                    loading: session.is_loading(),
                    active: index == self.active,
                }
            })
            .collect();
        render_tab_strip(
            strip_items,
            TabStripActions {
                on_select: Box::new(|this: &mut Self, idx, window, cx| {
                    this.select_tab(idx, window, cx);
                }),
                on_close: Box::new(|this: &mut Self, idx, window, cx| {
                    this.close_tab(idx, window, cx);
                }),
                on_new_tab: Box::new(|this: &mut Self, window, cx| {
                    this.open_tab(START_URL.to_owned(), true, window, cx);
                }),
            },
            cx,
        )
    }
}

impl Render for BrowserWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_active_viewport(window, cx);
        if !self.address_focus.is_focused(window) && self.url_editor.is_editing() {
            let cur = self
                .tabs
                .get(self.active)
                .map(|t| t.session.borrow().url().to_owned())
                .unwrap_or_else(|| START_URL.to_owned());
            self.url_editor.reset_to(&cur);
        }

        let (can_back, can_forward, loading, active_url, hover_url, active_view) = self
            .tabs
            .get(self.active)
            .map(|tab| {
                let session = tab.session.borrow();
                (
                    session.can_back(),
                    session.can_forward(),
                    session.is_loading(),
                    session.url().to_owned(),
                    tab.rendered_hover_url.clone(),
                    Some(tab.view.clone()),
                )
            })
            .unwrap_or_else(|| {
                (
                    false,
                    false,
                    false,
                    START_URL.to_owned(),
                    String::new(),
                    None,
                )
            });

        let fullscreen = self.dom_fullscreen;
        let bg = if fullscreen {
            rgb(0x0000_0000)
        } else {
            rgb(0x00ff_ffff)
        };
        let mut content = div()
            .id("browser-viewport")
            .relative()
            .flex_1()
            .min_h(px(0.))
            .w_full()
            .overflow_hidden()
            .bg(bg);
        if let Some(view) = active_view {
            content = content.child(view);
        }
        if !fullscreen && !hover_url.is_empty() {
            content = content.child(render_hover_pill(&hover_url));
        }

        let mut root = div()
            .id("browser-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(bg)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.capture_fullscreen_key(event, window, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_global_shortcut(event, window, cx);
            }));
        if !fullscreen {
            let tab_strip = self.render_tabs(cx);
            let toolbar =
                self.render_toolbar(can_back, can_forward, loading, &active_url, window, cx);
            root = root
                .child(tab_strip)
                .child(toolbar)
                .child(render_loading_bar(loading));
        }
        root.child(content)
    }
}

impl Drop for BrowserWindow {
    fn drop(&mut self) {
        crate::ctl::cleanup();
        for tab in self.tabs.drain(..) {
            tab.session.borrow_mut().close();
        }
        verve_page::allocator::purge();
    }
}

#[cfg(test)]
mod tests;
