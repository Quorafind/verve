//! The pages' isolates: making one, retiring it for a navigation, and what is sent to it and heard
//! from it, checked against the generation of the document it was made for.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use verve::isolate::{Health, Isolate};

use super::{Hub, PER_JOB, isolate_options, lock};
use crate::RendererGuest;
use crate::ids::ContentsId;
use crate::msg::{
    FromRenderer, GoneReason, RendererView, ToRenderer, ToRendererInput, WebPreferences,
};

/// What the main process holds of a page: its id, and the Hub that reaches the thread it runs on.
#[derive(Clone)]
pub struct RendererHandle {
    /// The page.
    pub contents: ContentsId,
    hub: Arc<Hub>,
}

impl RendererHandle {
    pub(crate) fn os_process_id(&self) -> u32 {
        #[cfg(feature = "renderer-process")]
        if self.hub.is_process_host() {
            return self
                .hub
                .slot(self.contents)
                .and_then(|slot| lock(&slot.remote).as_ref().map(|remote| remote.pid()))
                .unwrap_or(0);
        }
        std::process::id()
    }

    /// Sends `msg` to the page.
    pub fn to_renderer(&self, msg: ToRenderer) -> bool {
        self.hub.to_renderer(self.contents, msg)
    }
}

/// One page's isolate, the preferences it was made with, and the last view it published.
pub(super) struct RendererSlot {
    hub: Weak<Hub>,
    contents: ContentsId,
    /// What the page was made with: the isolate P20 makes anew on a navigation is made with these.
    prefs: WebPreferences,
    /// The zoom factor set since: the next document starts with it.
    zoom: Mutex<Option<f64>>,
    /// What the window under the page last said of itself: the next document is told it too.
    look: Mutex<Look>,
    /// Whether a document has been asked of the page: the next one gets an isolate of its own.
    loaded: AtomicBool,
    /// Which document's isolate is the page's now: it counts up with each one. What an isolate
    /// says, and what is said in its name, is heard only while its number is this one.
    generation: Arc<AtomicU64>,
    isolate: Mutex<Option<Isolate<RendererGuest>>>,
    #[cfg(feature = "renderer-process")]
    remote: Mutex<Option<super::process::Remote>>,
    /// 下一份文档打开同一路径的存储前，旧进程须先完成最后一次落盘。
    #[cfg(feature = "renderer-process")]
    retiring: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    view: Mutex<Option<RendererView>>,
    /// What the page hears while it waits in a synchronous request.
    lane: Arc<super::lane::Lane>,
    /// Whether the main process was told the page's process is gone.
    gone: AtomicBool,
    /// Whether the shell hands the page's keys to the main process first (`before-input-event`).
    intercept_keys: AtomicBool,
    /// When each input sent to the page and not yet taken by it was sent, oldest first. Emptied when
    /// the isolate goes: the jobs it had queued go with it.
    input: Mutex<std::collections::VecDeque<std::time::Instant>>,
}

/// The state of a window its page is told once, when it changes.
#[derive(Default)]
struct Look {
    viewport: Option<(f32, f32, f32)>,
    focused: Option<bool>,
    drawn: Option<bool>,
}

impl Look {
    fn note(&mut self, input: &ToRendererInput) {
        match *input {
            ToRendererInput::Viewport {
                width,
                height,
                scale,
            } => self.viewport = Some((width, height, scale)),
            ToRendererInput::Focus(on) => self.focused = Some(on),
            ToRendererInput::Visibility(on) => self.drawn = Some(on),
            _ => {}
        }
    }

    fn inputs(&self) -> Vec<ToRendererInput> {
        let viewport = |(width, height, scale)| ToRendererInput::Viewport {
            width,
            height,
            scale,
        };
        (self.viewport.map(viewport).into_iter())
            .chain(self.drawn.map(ToRendererInput::Visibility))
            .chain(self.focused.map(ToRendererInput::Focus))
            .collect()
    }
}

impl RendererSlot {
    #[cfg(feature = "renderer-process")]
    pub(super) fn received(&self, generation: u64, view: RendererView) -> bool {
        let mut waiting = lock(&self.view);
        if self.generation() != generation || self.gone.load(Ordering::SeqCst) {
            return false;
        }
        store_received(&mut waiting, view)
    }

