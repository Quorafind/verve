//! Rune 后台标签生命周期。页面线程确认冻结后才丢弃，回收画面不改变导航和会话。

use std::time::{Duration, Instant};

use rune::{Tx, WakeKey};
use verve_browser::discard::{
    self, Candidate, MAX_LIVE_HIDDEN_TABS, Policy, SURFACE_RELEASE_DELAY,
};

use super::browser::Browser;

const BACKGROUND_WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"tab-idle"));
const WAKE_MARGIN: Duration = Duration::from_millis(50);

/// 隔离线程与媒体线程退出可能晚于丢弃操作。合并短时间内连续丢弃产生的回收任务。
fn purge_due(deadlines: &mut [Option<Instant>; 2], now: Instant, discarded: bool) -> bool {
    if discarded {
        *deadlines = [350, 1200].map(|ms| Some(now + Duration::from_millis(ms)));
        return true;
    }
    let mut due = false;
    for deadline in deadlines {
        if deadline.is_some_and(|at| at <= now) {
            *deadline = None;
            due = true;
        }
    }
    due
}

impl Browser {
    pub(super) fn poll_background(&mut self, tx: &mut Tx) -> bool {
        let now = Instant::now();
        let policy = Policy::default();
        let mut discarded = false;
        let mut released = false;
        let mut next = None;
        if self.tabs.len() > 1 && !self.is_little() {
            // 分屏和 Peek 的底页仍然可见，不能只比较活动标签索引。
            for index in 0..self.tabs.len() {
                let Some(since) = self.tabs[index].hidden_since else {
                    continue;
                };
                if index == self.active || self.model().tab_visible(index) {
                    continue;
                }
                let tab = &mut self.tabs[index];
                if tab.surface.snapshot.is_none()
                    && tab.surface.list.is_none()
                    && tab.surface.images.is_empty()
                    && tab.surface.videos.is_empty()
                    && tab.live.as_ref().is_none_or(|videos| videos.is_empty())
                    && !tab.pixels.ready()
                    && !tab.paint_failed
                {
                    continue;
                }
                let remaining =
                    SURFACE_RELEASE_DELAY.saturating_sub(now.saturating_duration_since(since));
                if remaining.is_zero() || tab.session.is_frozen() {
                    // 暂停的视频没有下一帧，释放前先归还已从直通通道取走的画面。
                    if let Some(videos) = &tab.live
                        && let Some(sink) = tab.session.live_videos_handle()
                    {
                        sink.restore_taken(|| videos.capture());
                    }
                    tab.new_document();
                    tab.session.reset_live_video_cursor();
                    released = true;
                } else {
                    next = Some(remaining.min(next.unwrap_or(remaining)));
                }
            }

            let scope = self.model();
            let tabs = self.tabs.iter().enumerate().map(|(i, tab)| {
                Candidate::new(
                    &tab.session,
                    tab.hidden_since.filter(|_| !scope.tab_visible(i)),
                )
            });
            let mut background = discard::candidates(now, self.active, tabs);
            for index in policy.pick_duplicates_capped(&background, MAX_LIVE_HIDDEN_TABS) {
                let tab = &mut self.tabs[index];
                // 只有已确认冻结的页能在这里被丢弃，其画面已在上面释放。
                discarded |= discard::freeze_or_discard(&mut tab.session);
            }
            if discarded {
                background.retain(|(tab, _)| !self.tabs[tab.index].session.is_discarded());
            }
            next = next
                .into_iter()
                .chain(policy.next_duplicates_due(&background, MAX_LIVE_HIDDEN_TABS))
                .min()
                .map(|delay| delay + WAKE_MARGIN);
        }

        if purge_due(&mut self.purge_deadline, now, discarded) || released {
            verve_page::allocator::purge();
        }
        // 只保留一个窗口级定时器。已请求冻结的候选由页面回执唤醒，不空转。
        let purge = self
            .purge_deadline
            .iter()
            .flatten()
            .map(|at| at.saturating_duration_since(now));
        if let Some(delay) = next.into_iter().chain(purge).min() {
            tx.wake_after_key(BACKGROUND_WAKE, delay);
        } else {
            tx.cancel_wake(BACKGROUND_WAKE);
        }
        discarded
    }
}

#[test]
fn purge_coalesces_retirements_and_fires_each_deadline_only_once() {
    let now = Instant::now();
    let mut pending = [None; 2];
    let mut poll =
        |ms, discarded| purge_due(&mut pending, now + Duration::from_millis(ms), discarded);
    assert!(!poll(0, false));
    assert!(poll(1, true));
    assert!(poll(2, true));
    assert!(!poll(351, false));
    assert!(poll(352, false));
    assert!(!poll(352, false));
    assert!(poll(1202, false));
    assert!(!poll(1203, false));
}
