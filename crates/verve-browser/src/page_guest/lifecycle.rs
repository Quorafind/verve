//! Isolate turn loop (`Guest`), idle/periodic GC sweeps, background hibernation, and frame publishing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::isolate::{Guest, InterruptHandle, Outbox};
use verve_page::PageView;

use super::{LoadingSweep, ResumeTurn, TabEvent, WebPageGuest};

/// Hidden tabs throttle script timers (`setTimeout`/`setInterval`) to 1 Hz.
const HIDDEN_BEAT: Duration = Duration::from_secs(1);
pub(super) const AUTO_FREEZE_DELAY: Duration = Duration::from_secs(30);
const FREEZE_RETRY_DELAY: Duration = Duration::from_secs(5);

/// Soft time budget for foreground `run_due` timers per isolate turn so heavy JS timer bursts
/// yield promptly to image loading, parallel decoding, and frame publishing.
const FOREGROUND_TIMER_BUDGET: Duration = Duration::from_millis(12);

/// Active pages with ongoing animations, `rAF`, or media playback still run a periodic GC +
/// detached-DOM sweep at this cadence so transient buffers, deserialized code-cache entries, and
/// detached nodes never accumulate into multi-dozen-megabyte sawtooth spikes.
const ACTIVE_SWEEP_INTERVAL: Duration = Duration::from_secs(6);