    #[cfg(feature = "renderer-process")]
    pub(super) fn finished_input(&self, generation: u64) {
        let mut input = lock(&self.input);
        if self.generation() == generation {
            input.pop_front();
        }
    }

    #[cfg(feature = "renderer-process")]
    pub(super) fn disconnected(&self, generation: u64, reason: GoneReason) {
        // 只接受当前连接的退出。主动关页、替换和 forcefullyCrashRenderer 已取走它。
        let mut remote = lock(&self.remote);
        if self.generation() != generation || remote.is_none() {
            return;
        }
        let old = remote.take();
        let notify = !self.gone.swap(true, Ordering::SeqCst);
        self.loaded.store(true, Ordering::SeqCst);
        lock(&self.input).clear();
        drop(remote);
        drop(old);
        if notify && let Some(hub) = self.hub.upgrade() {
            hub.from_renderer(self.contents, generation, FromRenderer::Gone { reason });
        }
    }

    /// Which document's isolate the page has now.
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Called on the page's own thread, by its isolate, when it has a view, events, or died:
    /// the view waits for the shell, the events go to the main process's thread, and a page
    /// that died is reported to it — once — as `render-process-gone`. Answers whether the shell
    /// needs to be woken (a new view arrived, or console lines arrived while DevTools is open).
    fn published(&self, generation: u64) -> bool {
        crate::trace::mark(crate::trace::Point::PublishWake);
        let Some(hub) = self.hub.upgrade() else {
            return false;
        };
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        let (view, events, health) = match lock(&self.isolate).as_ref() {
            Some(isolate) => (isolate.take_view(), isolate.take_events(), isolate.health()),
            None => (None, Vec::new(), Health::Alive),
        };
        let has_view = view.is_some();
        if let Some(view) = view {
            #[cfg(feature = "renderer-process")]
            if let Some(worker) = hub.worker() {
                worker.publish(view);
            } else {
                store_view(&mut lock(&self.view), view);
            }
            #[cfg(not(feature = "renderer-process"))]
            store_view(&mut lock(&self.view), view);
        }
        let wake_devtools = hub.any_devtools.load(Ordering::Relaxed)
            && events
                .iter()
                .any(|e| matches!(e, FromRenderer::Console { .. }));
        if !events.is_empty() {
            hub.from_renderer_batch(self.contents, generation, events);
        }
        if let Health::Dead(message) = health
            && !self.gone.swap(true, Ordering::SeqCst)
        {
            crate::log::stderr!("electron: page {} crashed: {message}", self.contents);
            hub.from_renderer(
                self.contents,
                generation,
                FromRenderer::Gone {
                    reason: GoneReason::Crashed,
                },
            );
        }
        has_view || wake_devtools
    }
}

/// 宿主和 renderer_view 在同一把锁下交接。未读帧已有唤醒，取走后的
/// 第一帧重新唤醒。绘制线程仍须区分隐藏通知和待编码帧，不走这里。
#[cfg(feature = "renderer-process")]
fn store_received(waiting: &mut Option<RendererView>, view: RendererView) -> bool {
    let wake = waiting.is_none();
    if view.display_list.is_none()
        && let Some(unread) = waiting.as_mut()
    {
        // 隐藏没有新画面，保留未读的快照、清单和配套图表。
        unread.applied = view.applied;
        unread.wants_frame = false;
        unread.gliding.clear();
    } else {
        store_view(waiting, view);
    }
    wake
}

pub(super) fn store_view(waiting: &mut Option<RendererView>, mut view: RendererView) {
    if let Some(unread) = waiting.take() {
        carry_changes(unread, &mut view);
    }
    *waiting = Some(view);
}

