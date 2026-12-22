//! Isolate turn loop (`Guest`), idle/periodic GC sweeps, background hibernation, and frame publishing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::isolate::{Guest, InterruptHandle, Outbox};
use verve_page::PageView;

use super::{TabEvent, WebPageGuest};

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
const ACTIVE_SWEEP_INTERVAL: Duration = Duration::from_secs(15);

/// Hidden background tabs hibernate (release layout tree, decoded images, and transient caches)
/// once idle in the background for this duration.
pub(super) const HIBERNATE_DELAY: Duration = Duration::from_secs(6);

/// Maximum duration a hidden tab may defer hibernation while long-tail subresources or background
/// requests keep `Document::is_loading()` true.
const HIBERNATE_LOADING_CAP: Duration = Duration::from_secs(20);

/// Maximum duration to hold back paint while render-blocking `<head>` stylesheets load (or the
/// document is still being read: `Document::holds_paint`), preventing FOUC while guaranteeing
/// prompt progress when a third-party stylesheet server stalls.
const BLOCKING_SHEET_TIMEOUT: Duration = Duration::from_millis(1500);

impl WebPageGuest {
    pub(super) fn note_activity(&mut self) {
        self.lifecycle.last_activity = Instant::now();
        self.lifecycle.idle_swept = false;
    }

    fn can_idle_sweep(&self) -> bool {
        !self.lifecycle.idle_swept
            && !self.document.is_loading()
            && !self.document.wants_frame()
            && self.layout.gliding().is_empty()
            && self.media.next_due.is_none()
    }

    /// Notes whether the layout was used (laid out, or asked for geometry) since the last look.
    fn note_layout_use(&mut self) {
        let uses = self.layout.uses();
        if uses != self.lifecycle.layout_uses {
            self.lifecycle.layout_uses = uses;
            self.lifecycle.layout_used_at = Instant::now();
        }
    }

    /// How long until this hidden page hibernates: [`HIBERNATE_DELAY`] after it was hidden, and,
    /// once hibernated, again when a script has laid it out since (by reading geometry) and the
    /// layout has then gone unused for as long. `None` when there is nothing to release.
    pub(super) fn hibernate_due(&self) -> Option<Duration> {
        if !self.document.is_hidden() {
            return None;
        }
        let delay = if self.document.is_loading() {
            HIBERNATE_LOADING_CAP
        } else {
            HIBERNATE_DELAY
        };
        let hidden = self
            .lifecycle
            .hidden_since
            .map_or(delay, |since| delay.saturating_sub(since.elapsed()));
        if !self.lifecycle.hibernated {
            return Some(hidden);
        }
        self.layout.holds_layout().then(|| {
            hidden.max(HIBERNATE_DELAY.saturating_sub(self.lifecycle.layout_used_at.elapsed()))
        })
    }

    fn periodic_sweep_due(&self) -> Option<Duration> {
        if self.can_idle_sweep() || self.lifecycle.idle_swept {
            return None;
        }
        Some(ACTIVE_SWEEP_INTERVAL.saturating_sub(self.lifecycle.last_sweep.elapsed()))
    }

    fn maybe_idle_sweep(&mut self) {
        if self.hibernate_due().is_some_and(|due| due.is_zero()) {
            self.layout.hibernate(&self.document);
            if !self.lifecycle.hibernated {
                self.images.purge_hidden();
                self.publish.synced_images_gen = u64::MAX;
                self.document.release_transient_caches(&mut self.runtime);
                self.lifecycle.hibernated = true;
            }
            verve_page::allocator::purge();
            self.lifecycle.last_sweep = Instant::now();
            self.lifecycle.idle_swept = true;
            return;
        }
        if self.can_idle_sweep() {
            if !self.document.is_hidden()
                && self.lifecycle.last_activity.elapsed() < IDLE_SWEEP_DELAY
            {
                return;
            }
            self.runtime.flush_code_cache();
            self.document.sweep(&mut self.runtime);
            verve_page::allocator::purge();
            self.lifecycle.last_sweep = Instant::now();
            self.lifecycle.idle_swept = true;
            return;
        }
        if self.lifecycle.last_sweep.elapsed() >= ACTIVE_SWEEP_INTERVAL {
            self.runtime.flush_code_cache();
            self.document.sweep(&mut self.runtime);
            verve_page::allocator::purge();
            self.lifecycle.last_sweep = Instant::now();
        }
    }

