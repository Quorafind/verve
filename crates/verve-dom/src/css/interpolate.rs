//! Interpolation (CSS Values 4 §9, CSS Transitions 1 §2): the value part of the way from one
//! to another. Each kind of value that moves is one function of a table, tried in turn; what
//! none of them knows switches at the half.

use super::color::{color, srgb_text};
use super::syntax::{css_words, decimal, function_parts, split_outside, split_trimmed};
use super::transform::parse_angle_rad;

mod complex;
mod composite;
mod endpoints;
mod grid;
mod matrix3d;
pub(crate) use complex::{
    canonical_hyphenate_limit_chars, computed_shadows, font_stretch_computed,
    parse_transform_origin_triple,
};
pub(crate) use composite::{Composite, composite_property_ex};
pub(crate) use matrix3d::{eval_transform_4x4, format_mat4};

/// One way to take a value part of the way to another: `None` when the two are not of the
/// kind it knows.
type Lerp = fn(&str, &str, f32) -> Option<String>;

/// The kinds of value that move between two ends, tried in turn.
const LERPS: &[Lerp] = &[
    number,
    measure,
    angle_measure,
    mixed_px_percent,
    tint,
    structure,
];

/// The value part of the way from `from` to `to`. Values of a kind that moves — numbers,
/// lengths and other measures, colors, lists and functions of those that line up (a `transform`,
/// a `box-shadow`) — are interpolated, and go on moving past either end (an easing that
/// overshoots); anything else switches at the half. Colors mix in sRGB, as Chromium mixes the ones
/// written in a legacy notation.
fn interpolate(from: &str, to: &str, t: f32) -> String {
    LERPS
        .iter()
        .find_map(|lerp| lerp(from, to, t))
        .unwrap_or_else(|| if t < 0.5 { from } else { to }.to_owned())
}

/// [`interpolate`] for `property`: what goes on past either end held to what the property can
/// be (a width is never negative, an opacity is between 0 and 1), and an integer rounded.
pub(crate) fn interpolate_property(property: &str, from: &str, to: &str, t: f32) -> String {
    interpolate_property_ex(property, from, to, t, false)
}

/// Like [`interpolate_property`], with CSS Values 5 `interpolate-size: allow-keywords` context.
pub(crate) fn interpolate_property_ex(
    property: &str,
    from: &str,
    to: &str,
    t: f32,
    allow_keywords: bool,
) -> String {
    let switched = || if t < 0.5 { from } else { to }.trim().to_owned();
    if property == "aspect-ratio" {
        return aspect_ratio(from, to, t).unwrap_or_else(switched);
    }
    if property == "display" {
        return interpolate_display(from, to, t);
    }
    let (from, to) = (
        endpoints::computed(property, from),
        endpoints::computed(property, to),
    );
    let (from_t, to_t) = (from.as_ref(), to.as_ref());
    if let Some(cs) = super::calc_size::interpolate(property, from_t, to_t, t, allow_keywords) {
        return cs;
    }
    if let Some(special) = complex::interpolate_special(property, from_t, to_t, t) {
        return clamp_property_value(property, special, t);
    }
    if endpoints::never_moves(property, from_t, to_t) {
        return switched();
    }
    if (t == 0. || t == 1.)
        && !endpoints::is_alike_at_the_ends(property)
        && super::color_value::interpolate(from_t, to_t, t).is_none()
    {
        return if t == 0. { from_t } else { to_t }.to_owned();
    }
    let value = match endpoints::alike(property, from_t, to_t, t) {
        Some((from, to)) => interpolate(&from, &to, t),
        None => interpolate(from_t, to_t, t),
    };
    clamp_property_value(property, value, t)
}

fn interpolate_display(from: &str, to: &str, progress: f32) -> String {
    let (from, to) = (from.trim(), to.trim());
    let use_end = match (
        from.eq_ignore_ascii_case("none"),
        to.eq_ignore_ascii_case("none"),
    ) {
        (true, false) => progress > 0.,
        (false, true) => progress >= 1.,
        _ => progress >= 0.5,
    };
    if use_end { to } else { from }.to_owned()
}

