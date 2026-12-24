//! Keyframes: the frames a `@keyframes` rule or a script gives, read in the style of the element
//! they run on, and the values they give at a point between them.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::css::calc::{length, math_text};
use crate::css::cascade::Style;
use crate::css::easing::Easing;
use crate::css::interpolate::{Composite, composite_property, interpolate_property};
use crate::css::media::Environment;
use crate::css::sheet::{Declaration, declarations};
use crate::css::shorthand::expansion;
use crate::css::syntax::{matching_brace, matching_parenthesis, split_outside};
use crate::css::values::{
    ROOT_FONT_SIZE, computed_length_value, initial_value, is_inherited, substitute,
    unprefix_property,
};

/// One keyframe: where it falls, what it sets, how it composites, and how it moves on to the next.
#[derive(Clone, Debug)]
struct Frame {
    offset: f32,
    declarations: Vec<Declaration>,
    easing: Option<Easing>,
    composite: Option<Composite>,
}

/// A `@keyframes` rule: the values a property takes, by where the rule puts them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Keyframes {
    frames: Vec<Frame>,
}

/// Input tuple for constructing a [`Keyframes`] frame with optional easing and composite mode.
pub(crate) type KeyframeInput = (f32, Vec<Declaration>, Option<Easing>, Option<Composite>);

/// Snapshot tuple for `KeyframeEffect.prototype.getKeyframes()`.
pub(crate) type KeyframeSnapshot = (
    f32,
    Vec<(String, String)>,
    Option<String>,
    Option<Composite>,
);

impl Keyframes {
    /// Reads the body of `@keyframes`: `0%, 50% { … }` into offsets and declarations.
    pub(crate) fn parse(body: &str) -> Self {
        let mut frames = Vec::new();
        let mut rest = body;
        while let Some(open) = rest.find('{') {
            let close = matching_brace(rest, open).unwrap_or(rest.len() - 1);
            let declarations = declarations(&rest[open + 1..close]);
            let easing = declarations
                .iter()
                .rfind(|d| d.name == "animation-timing-function")
                .map(|d| Easing::parse(&d.value));
            let composite = declarations
                .iter()
                .rfind(|d| d.name == "animation-composition")
                .and_then(|d| Composite::from_keyframe_name(&d.value));
            let offsets: Vec<f32> = split_outside(rest[..open].trim(), ',')
                .iter()
                .filter_map(|s| offset(s.trim()))
                .collect();
            frames.extend(
                offsets
                    .into_iter()
                    .map(|at| (at, declarations.clone(), easing.clone(), composite)),
            );
            rest = rest.get(close + 1..).unwrap_or("");
        }
        Self::from_frames_with_composite(frames)
    }

    /// Frames a script or `@keyframes` rule gave — offset, declarations, optional per-frame
    /// easing, and optional per-frame composite mode — sorted by offset.
    pub(crate) fn from_frames_with_composite(frames: Vec<KeyframeInput>) -> Self {
        let mut frames: Vec<Frame> = frames
            .into_iter()
            .map(|(offset, declarations, easing, composite)| Frame {
                offset,
                declarations: animatable(declarations),
                easing,
                composite,
            })
            .collect();
        frames.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        Keyframes { frames }
    }

    /// The same keyframes with every `var()` in them read in the style of the element they run
    /// on; a value that cannot be is left out, as an invalid declaration is.
    pub(crate) fn in_context(self: &Arc<Self>, base: &Style, parent: Option<&Style>) -> Arc<Self> {
        let varied = |d: &Declaration| d.value.contains("var(");
        let keyword = |d: &Declaration| css_wide(&d.value).is_some();
        let has_calc = |d: &Declaration| d.value.to_ascii_lowercase().contains("calc(");
        if !self
            .frames
            .iter()
            .flat_map(|f| &f.declarations)
            .any(|d| varied(d) || keyword(d) || has_calc(d))
        {
            return self.clone();
        }
        let custom: HashMap<String, String> = base
            .iter()
            .filter(|(name, _)| name.starts_with("--"))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        let font_size = base
            .get("font-size")
            .and_then(|s| length(s, ROOT_FONT_SIZE))
            .unwrap_or(ROOT_FONT_SIZE);
        let mut frames = self.frames.clone();
        for frame in &mut frames {
            for declaration in &mut frame.declarations {
                if varied(declaration) {
                    declaration.value =
                        substitute(&declaration.value, &custom, 0).unwrap_or_default();
                }
                if !declaration.value.is_empty()
                    && declaration.value.to_ascii_lowercase().contains("calc(")
                {
                    declaration.value = fold_keyframe_calcs(&declaration.value, font_size);
                }
                // `initial`, `inherit` and `unset` are the values they stand for on this
                // element: the initial value, or the parent's.
                if let Some(word) = css_wide(&declaration.value) {
                    let name = declaration.name.as_str();
                    let inherit = word == "inherit" || (word == "unset" && is_inherited(name));
                    let from_parent = parent.filter(|_| inherit).and_then(|p| p.get(name));
                    let resolved = from_parent
                        .map(String::as_str)
                        .or_else(|| initial_value(name, None));
                    // A keyword no value stands for here is kept, and moves as a word does.
                    if let Some(resolved) = resolved {
                        declaration.value = resolved.to_owned();
                    }
                }
            }
            frame.declarations.retain(|d| !d.value.is_empty());
        }
        Arc::new(Keyframes { frames })
    }