/// Adds the update of the view `unread`, which `newer` takes the place of, to `newer`'s: a newer
/// view with no update keeps the unread one, and with one it has the changes of both. The nodes
/// the unread view freed are said once, however many views pass before the shell looks.
fn carry_changes(unread: RendererView, newer: &mut RendererView) {
    // A pop-up asked for is not forgotten because a newer view came before the shell looked.
    newer.open_select = newer.open_select.or(unread.open_select);
    let Some(old) = unread.update else {
        return;
    };
    let Some(new) = newer.update.as_mut() else {
        newer.update = Some(old);
        return;
    };
    let mut changes = old.changes;
    changes.merge(std::mem::take(&mut new.changes));
    let mut seen = std::collections::HashSet::new();
    changes.removed.retain(|node| seen.insert(*node));
    new.changes = changes;
}

/// Interrupts the script a page is running and lets its isolate go.
pub(super) fn stop(page: &RendererSlot) {
    #[cfg(feature = "renderer-process")]
    if let Some(remote) = lock(&page.remote).take() {
        *lock(&page.retiring) = Some(remote.retire());
    }
    let isolate = lock(&page.isolate).take();
    if let Some(isolate) = &isolate {
        isolate.retire();
    }
}

impl Hub {
    /// The slot of page `contents`, while it is registered.
    pub(super) fn slot(&self, contents: ContentsId) -> Option<Arc<RendererSlot>> {
        lock(&self.renderers).get(&contents).cloned()
    }

    /// What page `contents` hears while it waits in a synchronous request.
    pub(crate) fn lane_of(&self, contents: ContentsId) -> Option<Arc<super::lane::Lane>> {
        Some(Arc::clone(&self.slot(contents)?.lane))
    }

    /// Starts the isolate that renders page `contents`, which the app has just given a window,
    /// with `prefs`. A thread that cannot be made leaves the page registered with no isolate:
    /// its window still exists — a window whose page never ran — and the main process is told
    /// the page's process was gone before it started, which is Electron's `launch-failed`.
    pub fn create_renderer(
        self: &Arc<Self>,
        contents: ContentsId,
        prefs: WebPreferences,
    ) -> RendererHandle {
        #[cfg(feature = "renderer-process")]
        let generation = self.worker().map_or(0, |worker| worker.generation);
        #[cfg(not(feature = "renderer-process"))]
        let generation = 0;
        let slot = Arc::new(RendererSlot {
            hub: Arc::downgrade(self),
            contents,
            prefs,
            isolate: Mutex::new(None),
            #[cfg(feature = "renderer-process")]
            remote: Mutex::new(None),
            #[cfg(feature = "renderer-process")]
            retiring: Mutex::default(),
            view: Mutex::new(None),
            zoom: Mutex::default(),
            look: Mutex::default(),
            lane: Arc::default(),
            gone: AtomicBool::new(false),
            loaded: AtomicBool::new(false),
            intercept_keys: AtomicBool::new(false),
            input: Mutex::new(std::collections::VecDeque::new()),
            generation: Arc::new(AtomicU64::new(generation)),
        });
        // Registered first: what the page says while its isolate is made is heard.
        lock(&self.renderers).insert(contents, Arc::clone(&slot));
        self.start_kept_console(contents);
        self.spawn_renderer(&slot);
        RendererHandle {
            contents,
            hub: Arc::clone(self),
        }
    }