fn clamp_property_value(property: &str, value: String, t: f32) -> String {
    // The corners of an `inset()` are never cut the other way.
    if let Some((sides, radii)) = value.split_once(" round ")
        && radii.contains('-')
    {
        let radii = radii.trim_end_matches(')');
        return format!("{sides} round {})", held(radii, (0., f32::INFINITY)));
    }
    if INTEGER_PROPERTIES.contains(&property)
        && let Ok(n) = value.parse::<f32>()
    {
        return decimal(n.round());
    }
    if (0. ..=1.).contains(&t) {
        return value;
    }
    let range = match property {
        "opacity" | "fill-opacity" | "stroke-opacity" | "flood-opacity" | "stop-opacity" => {
            (0., 1.)
        }
        "font-weight" => (1., 1000.),
        "font-style" => (-90., 90.),
        _ if NON_NEGATIVE_PROPERTIES.contains(&property) => (0., f32::INFINITY),
        _ => return value,
    };
    held(&value, range)
}

/// `value` with each number and measure in it no less and no more than `range` says.
fn held(value: &str, range: (f32, f32)) -> String {
    let words: Vec<String> = css_words(value)
        .into_iter()
        .map(|word| match measured(word) {
            Some((n, unit)) if n < range.0 || n > range.1 => {
                format!("{}{unit}", decimal(n.clamp(range.0, range.1)))
            }
            _ => word.to_owned(),
        })
        .collect();
    words.join(" ")
}

/// `aspect-ratio`: the ratio moves as its logarithm does and is written `N / 1`. With `auto`
/// on one side only, or a ratio of nothing or of infinity, it does not move: `None`.
fn aspect_ratio(from: &str, to: &str, t: f32) -> Option<String> {
    fn read(value: &str) -> Option<(bool, f32)> {
        let spaced = value.replace('/', " / ");
        let mut auto = false;
        let mut numbers = Vec::new();
        for word in spaced.split_whitespace() {
            if word.eq_ignore_ascii_case("auto") {
                auto = true;
            } else if word != "/" {
                numbers.push(word.parse::<f32>().ok()?);
            }
        }
        let ratio = match numbers[..] {
            [w] => w,
            [w, h] => w / h,
            _ => return None,
        };
        (ratio.is_finite() && ratio > 0.).then_some((auto, ratio))
    }
    match (read(from), read(to)) {
        (Some((auto, a)), Some((other, b))) if auto == other => {
            let ratio = (a.ln() + (b.ln() - a.ln()) * t).exp();
            let ratio = decimal((ratio * 1e5).round() / 1e5);
            Some(if auto {
                format!("auto {ratio} / 1")
            } else {
                format!("{ratio} / 1")
            })
        }
        _ => None,
    }
}

/// The properties whose values are integers.
const INTEGER_PROPERTIES: &[&str] = &[
    "z-index",
    "order",
    "column-count",
    "orphans",
    "widows",
    "hyphenate-limit-lines",
];

/// The properties that are never negative.
const NON_NEGATIVE_PROPERTIES: &[&str] = &[
    "width",
    "height",
    "min-width",
    "min-height",
    "max-width",
    "max-height",
    "inline-size",
    "block-size",
    "min-inline-size",
    "min-block-size",
    "max-inline-size",
    "max-block-size",
    "padding",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "padding-block-start",
    "padding-block-end",
    "padding-inline-start",
    "padding-inline-end",
    "border-width",
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
    "outline-width",
    "column-rule-width",
    "border-radius",
    "border-top-left-radius",
    "border-top-right-radius",
    "border-bottom-right-radius",
    "border-bottom-left-radius",
    "font-size",
    "line-height",
    "font-stretch",
    "font-width",
    "font-size-adjust",
    "flex-grow",
    "flex-shrink",
    "flex-basis",
    "perspective",
    "column-gap",
    "row-gap",
    "gap",
    "column-width",
    "tab-size",
    "shape-margin",
    "stroke-width",
    "border-spacing",
    "background-size",
    "mask-size",
    "contain-intrinsic-width",
    "contain-intrinsic-height",
    "contain-intrinsic-inline-size",
    "contain-intrinsic-block-size",
    "contain-intrinsic-size",
    "hyphenate-limit-lines",
    "transition-duration",
    "animation-duration",
];

/// Whether a value can move between `from` and `to`, rather than switch.
fn can_interpolate(from: &str, to: &str) -> bool {
    from != to
        && LERPS
            .iter()
            .any(|lerp| lerp(from.trim(), to.trim(), 0.5).is_some())
}

