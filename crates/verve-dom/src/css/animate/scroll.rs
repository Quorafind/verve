//! Scroll-driven animations: the `scroll()` timeline an animation names, and what one that
//! runs on it shows at a given scroll progress.

use std::sync::Arc;

use super::{Direction, Keyframes};
use crate::css::cascade::Style;
use crate::css::easing::Easing;
use crate::dom::NodeId;

/// Scroll container source for `animation-timeline: scroll(...)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollSource {
    Nearest,
    Root,
    Self_,
}

/// Scroll axis for `animation-timeline: scroll(...)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollAxis {
    Block,
    Inline,
    X,
    Y,
}

/// Parsed CSS `animation-timeline: scroll([source] [axis])`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollTimeline {
    pub source: ScrollSource,
    pub axis: ScrollAxis,
}

impl ScrollTimeline {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        let lower = trimmed.to_ascii_lowercase();
        let args = lower
            .strip_prefix("scroll(")
            .and_then(|s| s.strip_suffix(')'))?;
        let mut source = ScrollSource::Nearest;
        let mut axis = ScrollAxis::Block;
        for word in args.split_whitespace() {
            match word {
                "nearest" => source = ScrollSource::Nearest,
                "root" => source = ScrollSource::Root,
                "self" => source = ScrollSource::Self_,
                "block" => axis = ScrollAxis::Block,
                "inline" => axis = ScrollAxis::Inline,
                "x" => axis = ScrollAxis::X,
                "y" => axis = ScrollAxis::Y,
                _ => return None,
            }
        }
        Some(Self { source, axis })
    }
}

/// Snapshot descriptor for an active scroll-driven CSS animation.
#[derive(Clone, Debug)]
pub struct ScrollAnimSpec {
    pub node: NodeId,
    pub timeline: ScrollTimeline,
    pub(super) keyframes: Arc<Keyframes>,
    pub(super) interval: Easing,
    pub(super) direction: Direction,
    pub(super) base: Arc<Style>,
}

impl PartialEq for ScrollAnimSpec {
    fn eq(&self, other: &Self) -> bool {
        self.node == other.node
            && self.timeline == other.timeline
            && self.direction == other.direction
            && Arc::ptr_eq(&self.keyframes, &other.keyframes)
    }
}

impl ScrollAnimSpec {
    /// Evaluates the animated properties at normalized scroll progress `progress` in `0..=1`.
    pub fn evaluate(&self, progress: f32) -> Style {
        let clamped = progress.clamp(0., 1.);
        let t = match self.direction {
            Direction::Reverse | Direction::AlternateReverse => 1. - clamped,
            Direction::Normal | Direction::Alternate => clamped,
        };
        self.keyframes.style_at(&self.base, t, &self.interval)
    }
}
