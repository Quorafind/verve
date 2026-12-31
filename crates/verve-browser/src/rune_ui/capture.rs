//! Rune 的脚本虚拟时间与 Verve 页面线程的实际时间分开。只在自动截取整窗时，
//! 从全部可见页面首次就绪开始计时。期间发生导航或尺寸变化会重置等待。
use super::Options;
use rune::{Tx, WakeKey};
use std::time::{Duration, Instant};
use verve_browser::shell::{frame::DEFAULT_SETTLE, journal::web_url};

impl Options {
    pub(super) fn capture_delay(&self) -> Duration {
        if !self.wait_for_page {
            return Duration::ZERO;
        }
        match self.settle_ms {
            Some(ms) => Duration::from_millis(ms.into()),
            None if self.launch.urls.first().is_some_and(|url| web_url(url)) => DEFAULT_SETTLE,
            None => Duration::ZERO,
        }
    }
}

#[derive(Default)]
pub(super) struct Capture {
    delay: Duration,
    ready_since: Option<Instant>,
}

impl Capture {
    pub(super) fn new(delay: Duration) -> Self {
        Self {
            delay,
            ready_since: None,
        }
    }

    pub(super) fn pending(&self) -> bool {
        !self.delay.is_zero()
    }

    fn remaining(&mut self, ready: bool, now: Instant) -> Option<Duration> {
        if !ready {
            self.ready_since = None;
            return None;
        }
        let since = self.ready_since.get_or_insert(now);
        Some(
            self.delay
                .saturating_sub(now.saturating_duration_since(*since)),
        )
    }

    pub(super) fn poll(&mut self, ready: bool, tx: &mut Tx) -> bool {
        const WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"snapshot"));
        let Some(left) = self.remaining(ready, Instant::now()) else {
            return false;
        };
        if !left.is_zero() {
            tx.wake_after_key(WAKE, left);
            return false;
        }
        self.delay = Duration::ZERO;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_a_second_document_restarts_capture_delay() {
        let mut capture = Capture::new(DEFAULT_SETTLE);
        let now = Instant::now();
        assert_eq!(capture.remaining(true, now), Some(DEFAULT_SETTLE));
        assert_eq!(capture.remaining(false, now + DEFAULT_SETTLE), None);
        assert_eq!(
            capture.remaining(true, now + DEFAULT_SETTLE),
            Some(DEFAULT_SETTLE)
        );
        assert_eq!(
            capture.remaining(true, now + 2 * DEFAULT_SETTLE),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn automatic_capture_distinguishes_network_pages_and_local_demos() {
        let parse = |args: &[&str]| Options::parse(args.iter().map(|s| s.to_string()));
        let delay = |args: &[&str]| parse(args).expect("parse").expect("run").capture_delay();
        assert_eq!(delay(&["--demo", "--snap", "a.png"]), Duration::ZERO);
        assert_eq!(delay(&["example.org", "--snap", "a.png"]), DEFAULT_SETTLE);
        assert_eq!(
            delay(&["example.org", "--snap", "a.png", "--settle-ms", "0"]),
            Duration::ZERO
        );
        assert_eq!(
            delay(&["example.org", "--snap", "a.png", "--script", "in.json"]),
            Duration::ZERO
        );
        assert!(parse(&["--snap", "a.png", "--settle-ms", "-1"]).is_err());
        assert!(parse(&["--settle-ms", "1"]).is_err());
    }
}