/// Properties defined as "not animatable" by CSS specifications; they must never trigger CSS
/// transitions (including under `transition-property: all` or `allow-discrete`).
pub(crate) fn is_not_animatable(property: &str) -> bool {
    matches!(
        property,
        "all"
            | "direction"
            | "unicode-bidi"
            | "interpolate-size"
            | "transition"
            | "transition-property"
            | "transition-duration"
            | "transition-timing-function"
            | "transition-delay"
            | "transition-behavior"
            | "animation"
            | "animation-name"
            | "animation-duration"
            | "animation-timing-function"
            | "animation-delay"
            | "animation-iteration-count"
            | "animation-direction"
            | "animation-fill-mode"
            | "animation-play-state"
            | "animation-composition"
            | "animation-timeline"
            | "animation-range"
            | "animation-range-start"
            | "animation-range-end"
            | "view-timeline"
            | "view-timeline-name"
            | "view-timeline-axis"
            | "view-timeline-inset"
            | "scroll-timeline"
            | "scroll-timeline-name"
            | "scroll-timeline-axis"
            | "timeline-scope"
            | "will-change"
    )
}

/// Whether `property` can smoothly interpolate between `from` and `to` (including property-aware
/// shadow, individual transform, 2D matrix decomposition, and filter list interpolation).
#[allow(dead_code)]
pub(crate) fn can_interpolate_property(property: &str, from: &str, to: &str) -> bool {
    can_interpolate_property_ex(property, from, to, false)
}

pub(crate) fn can_interpolate_property_ex(
    property: &str,
    from: &str,
    to: &str,
    allow_keywords: bool,
) -> bool {
    if property == "display" || is_not_animatable(property) {
        return false;
    }
    if property == "aspect-ratio" {
        return from.trim() != to.trim() && aspect_ratio(from, to, 0.5).is_some();
    }
    let (from, to) = (
        endpoints::computed(property, from),
        endpoints::computed(property, to),
    );
    let (from, to) = (from.as_ref(), to.as_ref());
    if from == to {
        return false;
    }
    super::calc_size::can_interpolate(property, from, to, allow_keywords)
        || complex::can_interpolate_special(property, from, to)
        || (!endpoints::never_moves(property, from, to)
            && match endpoints::alike(property, from, to, 0.5) {
                Some((from, to)) => can_interpolate(&from, &to),
                None => can_interpolate(from, to),
            })
}

fn number(from: &str, to: &str, t: f32) -> Option<String> {
    let (a, b) = (from.parse::<f32>().ok()?, to.parse::<f32>().ok()?);
    Some(decimal(a + (b - a) * t))
}

/// A number with a unit (`12px`, `50%`, `90deg`, `0.3s`): both of the one unit, or one of them a
/// bare `0`, which is that unit's.
pub(super) fn measure(from: &str, to: &str, t: f32) -> Option<String> {
    let ((a, unit_a), (b, unit_b)) = (measured(from)?, measured(to)?);
    let unit = if unit_a.is_empty() { unit_b } else { unit_a };
    let alike =
        unit_a == unit_b || (unit_a.is_empty() && a == 0.) || (unit_b.is_empty() && b == 0.);
    alike.then(|| format!("{}{unit}", decimal(a + (b - a) * t)))
}

/// Cross-unit `<angle>` interpolation (`deg`, `rad`, `grad`, `turn`, or bare `0`), normalized to `deg`.
pub(super) fn angle_measure(from: &str, to: &str, t: f32) -> Option<String> {
    let (a, b) = (parse_angle_rad(from)?, parse_angle_rad(to)?);
    let deg = (a + (b - a) * t).to_degrees();
    Some(format!("{}deg", decimal(deg)))
}

/// Linearly interpolates between mixed `px`, `%`, and linear `calc(...)` combinations
/// (CSS Values 4 §10), producing a `px`, `%`, or `calc(...)` expression.
pub(super) fn mixed_px_percent(from: &str, to: &str, t: f32) -> Option<String> {
    let (a_px, a_pct, a_has_pct) = linear_px_pct_info(from)?;
    let (b_px, b_pct, b_has_pct) = linear_px_pct_info(to)?;
    Some(length_percentage(
        a_px + (b_px - a_px) * t,
        a_pct + (b_pct - a_pct) * t,
        a_has_pct || b_has_pct,
    ))
}