    /// Makes the isolate that renders `slot`'s page, with the preferences the page was made with.
    fn spawn_renderer(self: &Arc<Self>, slot: &Arc<RendererSlot>) {
        let (contents, mut prefs) = (slot.contents, slot.prefs.clone());
        if let Some(factor) = *lock(&slot.zoom) {
            prefs.zoom_factor = factor;
        }
        let generation = slot.generation.load(Ordering::SeqCst);
        #[cfg(feature = "renderer-process")]
        if self.is_process_host() {
            let mut remote = lock(&slot.remote);
            let previous = lock(&slot.retiring).take();
            match super::process::Remote::spawn(self, contents, generation, prefs, previous) {
                Ok(process) => *remote = Some(process),
                Err(error) => {
                    slot.loaded.store(true, Ordering::SeqCst);
                    slot.gone.store(true, Ordering::SeqCst);
                    drop(remote);
                    crate::log::stderr!(
                        "electron: no renderer process for page {contents}: {error}"
                    );
                    self.from_renderer(
                        contents,
                        generation,
                        FromRenderer::Gone {
                            reason: GoneReason::LaunchFailed,
                        },
                    );
                }
            }
            return;
        }
        let hub = Arc::clone(self);
        let make = move || RendererGuest::new(&hub, contents, generation, prefs);
        let published = Arc::downgrade(slot);
        let weak = Arc::downgrade(self);
        // 只有子角色需要等待文档线程释放运行时和持久存储。
        #[cfg(feature = "renderer-process")]
        let retired = self.worker().and_then(|worker| worker.retirement_signal());
        let wake = move || {
            #[cfg(feature = "renderer-process")]
            let _guard = &retired;
            let wake_shell = published
                .upgrade()
                .is_some_and(|slot| slot.published(generation));
            if wake_shell && let Some(hub) = weak.upgrade() {
                hub.wake();
            }
        };
        match Isolate::spawn(isolate_options(format!("renderer-{contents}")), make, wake) {
            Ok(isolate) => {
                let poke = isolate.poker();
                isolate.send(move |guest, _| guest.set_waker(poke));
                *lock(&slot.isolate) = Some(isolate);
            }
            Err(error) => {
                crate::log::stderr!("electron: no thread for page {contents}: {error}");
                slot.gone.store(true, Ordering::SeqCst);
                self.from_renderer(
                    contents,
                    generation,
                    FromRenderer::Gone {
                        reason: GoneReason::LaunchFailed,
                    },
                );
            }
        }
    }

    /// A page that has loaded something navigates to another document in an isolate of its own,
    /// as Chromium gives a new document a new world: the old one is retired (the one place a
    /// page's isolate is torn down) and the new one is made with the same preferences. The first
    /// load of a page uses the isolate it was made with.
    fn renew_for_navigation(self: &Arc<Self>, contents: ContentsId) -> bool {
        let Some(slot) = self.slot(contents) else {
            return false;
        };
        if !slot.loaded.swap(true, Ordering::SeqCst) {
            return false;
        }
        stop(&slot);
        lock(&slot.input).clear();
        self.clear_kept_console(contents);
        // Nothing the old document said from here on is heard, nor what is said for it.
        slot.generation.fetch_add(1, Ordering::SeqCst);
        *lock(&slot.view) = None;
        // The new page's process may be gone in its turn, and the main process hears of that.
        slot.gone.store(false, Ordering::SeqCst);
        self.spawn_renderer(&slot);
        // The shell says only what changes, and nothing did for the window.
        let look = lock(&slot.look);
        for input in look.inputs() {
            self.send_input(contents, input, false);
        }
        true
    }

    /// The preferences page `contents` was made with, while it exists.
    pub fn preferences_of(&self, contents: ContentsId) -> Option<WebPreferences> {
        Some(self.slot(contents)?.prefs.clone())
    }

    /// `setZoomFactor`: page `contents` and the documents loaded in it later are zoomed by it.
    pub fn set_zoom_factor(self: &Arc<Self>, contents: ContentsId, factor: f64) {
        if let Some(slot) = self.slot(contents) {
            *lock(&slot.zoom) = Some(factor);
            self.to_renderer(contents, ToRenderer::SetZoomFactor(factor));
        }
    }

    /// What a page says: a lifecycle step, a request only the window can answer. `generation`
    /// is the document's: what a page that was replaced says is not heard.
    pub fn from_renderer(&self, contents: ContentsId, generation: u64, event: FromRenderer) {
        self.from_renderer_batch(contents, generation, vec![event]);
    }

