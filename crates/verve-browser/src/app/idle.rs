//! 后台标签的回收，以及前台空闲后归还绘制缓存和分配器内存。

use std::time::{Duration, Instant};

use gpui::{Context, Window};

use super::BrowserWindow;
use crate::discard::{self, Background, MAX_LIVE_HIDDEN_TABS};

/// Foreground idle delay before returning undrawn/retired sprite-atlas textures and UI allocator
/// pages back to the OS.
const UI_IDLE_TRIM_DELAY: Duration = Duration::from_secs(2);

/// Periodic UI-thread allocator purge cadence during continuous foreground activity (such as live
/// video playback where frames keep arriving faster than [`UI_IDLE_TRIM_DELAY`]).
const UI_ACTIVE_PURGE_INTERVAL: Duration = Duration::from_secs(5);

impl BrowserWindow {
    pub(super) fn collect_discard_candidates(&self, now: Instant) -> Vec<(Background, bool)> {
        let sessions: Vec<_> = self.tabs.iter().map(|tab| tab.session.borrow()).collect();
        let tabs = self
            .tabs
            .iter()
            .zip(&sessions)
            .map(|(tab, session)| discard::Candidate::new(session, tab.hidden_since));
        discard::candidates(now, self.active, tabs)
    }

    /// Discards the background tabs the [`Policy`] picks, and sets a wake-up for when the next
    /// one is due. Answers whether it discarded any.
    pub(super) fn discard_background_tabs(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let now = Instant::now();
        let background = self.collect_discard_candidates(now);
        let to_discard = self
            .discard
            .pick_duplicates_capped(&background, MAX_LIVE_HIDDEN_TABS);
        let mut discarded = false;
        for index in to_discard {
            let tab = &mut self.tabs[index];
            if discard::freeze_or_discard(&mut tab.session.borrow_mut()) {
                tab.surface_released = true;
                tab.view.update(cx, |v, _| v.release_surface(window));
                discarded = true;
            }
        }
        if discarded {
            verve_page::allocator::purge();
            self.schedule_deferred_purge(cx);
        }
        let rest: Vec<_> = background
            .into_iter()
            .filter(|(tab, _)| !self.tabs[tab.index].session.borrow().is_discarded())
            .collect();
        if let Some(due) = self
            .discard
            .next_duplicates_due(&rest, MAX_LIVE_HIDDEN_TABS)
        {
            self.wake_discard_after(due, cx);
        }
        discarded
    }

    /// Records foreground UI activity and schedules a debounced idle cache trim.
    pub(super) fn note_ui_activity(&mut self, cx: &mut Context<Self>) {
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
    pub(super) fn trim_ui_if_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    /// Wakes the window `due` from now to look at the background tabs again, unless an earlier
    /// wake-up is already set.
    pub(super) fn wake_discard_after(&mut self, due: Duration, cx: &mut Context<Self>) {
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
}