/// A length and a percentage as one value. A percentage of nothing is still said beside a length
/// when there was one to begin with (`calc(0% + 5px)`): what it is of may not be known.
pub(super) fn length_percentage(px: f32, pct: f32, has_pct: bool) -> String {
    let has_px = px.abs() > 1e-4;
    match (has_pct, has_px) {
        (false, _) => format!("{}px", decimal(px)),
        (true, false) => format!("{}%", decimal(pct)),
        (true, true) if px >= 0. => format!("calc({}% + {}px)", decimal(pct), decimal(px)),
        (true, true) => format!("calc({}% - {}px)", decimal(pct), decimal(-px)),
    }
}

pub(super) fn linear_px_pct(text: &str) -> Option<(f32, f32)> {
    let (px, pct, _) = linear_px_pct_info(text)?;
    Some((px, pct))
}

pub(super) fn linear_px_pct_info(text: &str) -> Option<(f32, f32, bool)> {
    let trimmed = text.trim();
    if let Some((n, unit)) = measured(trimmed) {
        return match unit {
            "px" => Some((n, 0., false)),
            "%" => Some((0., n, true)),
            "" if n == 0. => Some((0., 0., false)),
            _ => None,
        };
    }
    let (name, inner) = function_parts(trimmed)?;
    if !matches!(
        name.to_ascii_lowercase().as_str(),
        "calc" | "min" | "max" | "clamp"
    ) || has_relative_unit(inner)
    {
        return None;
    }
    let resolved = super::calc::length_calc(
        trimmed,
        super::ROOT_FONT_SIZE,
        super::ROOT_FONT_SIZE,
        &super::media::Environment::default(),
    )?;
    Some((resolved.px, resolved.percent, resolved.has_percent))
}