// 前台滚轮和页面滚动共用一次短暂避让。连续输入和重帧都以原截止为上限起点。
const SCROLL_SWEEP_QUIET: Duration = Duration::from_millis(200);
const SCROLL_SWEEP_MAX_DELAY: Duration = Duration::from_secs(2);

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
        let thawing = visible && self.lifecycle.frozen;
        if thawing {
            self.resume_frozen();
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
            self.lifecycle.loading_sweep = LoadingSweep::Initial;
            self.lifecycle.resume_turn = ResumeTurn::Normal;
            self.publish.pending_pointer_move = None;
            self.lifecycle
                .idle
                .hide(now, &mut self.images, self.runtime.context().heap_mut());
            self.lifecycle.hidden_since = Some(now);
            self.lifecycle.freeze_due = Some(now + AUTO_FREEZE_DELAY);
            self.lifecycle.automatic_freeze_disabled = false;
        } else {
            self.lifecycle.resume_turn = if thawing {
                ResumeTurn::Thawed
            } else {
                ResumeTurn::Shown
            };
            self.lifecycle.hidden_since = None;
            self.lifecycle.freeze_due = None;
            if std::mem::take(&mut self.lifecycle.hibernated) {
                // 深睡已清空启动缓存。仅消费重显前已到期的加载后清理，
                // 保留后续阶段和上次真实清理时间，后台新分配仍由周期回收兜底。
                while self.post_load_sweep_at().is_some_and(|due| due <= now) {
                    self.lifecycle.post_load_stage += 1;
                }
            }
            self.lifecycle
                .idle
                .resume_page(&self.document, &mut self.images);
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
        // freeze 回调也能改表单。先上报草稿，再允许宿主依据冻结回执卸载。
        if self.document.dom().has_form_draft() {
            self.pending_events.push(TabEvent::FormDraft {
                epoch: self.lifecycle.visibility_epoch,
            });
        }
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
        self.lifecycle.idle.note_activity();
    }

    fn can_idle_sweep(&self) -> bool {
        self.lifecycle.idle.can_sweep(&self.document, &self.layout) && self.media.next_due.is_none()
    }

    /// 仅在 can_idle_sweep 成立时查询。初次早休眠已包含完整清理，
    /// 等待期间只由 hibernate_due 唤醒，避免再安排一次零延迟 GC。
    pub(super) fn idle_sweep_delay(
        &self,
        now: Instant,
        pressure: verve_page::memory::Pressure,
    ) -> Option<Duration> {
        let hidden = self.document.is_hidden();
        #[cfg(feature = "renderer-process")]
        if hidden && self.lifecycle.release_hidden_early && !self.lifecycle.hibernated {
            return None;
        }
        let delay = self.lifecycle.idle.delay(hidden)?;
        // 长任务结束加载时，加载前累计的空闲时间可能已经到期。近期已完整回收过，
        // 则并入首次加载后清理。截止锚定加载结束，后续重帧不续期，也不跨过活动周期。
        if delay.is_zero()
            && !hidden
            && !self.stopped
            && pressure == verve_page::memory::Pressure::Normal
            && self.lifecycle.post_load_stage == 0
            && let Some(finished) = self.lifecycle.load_finished_at
            && self
                .lifecycle
                .last_heavy_turn
                .is_some_and(|t| t >= finished)
            && self.lifecycle.last_sweep < finished
            && let Some(due) = self.post_load_sweep_at()
            && due <= self.lifecycle.last_sweep + ACTIVE_SWEEP_INTERVAL
            && now < due
            && self.lifecycle.loading_sweep == LoadingSweep::Collected
        {
            return Some(due.duration_since(now));
        }
        Some(delay)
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
            false if self.lifecycle.release_hidden_early && !self.lifecycle.hibernated => self
                .lifecycle
                .idle
                .hibernate_after(Duration::from_millis(80)),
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
        // 深睡已执行完整清理。其他后台唤醒不能补跑调度器已忽略的过期清理。
        if self.lifecycle.hibernated {
            return None;
        }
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
        // 刚切回的连续输入可能分属多轮。只避让计划清理，不推迟活动页的周期回收。
        let resume = self.lifecycle.idle.after_resume(due).min(active);
        let scroll = self
            .lifecycle
            .last_scroll_input
            .map_or(due, |last_scroll_input| {
                due.max((last_scroll_input + SCROLL_SWEEP_QUIET).min(due + SCROLL_SWEEP_MAX_DELAY))
            });
        if self.lifecycle.post_load_stage == 0
            && let Some(last_heavy) = self.lifecycle.last_heavy_turn
        {
            let quiet = (last_heavy + HEAVY_SWEEP_QUIET).min(due + HEAVY_SWEEP_MAX_DELAY);
            return resume.max(scroll).max(quiet);
        }
        resume.max(scroll)
    }

    pub(super) fn periodic_sweep_due(&self, now: Instant) -> Option<Duration> {
        if self.defer_switch_sweep() {
            return None;
        }
        if self.can_idle_sweep() || (!self.lifecycle.idle.pending() && !self.document.is_hidden()) {
            return None;
        }
        let post_load = self.post_load_sweep_at();
        Some(
            self.periodic_sweep_at(post_load)
                .saturating_duration_since(now),
        )
    }

    fn defer_switch_sweep(&self) -> bool {
        #[cfg(feature = "renderer-process")]
        if self.lifecycle.release_hidden_early && self.lifecycle.idle.switching() {
            return !self.document.is_loading();
        }
        false
    }

    fn trim_background_caches(&mut self) {
        self.publish.synced_images_gen = u64::MAX;
        self.lifecycle.idle.hibernate_page(
            &self.document,
            &mut self.runtime,
            &mut self.layout,
            &mut self.images,
        );
        self.lifecycle.hibernated = true;
        self.lifecycle.last_sweep = Instant::now();
        self.lifecycle.last_webgl_check = self.lifecycle.last_sweep;
    }

    pub(super) fn sweep_after_turn(
        &mut self,
        now: Instant,
        elapsed: Duration,
        pressure: verve_page::memory::Pressure,
    ) {
        if pressure >= verve_page::memory::Pressure::Collect {
            self.lifecycle.last_scroll_input = None;
        }
        if !self.document.is_hidden() && elapsed >= HEAVY_TURN_THRESHOLD {
            self.lifecycle.last_heavy_turn = Some(now);
            // 超长任务可能一次越过周期清理的最晚期限。只给本次内容发布让路，
            // 不消费清理、不重置原截止时间，也不提前读取会推进发布版本的绘制列表。
            if self.lifecycle.loading_sweep != LoadingSweep::AfterPublish
                && pressure == verve_page::memory::Pressure::Normal
                && self.lifecycle.load_finished_at.is_none()
                && now >= self.periodic_sweep_at(None)
                && !self.stopped
                && self.document.is_loading()
                && !self.document.awaiting_commit()
                && !self.document.holds_paint()
                && self.document.has_pending_update()
            {
                self.lifecycle.loading_sweep = LoadingSweep::AfterPublish;
                return;
            }
        }
        self.maybe_idle_sweep_with_pressure(now, pressure);
    }

    #[cfg(test)]
    pub(super) fn maybe_idle_sweep(&mut self, now: Instant) {
        self.maybe_idle_sweep_with_pressure(now, verve_page::memory::Pressure::Normal);
    }

    fn maybe_idle_sweep_with_pressure(
        &mut self,
        now: Instant,
        pressure: verve_page::memory::Pressure,
    ) {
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
            self.lifecycle.idle.complete();
            return;
        }
        // 与 periodic_sweep_due 同时跳过待合并的普通 GC，避免零延迟轮询。
        if self.defer_switch_sweep() {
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
        // 发布后加载可能已结束，不能再等一个新的空闲窗口。
        let owed = self.lifecycle.loading_sweep == LoadingSweep::AfterPublish;
        let idle = self.can_idle_sweep();
        if !owed && idle && self.idle_sweep_delay(now, pressure) != Some(Duration::ZERO) {
            return;
        }
        let post_load = self.post_load_sweep_at();
        if owed || idle || now >= self.periodic_sweep_at(post_load) {
            // 两条路径都会完整清理文档。登记已到期的一轮，避免定时器唤醒后立即重复回收。
            // 前台空闲或播放动画时，首次窗口的后半段也可合并。后续截止时间保持不变。
            if post_load.is_some_and(|due| {
                now >= due
                    || (self.lifecycle.post_load_stage == 0
                        && due.duration_since(now) <= POST_LOAD_SWEEP_1 / 2
                        && !self.document.is_hidden()
                        && (idle || self.document.wants_frame()))
            }) {
                self.lifecycle.post_load_stage += 1;
            }
            if idle {
                self.lifecycle
                    .idle
                    .sweep_page(&self.document, &mut self.runtime);
            } else {
                self.runtime.flush_code_cache();
                self.document.sweep(&mut self.runtime);
                verve_page::allocator::purge();
            }
            self.lifecycle.last_sweep = Instant::now();
            self.lifecycle.loading_sweep =
                if self.lifecycle.load_finished_at.is_none() && !self.document.is_hidden() {
                    LoadingSweep::Collected
                } else {
                    LoadingSweep::Initial
                };
            if !idle {
                self.lifecycle.last_webgl_check = self.lifecycle.last_sweep;
            }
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

    pub(super) fn tick_with_memory_check(
        &mut self,
        check: impl FnOnce(&mut Self) -> verve_page::memory::Pressure,
    ) {
        if self.lifecycle.frozen {
            self.process_freeze_request();
            return;
        }
        let work_started = Instant::now();
        self.flush_viewport();
        self.flush_pointer_move();
        // 可见性作业与紧随的输入可能分属两轮。先交付布局与媒体状态；
        // 到期计时器和消息仍由下一轮处理，计划清理按独立截止时间唤醒。
        let resume_first_frame = std::mem::take(&mut self.lifecycle.resume_turn)
            != ResumeTurn::Normal
            && !self.document.is_hidden();
        if !resume_first_frame {
            self.drain_local_profile_events();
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
            if let Some(report) = self.find.refresh(&self.document, &mut self.layout) {
                self.pending_events.push(TabEvent::Found(report));
            }
        }
        self.note_layout_use();
        if self.document.is_hidden() && (self.images.pending() > 0 || self.images.release_due()) {
            self.images.poll_decoded();
        }
        let pressure = check(self);
        if pressure == verve_page::memory::Pressure::Critical
            && self.lifecycle.manual_freeze.is_none()
        {
            // 复用保活、手工解冻和重试保护，不直接丢弃任何标签。
            self.request_early_freeze();
        }
        self.process_freeze_request();
        if self.lifecycle.frozen || resume_first_frame {
            return;
        }
        let now = Instant::now();
        {
            let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::BrowserSweep);
            let previous = self.lifecycle.last_sweep;
            self.sweep_after_turn(now, now.duration_since(work_started), pressure);
            if self.lifecycle.last_sweep != previous
                && std::env::var_os("VERVE_TRACE_RECLAIM").is_some()
            {
                eprintln!(
                    "[tab-sweep] pid={} hidden={} hibernated={} stage={} turn_before_us={} sweep_us={}",
                    std::process::id(),
                    self.document.is_hidden(),
                    self.lifecycle.hibernated,
                    self.lifecycle.post_load_stage,
                    now.duration_since(work_started).as_micros(),
                    now.elapsed().as_micros(),
                );
            }
        }
        self.maybe_dump_memory(false);
    }
}

