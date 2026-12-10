//! Root GPUI multi-tab browser window (`BrowserWindow`).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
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
use crate::discard::{Background, Policy};
use crate::page_guest::{TabAction, TabInit, TabSession};
use crate::url_bar::{START_URL, normalize_input};

/// Background tabs release their GPUI sprite-atlas textures and cached paint/snapshot trees after
/// this duration; returning to foreground rebuilds them on the next frame.
const SURFACE_RELEASE_DELAY: Duration = Duration::from_secs(6);

/// Foreground idle delay before returning undrawn/retired sprite-atlas textures and UI allocator
/// pages back to the OS.
const UI_IDLE_TRIM_DELAY: Duration = Duration::from_secs(2);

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
    ui_idle_trimmed: bool,
    idle_trim_wake_at: Option<Instant>,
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
        let mut browser = Self {
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            address_focus,
            url_editor: UrlEditor::new(START_URL),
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
            ui_idle_trimmed: false,
            idle_trim_wake_at: None,
        };
        let urls = if initial_urls.is_empty() {
            vec![START_URL.to_owned()]
        } else {
            initial_urls
        };
        for (i, url) in urls.into_iter().enumerate() {
            browser.open_tab(url, i == 0, window, cx);
        }
        browser.sync_window_meta(window);
        browser
    }

    /// Pumps views, hover URL updates, and events from every live tab isolate onto GPUI.
    pub fn pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut changed = false;
        let mut to_open: Vec<String> = Vec::new();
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
        for url in to_open {
            self.open_tab(url, true, window, cx);
            changed = true;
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
        to_open: &mut Vec<String>,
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
                true
            }
            TabAction::OpenTab(url) => {
                to_open.push(url);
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

    /// Discards the background tabs the [`Policy`] picks, and sets a wake-up for when the next
    /// one is due. Answers whether it discarded any.
    fn discard_background_tabs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let now = Instant::now();
        let background: Vec<Background> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(index, tab)| *index != self.active && tab.session.borrow().can_discard())
            .filter_map(|(index, tab)| {
                tab.hidden_since.map(|since| Background {
                    index,
                    hidden_for: now.saturating_duration_since(since),
                })
            })
            .collect();
        let mut discarded = false;
        for index in self.discard.pick(&background) {
            let tab = &mut self.tabs[index];
            if tab.session.borrow_mut().discard() {
                tab.surface_released = true;
                tab.view.update(cx, |v, _| v.release_surface(window));
                discarded = true;
            }
        }
        if discarded {
            verve_page::allocator::purge();
        }
        let rest: Vec<Background> = background
            .into_iter()
            .filter(|tab| !self.tabs[tab.index].session.borrow().is_discarded())
            .collect();
        if let Some(due) = self.discard.next_due(&rest) {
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
    /// activity has been quiet for [`UI_IDLE_TRIM_DELAY`].
    fn trim_ui_if_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ui_idle_trimmed || self.last_ui_activity.elapsed() < UI_IDLE_TRIM_DELAY {
            return;
        }
        if let Some(tab) = self.tabs.get(self.active) {
            tab.view.update(cx, |v, _| v.trim_idle_caches(window));
        }
        verve_page::allocator::purge();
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
    fn show_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) -> String {
        let vp = self.current_viewport(window);
        let scale = window.scale_factor();
        let tab = &mut self.tabs[index];
        tab.hidden_since = None;
        tab.surface_released = false;
        let (url, reloaded) = {
            let mut session = tab.session.borrow_mut();
            let before = session.generation();
            session.set_viewport(vp.0, vp.1, scale);
            session.set_visible(true);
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
            if dom.show_videos(page_view.videos) {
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
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let vp = self.current_viewport(window);
        let wake_tx = self.wake_tx.clone();
        let session = Rc::new(RefCell::new(TabSession::new(TabInit {
            id,
            url,
            viewport: (vp.0, vp.1, self.scale),
            dark: self.dark,
            visible: activate,
            measurer: Arc::clone(&self.measurer),
            cookies: self.cookies.clone(),
            remote_fonts: false,
            wake: Arc::new(move || {
                let _ = wake_tx.try_send(());
            }),
        })));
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
        self.url_editor.reset_to(&url);
        self.focus_active_page(window, cx);
        self.sync_window_meta(window);
        self.schedule_frame_if_needed(self.active, window, cx);
        cx.notify();
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if index == self.active && self.dom_fullscreen {
            self.sync_fullscreen(false, window, cx);
        }
        let closing = self.tabs.remove(index);
        closing.session.borrow_mut().close();
        closing.view.update(cx, |v, _| v.release_surface(window));
        drop(closing);
        verve_page::allocator::purge();
        if self.tabs.is_empty() {
            window.remove_window();
            cx.quit();
            return;
        }
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if index < self.active {
            self.active -= 1;
        }
        let url = self.show_tab(self.active, window, cx);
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
            session.navigate(target.clone(), false);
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

#[cfg(test)]
mod tests {
    use gpui::{
        MouseButton, ScrollDelta, ScrollWheelEvent, TestAppContext, VisualTestContext, point, px,
    };

    use super::*;

    #[gpui::test]
    fn mouse_move_click_wheel_keys_and_tabs_do_not_panic(cx: &mut TestAppContext) {
        let (wake_tx, _wake_rx) = async_channel::bounded::<()>(16);
        let cookies = BrowserCookies::new();
        let (window, cx) = cx.add_window_view(|window, cx| {
            let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
            BrowserWindow::new(
                vec![START_URL.to_owned()],
                measurer,
                cookies,
                wake_tx,
                window,
                cx,
            )
        });
        let cx: &mut VisualTestContext = cx;
        cx.run_until_parked();
        window.update_in(cx, |view, window, cx| view.pump(window, cx));

        // 1. Move, click, release, and scroll inside the embedded webview (below 78px chrome).
        let in_page = point(px(300.), px(260.));
        cx.simulate_mouse_move(in_page, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(in_page, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(in_page, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_event(ScrollWheelEvent {
            position: in_page,
            delta: ScrollDelta::Lines(point(0., -3.)),
            modifiers: gpui::Modifiers::default(),
            touch_phase: gpui::TouchPhase::Moved,
        });

        // 2. Typing while the page has focus routes through `DomView::on_keys`.
        cx.simulate_keystrokes("a");

        // 3. Click the address bar, type a URL, and cancel with Escape.
        let in_addr = point(px(360.), px(56.));
        cx.simulate_mouse_down(in_addr, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(in_addr, MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_keystrokes("example.com");
        cx.simulate_keystrokes("escape");

        // 4. Open a second tab, switch between tabs, and close the extra tab.
        cx.simulate_keystrokes("ctrl-t");
        let count = window.read_with(cx, |view, _| view.tabs.len());
        assert_eq!(count, 2);
        cx.simulate_keystrokes("ctrl-tab");
        cx.simulate_keystrokes("ctrl-w");
        let count = window.read_with(cx, |view, _| view.tabs.len());
        assert_eq!(count, 1);
    }

    #[gpui::test]
    fn a_discarded_background_tab_loads_again_when_selected(cx: &mut TestAppContext) {
        let (wake_tx, _wake_rx) = async_channel::bounded::<()>(16);
        let cookies = BrowserCookies::new();
        let (window, cx) = cx.add_window_view(|window, cx| {
            let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
            BrowserWindow::new(
                vec![START_URL.to_owned()],
                measurer,
                cookies,
                wake_tx,
                window,
                cx,
            )
        });
        let cx: &mut VisualTestContext = cx;
        cx.run_until_parked();

        // A second tab sends the first to the background, where a policy without grace lets
        // its page go at the next pump.
        cx.simulate_keystrokes("ctrl-t");
        let generation = window.update_in(cx, |view, window, cx| {
            view.discard = Policy {
                live: 0,
                grace: Duration::ZERO,
                idle: Duration::ZERO,
            };
            view.pump(window, cx);
            let session = view.tabs[0].session.borrow();
            assert!(session.is_discarded(), "the background tab was discarded");
            assert!(
                !view.tabs[1].session.borrow().is_discarded(),
                "not the shown one"
            );
            session.generation()
        });

        // Selecting it again loads its page in a new generation.
        cx.simulate_keystrokes("ctrl-tab");
        window.read_with(cx, |view, _| {
            assert_eq!(view.active, 0);
            let session = view.tabs[0].session.borrow();
            assert!(!session.is_discarded());
            assert_eq!(session.generation(), generation + 1);
            assert_eq!(session.url(), START_URL);
        });
    }

    #[gpui::test]
    fn closing_a_tab_lets_its_page_and_view_go(cx: &mut TestAppContext) {
        let (wake_tx, _wake_rx) = async_channel::bounded::<()>(16);
        let cookies = BrowserCookies::new();
        let (window, cx) = cx.add_window_view(|window, cx| {
            let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
            BrowserWindow::new(
                vec![START_URL.to_owned()],
                measurer,
                cookies,
                wake_tx,
                window,
                cx,
            )
        });
        let cx: &mut VisualTestContext = cx;
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-t");
        cx.run_until_parked();
        let (session, view) = window.read_with(cx, |browser, _| {
            let tab = &browser.tabs[1];
            (Rc::downgrade(&tab.session), tab.view.downgrade())
        });

        cx.simulate_keystrokes("ctrl-w");
        cx.run_until_parked();
        assert_eq!(window.read_with(cx, |browser, _| browser.tabs.len()), 1);
        assert!(
            view.upgrade().is_none(),
            "the closed tab's view is released"
        );
        assert!(
            session.upgrade().is_none(),
            "the closed tab's session, and with it its page, is dropped"
        );
    }

    #[gpui::test]
    fn dom_fullscreen_hides_chrome_and_escape_exits(cx: &mut TestAppContext) {
        let (wake_tx, _wake_rx) = async_channel::bounded::<()>(16);
        let cookies = BrowserCookies::new();
        let (window, cx) = cx.add_window_view(|window, cx| {
            let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
            BrowserWindow::new(
                vec![START_URL.to_owned()],
                measurer,
                cookies,
                wake_tx,
                window,
                cx,
            )
        });
        let cx: &mut VisualTestContext = cx;
        cx.run_until_parked();

        // Trigger requestFullscreen() inside the active page isolate.
        let session = window.read_with(cx, |browser, _| Rc::clone(&browser.tabs[0].session));
        let entered = session
            .borrow()
            .eval_blocking(
                "document.body.requestFullscreen(); String(document.fullscreenElement === document.body)"
                    .to_owned(),
                Duration::from_secs(5),
            )
            .expect("eval fullscreen enter");
        assert_eq!(entered, "true");

        // Poll until the isolate delivers TabAction::FullscreenChanged(true).
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            let is_fs = window.update_in(cx, |browser, window, cx| {
                browser.pump(window, cx);
                browser.dom_fullscreen
            });
            if is_fs {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            window.read_with(cx, |browser, _| browser.dom_fullscreen
                && browser.tabs[0].fullscreen),
            "browser window enters DOM fullscreen mode"
        );
        cx.run_until_parked();

        // Press Escape to exit fullscreen; both browser chrome and DOM state must clear.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(
            window.read_with(cx, |browser, _| !browser.dom_fullscreen
                && !browser.tabs[0].fullscreen),
            "Escape exits browser DOM fullscreen mode"
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut cleared = false;
        while Instant::now() < deadline {
            let res = session
                .borrow()
                .eval_blocking(
                    "String(document.fullscreenElement === null)".to_owned(),
                    Duration::from_secs(5),
                )
                .expect("eval fullscreen exit");
            if res == "true" {
                cleared = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(cleared, "DOM fullscreenElement cleared after Escape");
    }
}
