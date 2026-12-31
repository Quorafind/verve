//! 只在宿主保留本次导航的数字和固定分类。复制报告不能等待页面、读取 JS 或收集浏览记录。
use std::cell::Cell;
use std::fmt::Write;
use std::time::Instant;

use super::{Renderer, TabSession};
use crate::diag::Phase;

#[derive(Default)]
struct Peak {
    count: u64,
    last_ms: u64,
    max_ms: u64,
}

impl Peak {
    fn add(&mut self, ms: u64) {
        self.count = self.count.saturating_add(1);
        self.last_ms = ms;
        self.max_ms = self.max_ms.max(ms);
    }
}

struct Slow {
    phase: Phase,
    durations: Peak,
    received_ms: u64,
}

pub(super) struct Feedback {
    started: Instant,
    commit: Option<u64>,
    dom: Option<u64>,
    load: Option<u64>,
    failure: Option<i32>,
    first_frame: Option<u64>,
    last_frame: Option<u64>,
    frames: u64,
    requested: bool,
    frame_interval: Peak,
    // 连续滚轮输入只等待第一条未见到对应页面帧的序号。合并的输入不反复重置等待时长。
    pending_input: Cell<Option<(u64, Instant)>>,
    input_to_frame: Peak,
    // 每类至多一项。只在首次出现慢阶段时分配，绝不保留渲染器提供的文本。
    slow: Vec<Slow>,
    frozen: Option<Box<str>>,
}

impl Default for Feedback {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            commit: None,
            dom: None,
            load: None,
            failure: None,
            first_frame: None,
            last_frame: None,
            frames: 0,
            requested: false,
            frame_interval: Peak::default(),
            pending_input: Cell::default(),
            input_to_frame: Peak::default(),
            slow: Vec::new(),
            frozen: None,
        }
    }
}

fn ms(start: Instant, now: Instant) -> u64 {
    now.saturating_duration_since(start).as_millis() as u64
}

fn value(n: Option<u64>) -> String {
    n.map_or_else(|| "n/a".into(), |n| n.to_string())
}

impl Feedback {
    pub(super) fn pause(&mut self) {
        self.requested = false;
        self.pending_input.set(None);
    }

    pub(super) fn input(&self, serial: u64) {
        if self.pending_input.get().is_none() {
            self.pending_input.set(Some((serial, Instant::now())));
        }
    }

    pub(super) fn frame(&mut self, applied: u64, wants_frame: bool, now: Instant) {
        let at = ms(self.started, now);
        self.first_frame.get_or_insert(at);
        if let Some(last) = self.last_frame.replace(at)
            && self.requested
        {
            self.frame_interval.add(at.saturating_sub(last));
        }
        self.requested = wants_frame;
        self.frames = self.frames.saturating_add(1);
        if let Some((serial, sent)) = self.pending_input.get()
            && applied >= serial
        {
            self.pending_input.set(None);
            self.input_to_frame.add(ms(sent, now));
        }
    }

    pub(super) fn event(&mut self, event: &super::TabEvent) {
        use super::TabEvent;
        match event {
            TabEvent::Committed { .. } => {
                self.commit
                    .get_or_insert(self.started.elapsed().as_millis() as u64);
            }
            TabEvent::DomContentLoaded => {
                self.dom
                    .get_or_insert(self.started.elapsed().as_millis() as u64);
            }
            TabEvent::LoadFinished => self.load = Some(self.started.elapsed().as_millis() as u64),
            TabEvent::LoadFailed { code, .. } => self.failure = Some(*code),
            TabEvent::SlowPhase { phase, elapsed_ms } => self.slow(*phase, *elapsed_ms),
            _ => {}
        }
    }

    fn slow(&mut self, phase: Phase, elapsed_ms: u32) {
        if phase == Phase::Idle || elapsed_ms < 50 {
            return;
        }
        let received_ms = self.started.elapsed().as_millis() as u64;
        if let Some(stats) = self.slow.iter_mut().find(|s| s.phase == phase) {
            stats.durations.add(u64::from(elapsed_ms));
            stats.received_ms = received_ms;
        } else {
            let mut durations = Peak::default();
            durations.add(u64::from(elapsed_ms));
            self.slow.push(Slow {
                phase,
                durations,
                received_ms,
            });
        }
    }

    fn describe(&self, output: &mut String, now: Instant) {
        let age = ms(self.started, now);
        let _ = writeln!(
            output,
            "navigation_ms={age} commit_ms={} dom_content_loaded_ms={} load_ms={} load_error={}",
            value(self.commit),
            value(self.dom),
            value(self.load),
            self.failure
                .map_or_else(|| "none".into(), |code| code.to_string())
        );
        let _ = writeln!(
            output,
            "frames_received={} first_frame_ms={} last_frame_ago_ms={} requested_intervals={} max_interval_ms={}",
            self.frames,
            value(self.first_frame),
            value(self.last_frame.map(|t| age.saturating_sub(t))),
            self.frame_interval.count,
            value((self.frame_interval.count > 0).then_some(self.frame_interval.max_ms))
        );
        let pending = self.pending_input.get().map(|(_, start)| ms(start, now));
        let input = &self.input_to_frame;
        let _ = writeln!(
            output,
            "input_to_frame samples={} last_ms={} max_ms={} pending_ms={}",
            input.count,
            value((input.count > 0).then_some(input.last_ms)),
            value((input.count > 0).then_some(input.max_ms)),
            value(pending)
        );
        let longest = self.slow.iter().max_by_key(|s| s.durations.max_ms);
        let _ = writeln!(
            output,
            "completed_slow_phases threshold_ms=50 longest={} peak_ms={}",
            longest.map_or("none_observed", |s| s.phase.as_str()),
            value(longest.map(|s| s.durations.max_ms))
        );
        for stage in &self.slow {
            let d = &stage.durations;
            let _ = writeln!(
                output,
                "  {} count={} max_ms={} last_ms={} received_ago_ms={}",
                stage.phase.as_str(),
                d.count,
                d.max_ms,
                d.last_ms,
                age.saturating_sub(stage.received_ms)
            );
        }
    }
}