/// Returns true when a math expression contains font- or viewport-relative units that cannot be
/// folded without layout/element metrics.
fn has_relative_unit(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() || bytes[i] == b'.' {
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            if i > start {
                let unit = &text[start..i];
                if !unit.eq_ignore_ascii_case("px") && !unit.eq_ignore_ascii_case("e") {
                    return true;
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

/// A number and the unit after it: `12px` as `(12, "px")`.
pub(super) fn measured(text: &str) -> Option<(f32, &str)> {
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+')))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let valid = unit.chars().all(|c| c.is_ascii_alphabetic() || c == '%');
    (valid && !number.is_empty()).then_some(())?;
    Some((number.parse().ok()?, unit))
}

pub(super) fn tint(from: &str, to: &str, t: f32) -> Option<String> {
    if let Some(color) = super::color_value::interpolate(from, to, t) {
        return Some(color);
    }
    let (a, b) = (color(from)?, color(to)?);
    let mix = |i: usize| a[i] + (b[i] - a[i]) * t;
    Some(srgb_text(mix(0), mix(1), mix(2), mix(3)))
}

/// `visibility` between `visible` and a hidden one is `visible` the whole way, so that a fade
/// that ends hidden is seen to its end.
fn visibility(from: &str, to: &str, t: f32) -> Option<String> {
    let known = |v: &str| matches!(v, "visible" | "hidden" | "collapse");
    (known(from) && known(to) && (from == "visible" || to == "visible")).then(|| {
        // Past the ends it is what the end is.
        if t <= 0. {
            from.to_owned()
        } else if t >= 1. {
            to.to_owned()
        } else {
            "visible".to_owned()
        }
    })
}

/// Lists and functions whose parts line up: `translateX(0px) scale(1)` to
/// `translateX(10px) scale(1.2)`, each part moving on its own. `none` is the identity of what
/// it is moved to or from.
pub(super) fn structure(from: &str, to: &str, t: f32) -> Option<String> {
    let (identity_from, identity_to);
    let (from, to) = match (from, to) {
        ("none", other) => {
            identity_from = identity(other)?;
            (identity_from.as_str(), other)
        }
        (other, "none") => {
            identity_to = identity(other)?;
            (other, identity_to.as_str())
        }
        pair => pair,
    };
    for separator in [',', ' '] {
        let split = |text| match separator {
            ',' => split_trimmed(text, ','),
            _ => css_words(text),
        };
        let (a, b) = (split(from), split(to));
        if a.len() > 1 || b.len() > 1 {
            if a.len() != b.len() {
                return None;
            }
            let parts: Option<Vec<String>> = a.iter().zip(&b).map(|(x, y)| part(x, y, t)).collect();
            let joiner = if separator == ',' { ", " } else { " " };
            return parts.map(|parts| parts.join(joiner));
        }
    }
    let ((name, a), (other, b)) = (function_parts(from)?, function_parts(to)?);
    name.eq_ignore_ascii_case(other).then_some(())?;
    // `repeat()`s of different counts are different lists: they do not move into each other.
    if name.eq_ignore_ascii_case("repeat") {
        let count = |args: &str| {
            split_outside(args, ',')
                .first()
                .map(|c| c.trim().to_owned())
        };
        (count(a) == count(b)).then_some(())?;
    }
    Some(format!(
        "{name}({})",
        structure(a, b, t).or_else(|| part(a, b, t))?
    ))
}

/// One part of a list or function: the same text, or two values that move.
fn part(from: &str, to: &str, t: f32) -> Option<String> {
    if from == to {
        return Some(from.to_owned());
    }
    LERPS.iter().find_map(|lerp| lerp(from, to, t))
}

/// The functions whose neutral argument is one, not zero.
const ONE: &[&str] = &[
    "scale",
    "scalex",
    "scaley",
    "scalez",
    "scale3d",
    "brightness",
    "contrast",
    "saturate",
    "opacity",
];

/// What `none` stands for beside `value`, a list of functions: each function with its
/// arguments made neutral — `rotate(90deg)` is `rotate(0deg)`, `scale(2)` is `scale(1)`.
pub(super) fn identity(value: &str) -> Option<String> {
    let neutral: Option<Vec<String>> = css_words(value)
        .into_iter()
        .map(|word| {
            let (name, args) = function_parts(word)?;
            let lower = name.to_ascii_lowercase();
            match lower.as_str() {
                "matrix" => return Some("matrix(1, 0, 0, 1, 0, 0)".to_owned()),
                "matrix3d" => {
                    return Some(
                        "matrix3d(1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1)".to_owned(),
                    );
                }
                "drop-shadow" => {
                    return Some("drop-shadow(0px 0px 0px rgba(0, 0, 0, 0))".to_owned());
                }
                _ => {}
            }
            let one = ONE.contains(&lower.as_str());
            let args: Option<Vec<String>> = split_outside(args, ',')
                .iter()
                .map(|arg| {
                    let trimmed = arg.trim();
                    if let Some((_, unit)) = measured(trimmed) {
                        Some(format!("{}{unit}", if one { 1 } else { 0 }))
                    } else if linear_px_pct(trimmed).is_some() {
                        Some(if one { "1" } else { "0px" }.to_owned())
                    } else {
                        None
                    }
                })
                .collect();
            Some(format!("{name}({})", args?.join(", ")))
        })
        .collect();
    neutral.map(|words| words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_interpolate_only_where_they_share_a_kind() {
        assert_eq!(interpolate("0", "1", 0.5), "0.5");
        assert_eq!(interpolate("0px", "10px", 0.25), "2.5px");
        assert_eq!(interpolate("0", "10px", 0.5), "5px");
        assert_eq!(
            interpolate("rgba(0, 0, 0, 0)", "rgb(0, 0, 0)", 0.5),
            "rgba(0, 0, 0, 0.5)"
        );
        assert_eq!(interpolate("none", "block", 0.4), "none");
        assert_eq!(interpolate("none", "block", 0.6), "block");
        assert_eq!(interpolate("10px", "2em", 0.4), "10px");
    }

    #[test]
    fn lists_and_functions_move_part_by_part() {
        assert_eq!(
            interpolate("translateX(0px) scale(1)", "translateX(10px) scale(2)", 0.5),
            "translateX(5px) scale(1.5)"
        );
        assert_eq!(
            interpolate("0 0 4px rgb(0, 0, 0)", "0 0 8px rgb(255, 255, 255)", 0.5),
            "0 0 6px rgb(128, 128, 128)"
        );
        // Functions that do not line up switch instead.
        assert_eq!(interpolate("scale(1)", "rotate(90deg)", 0.4), "scale(1)");
        assert!(can_interpolate("translateX(0px)", "translateX(5px)"));
        assert!(!can_interpolate("block", "none"));
    }

    #[test]
    fn a_list_may_be_separated_by_any_css_whitespace() {
        // CSS Syntax 3 section 4.2: whitespace is a space, a tab or a newline.
        assert_eq!(
            interpolate(
                "translateX(0px)\n\tscale(1)",
                "translateX(10px)\n\tscale(2)",
                0.5
            ),
            "translateX(5px) scale(1.5)"
        );
        assert_eq!(
            interpolate("none", "rotate(90deg)\tscale(2)", 0.5),
            "rotate(45deg) scale(1.5)"
        );
    }

    #[test]
    fn none_is_the_identity_of_what_it_moves_to() {
        assert_eq!(interpolate("none", "rotate(360deg)", 0.5), "rotate(180deg)");
        assert_eq!(interpolate("scale(3)", "none", 0.5), "scale(2)");
        assert_eq!(
            interpolate("none", "translate(10px, 20px) scale(2)", 0.5),
            "translate(5px, 10px) scale(1.5)"
        );
    }

    #[test]
    fn visibility_is_visible_while_either_end_is() {
        let at = |property, from, to, t| interpolate_property(property, from, to, t);
        assert_eq!(at("visibility", "visible", "hidden", 0.9), "visible");
        assert_eq!(at("visibility", "hidden", "visible", 0.1), "visible");
        assert!(can_interpolate_property("visibility", "visible", "hidden"));
        assert!(!can_interpolate_property(
            "visibility",
            "hidden",
            "collapse"
        ));
        // The same words of another property say nothing about what is seen.
        assert_eq!(at("overflow", "visible", "hidden", 0.9), "hidden");
        assert!(!can_interpolate_property("overflow", "visible", "hidden"));
    }

    #[test]
    fn past_the_ends_values_go_on_within_what_the_property_takes() {
        assert_eq!(interpolate_property("left", "0px", "10px", 1.5), "15px");
        assert_eq!(interpolate_property("left", "0px", "10px", -0.5), "-5px");
        assert_eq!(interpolate_property("width", "0px", "10px", -0.5), "0px");
        assert_eq!(interpolate_property("opacity", "0", "1", 1.5), "1");
        assert_eq!(interpolate_property("z-index", "1", "4", 0.6), "3");
        assert_eq!(
            interpolate_property("visibility", "visible", "hidden", 1.5),
            "hidden"
        );
        assert_eq!(
            interpolate_property("font-style", "oblique -90deg", "oblique 90deg", -1.),
            "oblique -90deg"
        );
    }

    #[test]
    fn ratios_move_as_their_logarithms() {
        assert_eq!(
            interpolate_property("aspect-ratio", "1 / 2", "2 / 1", 0.5),
            "1 / 1"
        );
        assert_eq!(
            interpolate_property("aspect-ratio", "0.5", "2", 1.5),
            "4 / 1"
        );
        assert_eq!(
            interpolate_property("aspect-ratio", "auto 1 / 2", "auto 2 / 1", 0.),
            "auto 0.5 / 1"
        );
        assert_eq!(
            interpolate_property("aspect-ratio", "1 / 0", "1 / 1", -0.3),
            "1 / 0"
        );
        assert_eq!(
            interpolate_property("aspect-ratio", "auto", "2 / 1", 0.6),
            "2 / 1"
        );
    }

    #[test]
    fn layers_shapes_and_filters_move_as_they_compute() {
        let half = |property, from, to| interpolate_property(property, from, to, 0.5);
        for (property, from, to, want) in [
            ("background-position", "left top", "right bottom", "50% 50%"),
            (
                "background-position",
                "0% 0%",
                "20px 20px",
                "calc(0% + 10px) calc(0% + 10px)",
            ),
            (
                "background-size",
                "10px 10px",
                "20px 20px, 0px 0px",
                "15px 15px, 5px 5px",
            ),
            ("filter", "blur()", "blur(10px)", "blur(5px)"),
            (
                "clip-path",
                "inset(0px)",
                "xywh(10px 10px 50% 50%)",
                "inset(5px calc(25% - 5px) calc(25% - 5px) 5px)",
            ),
        ] {
            assert_eq!(half(property, from, to), want, "{property}: {from} to {to}");
        }
        // A filter's amount stays one it can be, past the ends too.
        assert_eq!(
            interpolate_property("filter", "none", "blur(10px)", -1.),
            "blur(0px)"
        );
        assert_eq!(
            interpolate_property("filter", "none", "sepia(1)", 2.),
            "sepia(1)"
        );
        // `none` is a shape like no other: it switches.
        assert!(!can_interpolate_property(
            "clip-path",
            "none",
            "inset(20px)"
        ));
        assert!(!can_interpolate_property("aspect-ratio", "1 / 0", "1 / 1"));
        assert!(can_interpolate_property("aspect-ratio", "0.5", "2 / 1"));
    }

    #[test]
    fn repeats_of_other_counts_do_not_move() {
        assert_eq!(
            interpolate("repeat(2, 10px)", "repeat(3, 20px)", 0.4),
            "repeat(2, 10px)"
        );
        assert_eq!(
            interpolate("repeat(2, 10px)", "repeat(2, 20px)", 0.5),
            "repeat(2, 15px)"
        );
    }

    #[test]
    fn box_and_text_shadow_interpolate_from_none_and_pad_layers() {
        assert!(can_interpolate_property(
            "box-shadow",
            "none",
            "0px 4px 12px rgba(0, 0, 0, 0.2)"
        ));
        assert_eq!(
            interpolate_property("box-shadow", "none", "0px 4px 12px rgba(0, 0, 0, 0.4)", 0.5),
            "rgba(0, 0, 0, 0.2) 0px 2px 6px 0px"
        );
        assert_eq!(
            interpolate_property("text-shadow", "none", "2px 4px 6px rgba(0, 0, 0, 0.5)", 0.5),
            "rgba(0, 0, 0, 0.25) 1px 2px 3px"
        );
        assert_eq!(
            interpolate_property(
                "box-shadow",
                "0px 2px 4px rgb(0, 0, 0)",
                "0px 4px 8px rgb(0, 0, 0), inset 0px 2px 4px rgba(255, 0, 0, 0.5)",
                0.5
            ),
            "rgb(0, 0, 0) 0px 3px 6px 0px, rgba(255, 0, 0, 0.25) 0px 1px 2px 0px inset"
        );
    }

    #[test]
    fn individual_transforms_interpolate_from_none() {
        assert!(can_interpolate_property("scale", "none", "1.2"));
        assert_eq!(interpolate_property("scale", "none", "1.2", 0.5), "1.1");
        assert_eq!(
            interpolate_property("scale", "none", "2 1.5", 0.5),
            "1.5 1.25"
        );
        assert!(can_interpolate_property("translate", "none", "0px -10px"));
        assert_eq!(
            interpolate_property("translate", "none", "10px -20px", 0.5),
            "5px -10px"
        );
        assert!(can_interpolate_property("rotate", "none", "0.5turn"));
        assert_eq!(
            interpolate_property("rotate", "none", "0.5turn", 0.5),
            "90deg"
        );
    }

    #[test]
    fn transform_falls_back_to_2d_matrix_decomposition() {
        assert!(can_interpolate_property(
            "transform",
            "translateX(0px)",
            "translate3d(20px, 10px, 0px)"
        ));
        let mid = interpolate_property(
            "transform",
            "translateX(0px)",
            "translate3d(20px, 10px, 0px)",
            0.5,
        );
        assert_eq!(mid, "translate3d(10px, 5px, 0px)");
        assert_eq!(
            format_mat4(eval_transform_4x4(&mid, None, 16., 16.).expect("mat4")),
            "matrix(1, 0, 0, 1, 10, 5)"
        );
        assert_eq!(
            interpolate_property("transform", "none", "matrix(1, 0, 0, 1, 20, 40)", 0.5),
            "matrix(1, 0, 0, 1, 10, 20)"
        );
        assert!(can_interpolate_property(
            "transform",
            "scale(1)",
            "rotate(90deg)"
        ));
    }

    #[test]
    fn filters_and_angles_interpolate_across_units_and_drop_shadow() {
        assert_eq!(interpolate("0deg", "1turn", 0.25), "90deg");
        assert!(can_interpolate_property(
            "filter",
            "none",
            "drop-shadow(0px 4px 8px rgba(0, 0, 0, 0.5))"
        ));
        assert_eq!(
            interpolate_property(
                "filter",
                "none",
                "drop-shadow(0px 4px 8px rgba(0, 0, 0, 0.5))",
                0.5
            ),
            "drop-shadow(rgba(0, 0, 0, 0.25) 0px 2px 4px)"
        );
        assert_eq!(
            interpolate_property("filter", "brightness(1)", "brightness(1.2) blur(4px)", 0.5),
            "brightness(1.1) blur(2px)"
        );
    }
}
