//! Transitions and animations (CSS Transitions 1, CSS Animations 1, Web Animations 1): what a
//! property's value is between the two the cascade gives it, and the events that mark the way.
//!
//! The timeline lives in the document's state and moves a frame at a time, so `getComputedStyle`
//! reads the value of the moment and the events fall on the frame they belong to. Nothing here
//! runs unless something animates: the store is empty, and a restyle looks only at the nodes it
//! restyled. What a script asks of an animation (play it, move it, change its rate) takes effect
//! at the next frame, as it does in a browser, so it does not depend on when the last one was.

use std::collections::HashMap;
use std::sync::Arc;

mod declared;
mod keyframes;
mod scroll;

use declared::{
    CssAnimation, animations, discrete_transition_value, dom_depth, has_font_relative_unit,
    inherits_transitioning_property, resolved_transition_value, transitions,
};
pub(crate) use keyframes::Keyframes;
pub use scroll::{ScrollAnimSpec, ScrollAxis, ScrollSource, ScrollTimeline};

use super::calc::length;
use super::cascade::{Computed, Style, starting_style_of};
use super::easing::Easing;
use super::interpolate::{
    Composite, can_interpolate_property, interpolate_property, is_not_animatable,
};
use super::pseudo::{PseudoBox, PseudoElement};
use super::shorthand::expansion as shorthand_expansion;
use super::styler::Styler;
use super::values::ROOT_FONT_SIZE;
use crate::dom::{Dom, NodeId};

