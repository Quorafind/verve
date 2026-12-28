//! Isolate turn loop (`Guest`), idle/periodic GC sweeps, background hibernation, and frame publishing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::isolate::{Guest, InterruptHandle, Outbox};
use verve_page::PageView;

use super::{TabEvent, WebPageGuest};

/// Hidden tabs throttle script timers (`setTimeout`/`setInterval`) to 1 Hz.
const HIDDEN_BEAT: Duration = Duration::from_secs(1);
pub(super) const AUTO_FREEZE_DELAY: Duration = Duration::from_secs(30);
const FREEZE_RETRY_DELAY: Duration = Duration::from_secs(5);

/// Soft time budget for foreground `run_due` timers per isolate turn so heavy JS timer bursts
/// yield promptly to image loading, parallel decoding, and frame publishing.
const FOREGROUND_TIMER_BUDGET: Duration = Duration::from_millis(12);

/// Quiet tabs run a one-shot GC + detached-DOM sweep + allocator purge after this delay.
const IDLE_SWEEP_DELAY: Duration = Duration::from_secs(2);

/// Active pages with ongoing animations, `rAF`, or media playback still run a periodic GC +
/// detached-DOM sweep at this cadence so transient buffers, deserialized code-cache entries, and
/// detached nodes never accumulate into multi-dozen-megabyte sawtooth spikes.
const ACTIVE_SWEEP_INTERVAL: Duration = Duration::from_secs(6);

// 只避让前台的计划清理，上限锚定原截止；连续滚轮不能无限推迟。
const WHEEL_SWEEP_QUIET: Duration = Duration::from_millis(200);
const WHEEL_SWEEP_MAX_DELAY: Duration = Duration::from_secs(2);

// 前台首次加载后清理在连续重帧/长任务（如框架水合与首屏入场动画）期间短暂避让，
// 上限锚定原截止，不推迟后台标签页或后续周期清理。
const HEAVY_TURN_THRESHOLD: Duration = Duration::from_millis(16);
const HEAVY_SWEEP_QUIET: Duration = Duration::from_millis(300);
const HEAVY_SWEEP_MAX_DELAY: Duration = Duration::from_secs(3);

/// First post-load cleanup delay: flushes startup bundles to the persistent code cache and marks
/// initialization-only `CodeBlock`s for aging.
const POST_LOAD_SWEEP_1: Duration = Duration::from_secs(2);

/// Second post-load cleanup delay: flushes asynchronous player/comment bundles and reclaims cold
/// startup `CodeBlock`s + `FeedbackVector`s before post-navigation memory plateaus.
const POST_LOAD_SWEEP_2: Duration = Duration::from_secs(6);

/// Third post-load cleanup delay: reclaims late-loading player/danmaku/recommendation chunks that
/// arrive 6–11 seconds after initial document load.
const POST_LOAD_SWEEP_3: Duration = Duration::from_secs(11);

/// Lightweight polling interval for releasing idle offscreen WebGL contexts (e.g. fingerprinting
/// canvases) so graphics driver heaps do not linger until the next full GC sweep.
const WEBGL_IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Hidden background tabs hibernate (release layout tree, decoded images, and transient caches)
/// once idle in the background for this duration.
pub(super) const HIBERNATE_DELAY: Duration = Duration::from_secs(3);

/// Maximum duration a hidden tab may defer hibernation while long-tail subresources or background
/// requests keep `Document::is_loading()` true.
const HIBERNATE_LOADING_CAP: Duration = Duration::from_secs(8);

/// Maximum duration to hold back paint while render-blocking `<head>` stylesheets load (or the
/// document is still being read: `Document::holds_paint`), preventing FOUC while guaranteeing
/// prompt progress when a third-party stylesheet server stalls.
const BLOCKING_SHEET_TIMEOUT: Duration = Duration::from_millis(1500);

/// Periodic interval for `VERVE_MEM_DUMP=1` per-page memory ledger output.
const MEM_DUMP_INTERVAL: Duration = Duration::from_secs(5);