    /// What a page says in one turn, as one job of the main process: its thread is woken once
    /// for all of it, and hears it in order.
    pub fn from_renderer_batch(
        &self,
        contents: ContentsId,
        generation: u64,
        events: Vec<FromRenderer>,
    ) {
        let Some(current) = self.slot(contents).map(|slot| Arc::clone(&slot.generation)) else {
            return;
        };
        if current.load(Ordering::SeqCst) != generation {
            return;
        }
        #[cfg(feature = "renderer-process")]
        if let Some(worker) = self.worker() {
            worker.events(events);
            return;
        }
        for event in &events {
            if let FromRenderer::Console {
                level,
                message,
                line,
                source,
            } = event
            {
                self.log_console(Some(contents), message);
                self.keep_console(contents, *level, (source, *line), message);
                self.forward_console(contents, *level, (source, *line), message);
            }
            if let FromRenderer::Lifecycle(page_event) = event {
                self.log_page_event(contents, page_event);
            }
            self.log_from_renderer(contents, event);
        }
        // The REPL's answers are the inspector window's, and the main process never hears them.
        let events = self.take_inspector_replies(contents, events);
        // At most `PER_JOB` to a job, so what the shell or another page says in the meantime is
        // heard between them.
        let mut events = events.into_iter().peekable();
        while events.peek().is_some() {
            let chunk: Vec<_> = events.by_ref().take(PER_JOB).collect();
            let current = Arc::clone(&current);
            self.to_main(move |guest| {
                for event in chunk {
                    // The document may have been replaced since this was queued.
                    if current.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    guest.from_renderer(contents, event);
                }
            });
        }
    }

    /// Sends `msg` to page `contents`, to run as a job of its isolate.
    /// Answers whether the page's isolate was replaced by this (a `Load` of a page that has loaded):
    /// what the old one was asked will never be answered.
    pub fn to_renderer(self: &Arc<Self>, contents: ContentsId, msg: ToRenderer) -> bool {
        self.log_to_renderer(contents, &msg);
        let replaced =
            matches!(msg, ToRenderer::Load { .. }) && self.renew_for_navigation(contents);
        #[cfg(feature = "renderer-process")]
        if self.is_process_host() {
            if let Some(slot) = self.slot(contents)
                && let Some(remote) = lock(&slot.remote).as_ref()
            {
                remote.apply(msg);
            }
            return replaced;
        }
        // An answer the page waits for in a synchronous request cannot wait for a job.
        let msg = match self.slot(contents) {
            Some(slot) => match slot.lane.divert(msg) {
                Some(msg) => msg,
                None => return replaced,
            },
            None => msg,
        };
        self.on_renderer(contents, move |guest| guest.apply(msg));
        replaced
    }

    /// What a person did to the window, to the page under it: the hot path, and the only
    /// messages that never touch the main process. Answers the number of the job the page will
    /// run for it, which a view's `applied` reaches when it has (`0` when no page can).
    pub fn input(&self, contents: ContentsId, msg: ToRendererInput) -> u64 {
        // The shell says what the system's theme is; the page is told what `themeSource` makes
        // of it.
        let msg = match msg {
            ToRendererInput::ColorScheme { dark } => {
                let mut theme = lock(&self.theme);
                theme.set_system(dark);
                let dark = theme.dark();
                ToRendererInput::ColorScheme { dark }
            }
            other => other,
        };
        // A key for a page that cannot answer (never loaded, crashed) is left alone, so the
        // window's accelerators still work: Ctrl+R reloads a page that crashed. Expected from
        // Electron's views, whose focus manager fires them when no page takes the key; hidden
        // windows fire none, so this was not observed.
        if let ToRendererInput::Key {
            down: true, key, ..
        } = &msg
            && !self.has_renderer(contents)
        {
            let generation = self.page_generation(contents);
            self.from_renderer(
                contents,
                generation,
                FromRenderer::KeyUnhandled(key.clone()),
            );
        }
        // Only what a person does is waited for: frames and layouts queued behind a hang are no sign
        // the page is being asked anything.
        let by_person = matches!(
            msg,
            ToRendererInput::Pointer { .. }
                | ToRendererInput::Wheel { .. }
                | ToRendererInput::Key { .. }
                | ToRendererInput::Text(_)
                | ToRendererInput::Composition(_)
        );
        self.log_input(contents, &msg);
        // Held until it is sent: a new document must not hear an older look after this one.
        let slot = self.slot(contents);
        let mut look = slot.as_ref().map(|slot| lock(&slot.look));
        if let Some(look) = &mut look {
            look.note(&msg);
        }
        self.send_input(contents, msg, by_person)
    }

