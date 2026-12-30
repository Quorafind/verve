//! Browser 和 Electron 共用的空闲回收。宿主只负责判定媒体、休眠等额外约束。

use std::time::{Duration, Instant};

use crate::{
    PageImages, PageLayout,
    memory::{self, Monitor, Pressure},
};
use verve::{
    Runtime,
    boa_heap::{DEFAULT_MAX_POOLED_BLOCKS, Heap},
};
use verve_dom::Document;

// 刚回前台又切走，给下一次切换留一个前台空闲周期。从隐藏时计时，
// 保活脚本与解码回调不重置它。首次隐藏和长时间使用后的隐藏照常清理。
const SWITCH_INTERVAL: Duration = Duration::from_secs(2);

/// 有活动时重新计时，每段空闲最多清理一次。完成后不再唤醒事件循环。
pub struct IdleSweep {
    since: Option<Instant>,
    pressure: Monitor,
    hibernated: bool,
    resumed: Option<Instant>,
    switching: bool,
}

impl IdleSweep {
    pub fn new(now: Instant) -> Self {
        Self {
            since: Some(now),
            pressure: Monitor::default(),
            hibernated: false,
            resumed: None,
            switching: false,
        }
    }

    pub fn note_activity(&mut self) {
        self.since = Some(Instant::now());
    }

    pub fn pending(&self) -> bool {
        self.since.is_some()
    }

    pub fn can_sweep(&self, document: &Document, layout: &PageLayout) -> bool {
        self.pending() && !document.is_loading() && !document.wants_frame() && !layout.has_glides()
    }

    pub fn delay(&self, hidden: bool) -> Option<Duration> {
        self.since.map(|since| {
            if hidden {
                Duration::ZERO
            } else {
                Duration::from_secs(2).saturating_sub(since.elapsed())
            }
        })
    }

    /// 后台休眠已包含完整回收时，直接消费本次空闲机会。
    pub fn complete(&mut self) {
        self.since = None;
    }

    /// 可见性事件已交付。仅在无压力的冷恢复中，让小图解码与首次布局重叠。
    pub fn resume_page(&mut self, document: &Document, images: &mut PageImages) {
        if self.hibernated && self.pressure.level() == Pressure::Normal {
            images.resume_decoding(document);
        }
        self.resume();
    }

    fn resume(&mut self) {
        self.hibernated = false;
        self.switching = false;
        self.resumed = Some(Instant::now());
        self.since = self.resumed;
    }

    /// 短时来回切换，复用现有布局和视口内解码图，重显仍经过正常失效检查。
    pub fn hide(&mut self, now: Instant, images: &mut PageImages, heap: &mut Heap) {
        self.switching = self
            .resumed
            .take()
            .is_some_and(|shown| now.saturating_duration_since(shown) < SWITCH_INTERVAL)
            && self.pressure.level() == Pressure::Normal;
        if self.switching {
            images.trim_cache(false);
            return;
        }

        // 默认年轻代回收可留下最多 32 MiB 全空块。首次或久留后隐藏时
        // 归还超出常规热池的部分，不提前做完整 GC，也不碰仍有对象的块。
        let before = heap.stats().immix_blocks;
        if before <= DEFAULT_MAX_POOLED_BLOCKS {
            return;
        }
        static TRACE: std::sync::LazyLock<bool> =
            std::sync::LazyLock::new(|| std::env::var_os("VERVE_TRACE_RECLAIM").is_some());
        let start = (*TRACE).then(Instant::now);
        heap.trim_free_pools(DEFAULT_MAX_POOLED_BLOCKS);
        if let Some(start) = start {
            let released = before.saturating_sub(heap.stats().immix_blocks);
            eprintln!(
                "[hide-pool] pid={} blocks={} elapsed_us={}",
                std::process::id(),
                released,
                start.elapsed().as_micros(),
            );
        }
    }

    pub fn switching(&self) -> bool {
        self.switching && !self.hibernated
    }

    /// 重显后让首批输入避开加载后清理。反复切换最多从原截止推迟一个切换周期。
    pub fn after_resume(&self, due: Instant) -> Instant {
        if self.pressure.level() == Pressure::Normal
            && let Some(shown) = self.resumed
        {
            return due.max((shown + SWITCH_INTERVAL).min(due + SWITCH_INTERVAL));
        }
        due
    }

    /// 相对首次隐藏的等待期。显式冻结直接调用 hibernate_page，无需等待。
    pub fn hibernate_after(&self, normal: Duration) -> Duration {
        if self.pressure.level() >= Pressure::Collect {
            Duration::ZERO
        } else if self.switching() {
            normal.max(SWITCH_INTERVAL)
        } else {
            normal
        }
    }

    pub fn hibernated(&self) -> bool {
        self.hibernated
    }

    /// 两端共用一次后台清理。可见性与保活条件由调用方确认。
    pub fn hibernate_page(
        &mut self,
        document: &Document,
        runtime: &mut Runtime,
        layout: &mut PageLayout,
        images: &mut PageImages,
    ) {
        let trace = std::env::var_os("VERVE_TRACE_RECLAIM").is_some();
        let before = trace.then(|| (Instant::now(), runtime.heap_stats()));
        layout.hibernate(document);
        let decoded = images.hibernate();
        runtime.flush_code_cache();
        document.release_transient_caches(runtime);
        memory::trim_unused(runtime);
        crate::allocator::purge();
        self.hibernated = true;
        self.switching = false;
        self.complete();
        if let Some((start, previous)) = before {
            let after = runtime.heap_stats();
            eprintln!(
                "[hibernate] pid={} live={} full={} gc_us={} total_us={} decoded={decoded}",
                std::process::id(),
                previous.live_bytes,
                after
                    .full_collections
                    .saturating_sub(previous.full_collections),
                after
                    .total_pause
                    .saturating_sub(previous.total_pause)
                    .as_micros(),
                start.elapsed().as_micros(),
            );
        }
    }