impl Guest for WebPageGuest {
    type View = PageView;
    type Event = TabEvent;

    fn tick(&mut self) {
        self.tick_with_memory_check(|page| {
            page.lifecycle.idle.relieve_pressure(
                &page.document,
                &mut page.runtime,
                &mut page.images,
            )
        });
    }

    fn next_due(&self) -> Option<Duration> {
        if self.lifecycle.manual_freeze.is_some() {
            return Some(Duration::ZERO);
        }
        if self.lifecycle.frozen {
            return None;
        }
        if self.lifecycle.loading_sweep == LoadingSweep::AfterPublish {
            return Some(Duration::ZERO);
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
            .then(|| self.idle_sweep_delay(Instant::now(), verve_page::memory::Pressure::Normal))
            .flatten();
        let active_sweep = self.periodic_sweep_due(Instant::now());
        let hibernate = self.hibernate_due();
        let blocking_release = self
            .publish
            .blocking_since
            .and_then(|since| BLOCKING_SHEET_TIMEOUT.checked_sub(since.elapsed()));
        let arriving_release = self.document.holds_paint_remaining();
        let find = (!self.document.is_hidden())
            .then(|| self.find.due(&self.layout))
            .flatten();
        due.into_iter()
            .chain(find)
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

    fn park<R>(&mut self, jobs: &std::sync::mpsc::Receiver<R>) -> Option<R> {
        // 只有通过保活检查并完成 freeze 事件的页面才能压缩。唤醒后先还原，再处理输入。
        if self.lifecycle.frozen && self.lifecycle.manual_freeze.is_none() {
            // SAFETY: 既已冻结，隔离线程在任务之间独占运行时，无 JS/JIT 或元素借用。
            unsafe { verve_page::memory::park(&mut self.runtime, jobs) }
        } else {
            jobs.recv().ok()
        }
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
        self.lifecycle.resume_turn = ResumeTurn::Normal;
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
        // 下拉框在按下鼠标时请求打开，松开时的更新不能把它挤掉，除非节点已经移出文档。
        newer.open_select = newer.open_select.or_else(|| {
            older.open_select.filter(|&node| {
                newer
                    .update
                    .as_ref()
                    .is_none_or(|update| update.snapshot.dom.is_connected(node))
            })
        });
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
