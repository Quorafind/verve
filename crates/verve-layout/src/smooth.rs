//! Chromium's smooth wheel, fitted to Electron 39.8.10 on Windows (ten 100 px notches 120 ms apart:
//! 27, 70, 122, 165 ... every ~60 ms, 1000 at 1.38 s), not copied from its source. A segment lasts
//! `sqrt(distance) / 60` s and eases as a cubic Hermite from the speed the container had; a notch on
//! the way starts a segment from where it is, at that speed. The renderer moves a container by it a
//! frame at a time and the shell predicts with the same curve ([`Glides`]).

use std::collections::HashMap;
use std::time::Instant;

use verve_dom::NodeId;

/// One segment of a container's scroll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Smooth {
    pub from: [f32; 2],
    pub to: [f32; 2],
    secs: f32,
    /// The starting speed in distances per segment, at most 3: it never overshoots.
    slope: f32,
}

impl Smooth {
    /// From `from` to `to`, starting at `speed` pixels per second towards it.
    pub fn new(from: [f32; 2], to: [f32; 2], speed: f32) -> Self {
        let distance = (to[0] - from[0]).hypot(to[1] - from[1]);
        let secs = distance.sqrt() / 60.;
        let slope = if distance > 0. {
            (speed * secs / distance).clamp(0., 3.)
        } else {
            0.
        };
        Self {
            from,
            to,
            secs,
            slope,
        }
    }

    /// Whether it has arrived `t` seconds in.
    pub fn done(&self, t: f32) -> bool {
        t >= self.secs
    }

    /// How far along it is and how fast, as shares of the distance, `t` seconds in.
    fn ease(&self, t: f32) -> (f32, f32) {
        let x = if self.secs > 0. {
            (t / self.secs).clamp(0., 1.)
        } else {
            1.
        };
        let y = (x * x * x - 2. * x * x + x) * self.slope + 3. * x * x - 2. * x * x * x;
        (y, (1. - x) * (self.slope + x * (6. - 3. * self.slope)))
    }

    /// Where it is `t` seconds in.
    pub fn at(&self, t: f32) -> [f32; 2] {
        let y = self.ease(t).0;
        if self.done(t) {
            return self.to;
        }
        [0, 1].map(|axis| self.from[axis] + (self.to[axis] - self.from[axis]) * y)
    }

    /// The segment that goes on from here, `t` seconds in, to `to`.
    pub fn retarget(&self, t: f32, to: [f32; 2]) -> Self {
        let (here, (_, rate)) = (self.at(t), self.ease(t));
        let was = [self.to[0] - self.from[0], self.to[1] - self.from[1]];
        let go = [to[0] - here[0], to[1] - here[1]];
        let length = go[0].hypot(go[1]);
        // The speed it has towards the new target.
        let speed = if length > 0. && self.secs > 0. {
            (was[0] * go[0] + was[1] * go[1]) * rate / (self.secs * length)
        } else {
            0.
        };
        Self::new(here, to, speed)
    }
}

/// The containers a mouse wheel is easing, each along a [`Smooth`]. The renderer and the shell keep
/// one each and start a segment at the instant the shell stamped the notch with (one process, one
/// clock), so both follow one function of time.
#[derive(Default)]
pub struct Glides(HashMap<NodeId, Glide>);

struct Glide {
    curve: Smooth,
    since: Instant,
    /// The last time it was stepped: a notch never starts a segment before it, so a container
    /// does not go back.
    stepped: Instant,
    /// Where the last step left the container.
    set: [f32; 2],
}

