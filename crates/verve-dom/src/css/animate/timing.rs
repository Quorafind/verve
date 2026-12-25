//! Timing model types for CSS Transitions, CSS Animations, and Web Animations Level 1:
//! [`Direction`], [`Fill`], [`PlayState`], and [`Timing`].

use crate::css::easing::Easing;
use crate::css::interpolate::Composite;

/// Which way the iterations of an animation run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

impl Direction {
    /// The direction `animation-direction` or an `animate()` option names; `Normal` for any
    /// other word.
    pub(crate) fn from_name(name: &str) -> Self {
        match name.trim() {
            "reverse" => Self::Reverse,
            "alternate" => Self::Alternate,
            "alternate-reverse" => Self::AlternateReverse,
            _ => Self::Normal,
        }
    }

    /// Canonical CSS keyword for `AnimationEffect.getTiming().direction`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Reverse => "reverse",
            Self::Alternate => "alternate",
            Self::AlternateReverse => "alternate-reverse",
        }
    }
}

/// What an animation does before it begins and after it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fill {
    None,
    Forwards,
    Backwards,
    Both,
}

impl Fill {
    /// The fill mode `animation-fill-mode` or an `animate()` option names; `None` for any
    /// other word (`auto` too).
    pub(crate) fn from_name(name: &str) -> Self {
        match name.trim() {
            "forwards" => Self::Forwards,
            "backwards" => Self::Backwards,
            "both" => Self::Both,
            _ => Self::None,
        }
    }

    pub(crate) fn holds_after(self) -> bool {
        matches!(self, Self::Forwards | Self::Both)
    }

    pub(crate) fn holds_before(self) -> bool {
        matches!(self, Self::Backwards | Self::Both)
    }

    /// Canonical CSS keyword for `AnimationEffect.getTiming().fill`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Forwards => "forwards",
            Self::Backwards => "backwards",
            Self::Both => "both",
        }
    }
}

/// Where an animation stands, as `Animation.playState` says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlayState {
    /// Cancelled or newly constructed without `play()`: it applies nothing and has no time.
    Idle,
    Running,
    Paused,
    Finished,
}

impl PlayState {
    /// The word `playState` answers.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Finished => "finished",
        }
    }
}

/// When an animation goes, and how it moves along. Times are milliseconds.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Timing {
    /// How long one iteration lasts.
    pub(crate) duration: f64,
    /// How long it waits before the first.
    pub(crate) delay: f64,
    /// How long it holds after the active phase (`endDelay`).
    pub(crate) end_delay: f64,
    /// Where inside an iteration the animation starts (`iterationStart`).
    pub(crate) iteration_start: f64,
    /// How the progress of an iteration follows its time.
    pub(crate) easing: Easing,
    /// How many times it runs; infinite is `f64::INFINITY`.
    pub(crate) iterations: f64,
    pub(crate) direction: Direction,
    pub(crate) fill: Fill,
    pub(crate) composite: Composite,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            duration: 0.,
            delay: 0.,
            end_delay: 0.,
            iteration_start: 0.,
            easing: Easing::Linear,
            iterations: 1.,
            direction: Direction::Normal,
            fill: Fill::None,
            composite: Composite::Replace,
        }
    }
}

impl Timing {
    /// When it ends, from the start of its delay; infinite for one that never does.
    pub(crate) fn end(&self) -> f64 {
        (self.delay + self.active() + self.end_delay).max(0.)
    }

    /// How long it is active: all its iterations, without the delay.
    pub(crate) fn active(&self) -> f64 {
        if self.iterations == 0. || self.duration == 0. {
            0.
        } else {
            self.duration * self.iterations
        }
    }

    /// The progress within an iteration at `local`, `None` when it is applying nothing.
    pub(crate) fn progress(&self, local: f64) -> Option<f32> {
        if local < self.delay {
            return self.fill.holds_before().then(|| {
                let start = self.iteration_start.max(0.);
                self.iteration_progress(start.floor(), start.fract())
            });
        }
        let active = self.active();
        if local >= self.delay + active {
            if !self.fill.holds_after() {
                return None;
            }
            let total = self.iteration_start.max(0.) + self.iterations.max(0.);
            let whole = if total > 0. && total.fract() == 0. {
                (total - 1.).max(0.)
            } else {
                total.floor().max(0.)
            };
            let frac = if total > 0. && total.fract() == 0. {
                1.
            } else {
                total - whole
            };
            return Some(self.iteration_progress(whole, frac));
        }
        if self.duration <= 0. {
            return Some(1.);
        }
        let overall = self.iteration_start.max(0.) + (local - self.delay) / self.duration;
        let whole = overall.floor();
        Some(self.iteration_progress(whole, overall - whole))
    }

    fn iteration_progress(&self, iteration: f64, frac: f64) -> f32 {
        let odd = (iteration as i64) % 2 == 1;
        let reversed = match self.direction {
            Direction::Normal => false,
            Direction::Reverse => true,
            Direction::Alternate => odd,
            Direction::AlternateReverse => !odd,
        };
        self.easing
            .at(if reversed { 1. - frac } else { frac } as f32)
    }
}