pub(crate) type RestartInputs<'a> = (
    &'a HashMap<NodeId, Option<Arc<Style>>>,
    &'a HashMap<(NodeId, PseudoElement), PseudoBox>,
    &'a Computed,
);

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

    fn holds_after(self) -> bool {
        matches!(self, Self::Forwards | Self::Both)
    }

    fn holds_before(self) -> bool {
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
    /// Cancelled: it applies nothing and has no time.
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

/// What an animation drives.
enum Drives {
    Transition {
        property: String,
        from: String,
        to: String,
        allow_discrete: bool,
    },
    Animation {
        name: String,
        keyframes: Arc<Keyframes>,
        /// How it moves from one keyframe to the next, when the keyframe says nothing.
        interval: Easing,
        /// Optional scroll-driven timeline (`animation-timeline: scroll(...)`).
        timeline: Option<ScrollTimeline>,
    },
    Script {
        keyframes: Arc<Keyframes>,
    },
}

/// One transition or animation, running or kept after it ended.
pub(crate) struct Running {
    pub(crate) id: u32,
    pub(crate) node: NodeId,
    /// `None` for the element itself, `Some(Before | After)` for a generated pseudo-element.
    pub(crate) pseudo: Option<PseudoElement>,
    drives: Drives,
    pub(crate) timing: Timing,
    /// The time on the timeline `offset` was the animation's own; `None` while it waits for the
    /// next frame to say, or while it is held.
    pub(crate) start: Option<f64>,
    /// How far into its effect it was at `start`, or where it waits to begin.
    pub(crate) offset: f64,
    /// Where a paused or finished animation stands.
    pub(crate) hold: Option<f64>,
    /// How fast it goes: `-1` for one played in reverse.
    pub(crate) rate: f64,
    pub(crate) state: PlayState,
    /// The element's own style, for the parts a keyframe leaves out.
    base: Arc<Style>,
    /// Whether it has ever been given a place on the timeline.
    begun: bool,
    /// Whether its start has been announced.
    announced: bool,
    /// The iteration last announced, for `animationiteration`.
    iteration: f64,
}

impl Running {
    /// `propertyName` for a transition, `animationName` for an animation.
    pub(crate) fn name(&self) -> &str {
        match &self.drives {
            Drives::Transition { property, .. } => property,
            Drives::Animation { name, .. } => name,
            Drives::Script { .. } => "",
        }
    }

    /// Whether a script made it, with `element.animate()`.
    pub(crate) fn is_script(&self) -> bool {
        matches!(self.drives, Drives::Script { .. })
    }

    /// Whether it is a CSS transition.
    pub(crate) fn is_transition(&self) -> bool {
        matches!(self.drives, Drives::Transition { .. })
    }

    /// Whether this animation is driven by a scroll timeline instead of wall-clock time.
    pub(crate) fn is_scroll_driven(&self) -> bool {
        matches!(
            self.drives,
            Drives::Animation {
                timeline: Some(_),
                ..
            }
        )
    }

    /// Whether this animation is waiting for its first frame anchor (`Animation.pending`).
    pub(crate) fn is_pending(&self) -> bool {
        self.state == PlayState::Running && self.start.is_none()
    }

    /// Pseudo-element selector string for `KeyframeEffect.pseudoElement`, if any.
    pub(crate) fn pseudo_text(&self) -> Option<&'static str> {
        match self.pseudo {
            Some(PseudoElement::Before) => Some("::before"),
            Some(PseudoElement::After) => Some("::after"),
            _ => None,
        }
    }

    /// Snapshot of keyframes for `KeyframeEffect.prototype.getKeyframes()`.
    pub(crate) fn keyframes_snapshot(&self) -> Vec<keyframes::KeyframeSnapshot> {
        match &self.drives {
            Drives::Transition {
                property, from, to, ..
            } => vec![
                (0., vec![(property.clone(), from.clone())], None, None),
                (1., vec![(property.clone(), to.clone())], None, None),
            ],
            Drives::Animation { keyframes, .. } | Drives::Script { keyframes } => {
                keyframes.raw_frames()
            }
        }
    }

    /// Replaces the keyframes of a script animation (`KeyframeEffect.prototype.setKeyframes`).
    pub(crate) fn set_keyframes(&mut self, keyframes: Arc<Keyframes>) {
        if let Drives::Script { keyframes: slot } = &mut self.drives {
            *slot = keyframes;
        }
    }

    /// Milliseconds into its effect at `now`: where it stands, a held one where it is held.
    pub(crate) fn time(&self, now: f64) -> f64 {
        match (self.hold, self.start) {
            (Some(held), _) => held,
            (None, Some(start)) => self.offset + (now - start) * self.rate,
            (None, None) => self.offset,
        }
    }

    /// The time it has been active at `time`, the delay and the end left out: what the events
    /// call `elapsedTime`.
    fn active_at(&self, time: f64) -> f64 {
        let active = self.timing.active();
        (time - self.timing.delay).clamp(0., if active.is_finite() { active } else { f64::MAX })
    }

    /// How long it had been active when it began, if its delay was negative.
    fn head_start(&self) -> f64 {
        let active = self.timing.active();
        (-self.timing.delay).clamp(0., if active.is_finite() { active } else { f64::MAX })
    }

    /// Whether it has got to the end it plays towards.
    fn is_over(&self, now: f64) -> bool {
        let time = self.time(now);
        if self.rate < 0. {
            time <= 0.
        } else {
            self.rate > 0. && self.timing.iterations.is_finite() && time >= self.timing.end()
        }
    }

    fn iteration_at(&self, now: f64) -> f64 {
        let active = self.time(now) - self.timing.delay;
        if active <= 0.
            || !active.is_finite()
            || self.timing.duration <= 0.
            || !self.timing.duration.is_finite()
        {
            return 0.;
        }
        let raw = (active / self.timing.duration).floor();
        if raw.is_finite() { raw.max(0.) } else { 0. }
    }

    /// The properties it sets at `now`.
    fn values(
        &self,
        now: f64,
        registered: &crate::fxhash::FxHashMap<String, String>,
    ) -> Option<Style> {
        if self.state == PlayState::Idle {
            return None;
        }
        let progress = self.timing.progress(self.time(now))?;
        match &self.drives {
            Drives::Transition {
                property,
                from,
                to,
                allow_discrete,
            } => {
                let mut style = Style::new();
                let value = if property.starts_with("--") {
                    if let Some(syntax) = registered.get(property) {
                        keyframes::interpolate_registered_custom(syntax, from, to, progress)
                    } else {
                        if progress < 0.5 { from } else { to }.clone()
                    }
                } else if *allow_discrete && !can_interpolate_property(property, from, to) {
                    discrete_transition_value(property, from, to, progress)
                } else {
                    interpolate_property(property, from, to, progress)
                };
                style.insert(property.clone(), value);
                Some(style)
            }
            Drives::Animation {
                keyframes,
                interval,
                ..
            } => Some(keyframes.style_at_with_registered(
                &self.base,
                progress,
                interval,
                self.timing.composite,
                registered,
            )),
            Drives::Script { keyframes } => Some(keyframes.style_at_with_registered(
                &self.base,
                progress,
                &Easing::Linear,
                self.timing.composite,
                registered,
            )),
        }
    }

    /// Where it is in the order the cascade gives animations: transitions under CSS animations
    /// under a script's.
    fn layer(&self) -> u8 {
        match self.drives {
            Drives::Transition { .. } => 0,
            Drives::Animation { .. } => 1,
            Drives::Script { .. } => 2,
        }
    }

    /// An event of its own at `now`, `elapsed` ms into its active time.
    fn event(&self, kind: EventKind, elapsed: f64, now: f64) -> Event {
        Event {
            id: self.id,
            node: self.node,
            pseudo: self.pseudo,
            kind,
            name: self.name().to_owned(),
            elapsed,
            time: self.time(now),
            script: self.is_script(),
            silent: false,
        }
    }

    /// The kind of event that tells it ended.
    fn ending(&self) -> EventKind {
        match self.drives {
            Drives::Transition { .. } => EventKind::TransitionEnd,
            Drives::Animation { .. } => EventKind::AnimationEnd,
            Drives::Script { .. } => EventKind::Finish,
        }
    }

    /// The kind of event that tells it was cancelled.
    fn cancelled(&self) -> EventKind {
        match self.drives {
            Drives::Transition { .. } => EventKind::TransitionCancel,
            Drives::Animation { .. } => EventKind::AnimationCancel,
            Drives::Script { .. } => EventKind::Cancel,
        }
    }
}

