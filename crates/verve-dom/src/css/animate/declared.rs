//! What a style asks to animate: the transitions and the animations its `transition-*` and
//! `animation-*` lists name, read entry by entry.

use super::scroll::ScrollTimeline;
use super::{Direction, Fill, Timing};
use crate::css::calc::milliseconds;
use crate::css::cascade::Style;
use crate::css::easing::Easing;
use crate::css::shorthand::longhands;
use crate::css::syntax::split_outside;

/// The items of a comma-separated list a property holds.
fn listed(style: &Style, property: &str) -> Vec<String> {
    style.get(property).map_or_else(Vec::new, |value| {
        split_outside(value, ',')
            .into_iter()
            .map(|part| part.trim().to_owned())
            .collect()
    })
}

/// The item of a list at `index`, the list repeating to fill a longer one as CSS says.
fn at(list: &[String], index: usize) -> Option<&str> {
    (!list.is_empty()).then(|| list[index % list.len()].as_str())
}

/// The timing the `index`th entry of the lists `durations`, `delays` and `functions` give; a
/// timing function nothing says is `ease`.
fn timing_from(
    durations: &[String],
    delays: &[String],
    functions: &[String],
    index: usize,
) -> Timing {
    Timing {
        duration: at(durations, index).and_then(milliseconds).unwrap_or(0.),
        delay: at(delays, index).and_then(milliseconds).unwrap_or(0.),
        easing: Easing::parse(at(functions, index).unwrap_or("ease")),
        ..Timing::default()
    }
}

/// The transitions a node's style asks for: each property (a shorthand opened into its
/// longhands, or `all`, which is what a style that names none means) and when it runs. A
/// transition shows its starting value through its delay.
pub(crate) fn transitions(style: &Style) -> Vec<(String, Timing, bool)> {
    let mut properties = listed(style, "transition-property");
    if properties.is_empty() {
        properties.push("all".to_owned());
    }
    let (durations, delays, functions, behaviors) = (
        listed(style, "transition-duration"),
        listed(style, "transition-delay"),
        listed(style, "transition-timing-function"),
        listed(style, "transition-behavior"),
    );
    let mut out = Vec::new();
    for (index, property) in properties.iter().enumerate() {
        if property == "none" {
            continue;
        }
        let timing = Timing {
            fill: Fill::Backwards,
            ..timing_from(&durations, &delays, &functions, index)
        };
        let allow_discrete =
            at(&behaviors, index).is_some_and(|b| b.trim().eq_ignore_ascii_case("allow-discrete"));
        let canonical = crate::css::unprefix_property(property);
        out.extend(
            longhands(canonical)
                .into_iter()
                .map(|name| (name, timing.clone(), allow_discrete)),
        );
    }
    out
}

/// CSS Transitions 2 §2.1 discrete transition value: `display` / `content-visibility` stay visible
/// across the whole active interval `(0, 1)` so fade-out/in animations remain visible.
pub(super) fn discrete_transition_value(
    property: &str,
    from: &str,
    to: &str,
    progress: f32,
) -> String {
    let (from, to) = (from.trim(), to.trim());
    if property == "display" {
        if from != "none" && to == "none" {
            return if progress < 1. { from } else { to }.to_owned();
        }
        if from == "none" && to != "none" {
            return if progress > 0. { to } else { from }.to_owned();
        }
    } else if property == "content-visibility" {
        if from != "hidden" && to == "hidden" {
            return if progress < 1. { from } else { to }.to_owned();
        }
        if from == "hidden" && to != "hidden" {
            return if progress > 0. { to } else { from }.to_owned();
        }
    }
    if progress < 0.5 { from } else { to }.to_owned()
}

/// One animation a node's style asks for.
pub(crate) struct CssAnimation {
    /// The `@keyframes` it runs.
    pub(crate) name: String,
    pub(crate) timing: Timing,
    /// How it moves from one keyframe to the next: `animation-timing-function`, which is not
    /// how the whole iteration moves.
    pub(crate) interval: Easing,
    pub(crate) paused: bool,
    pub(crate) timeline: Option<ScrollTimeline>,
}

/// The animations a node's style asks for.
pub(crate) fn animations(style: &Style) -> Vec<CssAnimation> {
    let names = listed(style, "animation-name");
    if names.is_empty() || names.iter().all(|name| name == "none") {
        return Vec::new();
    }
    let (durations, delays, functions, counts, directions, fills, states, timelines) = (
        listed(style, "animation-duration"),
        listed(style, "animation-delay"),
        listed(style, "animation-timing-function"),
        listed(style, "animation-iteration-count"),
        listed(style, "animation-direction"),
        listed(style, "animation-fill-mode"),
        listed(style, "animation-play-state"),
        listed(style, "animation-timeline"),
    );
    names
        .into_iter()
        .enumerate()
        .filter(|(_, name)| name != "none")
        .map(|(index, name)| {
            let iterations = at(&counts, index).map_or(1., |count| match count {
                "infinite" => f64::INFINITY,
                count => count.parse().unwrap_or(1.),
            });
            let mut timing = Timing {
                iterations,
                direction: at(&directions, index).map_or(Direction::Normal, Direction::from_name),
                fill: at(&fills, index).map_or(Fill::None, Fill::from_name),
                ..timing_from(&durations, &delays, &functions, index)
            };
            let interval = std::mem::replace(&mut timing.easing, Easing::Linear);
            let timeline = at(&timelines, index).and_then(ScrollTimeline::parse);
            CssAnimation {
                name,
                timing,
                interval,
                paused: at(&states, index) == Some("paused"),
                timeline,
            }
        })
        .collect()
}
