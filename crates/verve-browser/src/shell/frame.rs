//! 页面线程只接受一条尚未确认的动画帧。窗口可用系统回调，
//! 无窗口或定时轮询的宿主也能使用同样的回执和超时规则。

use std::time::{Duration, Instant};
use verve_page::{PageInput, PageView};

use crate::page_guest::TabSession;

/// HTTP 页面加载后，截图前留给异步排版和首段动画的默认时间。
pub const DEFAULT_SETTLE: Duration = Duration::from_millis(350);

const STALL: Duration = Duration::from_millis(250);
const INTERVAL: Duration = Duration::from_millis(16);

#[derive(Default)]
pub struct FrameScheduler {
    wants_frame: bool,
    queued: bool,
    in_flight: Option<(u64, Instant)>,
    next_tick: Option<Instant>,
}

impl FrameScheduler {
    pub fn observe(&mut self, view: &PageView) {
        self.acknowledge(view.wants_frame, view.applied);
    }

    fn acknowledge(&mut self, wants_frame: bool, applied: u64) {
        self.wants_frame = wants_frame;
        if self.in_flight.is_some_and(|(job, _)| applied >= job) {
            self.in_flight = None;
        }
    }

    /// 页面线程随文档重建，作业编号从头计数。丢弃上一代的请求和回执，
    /// 由新线程发布的第一份视图决定是否调度动画。
    pub fn document_changed(&mut self) {
        *self = Self::default();
    }
    /// 返回 true 时，宿主需在下一次显示刷新时调用一次 dispatch。
    pub fn request(&mut self, now: Instant) -> bool {
        if self
            .in_flight
            .is_some_and(|(_, sent)| now.saturating_duration_since(sent) >= STALL)
        {
            self.in_flight = None;
        }
        if !self.wants_frame || self.queued || self.in_flight.is_some() {
            return false;
        }
        self.queued = true;
        true
    }

    pub fn dispatch(&mut self, tab: &TabSession) {
        self.send(Instant::now(), || {
            tab.send_input(PageInput::Frame { now: 0. })
        });
    }

    fn send(&mut self, now: Instant, submit: impl FnOnce() -> u64) {
        if std::mem::take(&mut self.queued) && self.wants_frame {
            let job = submit();
            self.in_flight = (job != 0).then_some((job, now));
        }
    }

    /// 定时宿主专用。页面回执会唤醒宿主，额外计时器只负责节流和超时恢复。
    pub fn tick(&mut self, tab: &TabSession) -> Option<Duration> {
        self.tick_at(Instant::now(), || {
            tab.send_input(PageInput::Frame { now: 0. })
        })
    }

    fn tick_at(&mut self, now: Instant, submit: impl FnOnce() -> u64) -> Option<Duration> {
        if !self.wants_frame {
            return None;
        }
        if let Some((_, sent)) = self.in_flight {
            let remaining = STALL.saturating_sub(now.saturating_duration_since(sent));
            if !remaining.is_zero() {
                return Some(remaining);
            }
        }
        if let Some(next) = self.next_tick.filter(|next| *next > now) {
            return Some(next - now);
        }
        if self.request(now) {
            self.send(now, submit);
            self.next_tick = Some(now + INTERVAL);
        }
        Some(if self.in_flight.is_some() {
            STALL
        } else {
            INTERVAL
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_callback_per_frame_and_acknowledgement() {
        let t = Instant::now();
        let mut frames = FrameScheduler::default();
        assert!(!frames.request(t));
        frames.acknowledge(true, 0);
        assert!(frames.request(t));
        assert!(!frames.request(t));
        frames.send(t, || 5);
        frames.acknowledge(true, 4);
        assert!(!frames.request(t));
        frames.acknowledge(true, 5);
        assert!(frames.request(t));
        frames.acknowledge(false, 5);
        frames.send(t, || panic!("已取消的动画不能发送帧"));
        frames.acknowledge(true, 5);
        assert!(frames.request(t));
    }

    #[test]
    fn timed_host_throttles_recovers_and_resets_on_navigation() {
        let t = Instant::now();
        let mut frames = FrameScheduler::default();
        assert_eq!(frames.tick_at(t, || 1), None);
        frames.acknowledge(true, 0);
        assert_eq!(frames.tick_at(t, || 1), Some(STALL));
        assert_eq!(
            frames.tick_at(t + INTERVAL, || panic!()),
            Some(STALL - INTERVAL)
        );
        assert_eq!(frames.tick_at(t + STALL, || 2), Some(STALL));
        frames.acknowledge(true, 2);
        assert_eq!(frames.tick_at(t + STALL, || panic!()), Some(INTERVAL));
        frames.document_changed();
        assert_eq!(frames.tick_at(t + STALL, || panic!()), None);
        frames.acknowledge(true, 0);
        assert_eq!(frames.tick_at(t + STALL, || 0), Some(INTERVAL));
        assert!(frames.in_flight.is_none());
    }

    #[test]
    fn new_document_drops_old_callback_and_unacknowledged_job() {
        let t = Instant::now();
        let mut frames = FrameScheduler::default();
        frames.acknowledge(true, 0);
        assert!(frames.request(t));
        frames.document_changed();
        frames.send(t, || panic!("旧文档的刷新回调必须作废"));
        assert!(!frames.request(t));
        frames.acknowledge(true, 0);
        assert!(frames.request(t));
        frames.send(t, || 900);
        frames.document_changed();
        frames.acknowledge(true, 1);
        assert!(frames.request(t));
    }
}