/// Returns whether opt-in per-subsystem memory ledger logging (`VERVE_MEM_DUMP=1`) is enabled.
pub(crate) fn mem_dump_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("VERVE_MEM_DUMP").is_some_and(|v| !v.is_empty() && v != "0")
    })
}

impl WebPageGuest {
    pub(super) fn set_tab_visibility(&mut self, visible: bool, epoch: u64) {
        if epoch < self.lifecycle.visibility_epoch {
            return;
        }
        if (visible || epoch != self.lifecycle.visibility_epoch)
            && let Some((_, request_epoch)) = self.lifecycle.manual_freeze.take()
        {
            self.pending_events.push(TabEvent::ManualFreezeResult {
                epoch: request_epoch,
                accepted: false,
            });
        }
        self.lifecycle.visibility_epoch = epoch;
        if visible && self.lifecycle.frozen {
            self.resume_frozen();
            self.lifecycle.resume_first_frame = true;
        }
        let hidden = !visible;
        if self.document.is_hidden() == hidden {
            return;
        }
        let now = Instant::now();
        self.document.set_visibility(&mut self.runtime, hidden);
        self.images.set_hidden(hidden, now);
        self.media.backend.set_hidden(hidden);
        self.lifecycle.freeze_retry_after = None;
        if hidden {
            self.publish.pending_pointer_move = None;
            self.lifecycle.hidden_since = Some(now);
            self.lifecycle.freeze_due = Some(now + AUTO_FREEZE_DELAY);
            self.lifecycle.automatic_freeze_disabled = false;
        } else {
            self.lifecycle.hidden_since = None;
            self.lifecycle.freeze_due = None;
            self.lifecycle.hibernated = false;
            self.publish.needs_publish = true;
        }
    }

    pub(super) fn request_early_freeze(&mut self) {
        if self.document.is_hidden()
            && !self.lifecycle.frozen
            && !self.lifecycle.automatic_freeze_disabled
        {
            let now = Instant::now();
            self.lifecycle.freeze_due = Some(
                self.lifecycle
                    .freeze_retry_after
                    .map_or(now, |retry| retry.max(now)),
            );
        }
    }

    pub(super) fn set_manual_freeze(&mut self, frozen: bool) {
        self.lifecycle.manual_freeze = Some((frozen, self.lifecycle.visibility_epoch));
    }

    fn freeze_blocked(&self) -> bool {
        !self.document.is_hidden()
            || self.document.is_loading()
            || self.document.pending_loads() > 0
            || self.document.is_fullscreen()
            || self.document.media_blocks_freeze()
            || self.runtime.has_background_freeze_blockers()
            || self.pending_events.iter().any(|event| {
                matches!(
                    event,
                    TabEvent::NavigateRequest { .. } | TabEvent::ReloadRequest { .. }
                )
            })
    }

    fn resume_frozen(&mut self) {
        if !self.lifecycle.frozen {
            return;
        }
        self.lifecycle.frozen = false;
        self.document
            .dispatch_freeze_event(&mut self.runtime, false);
        self.pending_events.push(TabEvent::FreezeChanged {
            epoch: self.lifecycle.visibility_epoch,
            frozen: false,
        });
        self.flush_viewport();
        if let Some(dark) = self.lifecycle.deferred_color_scheme.take() {
            self.document.set_color_scheme(&mut self.runtime, dark);
        }
        for input in std::mem::take(&mut self.lifecycle.deferred_inputs) {
            self.apply_input(input);
        }
        self.publish.needs_publish = true;
        self.note_activity();
    }