/// Something an animation has to tell the document about.
pub(crate) struct Event {
    /// The animation it is about, so its object can hear of it and its `finished` settle.
    pub(crate) id: u32,
    pub(crate) node: NodeId,
    /// `Some(Before | After)` when this event originated from a pseudo-element animation.
    pub(crate) pseudo: Option<PseudoElement>,
    pub(crate) kind: EventKind,
    /// `propertyName` for a transition, `animationName` for an animation.
    pub(crate) name: String,
    /// `elapsedTime`, in milliseconds: how long the animation had been active, which leaves its
    /// delay out.
    pub(crate) elapsed: f64,
    /// Where the animation stood, in milliseconds: its `currentTime`.
    pub(crate) time: f64,
    /// Whether it is a script's animation, whose events are the `Animation` object's own.
    pub(crate) script: bool,
    /// Whether nobody is to be told but whoever waits on `finished`: its element is gone.
    pub(crate) silent: bool,
}

/// What happened to an animation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EventKind {
    TransitionRun,
    TransitionStart,
    TransitionEnd,
    TransitionCancel,
    AnimationStart,
    AnimationIteration,
    AnimationEnd,
    AnimationCancel,
    /// A script animation finished: `finish` on its object.
    Finish,
    /// A script animation was cancelled: `cancel` on its object.
    Cancel,
}

impl EventKind {
    /// Whether it is a `TransitionEvent`.
    pub(crate) fn is_transition(self) -> bool {
        matches!(
            self,
            Self::TransitionRun
                | Self::TransitionStart
                | Self::TransitionEnd
                | Self::TransitionCancel
        )
    }

    /// The class of the event object: `TransitionEvent`, `AnimationEvent`, or a plain `Event`.
    pub(crate) fn class(self) -> &'static str {
        match self {
            _ if self.is_transition() => "TransitionEvent",
            Self::Finish | Self::Cancel => "Event",
            _ => "AnimationEvent",
        }
    }

    /// The event's `type`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::TransitionRun => "transitionrun",
            Self::TransitionStart => "transitionstart",
            Self::TransitionEnd => "transitionend",
            Self::TransitionCancel => "transitioncancel",
            Self::AnimationStart => "animationstart",
            Self::AnimationIteration => "animationiteration",
            Self::AnimationEnd => "animationend",
            Self::AnimationCancel => "animationcancel",
            Self::Finish => "finish",
            Self::Cancel => "cancel",
        }
    }

    /// How it settles the `finished` promise of its animation; `None` leaves it be.
    pub(crate) fn settles(self) -> Option<Outcome> {
        match self {
            Self::TransitionEnd | Self::AnimationEnd | Self::Finish => Some(Outcome::Finished),
            Self::TransitionCancel | Self::AnimationCancel | Self::Cancel => {
                Some(Outcome::Cancelled)
            }
            _ => None,
        }
    }
}

/// How the `finished` promise of an animation was settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Resolved: it ran to its end.
    Finished,
    /// Rejected with an `AbortError`: it was cancelled.
    Cancelled,
}

/// Every transition and animation the document runs, and the events the last frame queued.
#[derive(Default)]
pub(crate) struct AnimationStore {
    running: Vec<Running>,
    events: Vec<Event>,
    next_id: u32,
    /// The time of the last frame.
    now: f64,
    /// How many nodes a restyle has looked at for animations, over the store's life.
    examined: usize,
    /// Active `@property` syntax definitions (`--name -> syntax`) for typed custom-property interpolation.
    registered: crate::fxhash::FxHashMap<String, String>,
}

impl AnimationStore {
    /// Takes the events queued since they were last taken.
    pub(crate) fn take_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    /// Whether any event waits to be taken.
    pub(crate) fn has_events(&self) -> bool {
        !self.events.is_empty()
    }