impl TabSession {
    /// A bounded, local-only report. No renderer round trip, URLs, titles, input or console text.
    pub fn feedback_report(&self) -> String {
        match &self.feedback.frozen {
            Some(saved) => saved.to_string(),
            None => self.describe_document(false),
        }
    }

    #[cfg(feature = "renderer-process")]
    pub(super) fn freeze_feedback(&mut self) {
        if self.feedback.frozen.is_none() {
            self.feedback.frozen = Some(self.describe_document(true).into_boxed_str());
        }
    }

    fn describe_document(&self, exited: bool) -> String {
        let state = if exited || self.crashed {
            "renderer_exited"
        } else if self.discarded {
            "discarded"
        } else if self.loading {
            "loading"
        } else if self.feedback.failure.is_some() {
            "load_failed"
        } else if self.renderer.is_none() {
            "no_renderer"
        } else {
            "loaded"
        };
        let (width, height, scale) = self.viewport;
        let mut report = String::with_capacity(850);
        #[cfg(feature = "renderer-process")]
        let backend = crate::page_guest::process::backend_label();
        #[cfg(not(feature = "renderer-process"))]
        let backend = "local";
        let _ = writeln!(
            report,
            "Verve Browser feedback v1\nversion={} os={} arch={} jit_build={}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            cfg!(feature = "jit")
        );
        let _ = writeln!(
            report,
            "state={state} backend={backend} generation={} visible={} viewport={width:.0}x{height:.0} scale={scale:.2} zoom_pct={}",
            self.generation, self.visible, self.zoom
        );
        match &self.renderer {
            #[cfg(feature = "renderer-process")]
            Some(Renderer::Process(process)) => {
                let _ = writeln!(report, "renderer=process {}", process.feedback_snapshot());
            }
            Some(Renderer::Local(_)) => report.push_str("renderer=local\n"),
            None => report.push_str("renderer=unavailable\n"),
        }
        self.feedback.describe(&mut report, Instant::now());
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn feedback_does_not_count_idle_or_background_as_a_frame_stall() {
        let mut stats = Feedback::default();
        let at = stats.started;
        stats.frame(1, false, at);
        stats.frame(2, true, at + Duration::from_secs(60));
        stats.frame(3, true, at + Duration::from_millis(60_022));
        stats.pause();
        stats.frame(4, false, at + Duration::from_secs(600));
        assert_eq!(stats.frame_interval.count, 1);
        assert_eq!(stats.frame_interval.max_ms, 22);
        assert_eq!(stats.first_frame, Some(0));
    }

    #[test]
    fn feedback_waits_for_the_first_pending_input_and_resets_on_hide() {
        let mut stats = Feedback::default();
        stats.input(7);
        let (_, start) = stats.pending_input.get().unwrap();
        stats.input(9);
        stats.frame(6, false, start + Duration::from_millis(15));
        assert_eq!(stats.pending_input.get(), Some((7, start)));
        stats.frame(8, false, start + Duration::from_millis(73));
        assert_eq!(stats.input_to_frame.last_ms, 73);
        stats.input(10);
        stats.pause();
        stats.frame(10, false, start + Duration::from_secs(20));
        assert_eq!(stats.input_to_frame.count, 1);
    }

    #[test]
    fn feedback_is_bounded_and_ignores_page_controlled_text() {
        let mut stats = Feedback::default();
        stats.event(&super::super::TabEvent::LoadFailed {
            url: "https://private.invalid/?key=secret".into(),
            code: -118,
            description: "private message".into(),
        });
        stats.slow(Phase::Idle, u32::MAX);
        stats.slow(Phase::BrowserLayout, 49);
        for _ in 0..10_000 {
            stats.slow(Phase::JsTimer, 50);
        }
        stats.slow(Phase::BrowserLayout, 130);
        stats.slow(Phase::BrowserLayout, 54);
        let mut out = String::new();
        stats.describe(&mut out, Instant::now());
        assert!(out.contains("load_error=-118"));
        assert!(out.contains("longest=browser::layout peak_ms=130"));
        assert!(out.contains("browser::layout count=2 max_ms=130 last_ms=54"));
        assert!(out.contains("count=10000"));
        assert!(!out.contains("private"));
        assert!(!out.contains("secret"));
        assert_eq!(stats.slow.len(), 2);
        assert!(out.len() < 1024);
    }
}