    fn try_freeze(&mut self) -> bool {
        if self.lifecycle.frozen {
            return true;
        }
        self.collect_requests();
        if self.freeze_blocked() {
            return false;
        }
        self.document.dispatch_freeze_event(&mut self.runtime, true);
        self.collect_load_events();
        self.collect_requests();
        if self.freeze_blocked() {
            self.document
                .dispatch_freeze_event(&mut self.runtime, false);
            return false;
        }
        self.trim_background_caches();
        self.collect_load_events();
        self.collect_requests();
        if self.freeze_blocked() {
            self.document
                .dispatch_freeze_event(&mut self.runtime, false);
            return false;
        }
        self.lifecycle.frozen = true;
        self.lifecycle.freeze_due = None;
        self.publish.pending_pointer_move = None;
        self.pending_events.push(TabEvent::FreezeChanged {
            epoch: self.lifecycle.visibility_epoch,
            frozen: true,
        });
        self.maybe_dump_memory(true);
        true
    }

    fn defer_freeze(&mut self) {
        let retry = Instant::now() + FREEZE_RETRY_DELAY;
        self.lifecycle.freeze_retry_after = Some(retry);
        self.lifecycle.freeze_due = Some(
            self.lifecycle
                .freeze_due
                .map_or(retry, |due| due.max(retry)),
        );
    }

    fn process_freeze_request(&mut self) {
        if let Some((frozen, epoch)) = self.lifecycle.manual_freeze.take() {
            let accepted = if frozen {
                self.try_freeze()
            } else if self.document.is_hidden() {
                self.resume_frozen();
                self.lifecycle.automatic_freeze_disabled = true;
                self.lifecycle.freeze_due = None;
                true
            } else {
                false
            };
            self.pending_events
                .push(TabEvent::ManualFreezeResult { epoch, accepted });
            if frozen
                && !accepted
                && self.document.is_hidden()
                && !self.lifecycle.automatic_freeze_disabled
            {
                self.defer_freeze();
            }
            return;
        }
        if self
            .lifecycle
            .freeze_due
            .is_some_and(|due| Instant::now() >= due)
            && !self.lifecycle.automatic_freeze_disabled
            && !self.try_freeze()
        {
            self.defer_freeze();
        }
    }

    pub(super) fn maybe_dump_memory(&mut self, force: bool) {
        if !mem_dump_enabled() {
            return;
        }
        if !force && self.lifecycle.last_mem_dump.elapsed() < MEM_DUMP_INTERVAL {
            return;
        }
        self.lifecycle.last_mem_dump = Instant::now();
        let fields = self.memory_fields();
        let get = |key: &str| -> u64 {
            fields
                .iter()
                .find_map(|(k, v)| (*k == key).then_some(*v))
                .unwrap_or(0)
        };
        let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        let ext_mb = mb(verve::boa_engine::heap::thread_external_bytes() as u64);
        let hist = self.runtime.context().detailed_cell_histogram();
        let top_cells: Vec<String> = hist
            .iter()
            .take(10)
            .map(|(name, count, bytes)| {
                format!("{name}:{count}({:.1}MB)", *bytes as f64 / 1_048_576.0)
            })
            .collect();
        let (cb_comp, cb_lazy, cb_bytes) = self.runtime.context().code_block_memory_summary();
        #[cfg(feature = "jit")]
        let jit_str = {
            let jit = self.runtime.jit_stats();
            format!(
                " jit_live={:.1}MB({})",
                jit.live_code_bytes as f64 / 1_048_576.0,
                jit.live_functions
            )
        };
        #[cfg(not(feature = "jit"))]
        let jit_str = String::new();
        eprintln!(
            "[mem] url={} frozen={} gc_live={:.1}MB gc_old={:.1}MB immix_blk={}({:.1}MB) ext={:.1}MB cb={}/{}:{:.1}MB style={:.1}MB box={:.1}MB items={} shaped={:.1}MB img_src={:.1}MB img_dec={:.1}MB canvas_font_cache_bytes={} cc_pend={:.1}MB{} top=[{}]",
            self.url,
            self.lifecycle.frozen,
            mb(get("gc_bytes")),
            mb(get("gc_old_bytes")),
            get("gc_immix_blocks"),
            get("gc_immix_blocks") as f64 * 32.0 / 1024.0,
            ext_mb,
            cb_comp,
            cb_lazy,
            mb(cb_bytes as u64),
            mb(get("style_bytes")),
            mb(get("box_bytes")),
            get("items"),
            mb(get("shaped_run_bytes")),
            mb(get("image_source_bytes")),
            mb(get("img_decoded_bytes")),
            get("canvas_font_cache_bytes"),
            mb(get("cc_pending_bytes")),
            jit_str,
            top_cells.join(", "),
        );
        eprintln!(
            "[mem-detail] {}",
            self.runtime.context().detailed_offheap_summary()
        );
    }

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

