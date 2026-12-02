//! `VERVE_FRAME_STATS=1`: the window draws frames one after the other and logs, every
//! [`REPORT_EVERY`] frames, the median and the 95th percentile of how long a frame took to build
//! and how far apart frames came. A frame is built from the start of its prepaint (the hitboxes
//! of the page) to the end of its paint.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

/// Whether `VERVE_FRAME_STATS` is set, for the timers below to cost nothing when it is not.
static ON: AtomicBool = AtomicBool::new(false);

/// What the shell's OS thread spent its time on, in microseconds, since the last frame ended: the
/// pump's turns, the plan's builds, the wheel's handler.
static BUSY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// What a [`Timer`] adds its time to.
#[derive(Clone, Copy)]
pub(crate) enum Busy {
    /// `Shell::process`: messages, views handed over.
    Pump = 0,
    /// `DomState::plan`: the display list cut to the window.
    Plan = 1,
    /// `wheel::turned`.
    Wheel = 2,
}

/// Adds the time from its making to its drop to a [`Busy`] total, when the stats are on.
pub(crate) struct Timer(Option<(Busy, Instant)>);

impl Timer {
    pub(crate) fn start(what: Busy) -> Self {
        Self(ON.load(Ordering::Relaxed).then(|| (what, Instant::now())))
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some((what, began)) = self.0 {
            let us = u64::try_from(began.elapsed().as_micros()).unwrap_or(u64::MAX);
            BUSY[what as usize].fetch_add(us, Ordering::Relaxed);
        }
    }
}

/// How many frames the stats take between lines.
const REPORT_EVERY: usize = 240;

/// How long frames took to build and how far apart they came.
pub(crate) struct FrameStats {
    began: Option<Instant>,
    last: Option<Instant>,
    built: Vec<f32>,
    apart: Vec<f32>,
}

impl FrameStats {
    /// The stats `VERVE_FRAME_STATS` asks for, if it is set.
    pub(crate) fn from_env() -> Option<Self> {
        std::env::var_os("VERVE_FRAME_STATS").map(|_| Self {
            began: {
                ON.store(true, Ordering::Relaxed);
                None
            },
            last: None,
            built: Vec::new(),
            apart: Vec::new(),
        })
    }

    /// A frame begins to be built.
    pub(crate) fn begin(&mut self) {
        self.began = Some(Instant::now());
    }

    /// The frame that began last was built.
    pub(crate) fn end(&mut self) {
        let Some(began) = self.began.take() else {
            return;
        };
        self.built.push(began.elapsed().as_secs_f32() * 1000.);
        let busy = BUSY.each_ref().map(|us| us.swap(0, Ordering::Relaxed));
        if let Some(last) = self.last.replace(began) {
            let apart = (began - last).as_secs_f32() * 1000.;
            self.apart.push(apart);
            // A gap of more than one and a half 60 Hz intervals: what the OS thread did in it.
            if apart > 25. {
                verve_electron::log::stderr_line(format_args!(
                    "slow frame: apart {apart:.1} ms, built {:.1} ms; since the frame before, pump {:.1} ms, plan {:.1} ms, wheel {:.1} ms",
                    self.built.last().copied().unwrap_or_default(),
                    busy[0] as f32 / 1000.,
                    busy[1] as f32 / 1000.,
                    busy[2] as f32 / 1000.,
                ));
            }
        }
        if self.built.len() >= REPORT_EVERY {
            verve_electron::log::stderr_line(format_args!(
                "frames: {} built p50 {:.2} ms p95 {:.2} ms, apart p50 {:.2} ms p95 {:.2} ms",
                self.built.len(),
                percentile(&mut self.built, 0.5),
                percentile(&mut self.built, 0.95),
                percentile(&mut self.apart, 0.5),
                percentile(&mut self.apart, 0.95),
            ));
            self.built.clear();
            self.apart.clear();
        }
    }
}

/// The value `share` of the way up the sorted values, `0` for none.
pub(crate) fn percentile(values: &mut [f32], share: f32) -> f32 {
    values.sort_by(f32::total_cmp);
    match values.len() {
        0 => 0.,
        n => values[((n - 1) as f32 * share).round() as usize],
    }
}

#[cfg(test)]
mod tests {
    use super::percentile;

    #[test]
    fn the_median_and_the_95th_percentile_of_a_hundred_values() {
        let mut values: Vec<f32> = (1..=100).rev().map(|n| n as f32).collect();
        assert_eq!(percentile(&mut values, 0.5), 51.);
        assert_eq!(percentile(&mut values, 0.95), 95.);
        assert_eq!(percentile(&mut [], 0.5), 0.);
    }
}