    /// Whether the store holds nothing at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.running.is_empty()
    }

    /// How many nodes restyles have looked at: only the ones they restyled.
    #[cfg(test)]
    pub(crate) fn examined(&self) -> usize {
        self.examined
    }

    /// The animation `id`, if the store still holds it.
    pub(crate) fn find(&self, id: u32) -> Option<&Running> {
        self.running.iter().find(|r| r.id == id)
    }

    pub(crate) fn find_mut(&mut self, id: u32) -> Option<&mut Running> {
        self.running.iter_mut().find(|r| r.id == id)
    }

    /// The animations on `node`, or on any, that have an effect now or may have again.
    pub(crate) fn of_node(&self, node: Option<NodeId>) -> Vec<u32> {
        self.running
            .iter()
            .filter(|r| {
                r.pseudo.is_none()
                    && node.is_none_or(|node| r.node == node)
                    && (matches!(r.state, PlayState::Running | PlayState::Paused)
                        || r.values(self.now, &self.registered).is_some())
            })
            .map(|r| r.id)
            .collect()
    }

    /// Whether something is still moving that is worth a frame: on a node `visible` says is
    /// drawn, or a script's animation that ends and so must be let to. A spinner that left the
    /// document, or is under `display: none`, does not keep frames coming.
    pub(crate) fn is_animating(&self, visible: impl Fn(NodeId) -> bool) -> bool {
        self.running.iter().any(|r| {
            r.state == PlayState::Running
                && r.rate != 0.
                && !r.is_scroll_driven()
                && (visible(r.node) || (r.is_script() && r.timing.iterations.is_finite()))
        })
    }

    fn push(
        &mut self,
        node: NodeId,
        pseudo: Option<PseudoElement>,
        drives: Drives,
        timing: Timing,
        base: Arc<Style>,
    ) -> u32 {
        self.next_id += 1;
        self.running.push(Running {
            id: self.next_id,
            node,
            pseudo,
            drives,
            timing,
            start: None,
            offset: 0.,
            hold: None,
            rate: 1.,
            state: PlayState::Running,
            base,
            begun: false,
            announced: false,
            iteration: 0.,
        });
        self.next_id
    }

    /// A script's `element.animate()`.
    pub(crate) fn start_script(
        &mut self,
        node: NodeId,
        keyframes: Arc<Keyframes>,
        base: Arc<Style>,
        timing: Timing,
    ) -> u32 {
        let keyframes = keyframes.in_context(&base, None);
        self.push(node, None, Drives::Script { keyframes }, timing, base)
    }

    fn start_transition(
        &mut self,
        target: (NodeId, Option<PseudoElement>),
        property: &str,
        ends: (&str, &str),
        timing: Timing,
        allow_discrete: bool,
    ) {
        let drives = Drives::Transition {
            property: property.to_owned(),
            from: ends.0.to_owned(),
            to: ends.1.to_owned(),
            allow_discrete,
        };
        self.push(target.0, target.1, drives, timing, Arc::default());
    }

    /// Stops `id` where it is: what `cancel()` and a style that no longer asks for it do. A
    /// script's animation stays, idle, to be played again; any other goes.
    pub(crate) fn cancel(&mut self, id: u32) {
        let now = self.now;
        let Some(at) = self.running.iter().position(|r| r.id == id) else {
            return;
        };
        let r = &mut self.running[at];
        if r.state == PlayState::Idle {
            return;
        }
        let event = r.event(r.cancelled(), r.active_at(r.time(now)), now);
        if r.is_script() {
            (r.state, r.hold, r.start, r.offset) = (PlayState::Idle, None, None, 0.);
            r.announced = false;
        } else {
            self.running.remove(at);
        }
        self.events.push(event);
    }

    /// Forgets the animations of nodes that are gone. No one is told, bar whoever waits on
    /// `finished`, who hears that it was cancelled.
    pub(crate) fn forget(&mut self, ids: &[NodeId]) {
        let now = self.now;
        let (gone, kept): (Vec<Running>, Vec<Running>) = std::mem::take(&mut self.running)
            .into_iter()
            .partition(|r| ids.contains(&r.node));
        self.running = kept;
        self.events.extend(gone.iter().map(|r| Event {
            silent: true,
            ..r.event(r.cancelled(), 0., now)
        }));
    }

    /// Lets go of the script animations that are over, or cancelled, and nothing holds the
    /// object of any more.
    pub(crate) fn release_finished(&mut self, held: impl Fn(u32) -> bool) {
        self.running.retain(|r| {
            // A finished one whose fill holds the value is part of the style until it is
            // replaced or cancelled, whether or not anything holds its object.
            let holds = r.state == PlayState::Finished
                && matches!(r.timing.fill, Fill::Forwards | Fill::Both);
            let gone =
                matches!(r.state, PlayState::Finished | PlayState::Idle) && !holds && !held(r.id);
            !gone
        });
    }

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
                // Anchored where the timeline is now, so that the time since the last frame
                // goes on at the new rate.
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

    /// Takes `id` to the end it plays towards, now: `finish()`, for it alone. `None` for one
    /// that has no end, which cannot be finished (or is not there): `false`.
    pub(crate) fn finish(&mut self, id: u32) -> bool {
        let Some(r) = self.find(id) else { return false };
        if r.rate >= 0. && !r.timing.end().is_finite() {
            return false;
        }
        if r.state != PlayState::Finished {
            self.end_inner(id, true);
        }
        true
    }

    /// Advances everything to `now`: gives what has no place on the timeline its place, queues
    /// the events this frame crosses, and lets go of what finished. What a style made on a node
    /// `connected` does not know is dropped without a word.
    pub(crate) fn advance(&mut self, now: f64, connected: impl Fn(NodeId) -> bool) {
        self.now = now;
        // A script's animation goes on in a tree of its own; a style's does not outlive its
        // element's place in the document.
        let (kept, gone): (Vec<Running>, Vec<Running>) = std::mem::take(&mut self.running)
            .into_iter()
            .partition(|r| r.is_script() || connected(r.node));
        self.running = kept;
        self.events.extend(gone.iter().map(|r| Event {
            silent: true,
            ..r.event(r.cancelled(), 0., now)
        }));
        let mut ended = Vec::new();
        for r in &mut self.running {
            if r.state != PlayState::Running || r.is_scroll_driven() {
                continue;
            }
            if r.start.is_none() {
                r.start = Some(now);
                if !std::mem::replace(&mut r.begun, true) && r.is_transition() {
                    self.events
                        .push(r.event(EventKind::TransitionRun, r.head_start(), now));
                }
            }
            if !r.announced && r.time(now) >= r.timing.delay {
                r.announced = true;
                // Anchor the starting iteration on first active entry so negative delays do not
                // synthesize historical `animationiteration` events before the animation started.
                r.iteration = r.iteration_at(now);
                let kind = if r.is_transition() {
                    EventKind::TransitionStart
                } else {
                    EventKind::AnimationStart
                };
                if !r.is_script() {
                    self.events.push(r.event(kind, r.head_start(), now));
                }
            }
            if r.is_over(now) {
                ended.push(r.id);
            } else if !r.is_transition() && !r.is_script() {
                // Per CSS Animations §6.2, advancing across multiple iterations within a single
                // frame emits at most one `animationiteration` event for the latest reached
                // iteration (also preventing OOM/infinite loops on sub-millisecond durations).
                let at = r.iteration_at(now);
                if at > r.iteration {
                    r.iteration = at;
                    let elapsed = at * r.timing.duration;
                    self.events
                        .push(r.event(EventKind::AnimationIteration, elapsed, now));
                }
            }
        }
        for id in ended {
            self.end(id);
        }
    }

    /// `id` got to its end: its event, and out of the store unless something keeps its effect —
    /// a script's animation, a fill that holds the last frame.
    fn end(&mut self, id: u32) {
        self.end_inner(id, false);
    }

    fn end_inner(&mut self, id: u32, keep_for_script: bool) {
        let now = self.now;
        let Some(at) = self.running.iter().position(|r| r.id == id) else {
            return;
        };
        let r = &mut self.running[at];
        let end = if r.rate < 0. { 0. } else { r.timing.end() };
        let elapsed = if r.rate < 0. { 0. } else { r.timing.active() };
        let mut event = r.event(r.ending(), elapsed, now);
        event.time = end;
        let keeps =
            keep_for_script || r.is_script() || (!r.is_transition() && r.timing.fill.holds_after());
        if keeps {
            (r.hold, r.start, r.state) = (Some(end), None, PlayState::Finished);
        } else {
            self.running.remove(at);
        }
        self.events.push(event);
    }

    /// The style of every node an animation drives at `now`, over what `base` gives it.
    pub(crate) fn styles(
        &self,
        now: f64,
        base: impl Fn(NodeId) -> Option<Arc<Style>>,
    ) -> HashMap<NodeId, Arc<Style>> {
        let mut nodes: Vec<NodeId> = self
            .running
            .iter()
            .filter(|r| r.pseudo.is_none())
            .map(|r| r.node)
            .collect();
        nodes.sort_unstable();
        nodes.dedup();
        let mut out = HashMap::new();
        for node in nodes {
            let Some(base) = base(node) else { continue };
            if let Some(animated) = self.animated(node, now) {
                let mut style = (*base).clone();
                style.extend(animated);
                out.insert(node, Arc::new(style));
            }
        }
        out
    }

    /// The style of every pseudo-element an animation drives at `now`, over what `base` gives it.
    pub(crate) fn pseudo_styles(
        &self,
        now: f64,
        base: impl Fn(NodeId, PseudoElement) -> Option<Arc<Style>>,
    ) -> HashMap<(NodeId, PseudoElement), Arc<Style>> {
        let mut targets: Vec<(NodeId, PseudoElement)> = self
            .running
            .iter()
            .filter_map(|r| r.pseudo.map(|part| (r.node, part)))
            .collect();
        targets.sort_unstable();
        targets.dedup();
        let mut out = HashMap::new();
        for (node, part) in targets {
            let Some(base) = base(node, part) else {
                continue;
            };
            if let Some(animated) = self.animated_pseudo(node, part, now) {
                let mut style = (*base).clone();
                style.extend(animated);
                out.insert((node, part), Arc::new(style));
            }
        }
        out
    }

    /// What the animations on `node` make of its properties at `now`, and only those; `None`
    /// when none of them applies anything.
    pub(crate) fn animated(&self, node: NodeId, now: f64) -> Option<Style> {
        self.animated_target((node, None), now)
    }

    /// What the animations on `(node, part)` make of its properties at `now`.
    pub(crate) fn animated_pseudo(
        &self,
        node: NodeId,
        part: PseudoElement,
        now: f64,
    ) -> Option<Style> {
        self.animated_target((node, Some(part)), now)
    }

    fn animated_target(&self, target: (NodeId, Option<PseudoElement>), now: f64) -> Option<Style> {
        let mut running: Vec<&Running> = self
            .running
            .iter()
            .filter(|r| (r.node, r.pseudo) == target)
            .collect();
        running.sort_by_key(|r| r.layer());
        let mut style: Option<Style> = None;
        let registered = &self.registered;
        for values in running.iter().filter_map(|r| r.values(now, registered)) {
            style.get_or_insert_with(Style::new).extend(values);
        }
        style
    }

    /// Starts and stops the transitions and animations the cascade now asks for of `nodes`,
    /// the ones it restyled, given what it said before. Covers both the elements themselves and
    /// their `::before` / `::after` generated pseudo-elements.
    pub(crate) fn restart(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        (before, before_pseudo, after): RestartInputs<'_>,
        nodes: &[NodeId],
        parent: &dyn Fn(NodeId) -> Option<Arc<Style>>,
    ) {
        let has_any_running = !self.running.is_empty();
        if !styler.properties.is_empty() || !self.registered.is_empty() {
            self.registered.clear();
            for (name, prop) in &styler.properties {
                self.registered.insert(name.clone(), prop.syntax.clone());
            }
        }
        let has_any_pseudo = !before_pseudo.is_empty()
            || !after.cascaded_pseudo_map().is_empty()
            || self.running.iter().any(|r| r.pseudo.is_some());
        let needs_transition_order = nodes.len() > 1
            && (has_any_running
                || nodes.iter().any(|&n| {
                    after
                        .cascaded_ref(n)
                        .is_some_and(|s| s.get("transition-duration").is_some())
                }));
        let sorted_nodes;
        let ordered: &[NodeId] = if needs_transition_order {
            let mut list: Vec<NodeId> = nodes.to_vec();
            list.sort_by_key(|&n| dom_depth(dom, n));
            sorted_nodes = list;
            &sorted_nodes
        } else {
            nodes
        };
        let root_font = after
            .cascaded_ref(dom.html)
            .and_then(|s| s.get("font-size"))
            .and_then(|v| length(v, ROOT_FONT_SIZE))
            .unwrap_or(ROOT_FONT_SIZE);
        for &node in ordered {
            self.examined += 1;
            let Some(base) = after.cascaded_ref(node) else {
                continue;
            };
            if has_any_running || base.get("transition-duration").is_some() {
                self.restart_transitions(
                    dom,
                    styler,
                    (node, None),
                    base,
                    before.get(&node).and_then(Option::as_deref),
                    before,
                    after,
                    root_font,
                );
            }
            if has_any_running
                || base
                    .get("animation-name")
                    .is_some_and(|n| n.trim() != "none")
            {
                let parent_style = parent(node);
                self.restart_animations(styler, (node, None), base, parent_style.as_deref());
            }
            if has_any_pseudo {
                for part in [PseudoElement::Before, PseudoElement::After] {
                    self.restart_pseudo(
                        dom,
                        styler,
                        node,
                        part,
                        base,
                        before,
                        before_pseudo,
                        after,
                        root_font,
                    );
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn restart_pseudo(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        node: NodeId,
        part: PseudoElement,
        host_base: &Arc<Style>,
        before: &HashMap<NodeId, Option<Arc<Style>>>,
        before_pseudo: &HashMap<(NodeId, PseudoElement), PseudoBox>,
        after: &Computed,
        root_font: f32,
    ) {
        let target = (node, Some(part));
        let Some(pbase) = after.cascaded_pseudo(node, part) else {
            let gone: Vec<u32> = self
                .running
                .iter()
                .filter(|r| (r.node, r.pseudo) == target)
                .map(|r| r.id)
                .collect();
            for id in gone {
                self.cancel(id);
            }
            return;
        };
        let prev = before_pseudo.get(&(node, part)).map(|b| &*b.style);
        self.restart_transitions(dom, styler, target, &pbase, prev, before, after, root_font);
        self.restart_animations(styler, target, &pbase, Some(host_base));
    }

    #[allow(clippy::too_many_arguments)]
    fn restart_transitions(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        target: (NodeId, Option<PseudoElement>),
        base: &Style,
        previous: Option<&Style>,
        before_map: &HashMap<NodeId, Option<Arc<Style>>>,
        after: &Computed,
        root_font: f32,
    ) {
        let has_running = self
            .running
            .iter()
            .any(|r| (r.node, r.pseudo) == target && r.is_transition());
        if !has_running && base.get("transition-duration").is_none() {
            return;
        }
        let wanted = transitions(base);
        if has_running {
            let covered =
                |property: &str| wanted.iter().any(|(p, _, _)| p == property || p == "all");
            let stale: Vec<u32> = self
                .running
                .iter()
                .filter(|r| (r.node, r.pseudo) == target && r.is_transition() && !covered(r.name()))
                .map(|r| r.id)
                .collect();
            for id in stale {
                self.cancel(id);
            }
        } else if !wanted.iter().any(|(_, timing, _)| timing.duration > 0.) {
            return;
        }
        // A newly appearing element (first style or `display: none` -> visible) uses
        // `@starting-style` as its before-change style when any `@starting-style` rules exist.
        let starting_prev;
        let previous = if target.1.is_none()
            && styler.has_starting_style
            && needs_starting_style(previous, base)
        {
            starting_prev = Some(starting_style_of(dom, styler, target.0));
            starting_prev.as_ref()
        } else {
            previous
        };
        // A node new to the document does not transition into it without `@starting-style`.
        let Some(previous) = previous else { return };
        // `all` moves whatever changed; a list moves the properties it names.
        let mut properties: Vec<&str> = wanted
            .iter()
            .map(|(p, _, _)| p.as_str())
            .filter(|p| *p != "all")
            .collect();
        if wanted.iter().any(|(p, _, _)| p == "all") {
            let font_changed = previous.get("font-size") != base.get("font-size");
            properties.extend(
                base.plain_iter()
                    .map(|(p, _)| p)
                    .chain(previous.plain_iter().map(|(p, _)| p))
                    .filter(|p| {
                        !is_not_animatable(p)
                            && *p != "font"
                            && shorthand_expansion(p).is_none()
                            && (previous.get(*p) != base.get(*p)
                                || (font_changed
                                    && base.get(*p).is_some_and(|v| has_font_relative_unit(v))))
                    })
                    .map(String::as_str),
            );
        }
        properties.sort_unstable();
        properties.dedup();
        for property in properties {
            if is_not_animatable(property) {
                continue;
            }
            // The last entry that names it (or `all`) is the one that applies.
            let Some((_, timing, allow_discrete)) =
                wanted.iter().rfind(|(p, _, _)| p == property || p == "all")
            else {
                continue;
            };
            // CSS Transitions 1 §3: do not start a transition when the computed value changed
            // because it is inherited (directly, or indirectly via inherited `font-size` on an
            // `em`-based length) from an ancestor currently transitioning that property.
            if target.1.is_none()
                && self.suppressed_by_ancestor_transition(
                    dom, target.0, property, previous, base, before_map, after,
                )
            {
                continue;
            }
            let ends = (
                resolved_transition_value(previous, property, root_font),
                resolved_transition_value(base, property, root_font),
            );
            if let (Some(from), Some(to)) = ends {
                self.restart_transition(
                    target,
                    property,
                    (from.as_ref(), to.as_ref()),
                    timing,
                    *allow_discrete,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn suppressed_by_ancestor_transition(
        &self,
        dom: &Dom,
        node: NodeId,
        property: &str,
        previous: &Style,
        base: &Style,
        before_map: &HashMap<NodeId, Option<Arc<Style>>>,
        after: &Computed,
    ) -> bool {
        let has_anc = |prop: &str| {
            self.running.iter().any(|r| {
                r.node != node
                    && r.pseudo.is_none()
                    && matches!(&r.drives, Drives::Transition { property: p, .. } if p == prop)
            })
        };
        let anc_running = |anc: NodeId, prop: &str| {
            self.running.iter().any(|r| {
                r.node == anc
                    && r.pseudo.is_none()
                    && matches!(&r.drives, Drives::Transition { property: p, .. } if p == prop)
            })
        };
        if has_anc(property)
            && inherits_transitioning_property(dom, node, property, before_map, after, anc_running)
        {
            return true;
        }
        // Indirectly inherited via an ancestor's transitioning `font-size` (e.g. `em` length).
        if property != "font-size"
            && previous.get(property) == base.get(property)
            && base
                .get(property)
                .is_some_and(|v| has_font_relative_unit(v))
            && has_anc("font-size")
            && inherits_transitioning_property(
                dom,
                node,
                "font-size",
                before_map,
                after,
                anc_running,
            )
        {
            return true;
        }
        false
    }

    /// The transition of `property` on `target`, its place in the store, where it is heading and
    /// the value it shows now.
    fn transition_of(
        &self,
        target: (NodeId, Option<PseudoElement>),
        property: &str,
    ) -> Option<(u32, String, Option<String>)> {
        self.running.iter().find_map(|r| match &r.drives {
            Drives::Transition {
                property: p, to, ..
            } if (r.node, r.pseudo) == target && p == property => Some((
                r.id,
                to.clone(),
                r.values(self.now, &self.registered)
                    .and_then(|s| s.get(property).cloned()),
            )),
            _ => None,
        })
    }

    fn restart_transition(
        &mut self,
        target: (NodeId, Option<PseudoElement>),
        property: &str,
        (from, to): (&str, &str),
        timing: &Timing,
        allow_discrete: bool,
    ) {
        if is_not_animatable(property) {
            return;
        }
        let going = self.transition_of(target, property);
        // A duration of nothing is no transition, and ends the one that was under way.
        if timing.duration <= 0. {
            if let Some((id, ..)) = going {
                self.cancel(id);
            }
            return;
        }
        let from = match going {
            Some((_, heading, _)) if heading == to => return,
            // Interrupted: the new one starts from the value the old one shows.
            Some((id, _, shown)) => {
                self.cancel(id);
                shown.unwrap_or_else(|| from.to_owned())
            }
            None => from.to_owned(),
        };
        if can_interpolate_property(property, &from, to)
            || (allow_discrete && from.trim() != to.trim())
        {
            self.start_transition(
                target,
                property,
                (&from, to),
                timing.clone(),
                allow_discrete,
            );
        }
    }

    fn restart_animations(
        &mut self,
        styler: &Styler,
        target: (NodeId, Option<PseudoElement>),
        base: &Arc<Style>,
        parent: Option<&Style>,
    ) {
        let has_running = self
            .running
            .iter()
            .any(|r| (r.node, r.pseudo) == target && matches!(r.drives, Drives::Animation { .. }));
        if !has_running
            && base
                .get("animation-name")
                .is_none_or(|n| n.trim() == "none")
        {
            return;
        }
        let wanted = animations(base);
        if has_running {
            let gone: Vec<u32> = self
                .running
                .iter()
                .filter(|r| {
                    (r.node, r.pseudo) == target
                        && matches!(&r.drives, Drives::Animation { name, .. } if !wanted.iter().any(|w| w.name == *name))
                })
                .map(|r| r.id)
                .collect();
            for id in gone {
                self.cancel(id);
            }
        }
        for CssAnimation {
            name,
            mut timing,
            interval,
            paused,
            timeline,
        } in wanted
        {
            let running = self.running.iter().find(|r| {
                (r.node, r.pseudo) == target
                    && matches!(&r.drives, Drives::Animation { name: n, .. } if *n == name)
            });
            match running.map(|r| (r.id, r.state)) {
                Some((id, PlayState::Running)) if paused => self.pause(id),
                Some((id, PlayState::Paused)) if !paused => self.play(id),
                Some(_) => {}
                None => {
                    let Some(keyframes) = styler.keyframes(&name) else {
                        continue;
                    };
                    let keyframes = keyframes.in_context(base, parent);
                    if timeline.is_some() {
                        if timing.duration <= 0. {
                            timing.duration = 1000.;
                        }
                        timing.fill = Fill::Both;
                    }
                    let drives = Drives::Animation {
                        name,
                        keyframes,
                        interval,
                        timeline,
                    };
                    let id = self.push(target.0, target.1, drives, timing, base.clone());
                    if timeline.is_some()
                        && let Some(r) = self.find_mut(id)
                    {
                        r.hold = Some(0.);
                    }
                    if paused {
                        self.pause(id);
                    }
                }
            }
        }
    }

    /// Active scroll-driven animations for layout-side evaluation against scroll container extents.
    pub(crate) fn scroll_animations(&self) -> Vec<ScrollAnimSpec> {
        self.running
            .iter()
            .filter(|r| r.state != PlayState::Idle)
            .filter_map(|r| match &r.drives {
                Drives::Animation {
                    keyframes,
                    interval,
                    timeline: Some(timeline),
                    ..
                } => Some(ScrollAnimSpec {
                    node: r.node,
                    timeline: *timeline,
                    keyframes: keyframes.clone(),
                    interval: interval.clone(),
                    direction: r.timing.direction,
                    base: r.base.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    /// Writes what `id` shows now into the style of its element: `commitStyles()`.
    pub(crate) fn committed(&self, id: u32) -> Option<(NodeId, Style)> {
        let r = self.find(id)?;
        Some((
            r.node,
            r.values(self.now, &self.registered).unwrap_or_default(),
        ))
    }
}

fn needs_starting_style(previous: Option<&Style>, base: &Style) -> bool {
    let now_visible = base
        .get("display")
        .is_none_or(|d| !d.trim().eq_ignore_ascii_case("none"));
    if !now_visible {
        return false;
    }
    match previous {
        None => true,
        Some(prev) => prev
            .get("display")
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("none")),
    }
}

#[cfg(test)]
#[path = "animate_tests.rs"]
mod tests;