    /// 仅在 can_idle_sweep 成立时查询。初次早休眠已包含完整清理，
    /// 等待期间只由 hibernate_due 唤醒，避免再安排一次零延迟 GC。
    fn idle_sweep_delay(&self) -> Option<Duration> {
        if !self.document.is_hidden() {
            return Some(IDLE_SWEEP_DELAY.saturating_sub(self.lifecycle.last_activity.elapsed()));
        }
        #[cfg(feature = "renderer-process")]
        if self.lifecycle.release_hidden_early && !self.lifecycle.hibernated {
            return None;
        }
        Some(Duration::ZERO)
    }

    /// Notes whether the layout was used (laid out, or asked for geometry) since the last look.
    fn note_layout_use(&mut self) {
        let uses = self.layout.uses();
        if uses != self.lifecycle.layout_uses {
            self.lifecycle.layout_uses = uses;
            self.lifecycle.layout_used_at = Instant::now();
        }
    }

    /// 隐藏后首次回收可重建缓存。后台脚本再次使用布局时仍保留完整的空闲期，
    /// 避免每次读取几何信息都重新布局。此处不改变脚本冻结和标签丢弃条件。
    pub(super) fn hibernate_due(&self) -> Option<Duration> {
        if !self.document.is_hidden() {
            return None;
        }
        let delay = match self.document.is_loading() {
            true => HIBERNATE_LOADING_CAP,
            // 独立进程的宿主表面已经释放，短暂等待可避免连续切换时立即重建。
            #[cfg(feature = "renderer-process")]
            false if self.lifecycle.release_hidden_early && !self.lifecycle.hibernated => {
                Duration::from_millis(80)
            }
            false => HIBERNATE_DELAY,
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

    fn post_load_sweep_at(&self) -> Option<Instant> {
        let finished = self.lifecycle.load_finished_at?;
        let delay = match self.lifecycle.post_load_stage {
            0 => POST_LOAD_SWEEP_1,
            1 => POST_LOAD_SWEEP_2,
            2 => POST_LOAD_SWEEP_3,
            _ => return None,
        };
        Some(finished + delay)
    }

    fn periodic_sweep_at(&self, post_load: Option<Instant>) -> Instant {
        let active = self.lifecycle.last_sweep + ACTIVE_SWEEP_INTERVAL;
        let due = post_load.map_or(active, |post_load| active.min(post_load));
        if self.document.is_hidden() {
            return due;
        }
        let due = self.lifecycle.last_wheel.map_or(due, |last_wheel| {
            due.max((last_wheel + WHEEL_SWEEP_QUIET).min(due + WHEEL_SWEEP_MAX_DELAY))
        });
        if self.lifecycle.post_load_stage == 0
            && let Some(last_heavy) = self.lifecycle.last_heavy_turn
        {
            return due.max((last_heavy + HEAVY_SWEEP_QUIET).min(due + HEAVY_SWEEP_MAX_DELAY));
        }
        due
    }

    pub(super) fn periodic_sweep_due(&self, now: Instant) -> Option<Duration> {
        if self.can_idle_sweep() || (self.lifecycle.idle_swept && !self.document.is_hidden()) {
            return None;
        }
        let post_load = if self.lifecycle.hibernated {
            None
        } else {
            self.post_load_sweep_at()
        };
        Some(
            self.periodic_sweep_at(post_load)
                .saturating_duration_since(now),
        )
    }

    fn trim_background_caches(&mut self) {
        self.layout.hibernate(&self.document);
        self.images.purge_hidden();
        self.publish.synced_images_gen = u64::MAX;
        self.runtime.flush_code_cache();
        self.document.release_transient_caches(&mut self.runtime);
        verve_page::allocator::purge();
        self.lifecycle.hibernated = true;
        self.lifecycle.last_sweep = Instant::now();
        self.lifecycle.last_webgl_check = self.lifecycle.last_sweep;
    }

    pub(super) fn maybe_idle_sweep(&mut self, now: Instant) {
        if !self.document.is_loading() && self.lifecycle.load_finished_at.is_none() {
            self.lifecycle.load_finished_at = Some(now);
        }
        if self.hibernate_due().is_some_and(|due| due.is_zero()) {
            if self.lifecycle.hibernated {
                self.layout.hibernate(&self.document);
                verve_page::allocator::purge();
                self.lifecycle.last_sweep = Instant::now();
            } else {
                self.trim_background_caches();
            }
            self.lifecycle.idle_swept = true;
            return;
        }
        if self.lifecycle.hibernated
            && self.document.is_hidden()
            && self.lifecycle.last_sweep.elapsed() >= ACTIVE_SWEEP_INTERVAL
        {
            // Background timers or delayed subresource callbacks may re-allocate JIT code,
            // decoded bytecode, or source buffers after the initial hibernation pass; re-compact
            // periodically so hidden tabs never bloat back up.
            self.trim_background_caches();
            return;
        }
        if self.can_idle_sweep() {
            if self.idle_sweep_delay() != Some(Duration::ZERO) {
                return;
            }
            self.runtime.flush_code_cache();
            self.document.sweep(&mut self.runtime);
            verve_page::allocator::purge();
            self.lifecycle.last_sweep = Instant::now();
            self.lifecycle.idle_swept = true;
            return;
        }
        let post_load = self.post_load_sweep_at();
        if now >= self.periodic_sweep_at(post_load) {
            // 前台动画持续运行时，活动页的定期清理可能撞上首次加载后清理。
            // 已进入首次窗口的后半段就合并这一轮，不推迟定期回收或后两次清理。
            if post_load.is_some_and(|due| {
                now >= due
                    || (self.lifecycle.post_load_stage == 0
                        && due.duration_since(now) <= POST_LOAD_SWEEP_1 / 2
                        && !self.document.is_hidden()
                        && self.document.wants_frame())
            }) {
                self.lifecycle.post_load_stage += 1;
            }
            self.runtime.flush_code_cache();
            self.document.sweep(&mut self.runtime);
            verve_page::allocator::purge();
            self.lifecycle.last_sweep = Instant::now();
            self.lifecycle.last_webgl_check = self.lifecycle.last_sweep;
            return;
        }
        if self.lifecycle.last_webgl_check.elapsed() >= WEBGL_IDLE_CHECK_INTERVAL {
            self.lifecycle.last_webgl_check = Instant::now();
            let released = self
                .document
                .release_idle_webgl(Duration::from_millis(1500), Duration::from_secs(5));
            if released > 0 {
                verve_page::allocator::purge();
            }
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
        let blocked = self.document.holds_paint();
        if blocked {
            let since = *self.publish.blocking_since.get_or_insert_with(Instant::now);
            if since.elapsed() < BLOCKING_SHEET_TIMEOUT {
                self.publish.needs_publish = true;
                return true;
            }
        }
        if verve::timing::enabled()
            && !self.publish.has_published_snapshot
            && let Some(since) = self.publish.blocking_since
        {
            let reason = if blocked { "timeout" } else { "ready" };
            crate::shell::frame::write_timing(format_args!(
                "[trace] paint_gate: reason={reason} held_ms={}",
                since.elapsed().as_millis()
            ));
        }
        if !blocked {
            self.publish.blocking_since = None;
        }
        false
    }

    fn prepare_frame_layout(&mut self) -> f64 {
        let start = verve_dom::img_trace::enabled().then(Instant::now);
        {
            let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::BrowserLayout);
            self.document.commit_canvases();
            self.document.ensure_layout();
            self.document.route_load_requests(&mut self.runtime);
        }
        start.map_or(0., |t| t.elapsed().as_secs_f64() * 1000.)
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
        if self.lifecycle.frozen {
            self.process_freeze_request();
            return;
        }
        let work_started = Instant::now();
        self.flush_viewport();
        self.flush_pointer_move();
        let resume_first_frame =
            std::mem::take(&mut self.lifecycle.resume_first_frame) && !self.document.is_hidden();
        if !resume_first_frame {
            let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::JsTimer);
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
        }
        {
            let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::JsLoad);
            self.document.pump_loads(&mut self.runtime);
        }
        self.serve_media();
        self.collect_load_events();
        // A hidden document skips the rendering steps, as in a browser: its resize and
        // intersection observers hear of changes once it is shown, rather than laying the page
        // out again every beat in the background (which also undid hibernation).
        if !self.document.is_hidden() {
            let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::BrowserLayout);
            self.document.deliver_layout(&mut self.runtime);
        }
        self.note_layout_use();
        self.process_freeze_request();
        if self.lifecycle.frozen || resume_first_frame {
            return;
        }
        let now = Instant::now();
        if !self.document.is_hidden() && now.duration_since(work_started) >= HEAVY_TURN_THRESHOLD {
            self.lifecycle.last_heavy_turn = Some(now);
        }
        {
            let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::BrowserSweep);
            self.maybe_idle_sweep(now);
        }
        self.maybe_dump_memory(false);
    }

    fn next_due(&self) -> Option<Duration> {
        if self.lifecycle.manual_freeze.is_some() {
            return Some(Duration::ZERO);
        }
        if self.lifecycle.frozen {
            return None;
        }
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
        let idle_sweep = self
            .can_idle_sweep()
            .then(|| self.idle_sweep_delay())
            .flatten();
        let active_sweep = self.periodic_sweep_due(Instant::now());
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
            .chain(
                self.lifecycle
                    .freeze_due
                    .map(|due| due.saturating_duration_since(Instant::now())),
            )
            .min()
    }

    fn drain(&mut self, out: &mut Outbox<TabEvent>) {
        if !self.lifecycle.frozen {
            self.collect_load_events();
            self.collect_requests();
        }
        for event in self.pending_events.drain(..) {
            out.push(event);
        }
    }

    fn publish(&mut self, applied: u64, _ran: bool) -> Option<PageView> {
        if self.lifecycle.frozen {
            return None;
        }
        self.lifecycle.resume_first_frame = false;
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
        let _pub_phase = crate::diag::enter(&self.diag, crate::diag::Phase::BrowserPublish);
        let lay_ms = self.prepare_frame_layout();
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

    fn merge_pending_view(newer: &mut PageView, older: &mut PageView) {
        // 每次跨文档导航都有独立的隔离线程和帧槽。仅确认输入或更新媒体的帧
        // 可以复用本槽尚未读走的 DOM，不能覆盖新快照、最新滚动量或作业编号。
        if newer.update.is_none() {
            newer.open_select = newer.open_select.or(older.open_select);
        }
        if newer.update.is_none() && older.update.is_some() {
            newer.update = older.update.take();
            newer.ime_rect = older.ime_rect;
        }
    }

    fn interrupt_handle(&mut self) -> Option<InterruptHandle> {
        Some(self.runtime.interrupt_handle())
    }

    fn needs_idle_poll(&self) -> bool {
        !self.lifecycle.frozen
    }

    fn shutdown(&mut self) {
        self.maybe_dump_memory(true);
        self.flush_and_trace();
        self.document.shutdown_webgl();
    }
}

#[cfg(test)]
mod coalescing;