    pub(super) fn send_input(
        &self,
        contents: ContentsId,
        msg: ToRendererInput,
        by_person: bool,
    ) -> u64 {
        let Some(slot) = self.slot(contents) else {
            return 0;
        };
        #[cfg(feature = "renderer-process")]
        if self.is_process_host() {
            let generation = slot.generation();
            let connection = lock(&slot.remote);
            let Some(remote) = connection.as_ref() else {
                return 0;
            };
            if slot.generation() != generation || slot.gone.load(Ordering::SeqCst) {
                return 0;
            }
            // 在取走旧连接前完成登记和发送，换代时一起清空旧输入。
            if by_person {
                lock(&slot.input).push_back(std::time::Instant::now());
            }
            let serial = remote.input(msg, by_person);
            if serial == 0 && by_person {
                lock(&slot.input).pop_back();
            }
            return serial;
        }
        let slot = (by_person && self.has_renderer(contents)).then_some(slot);
        if let Some(slot) = &slot {
            lock(&slot.input).push_back(std::time::Instant::now());
        }
        self.on_renderer(contents, move |guest| {
            guest.input(msg);
            if let Some(slot) = slot {
                lock(&slot.input).pop_front();
            }
        })
    }

    /// Runs `job` on page `contents`'s thread, in turn. It never waits for the page: a caller
    /// that needs an answer has the job send it back, from a thread that may wait. Answers the
    /// job's number, `0` when the page has no isolate to run it.
    pub fn on_renderer(
        &self,
        contents: ContentsId,
        job: impl FnOnce(&mut RendererGuest) + Send + 'static,
    ) -> u64 {
        let slot = self.slot(contents);
        if let Some(slot) = slot
            && let Some(isolate) = lock(&slot.isolate).as_ref()
        {
            return isolate.send(move |guest, _| job(guest));
        }
        0
    }

    /// Whether page `contents` has an isolate to answer: one that was never made, has been
    /// retired or has crashed answers nothing.
    pub fn has_renderer(&self, contents: ContentsId) -> bool {
        let slot = self.slot(contents);
        #[cfg(feature = "renderer-process")]
        if self.is_process_host() {
            return slot.is_some_and(|slot| {
                !slot.gone.load(Ordering::SeqCst) && lock(&slot.remote).is_some()
            });
        }
        slot.is_some_and(|slot| !slot.gone.load(Ordering::SeqCst) && lock(&slot.isolate).is_some())
    }

    /// How long the oldest input sent to page `contents` has waited for the page to take it, if
    /// any has: with a script that has run as long, the page is not answering (Chromium's hang rule).
    pub fn input_waiting_for(&self, contents: ContentsId) -> Option<Duration> {
        let slot = self.slot(contents)?;
        let since = lock(&slot.input).front().copied();
        since.map(|since| since.elapsed())
    }

    /// How long the script page `contents` runs has been running, when it runs one: what the main
    /// process's heartbeat reads for `'unresponsive'`.
    pub fn renderer_busy_for(&self, contents: ContentsId) -> Option<Duration> {
        let slot = self.slot(contents)?;
        #[cfg(feature = "renderer-process")]
        if self.is_process_host() {
            return lock(&slot.remote)
                .as_ref()?
                .busy_for()
                .or_else(|| lock(&slot.input).front().map(std::time::Instant::elapsed));
        }
        lock(&slot.isolate).as_ref()?.busy_for()
    }

    /// Ends page `contents`' process as `forcefullyCrashRenderer()` does: the isolate is dropped, the
    /// main process hears it crashed (Electron 39.8.10 says `crashed`, not `killed`), and the next
    /// load makes a new one.
    pub fn kill_renderer(self: &Arc<Self>, contents: ContentsId) {
        let Some(slot) = self.slot(contents) else {
            return;
        };
        slot.loaded.store(true, Ordering::SeqCst);
        if !slot.gone.swap(true, Ordering::SeqCst) {
            #[cfg(feature = "renderer-process")]
            if let Some(remote) = lock(&slot.remote).take() {
                remote.abort();
            }
            stop(&slot);
            lock(&slot.input).clear();
            let generation = slot.generation.load(Ordering::SeqCst);
            let reason = GoneReason::Crashed;
            self.from_renderer(contents, generation, FromRenderer::Gone { reason });
        }
    }