    /// 轻压只归还可重建的缓存。继续上升时优先后台深度清理，
    /// 在临界压力下允许活动页于当前任务结束后做完整回收。
    pub fn relieve_pressure(
        &mut self,
        document: &Document,
        runtime: &mut Runtime,
        images: &mut PageImages,
    ) -> Pressure {
        let level = self.pressure.poll();
        if level == Pressure::Normal {
            return level;
        }
        self.switching = false;
        let hidden = document.is_hidden();
        let decoded = images.trim_cache(hidden && level >= Pressure::Collect);
        // 隐藏后的首次深度清理本身已包含 GC，避免同一轮连做两次。
        let collect = (!hidden
            || self.hibernated
            || document.is_loading()
            || document.media_blocks_freeze()
            || document.is_fullscreen())
            && (level == Pressure::Critical
                || (level == Pressure::Collect
                    && (hidden || (!document.is_loading() && !document.wants_frame()))));
        if collect {
            self.sweep_page(document, runtime);
            memory::trim_unused(runtime);
        } else {
            runtime.context().heap_mut().trim_free_pools(0);
            crate::allocator::purge();
        }
        if std::env::var_os("VERVE_TRACE_RECLAIM").is_some() {
            eprintln!(
                "[reclaim] pid={} level={level:?} hidden={hidden} gc={collect} decoded={decoded}",
                std::process::id()
            );
        }
        level
    }

    /// 文档清理已触发完整 GC。只归还剩余的空闲块，避免马上再跑一次 GC。
    pub fn sweep_page(&mut self, document: &Document, runtime: &mut Runtime) {
        runtime.flush_code_cache();
        document.sweep(runtime);
        runtime.context().heap_mut().trim_free_pools(0);
        crate::allocator::purge();
        self.complete();
    }

    /// 应用主线程没有 DOM，仍使用相同的空闲计时和堆回收钩子。
    pub fn sweep_runtime(&mut self, runtime: &mut Runtime) {
        runtime.run_microtasks();
        runtime.trim_idle_memory();
        crate::allocator::purge();
        self.complete();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_grace_only_applies_after_a_quick_return_and_yields_to_pressure() {
        let normal = Duration::from_millis(80);
        let mut idle = IdleSweep::new(Instant::now());
        let mut images = PageImages::new();
        let mut heap = Heap::new();
        idle.hide(Instant::now(), &mut images, &mut heap);
        assert_eq!(idle.hibernate_after(normal), normal);
        idle.resume();
        let now = idle.resumed.unwrap() + SWITCH_INTERVAL;
        idle.hide(now, &mut images, &mut heap);
        assert_eq!(idle.hibernate_after(normal), normal);
        idle.resume();
        let now = idle.resumed.unwrap();
        idle.hide(now, &mut images, &mut heap);
        idle.note_activity();
        assert_eq!(idle.hibernate_after(normal), SWITCH_INTERVAL);
        idle.pressure.update(85, 100, now);
        assert_eq!(idle.hibernate_after(normal), Duration::ZERO);
        idle.resume();
        assert!(!idle.switching());
    }

    #[test]
    fn long_visible_hide_returns_only_excess_empty_blocks_without_collecting() {
        let mut heap = Heap::new();
        let live = heap.alloc_managed_raw(42_u32);
        for _ in 0..(DEFAULT_MAX_POOLED_BLOCKS + 2) * verve::boa_heap::BLOCK_SIZE / 1024 {
            heap.alloc_managed_raw([0_u8; 1024]);
        }
        heap.collect_minor(&[live]);
        let before = heap.stats();
        assert!(before.immix_blocks > DEFAULT_MAX_POOLED_BLOCKS + 1);

        let mut idle = IdleSweep::new(Instant::now());
        let mut images = PageImages::new();
        idle.resume();
        idle.hide(idle.resumed.unwrap(), &mut images, &mut heap);
        assert_eq!(heap.stats().immix_blocks, before.immix_blocks);
        idle.resume();
        let now = idle.resumed.unwrap() + SWITCH_INTERVAL;
        idle.hide(now, &mut images, &mut heap);
        let after = heap.stats();
        assert_eq!(after.immix_blocks, DEFAULT_MAX_POOLED_BLOCKS + 1);
        assert_eq!(after.collections, before.collections);
        assert_eq!(after.live_bytes, before.live_bytes);
        assert!(heap.verify(&[live]).is_ok());
        heap.trim_free_pools(0);
        assert_eq!(heap.stats().immix_blocks, 1);
    }

    #[test]
    fn a_quiet_period_arms_only_one_sweep() {
        let mut idle = IdleSweep::new(Instant::now() - Duration::from_secs(3));
        assert_eq!(idle.delay(false), Some(Duration::ZERO));
        idle.complete();
        assert!(!idle.pending());
        assert_eq!(idle.delay(false), None);
        assert_eq!(idle.delay(true), None);
        idle.note_activity();
        assert!(idle.delay(false).is_some_and(|delay| !delay.is_zero()));
        assert_eq!(idle.delay(true), Some(Duration::ZERO));
    }
}
