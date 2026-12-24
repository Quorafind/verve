//! Animation and transition lifecycle events and `Animation.finished` promise outcomes.

use crate::css::pseudo::PseudoElement;
use crate::dom::NodeId;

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
