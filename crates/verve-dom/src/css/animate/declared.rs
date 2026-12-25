//! What a style asks to animate: the transitions and the animations its `transition-*` and
//! `animation-*` lists name, read entry by entry.

use std::borrow::Cow;

use super::keyframes::value_of;
use super::scroll::ScrollTimeline;
use super::{Direction, Fill, Timing};
use crate::css::calc::{length, milliseconds};
use crate::css::cascade::Style;
use crate::css::easing::Easing;
use crate::css::interpolate::computed_shadows;
use crate::css::shorthand::longhands;
use crate::css::syntax::split_outside;
use crate::css::values::{MEDIUM, ROOT_FONT_SIZE, computed_length_value};

/// Resolves a transition endpoint's relative font/length units (`em`, `rem`, `pt`, `pc`, …) into
/// pixels against `style`'s own `font-size` and `root_font`, so implicit changes driven by
/// `font-size` (CSS Transitions 1 §3) compare and interpolate using computed pixel lengths.
pub(super) fn resolved_transition_value<'a>(
    style: &'a Style,
    property: &str,
    root_font: f32,
) -> Option<Cow<'a, str>> {
    let raw = match style.get(property) {
        // It is `medium` before anything sets it, drawn or not.
        None if property == "column-rule-width" => MEDIUM,
        _ => value_of(style, property)?,
    };
    let font_size = style
        .get("font-size")
        .and_then(|v| length(v, ROOT_FONT_SIZE))
        .unwrap_or(ROOT_FONT_SIZE);
    let resolved = computed_length_value(property, raw, font_size, || root_font);
    let current_color = style.get("color").map_or("rgb(0, 0, 0)", String::as_str);
    Some(computed_shadows(property, &resolved, current_color).map_or(resolved, Cow::Owned))
}

pub(super) fn needs_starting_style(previous: Option<&Style>, base: &Style) -> bool {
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

/// Fast ASCII check for font-relative length suffixes (`em`, `ex`, `ch`, `lh`, `cap`, `ic`)
/// whose computed pixels change implicitly when the element's `font-size` changes.
pub(super) fn has_font_relative_unit(value: &str) -> bool {
    let bytes = value.as_bytes();
    if !bytes.iter().any(u8::is_ascii_digit) {
        return false;
    }
    for i in 0..bytes.len().saturating_sub(1) {
        let a = bytes[i].to_ascii_lowercase();
        let b = bytes[i + 1].to_ascii_lowercase();
        if (a == b'e' && matches!(b, b'm' | b'x'))
            || (a == b'c' && b == b'h')
            || (a == b'l' && b == b'h')
            || (a == b'i' && b == b'c')
            || (a == b'c'
                && b == b'a'
                && bytes
                    .get(i + 2)
                    .is_some_and(|c| c.eq_ignore_ascii_case(&b'p')))
        {
            return true;
        }
    }
    false
}

/// Depth of `node` in `dom` (0 for root), used to ensure ancestors process transitions before
/// descendants so CSS Transitions 1 §3 inheritance suppression sees parent transitions first.
pub(super) fn dom_depth(dom: &crate::dom::Dom, mut node: crate::dom::NodeId) -> usize {
    let mut depth = 0;
    while let Some(parent) = dom.parent(node) {
        depth += 1;
        node = parent;
    }
    depth
}

/// Checks whether `node` inherits `property` in both before-change (`before`) and after-change
/// (`after`) styles from an ancestor where `anc_transitioning(anc, property)` is true.
///
/// Per CSS Transitions 1 §3, a descendant does not start a transition when a property's computed
/// value changed solely because it was already inherited from an ancestor transitioning that
/// property (as opposed to newly becoming inherited, e.g. `color: black` -> `color: unset`).
pub(super) fn inherits_transitioning_property(
    dom: &crate::dom::Dom,
    node: crate::dom::NodeId,
    property: &str,
    before: &std::collections::HashMap<crate::dom::NodeId, Option<std::sync::Arc<Style>>>,
    after: &crate::css::cascade::Computed,
    anc_transitioning: impl Fn(crate::dom::NodeId, &str) -> bool,
) -> bool {
    let default_inherited = crate::css::values::is_inherited(property);
    let mut cur = node;
    while let Some(parent) = dom.parent(cur) {
        let Some(cur_after) = after.cascaded_ref(cur) else {
            return false;
        };
        let inherits_after = if default_inherited {
            cur_after.is_explicit_inherit(property)
                || after
                    .cascaded_ref(parent)
                    .is_some_and(|ps| cur_after.get(property) == ps.get(property))
        } else {
            cur_after.is_explicit_inherit(property)
        };
        if !inherits_after {
            return false;
        }
        // Must also have inherited the property before the change; if `cur` previously had its own
        // different value (e.g. `after-change-style-inherited.html`), a transition must start.
        let cur_before = before.get(&cur).and_then(Option::as_deref);
        let par_before = before.get(&parent).and_then(Option::as_deref);
        let inherits_before = match (cur_before, par_before) {
            (Some(cb), Some(pb)) => {
                if default_inherited {
                    cb.is_explicit_inherit(property) || cb.get(property) == pb.get(property)
                } else {
                    cb.is_explicit_inherit(property)
                }
            }
            _ => true,
        };
        if !inherits_before {
            return false;
        }
        if anc_transitioning(parent, property) {
            return true;
        }
        cur = parent;
    }
    false
}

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
        let canonical = crate::css::unaliased(property);
        let rtl = style
            .get("direction")
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"));
        let wm = style
            .get("writing-mode")
            .map_or(crate::css::logical::WritingMode::HorizontalTb, |w| {
                crate::css::logical::WritingMode::parse(w)
            });
        if crate::css::logical::maybe_logical(canonical)
            && let Some(pairs) = crate::css::logical::physical(canonical, "0", rtl, wm)
        {
            out.extend(
                pairs
                    .into_iter()
                    .map(|(name, _)| (name, timing.clone(), allow_discrete)),
            );
        } else {
            out.extend(
                longhands(canonical)
                    .into_iter()
                    .map(|name| (name, timing.clone(), allow_discrete)),
            );
        }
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
    let (durations, delays, functions, counts, directions, fills, states, timelines, compositions) = (
        listed(style, "animation-duration"),
        listed(style, "animation-delay"),
        listed(style, "animation-timing-function"),
        listed(style, "animation-iteration-count"),
        listed(style, "animation-direction"),
        listed(style, "animation-fill-mode"),
        listed(style, "animation-play-state"),
        listed(style, "animation-timeline"),
        listed(style, "animation-composition"),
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
            let composite = at(&compositions, index)
                .map_or(crate::css::interpolate::Composite::Replace, |c| {
                    crate::css::interpolate::Composite::from_name(c)
                });
            let mut timing = Timing {
                iterations,
                direction: at(&directions, index).map_or(Direction::Normal, Direction::from_name),
                fill: at(&fills, index).map_or(Fill::None, Fill::from_name),
                composite,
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