    fn holds_paint_budget(&mut self) -> bool {
        if self.stopped {
            self.publish.blocking_since = None;
            return false;
        }
        if self.document.awaiting_commit() {
            self.publish.needs_publish = true;
            return true;
        }
        if self.document.holds_paint() {
            let since = *self.publish.blocking_since.get_or_insert_with(Instant::now);
            if since.elapsed() < BLOCKING_SHEET_TIMEOUT {
                self.publish.needs_publish = true;
                return true;
            }
        } else {
            self.publish.blocking_since = None;
        }
        false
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
            self.publish.has_published_snapshot = true;
            self.publish.synced_images_gen = self.document.images_generation();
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
        if images_gen != self.publish.synced_images_gen {
            let (images, canvases, viewport) = self.document.media_state();
            self.publish.synced_images_gen = images_gen;
            self.images.sync(&images, &canvases, (None, viewport));
        } else if self.images.pending() > 0 || self.images.release_due() {
            self.images.poll_decoded();
        }
    }

    fn sync_published_videos(&mut self) -> bool {
        if self.media.direct_video {
            return false;
        }
        let latest_videos = self.media.backend.snapshot_frames();
        let changed = !self.media.published_videos.same_seqs(&latest_videos);
        if changed {
            self.media.published_videos = Arc::new(latest_videos);
        }
        changed
    }
}

impl Guest for WebPageGuest {
    type View = PageView;
    type Event = TabEvent;

    fn tick(&mut self) {
        self.flush_viewport();
        self.flush_pointer_move();
        if self.document.is_hidden() && self.lifecycle.timers_ran.elapsed() < HIDDEN_BEAT {
            self.runtime.run_due_free();
            self.runtime.run_workers();
            self.runtime.run_microtasks();
        } else {
            self.runtime
                .run_due_until(Some(Instant::now() + FOREGROUND_TIMER_BUDGET));
            self.runtime.run_workers();
            self.runtime.run_microtasks();
            self.lifecycle.timers_ran = Instant::now();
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
            .then(|| HIDDEN_BEAT.saturating_sub(self.lifecycle.timers_ran.elapsed()));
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
                IDLE_SWEEP_DELAY.saturating_sub(self.lifecycle.last_activity.elapsed())
            }
        });
        let active_sweep = self.periodic_sweep_due();
        let hibernate = self.hibernate_due();
        let blocking_release = self
            .publish
            .blocking_since
            .and_then(|since| BLOCKING_SHEET_TIMEOUT.checked_sub(since.elapsed()));
        let arriving_release = self.document.holds_paint_remaining();
        due.into_iter()
            .chain(loading_poll)
            .chain(decoding)
            .chain(frame)
            .chain(self.media.next_due)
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
            self.publish.said_wants_frame = false;
            return None;
        }
        if self.holds_paint_budget() {
            self.sync_images_incremental();
            return None;
        }
        let forced =
            std::mem::take(&mut self.publish.needs_publish) || !self.publish.has_published_snapshot;
        let ack = std::mem::take(&mut self.publish.ack_pending);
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
        let new_videos = self.sync_published_videos();
        let open_select = self.document.take_open_select();
        let gliding = self.layout.gliding();
        let wants_frame = self.document.wants_frame() || !gliding.is_empty();
        let flipped =
            std::mem::replace(&mut self.publish.said_wants_frame, wants_frame) != wants_frame;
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
            ime_rect,
            drop_effect: self.publish.drop_effect,
            display_list: Some(list),
            images,
            videos: Arc::clone(&self.media.published_videos),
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