    /// The values it gives at `t`, over the `base` style: a property no frame sets at an end
    /// takes the base value there — or its initial value, when the element has none — as CSS
    /// says. Between two frames the first one's easing moves it, `interval` when it has none.
    pub(crate) fn style_at(&self, base: &Style, t: f32, interval: &Easing) -> Style {
        static EMPTY: std::sync::OnceLock<crate::fxhash::FxHashMap<String, String>> =
            std::sync::OnceLock::new();
        self.style_at_with_registered(
            base,
            t,
            interval,
            Composite::Replace,
            EMPTY.get_or_init(Default::default),
        )
    }

    /// Like [`Keyframes::style_at`], additionally performing typed interpolation for `@property`
    /// registered custom properties and Web Animations `composite` (`add` / `accumulate`).
    pub(crate) fn style_at_with_registered(
        &self,
        base: &Style,
        t: f32,
        interval: &Easing,
        effect_composite: Composite,
        registered: &crate::fxhash::FxHashMap<String, String>,
    ) -> Style {
        let mut properties: Vec<&str> = Vec::new();
        for declaration in self.frames.iter().flat_map(|f| &f.declarations) {
            if !properties.contains(&declaration.name.as_str()) {
                properties.push(&declaration.name);
            }
        }
        let font_size = base
            .get("font-size")
            .and_then(|s| length(s, ROOT_FONT_SIZE))
            .unwrap_or(ROOT_FONT_SIZE);
        let mut out = Style::new();
        for property in properties {
            let under_resolved = value_of(base, property).map(|raw| {
                computed_length_value(property, raw, font_size, || ROOT_FONT_SIZE).into_owned()
            });
            let mut stops: Vec<(f32, Cow<'_, str>, &Easing)> = self
                .frames
                .iter()
                .filter_map(|frame| {
                    let found = frame.declarations.iter().rfind(|d| d.name == property)?;
                    let easing = frame.easing.as_ref().unwrap_or(interval);
                    let comp = frame.composite.unwrap_or(effect_composite);
                    let resolved =
                        computed_length_value(property, found.value.as_str(), font_size, || {
                            ROOT_FONT_SIZE
                        });
                    let value = if comp != Composite::Replace
                        && let Some(under) = under_resolved.as_deref()
                    {
                        Cow::Owned(composite_property(property, under, &resolved, comp))
                    } else {
                        resolved
                    };
                    Some((frame.offset, value, easing))
                })
                .collect();
            // Under the frames there is the element's own value, held at both ends.
            if let Some(under) = under_resolved.as_deref() {
                if stops.first().is_none_or(|(offset, ..)| *offset > 0.) {
                    stops.insert(0, (0., Cow::Borrowed(under), interval));
                }
                if stops.last().is_none_or(|(offset, ..)| *offset < 1.) {
                    stops.push((1., Cow::Borrowed(under), interval));
                }
            }
            let stop_refs: Vec<(f32, &str, &Easing)> =
                stops.iter().map(|(o, v, e)| (*o, v.as_ref(), *e)).collect();
            let syntax = property
                .starts_with("--")
                .then(|| registered.get(property).map(String::as_str))
                .flatten();
            out.insert(property.to_owned(), sample(property, syntax, &stop_refs, t));
        }
        out
    }

    /// Snapshot of keyframe offsets, `(property, value)` pairs, per-frame easing CSS text, and
    /// per-frame composite operation for `KeyframeEffect.prototype.getKeyframes()`.
    pub(crate) fn raw_frames(&self) -> Vec<KeyframeSnapshot> {
        self.frames
            .iter()
            .map(|f| {
                let decls = f
                    .declarations
                    .iter()
                    .map(|d| (d.name.clone(), d.value.clone()))
                    .collect();
                (
                    f.offset,
                    decls,
                    f.easing.as_ref().map(Easing::as_css),
                    f.composite,
                )
            })
            .collect()
    }
}

/// Folds static `calc(...)` sub-expressions (e.g. `translateY(calc(64px * -1))` ->
/// `translateY(-64px)`) so keyframe interpolation sees simplified length/percentage values.
fn fold_keyframe_calcs(value: &str, font_size: f32) -> String {
    let env = Environment::default();
    let lower = value.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len());
    let mut at = 0;
    while let Some(rel) = lower[at..].find("calc(") {
        let start = at + rel;
        let open = start + 4;
        out.push_str(&value[at..start]);
        let Some(close) = matching_parenthesis(value, open) else {
            out.push_str(&value[start..]);
            return out;
        };
        let expr = &value[start..=close];
        if !has_viewport_unit(&expr[5..expr.len() - 1])
            && let Some(folded) = math_text(expr, font_size, ROOT_FONT_SIZE, &env)
        {
            out.push_str(&folded);
        } else {
            out.push_str(expr);
        }
        at = close + 1;
    }
    out.push_str(&value[at..]);
    out
}