impl Glides {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The containers that glide.
    pub fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.0.keys().copied()
    }

    /// Where `node` is going, if it glides.
    pub fn target(&self, node: NodeId) -> Option<[f32; 2]> {
        self.0.get(&node).map(|glide| glide.curve.to)
    }

    /// Ends the glides `keep` does not say yes to.
    pub fn retain(&mut self, mut keep: impl FnMut(NodeId) -> bool) {
        self.0.retain(|&node, _| keep(node));
    }

    pub fn end(&mut self, node: NodeId) {
        self.0.remove(&node);
    }

    /// Ends the glides of containers that are not where the last step left them (`here` says
    /// where they are): a script, a reveal or a touchpad scrolled them, and what they did stays.
    pub fn settle(&mut self, here: impl Fn(NodeId) -> [f32; 2]) {
        self.0.retain(|&node, glide| here(node) == glide.set);
    }

    /// A notch stamped `stamp` takes `node`, at `here`, to `to`: on from where the segment it is on
    /// has it, or from rest.
    pub fn aim(&mut self, node: NodeId, here: [f32; 2], to: [f32; 2], stamp: Instant) {
        let glide = match self.0.remove(&node) {
            Some(was) => {
                let at = stamp.max(was.stepped);
                let curve = was.curve.retarget((at - was.since).as_secs_f32(), to);
                Glide {
                    curve,
                    since: at,
                    stepped: at,
                    set: was.set,
                }
            }
            None => Glide {
                curve: Smooth::new(here, to, 0.),
                since: stamp,
                stepped: stamp,
                set: here,
            },
        };
        self.0.insert(node, glide);
    }

    /// Moves each glide to where its curve has it at `now`: the containers and their offsets to
    /// set. A glide that arrives ends with this step.
    pub fn step(&mut self, now: Instant) -> Vec<(NodeId, [f32; 2])> {
        let mut steps = Vec::new();
        self.0.retain(|&node, glide| {
            let t = now.saturating_duration_since(glide.since).as_secs_f32();
            glide.stepped = glide.stepped.max(now);
            glide.set = glide.curve.at(t);
            steps.push((node, glide.set));
            !glide.curve.done(t)
        });
        steps
    }

    /// The container is at `at` after a step (it was clamped to what it can scroll).
    pub fn landed(&mut self, node: NodeId, at: [f32; 2]) {
        if let Some(glide) = self.0.get_mut(&node) {
            glide.set = at;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Where ten notches of 100 px, `0.12` s apart and the first `delay` s after the start, have a
    /// container `sample` s after the start.
    fn ten_notches(delay: f32, sample: f32) -> f32 {
        let start = Instant::now();
        let at = |secs: f32| start + Duration::from_secs_f32(secs);
        let mut glides = Glides::default();
        for notch in 0..10 {
            let when = delay + notch as f32 * 0.12;
            if when > sample {
                break;
            }
            let to = [0., (notch + 1) as f32 * 100.];
            glides.aim(1, [0.; 2], to, at(when));
        }
        glides.step(at(sample)).first().map_or(0., |step| step.1[1])
    }

    /// Electron 39.8.10 on Windows (`wheel-curve.ps1`, ten `WM_MOUSEWHEEL` notches of
    /// 100 px 120 ms apart, `scrollTop` sampled every ~60 ms) read 27, 70, 122, 165 and reached
    /// 1000 at 1.38 s, against 1.14 s for an instant wheel. With the notches 50 ms after the start
    /// and the samples at 100, 160, 220 and 280 ms the model is within 7 px of each (6.3 at most). It
    /// arrives about 50 ms before Electron does; the real window with its frame and input delays
    /// reads 1000 at about 1.40 s.
    #[test]
    fn ten_notches_follow_what_electron_measured() {
        for (at, measured) in [(0.1, 27.), (0.16, 70.), (0.22, 122.), (0.28, 165.)] {
            let got = ten_notches(0.05, at);
            assert!((got - measured).abs() < 7., "{at}: {got} for {measured}");
        }
        assert!((ten_notches(0.05, 0.9) - ten_notches(0.05, 0.84) - 50.).abs() < 6.);
        assert!(ten_notches(0.05, 1.2) < 1000. && ten_notches(0.05, 1.33) == 1000.);
    }

    #[test]
    fn a_segment_goes_straight_to_its_target_without_overshooting() {
        let curve = Smooth::new([0., 10.], [0., 110.], 0.);
        let mut last = 10.;
        for step in 0..=20 {
            let y = curve.at(step as f32 * 0.01)[1];
            assert!((last..=110.).contains(&y), "{step}: {y}");
            last = y;
        }
        assert_eq!(curve.at(1.), [0., 110.]);
        // A fast start towards a nearer target still ends there.
        let again = curve.retarget(0.08, [0., 130.]);
        assert!((0..=30).all(|s| again.at(s as f32 * 0.01)[1] <= 130.));
        assert_eq!(again.at(1.), [0., 130.]);
    }

    #[test]
    fn a_notch_never_takes_a_container_back_and_one_that_was_moved_ends_the_glide() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut glides = Glides::default();
        glides.aim(1, [0.; 2], [0., 100.], at(0));
        let mut last = 0.;
        // A frame at 10 ms, then a notch stamped before it (the page ran the frame first), then
        // frames: the offsets never go down.
        for (ms, notch) in [
            (10, false),
            (12, true),
            (14, false),
            (30, false),
            (200, true),
        ] {
            if notch {
                glides.aim(1, [0.; 2], [0., 200.], at(ms - 8));
            }
            let steps = glides.step(at(ms));
            let y = steps[0].1[1];
            assert!(y >= last, "{ms} ms: {y} after {last}");
            last = y;
        }
        // Someone else scrolled it: `settle` ends the glide, and the offset they set stays.
        glides.settle(|_| [0., last + 3.]);
        assert!(glides.is_empty());
        glides.aim(1, [0.; 2], [0., 100.], at(300));
        glides.step(at(310));
        glides.landed(1, [0., 5.]);
        glides.settle(|_| [0., 5.]);
        assert_eq!(glides.target(1), Some([0., 100.]));
    }
}