    /// Whether the shell is to hand page `contents`' keys to the main process before the page.
    pub fn set_intercept_keys(&self, contents: ContentsId, on: bool) {
        if let Some(slot) = self.slot(contents) {
            slot.intercept_keys.store(on, Ordering::SeqCst);
        }
    }

    /// Whether keys for page `contents` go to the main process first, as [`crate::msg::FromShell::KeyForContents`].
    pub fn intercepts_keys(&self, contents: ContentsId) -> bool {
        let slot = self.slot(contents);
        slot.is_some_and(|slot| slot.intercept_keys.load(Ordering::SeqCst))
    }

    /// The view the shell has not read yet. Taken: a view is delivered once.
    pub fn renderer_view(&self, contents: ContentsId) -> Option<RendererView> {
        let slot = self.slot(contents)?;
        lock(&slot.view).take()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{app, wait};
    use super::*;
    use crate::msg::LoadOptions;

    /// A view whose document changed at `nodes` since the view before it.
    fn view_changing(nodes: Vec<verve_dom::NodeId>) -> RendererView {
        let mut runtime = verve::Runtime::new();
        let document = verve_dom::install(&mut runtime, verve_dom::Options::default())
            .expect("a document installs");
        let mut update = document.update();
        update.changes = verve_dom::Changes {
            nodes,
            ..verve_dom::Changes::default()
        };
        RendererView {
            applied: 0,
            update: Some(update),
            wants_frame: false,
            gliding: Vec::new(),
            ime_rect: None,
            drop_effect: None,
            display_list: None,
            images: std::sync::Arc::default(),
            videos: std::sync::Arc::default(),
            open_select: None,
        }
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn hidden_keeps_unread_pixels_and_rearms_the_wake_after_consumption() {
        use verve_browser::page_guest::process::frame::Decoder;

        let decoder = Decoder::default();
        let mut visible = view_changing(vec![5]);
        visible.applied = 10;
        visible.display_list = Some(Arc::default());
        visible.open_select = Some(5);
        visible.wants_frame = true;
        let images = visible.images.clone();
        let mut waiting = None;
        assert!(store_received(&mut waiting, visible));
        assert!(!store_received(&mut waiting, decoder.hidden_view(11)));
        let hidden = waiting.take().unwrap();
        assert_eq!(hidden.applied, 11);
        assert!(!hidden.wants_frame);
        assert!(hidden.display_list.is_some());
        assert!(Arc::ptr_eq(&hidden.images, &images));
        assert_eq!(hidden.open_select, Some(5));
        assert_eq!(hidden.update.unwrap().changes.nodes, [5]);

        let prior = decoder.hidden_view(12);
        assert!(store_received(&mut waiting, decoder.hidden_view(13)));
        let notice = waiting.as_ref().unwrap();
        assert!(notice.display_list.is_none());
        assert!(Arc::ptr_eq(&prior.images, &notice.images));
        assert!(Arc::ptr_eq(&prior.videos, &notice.videos));

        let mut resumed = view_changing(vec![7]);
        resumed.applied = 14;
        resumed.display_list = Some(Arc::default());
        resumed.wants_frame = true;
        assert!(!store_received(&mut waiting, resumed));
        let latest = waiting.take().unwrap();
        assert_eq!(latest.applied, 14);
        assert!(latest.wants_frame);
        assert_eq!(latest.update.unwrap().changes.nodes, [7]);
    }

    #[test]
    fn a_view_the_shell_did_not_read_leaves_its_changes_to_the_one_that_replaces_it() {
        let mut unread = view_changing(vec![5, 9]);
        unread.update.as_mut().unwrap().changes.removed = vec![3, 4];
        let mut newer = view_changing(vec![7, 9]);
        newer.update.as_mut().unwrap().changes.removed = vec![4, 6];
        carry_changes(unread, &mut newer);
        let changes = newer.update.expect("an update").changes;
        assert_eq!(changes.nodes, [5, 7, 9]);
        assert_eq!(changes.removed, [3, 4, 6]);
    }

    #[test]
    fn a_newer_view_with_no_update_keeps_the_unread_ones() {
        let unread = view_changing(vec![5]);
        let mut newer = view_changing(vec![]);
        newer.update = None;
        carry_changes(unread, &mut newer);
        assert_eq!(newer.update.expect("the unread update").changes.nodes, [5]);
    }

    #[test]
    fn a_page_that_panics_is_reported_gone_once() {
        let (hub, shell, _) = app();
        assert!(wait(|| !shell.windows().is_empty()));
        let page = shell.windows()[0].contents;
        let slot = hub.slot(page).expect("the page");
        assert!(!slot.gone.load(Ordering::SeqCst));
        hub.on_renderer(page, |_| panic!("the page broke"));
        assert!(wait(|| slot.gone.load(Ordering::SeqCst)));
        // The app is still up, and a second wake does not say it again.
        assert_eq!(shell.exit_code(), None);
        slot.published(0);
        assert!(slot.gone.load(Ordering::SeqCst));
        hub.shutdown(0);
    }

    #[test]
    fn a_document_that_was_replaced_runs_and_says_nothing_more() {
        let (hub, shell, _) = app();
        hub.record_console();
        assert!(wait(|| !shell.windows().is_empty()));
        let page = shell.windows()[0].contents;
        let load = || ToRenderer::Load {
            url: "data:text/html,x".into(),
            options: LoadOptions::default(),
        };
        let say = |text: &'static str| {
            move |guest: &mut RendererGuest| {
                let _ = guest.eval(text);
            }
        };
        hub.to_renderer(page, load());
        // The old document's thread is busy while the page is replaced: what it was sent is
        // still queued, and a timer it set is due.
        hub.on_renderer(page, |_| std::thread::sleep(Duration::from_millis(300)));
        hub.on_renderer(page, say("console.log('OLD-queued')"));
        hub.on_renderer(page, say("setTimeout(() => console.log('OLD-timer'), 10)"));
        hub.to_renderer(page, load());
        hub.on_renderer(page, say("console.log('NEW')"));
        let lines = || -> Vec<String> { hub.console_lines().into_iter().map(|l| l.text).collect() };
        assert!(wait(|| lines().iter().any(|l| l.contains("NEW"))));
        std::thread::sleep(Duration::from_millis(600));
        let lines = lines();
        assert!(!lines.iter().any(|l| l.contains("OLD")), "{lines:?}");
        hub.shutdown(0);
    }

    #[test]
    fn a_page_that_crashed_is_not_asked_anything() {
        let (hub, shell, _) = app();
        assert!(wait(|| !shell.windows().is_empty()));
        let page = shell.windows()[0].contents;
        hub.to_renderer(
            page,
            ToRenderer::Load {
                url: "data:text/html,x".into(),
                options: LoadOptions::default(),
            },
        );
        assert!(hub.has_renderer(page));
        hub.on_renderer(page, |_| panic!("the page broke"));
        assert!(wait(|| !hub.has_renderer(page)));
        hub.shutdown(0);
    }

    #[test]
    fn a_page_that_is_loaded_again_is_reported_gone_again() {
        let (hub, shell, _) = app();
        assert!(wait(|| !shell.windows().is_empty()));
        let page = shell.windows()[0].contents;
        let slot = hub.slot(page).expect("the page");
        let load = || ToRenderer::Load {
            url: "data:text/html,x".into(),
            options: LoadOptions::default(),
        };
        // The first load keeps the page's first isolate; the second gives it a new one.
        hub.to_renderer(page, load());
        hub.to_renderer(page, load());
        hub.on_renderer(page, |_| panic!("the page broke"));
        assert!(wait(|| slot.gone.load(Ordering::SeqCst)));
        hub.to_renderer(page, load());
        assert!(!slot.gone.load(Ordering::SeqCst));
        hub.on_renderer(page, |_| panic!("the page broke again"));
        assert!(wait(|| slot.gone.load(Ordering::SeqCst)));
        hub.shutdown(0);
    }
}