fn has_viewport_unit(inner: &str) -> bool {
    let lower = inner.to_ascii_lowercase();
    for unit in [
        "vw", "vh", "vmin", "vmax", "vi", "vb", "cqw", "cqh", "cqi", "cqb",
    ] {
        if lower.contains(unit) {
            return true;
        }
    }
    false
}

/// The CSS-wide keyword `value` is, in lower case: `initial`, `inherit` or `unset`.
fn css_wide(value: &str) -> Option<&'static str> {
    let value = value.trim();
    ["initial", "inherit", "unset"]
        .into_iter()
        .find(|word| value.eq_ignore_ascii_case(word))
}

/// `property` of `style`, or its initial value when the style says nothing of it: a style holds
/// what the cascade set, and a property no rule mentions still has a value to move from or to.
pub(super) fn value_of<'a>(style: &'a Style, property: &str) -> Option<&'a str> {
    let raw = style.get(property).map(String::as_str);
    if matches!(
        property,
        "border-top-color"
            | "border-right-color"
            | "border-bottom-color"
            | "border-left-color"
            | "outline-color"
            | "text-decoration-color"
            | "column-rule-color"
    ) && (raw.is_none() || raw.is_some_and(|v| v.eq_ignore_ascii_case("currentcolor")))
    {
        return Some(style.get("color").map_or("rgb(0, 0, 0)", String::as_str));
    }
    if matches!(
        property,
        "outline-width" | "gap" | "row-gap" | "column-gap" | "letter-spacing" | "word-spacing"
    ) && (raw.is_none() || raw.is_some_and(|v| v.eq_ignore_ascii_case("normal")))
    {
        return Some("0px");
    }
    raw.or_else(|| initial_value(property, None))
}

/// The declarations of a keyframe that animate: shorthands opened into the longhands that move,
/// and not what is no property of the element's (`animation-timing-function` is the frame's
/// easing).
fn animatable(declarations: Vec<Declaration>) -> Vec<Declaration> {
    let mut out = Vec::new();
    for mut declaration in declarations {
        let canonical = unprefix_property(&declaration.name);
        if canonical != declaration.name {
            declaration.name = canonical.to_owned();
        }
        if declaration.name.starts_with("animation") || declaration.name.starts_with("transition") {
            continue;
        }
        if declaration.name == "font"
            && let Some(opened) = crate::css::values::font_longhands(&declaration.value)
        {
            for (name, mut value) in opened {
                if name == "font-weight" {
                    if value.eq_ignore_ascii_case("normal") {
                        value = "400".to_owned();
                    } else if value.eq_ignore_ascii_case("bold") {
                        value = "700".to_owned();
                    }
                } else if name == "font-stretch" {
                    value = crate::css::font_stretch_computed(&value);
                }
                out.push(Declaration {
                    name: name.to_owned(),
                    value,
                    important: false,
                });
            }
            continue;
        }
        let Some(expand) = expansion(&declaration.name) else {
            out.push(declaration);
            continue;
        };
        let mut opened = Style::new();
        expand(&mut opened, &declaration.name, &declaration.value);
        opened.remove(&declaration.name);
        let mut named: Vec<_> = opened.into_iter().collect();
        named.sort();
        out.extend(named.into_iter().map(|(name, value)| Declaration {
            name,
            value,
            important: false,
        }));
    }
    out
}

