use super::{AnimationStore, PlayState};

impl AnimationStore {
    /// Pauses `id` where it stands.
    pub(crate) fn pause(&mut self, id: u32) {
        let now = self.now;
        if let Some(r) = self.find_mut(id).filter(|r| r.state == PlayState::Running) {
            (r.hold, r.start, r.state) = (Some(r.time(now)), None, PlayState::Paused);
        }
    }

    /// Plays `id` on from where it stands, from the start of what it plays towards when it had
    /// finished or was cancelled. It takes its place on the timeline at the next frame.
    pub(crate) fn play(&mut self, id: u32) {
        let now = self.now;
        let Some(r) = self.find_mut(id) else { return };
        let end = if r.timing.end().is_finite() {
            r.timing.end()
        } else {
            0.
        };
        let at = match r.state {
            PlayState::Finished | PlayState::Idle => {
                r.announced = false;
                if r.rate < 0. { end } else { 0. }
            }
            _ => r.time(now),
        };
        (r.hold, r.start, r.offset, r.state) = (None, None, at, PlayState::Running);
    }

    /// Changes how fast `id` goes from where it stands, at the next frame: `updatePlaybackRate()`
    /// and `reverse()`.
    pub(crate) fn update_rate(&mut self, id: u32, rate: f64) {
        let now = self.now;
        if let Some(r) = self.find_mut(id) {
            if r.hold.is_none() && r.state == PlayState::Running {
                (r.offset, r.start) = (r.time(now), None);
            }
            r.rate = rate;
        }
    }

    /// Changes how fast `id` goes, from where it stands now: the `playbackRate` setter.
    pub(crate) fn set_rate(&mut self, id: u32, rate: f64) {
        let now = self.now;
        if let Some(r) = self.find_mut(id) {
            if r.hold.is_none() && r.state == PlayState::Running {
                (r.offset, r.start) = (r.time(now), Some(now));
            }
            r.rate = rate;
        }
    }

    /// Moves `id` to `time` milliseconds into its effect: a running one goes on from there at
    /// the next frame, any other waits there, paused.
    pub(crate) fn seek(&mut self, id: u32, time: f64) {
        let now = self.now;
        let Some(r) = self.find_mut(id) else { return };
        if r.state == PlayState::Running {
            (r.offset, r.start, r.hold) = (time, Some(now), None);
        } else {
            (r.hold, r.state) = (Some(time), PlayState::Paused);
        }
        r.iteration = if r.timing.duration > 0. {
            ((time - r.timing.delay) / r.timing.duration)
                .floor()
                .max(0.)
        } else {
            0.
        };
    }

    /// Takes `id` to the end it plays towards, now. An animation that cannot finish returns false.
    pub(crate) fn finish(&mut self, id: u32) -> bool {
        let now = self.now;
        let Some(r) = self.find_mut(id) else {
            return false;
        };
        if r.rate >= 0. && !r.timing.end().is_finite() {
            return false;
        }
        if r.state != PlayState::Finished {
            let event = r.finish(now);
            self.events.push(event);
        }
        true
    }
}