fn offset(text: &str) -> Option<f32> {
    match text {
        "from" => Some(0.),
        "to" => Some(1.),
        _ => text
            .strip_suffix('%')?
            .trim()
            .parse::<f32>()
            .ok()
            .map(|p| p / 100.),
    }
}

/// Typed interpolation for `@property`-registered custom properties (`<color>`, `<length>`,
/// `<percentage>`, `<length-percentage>`, `<number>`, `<integer>`, `<angle>`).
pub(super) fn interpolate_registered_custom(syntax: &str, from: &str, to: &str, t: f32) -> String {
    let syn = syntax.trim().trim_matches(['"', '\'']).trim();
    match syn {
        "<color>" => interpolate_property("color", from, to, t),
        "<length>" | "<percentage>" | "<length-percentage>" => {
            interpolate_property("width", from, to, t)
        }
        "<number>" => interpolate_property("opacity", from, to, t),
        "<integer>" => interpolate_property("z-index", from, to, t),
        "<angle>" => interpolate_angle(from, to, t)
            .unwrap_or_else(|| if t < 0.5 { from } else { to }.to_owned()),
        _ => if t < 0.5 { from } else { to }.to_owned(),
    }
}

fn parse_angle_deg(text: &str) -> Option<f32> {
    let s = text.trim();
    if let Some(v) = s.strip_suffix("deg") {
        v.trim().parse::<f32>().ok()
    } else if let Some(v) = s.strip_suffix("rad") {
        v.trim().parse::<f32>().ok().map(f32::to_degrees)
    } else if let Some(v) = s.strip_suffix("grad") {
        v.trim().parse::<f32>().ok().map(|g| g * 0.9)
    } else if let Some(v) = s.strip_suffix("turn") {
        v.trim().parse::<f32>().ok().map(|n| n * 360.)
    } else {
        None
    }
}

fn interpolate_angle(from: &str, to: &str, t: f32) -> Option<String> {
    let a = parse_angle_deg(from)?;
    let b = parse_angle_deg(to)?;
    let v = a + (b - a) * t;
    let rounded = (v * 1000.).round() / 1000.;
    if (rounded - rounded.round()).abs() < 1e-4 {
        Some(format!("{}deg", rounded.round() as i64))
    } else {
        Some(format!("{rounded}deg"))
    }
}

fn sample(property: &str, syntax: Option<&str>, stops: &[(f32, &str, &Easing)], t: f32) -> String {
    if stops.is_empty() {
        return String::new();
    }
    if stops.len() == 1 {
        return stops[0].1.to_owned();
    }
    // Select the enclosing segment; outside `[first, last]` extrapolate along the first or last
    // non-degenerate segment per Web Animations 1 §5.2.3 so overshooting easings move past ends.
    let (from_offset, from, easing, to_offset, to) = if t < stops[0].0 {
        let (a, b) = (stops[0], stops[1]);
        (a.0, a.1, a.2, b.0, b.1)
    } else if t > stops[stops.len() - 1].0 {
        let (a, b) = (stops[stops.len() - 2], stops[stops.len() - 1]);
        (a.0, a.1, a.2, b.0, b.1)
    } else if let Some(pair) = stops.windows(2).find(|p| t <= p[1].0) {
        (pair[0].0, pair[0].1, pair[0].2, pair[1].0, pair[1].1)
    } else {
        return stops[stops.len() - 1].1.to_owned();
    };
    let span = to_offset - from_offset;
    let along = if span <= f32::EPSILON {
        if t < from_offset { 0. } else { 1. }
    } else {
        easing.at((t - from_offset) / span)
    };
    if property.starts_with("--") {
        if let Some(syn) = syntax {
            return interpolate_registered_custom(syn, from, to, along);
        }
        return if along < 0.5 { from } else { to }.to_owned();
    }
    interpolate_property(property, from, to, along)
}
