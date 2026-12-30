//! Keyframes: the frames a `@keyframes` rule or a script gives, read in the style of the element
//! they run on, and the values they give at a point between them.

use std::borrow::Cow;
use std::sync::Arc;

use crate::css::calc::{Metrics, length, length_calc_with_metrics, math_text_with_metrics};
use crate::css::cascade::Style;
use crate::css::color::color_text_with_current;
use crate::css::easing::Easing;
use crate::css::interpolate::{
    Composite, composite_property_ex, computed_shadows, interpolate_property,
    interpolate_property_ex, is_not_animatable,
};
use crate::css::layers;
use crate::css::logical::{WritingMode, maybe_logical, physical};
use crate::css::media::Environment;
use crate::css::post::{
    Surroundings, font_size_of, has_viewport_unit, is_color_property, is_dark_scheme,
    mentions_cascade_unit,
};
use crate::css::sheet::{Declaration, declarations};
use crate::css::shorthand::expansion;
use crate::css::syntax::{decimal, matching_brace, matching_parenthesis, split_outside};
use crate::css::transform::parse_angle_rad;
use crate::css::values::{
    MEDIUM, ROOT_FONT_SIZE, computed_length_value, font_size_px, initial_value, is_inherited,
    starts_at_current_color, unset_line_width,
};
use crate::css::variables::substitute;

/// One keyframe: where it falls, what it sets, how it composites, and how it moves on to the next.
#[derive(Clone, Debug)]
struct Frame {
    /// Author-specified offset (`None` when omitted in JS keyframes).
    specified_offset: Option<f64>,
    /// Exact computed offset in `[0, 1]` (f64 for Web Animations `getKeyframes()`).
    computed_offset: f64,
    /// Computed offset in `[0, 1]` for interpolation sampling.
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

/// Script keyframe input preserving author-specified offset (`None` when omitted).
pub(crate) type ScriptKeyframeInput = (
    Option<f64>,
    Vec<Declaration>,
    Option<Easing>,
    Option<Composite>,
);

/// Snapshot tuple `(specified_offset, computed_offset, declarations, easing, composite)` for
/// `KeyframeEffect.prototype.getKeyframes()`.
pub(crate) type KeyframeSnapshot = (
    Option<f64>,
    f64,
    Vec<(String, String)>,
    Option<String>,
    Option<Composite>,
);

impl Keyframes {
    /// Every declaration of its frames.
    pub(crate) fn declarations(&self) -> impl Iterator<Item = &Declaration> {
        self.frames.iter().flat_map(|frame| &frame.declarations)
    }

    /// The declarations of each of its frames, to be changed.
    pub(crate) fn declarations_mut(&mut self) -> impl Iterator<Item = &mut [Declaration]> {
        self.frames
            .iter_mut()
            .map(|frame| frame.declarations.as_mut_slice())
    }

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

    /// Frames a CSS `@keyframes` rule gave — explicit offset, declarations, optional per-frame
    /// easing, and optional per-frame composite mode — sorted by offset.
    pub(crate) fn from_frames_with_composite(frames: Vec<KeyframeInput>) -> Self {
        let mut frames: Vec<Frame> = frames
            .into_iter()
            .map(|(offset, declarations, easing, composite)| Frame {
                specified_offset: Some(f64::from(offset)),
                computed_offset: f64::from(offset),
                offset,
                declarations: animatable(declarations),
                easing,
                composite,
            })
            .collect();
        frames.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        Keyframes { frames }
    }

    /// Script keyframes with optional author-specified offsets, resolving missing offsets per
    /// Web Animations 1 §5.3 ("Compute missing keyframe offsets").
    pub(crate) fn from_script_frames(input: Vec<ScriptKeyframeInput>) -> Self {
        let len = input.len();
        if len == 0 {
            return Self::default();
        }
        let mut frames: Vec<Frame> = input
            .into_iter()
            .map(
                |(specified_offset, declarations, easing, composite)| Frame {
                    specified_offset,
                    computed_offset: specified_offset.unwrap_or(f64::NAN),
                    offset: specified_offset.map_or(f32::NAN, |o| o as f32),
                    declarations: animatable(declarations),
                    easing,
                    composite,
                },
            )
            .collect();
        if len == 1 {
            if frames[0].computed_offset.is_nan() {
                frames[0].computed_offset = 1.;
            }
            frames[0].offset = frames[0].computed_offset as f32;
            return Keyframes { frames };
        }
        if frames[len - 1].computed_offset.is_nan() {
            frames[len - 1].computed_offset = 1.;
        }
        if frames[0].computed_offset.is_nan() {
            frames[0].computed_offset = 0.;
        }
        let mut prev = 0usize;
        for i in 1..len {
            if !frames[i].computed_offset.is_nan() {
                if i > prev + 1 {
                    let start = frames[prev].computed_offset;
                    let end = frames[i].computed_offset;
                    let span = (i - prev) as f64;
                    for (step, frame) in frames[(prev + 1)..i].iter_mut().enumerate() {
                        frame.computed_offset = start + (end - start) * (step + 1) as f64 / span;
                    }
                }
                prev = i;
            }
        }
        for frame in &mut frames {
            frame.offset = frame.computed_offset as f32;
        }
        frames.sort_by(|a, b| a.computed_offset.total_cmp(&b.computed_offset));
        Keyframes { frames }
    }

    /// Script keyframes from a property-indexed object where offsets are already spaced per
    /// property, preserving each frame's `specified_offset` and `computed_offset`.
    pub(crate) fn from_indexed_frames(
        input: Vec<(
            Option<f64>,
            f64,
            Vec<Declaration>,
            Option<Easing>,
            Option<Composite>,
        )>,
    ) -> Self {
        let mut frames: Vec<Frame> = input
            .into_iter()
            .map(
                |(specified_offset, computed_offset, declarations, easing, composite)| Frame {
                    specified_offset,
                    computed_offset,
                    offset: computed_offset as f32,
                    declarations: animatable(declarations),
                    easing,
                    composite,
                },
            )
            .collect();
        frames.sort_by(|a, b| a.computed_offset.total_cmp(&b.computed_offset));
        Keyframes { frames }
    }

    /// The same keyframes with every `var()`, CSS-wide keyword, `calc()`, relative `font-size`,
    /// and shadow `currentColor` resolved against the element's style, parent style, and root
    /// font size; a value that cannot be resolved is dropped as an invalid declaration.
    pub(crate) fn in_context(
        self: &Arc<Self>,
        base: &Style,
        parent: Option<&Style>,
        surroundings: &Surroundings,
    ) -> Arc<Self> {
        let needs_resolve = |d: &Declaration| {
            d.value.contains("var(")
                || css_wide(&d.value).is_some()
                || d.value.to_ascii_lowercase().contains("calc(")
                || crate::css::calc_size::has_calc_size(&d.value)
                || maybe_logical(&d.name)
                || mentions_cascade_unit(&d.value)
                || d.name == "font-size"
                || is_color_property(&d.name)
                || matches!(
                    d.name.as_str(),
                    "text-shadow" | "box-shadow" | "filter" | "backdrop-filter"
                )
        };
        if !self
            .frames
            .iter()
            .flat_map(|f| &f.declarations)
            .any(needs_resolve)
        {
            return self.clone();
        }
        let root_font = surroundings.root_font();
        let font_size = font_size_of(Some(base));
        let parent_font = font_size_of(parent);
        let current_color = base.get("color").map_or("rgb(0, 0, 0)", String::as_str);
        let dark = is_dark_scheme(base, surroundings.prefers_dark());
        let rtl = base
            .get("direction")
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"));
        let wm = base
            .get("writing-mode")
            .map_or(WritingMode::HorizontalTb, |w| WritingMode::parse(w));
        let metrics = Metrics::from_fonts(font_size, root_font);
        let env = Environment::default();
        let mut frames = self.frames.clone();
        for frame in &mut frames {
            let mut mapped_decls: Vec<Declaration> = Vec::with_capacity(frame.declarations.len());
            for mut declaration in frame.declarations.drain(..) {
                if declaration.value.contains("var(") {
                    // 按需查询层叠后的变量，不为每个关键帧目标复制整份继承变量表。
                    declaration.value = substitute(&declaration.value, base, 0).unwrap_or_default();
                }
                if declaration.value.is_empty() {
                    continue;
                }
                // Map logical properties (`block-size`, `inline-size`, `min/max-*`, etc.) to their
                // physical equivalents under the element's `direction` and `writing-mode`.
                let expanded: Vec<(String, String)> = if maybe_logical(&declaration.name)
                    && let Some(pairs) = physical(&declaration.name, &declaration.value, rtl, wm)
                {
                    pairs
                } else {
                    vec![(declaration.name, declaration.value)]
                };
                for (name, mut value) in expanded {
                    let measured = if name == "font-size" {
                        parent
                    } else {
                        Some(base)
                    };
                    if let Some(pixels) = surroundings.with_pixels(&value, measured) {
                        value = pixels;
                    }
                    if crate::css::calc_size::has_calc_size(&value) {
                        if let Some(computed) =
                            crate::css::calc_size::compute(&name, &value, metrics, &env)
                        {
                            value = computed;
                        }
                    } else if value.to_ascii_lowercase().contains("calc(") {
                        let calc_font = if name == "font-size" {
                            parent_font
                        } else {
                            font_size
                        };
                        value = fold_keyframe_calcs(&value, calc_font, root_font);
                    }
                    // `initial`, `inherit` and `unset` are the values they stand for on this
                    // element: the initial value, or the parent's.
                    if css_wide(&value).is_some_and(|word| word != "inherit")
                        && matches!(name.as_str(), "outline-width" | "column-rule-width")
                    {
                        value = MEDIUM.to_owned();
                    } else if let Some(word) = css_wide(&value) {
                        let inherit = word == "inherit" || (word == "unset" && is_inherited(&name));
                        let from_parent = parent.filter(|_| inherit).and_then(|p| p.get(&name));
                        let resolved = from_parent
                            .map(String::as_str)
                            .or_else(|| initial_value(&name, None))
                            .or_else(|| starts_at_current_color(&name).then_some(current_color));
                        if let Some(resolved) = resolved {
                            value = resolved.to_owned();
                        }
                    }
                    if name == "font-size" && !value.is_empty() {
                        if let Some(px) = resolve_keyframe_font_size(&value, parent_font, root_font)
                        {
                            value = format!("{}px", decimal(px));
                        }
                    } else if name != "color" && is_color_property(&name) {
                        if let Some(color) = color_text_with_current(&value, current_color, dark) {
                            value = color;
                        }
                    } else if let Some(shadows) = computed_shadows(
                        &name,
                        &computed_length_value(&name, &value, font_size, || root_font),
                        current_color,
                    ) {
                        value = shadows;
                    }
                    if !value.is_empty() {
                        mapped_decls.push(Declaration {
                            name,
                            value,
                            important: false,
                        });
                    }
                }
            }
            frame.declarations = mapped_decls;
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
        let allow_keywords = base
            .get("interpolate-size")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("allow-keywords"));
        let mut out = Style::new();
        for property in properties {
            let stops = self.frames.iter().filter_map(|frame| {
                let found = frame.declarations.iter().rfind(|d| d.name == property)?;
                Some(Stop {
                    offset: frame.offset,
                    value: Some(&found.value),
                    easing: frame.easing.as_ref().unwrap_or(interval),
                    composite: frame.composite.unwrap_or(effect_composite),
                })
            });
            let under = value_of(base, property);
            let (start, end) = segment(stops, t, under.is_some(), interval);
            // 只有缺省端点或叠加合成需要解析底值。中间关键帧不影响当前区间。
            let under_resolved = if start.needs_base() || end.is_some_and(|s| s.needs_base()) {
                under.map(|raw| {
                    let len = computed_length_value(property, raw, font_size, || ROOT_FONT_SIZE);
                    let color = base.get("color").map_or("rgb(0, 0, 0)", String::as_str);
                    computed_shadows(property, &len, color)
                        .map(Cow::Owned)
                        .unwrap_or(len)
                })
            } else {
                None
            };
            let under = under_resolved.as_deref();
            let from = start.resolve(property, font_size, under, allow_keywords);
            let Some(end) = end else {
                out.insert(property.to_owned(), from.into_owned());
                continue;
            };
            let to = end.resolve(property, font_size, under, allow_keywords);
            let syntax = property
                .starts_with("--")
                .then(|| registered.get(property).map(String::as_str))
                .flatten();
            out.insert(
                property.to_owned(),
                sample(
                    property,
                    syntax,
                    &from,
                    &to,
                    start.progress(end.offset, t),
                    allow_keywords,
                ),
            );
        }
        out
    }

    /// Whether a value of it has a length in a unit of the viewport.
    pub(crate) fn uses_viewport(&self) -> bool {
        self.frames
            .iter()
            .flat_map(|frame| &frame.declarations)
            .any(|declaration| has_viewport_unit(&declaration.value))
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
                    f.specified_offset,
                    f.computed_offset,
                    decls,
                    f.easing.as_ref().map(Easing::as_css),
                    f.composite,
                )
            })
            .collect()
    }
}

/// Resolves a keyframe `font-size` value (keywords, `%`, `em`, `rem`, absolute lengths, `calc`)
/// against `parent_font` and `root_font`.
fn resolve_keyframe_font_size(value: &str, parent_font: f32, root_font: f32) -> Option<f32> {
    let trimmed = value.trim();
    if let Some(px) = font_size_px(trimmed, parent_font) {
        return Some(px);
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains('(') || lower.ends_with("rem") || lower.ends_with("px") {
        let amount = length_calc_with_metrics(
            trimmed,
            Metrics::from_fonts(parent_font, root_font),
            &Environment::default(),
        )?;
        return Some(amount.px + amount.percent / 100. * parent_font);
    }
    None
}

/// Folds static `calc(...)` sub-expressions (e.g. `translateY(calc(64px * -1))` ->
/// `translateY(-64px)`) so keyframe interpolation sees simplified length/percentage values.
fn fold_keyframe_calcs(value: &str, font_size: f32, root_font: f32) -> String {
    let env = Environment::default();
    let metrics = Metrics::from_fonts(font_size, root_font);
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
        if let Some(folded) = math_text_with_metrics(expr, metrics, &env) {
            out.push_str(&folded);
        } else {
            out.push_str(expr);
        }
        at = close + 1;
    }
    out.push_str(&value[at..]);
    out
}

/// An axis of `background-position` that moves by itself, put into the position it is an axis of,
/// which is what the background is drawn at: the other one is the element's own.
pub(super) fn join_position_axes(base: &Style, moved: &mut Style) {
    let axis = |name: &str| moved.get(name).cloned();
    let (x, y) = (axis("background-position-x"), axis("background-position-y"));
    if x.is_none() && y.is_none() {
        return;
    }
    let whole = moved
        .get("background-position")
        .map(String::as_str)
        .or_else(|| value_of(base, "background-position"))
        .unwrap_or("0% 0%");
    let own = layers::axes(whole);
    let whole = layers::position_of_axes(&x.unwrap_or(own.0), &y.unwrap_or(own.1));
    moved.insert("background-position".to_owned(), whole);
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
    if starts_at_current_color(property)
        && raw.is_none_or(|v| v.eq_ignore_ascii_case("currentcolor"))
    {
        return Some(style.get("color").map_or("rgb(0, 0, 0)", String::as_str));
    }
    if property == "word-spacing" && raw.is_none_or(|v| v.eq_ignore_ascii_case("normal")) {
        return Some("0px");
    }
    if raw.is_none()
        && let Some(width) = unset_line_width(property, |name| style.get(name).map(String::as_str))
    {
        return Some(width);
    }
    if property.starts_with("background-position-") && raw.is_none() {
        return Some("0%");
    }
    raw.or_else(|| initial_value(property, None))
}

/// The declarations of a keyframe that animate: shorthands opened into the longhands that move,
/// and not what is no property of the element's (`animation-timing-function` is the frame's
/// easing).
fn animatable(declarations: Vec<Declaration>) -> Vec<Declaration> {
    let mut out = Vec::new();
    for mut declaration in declarations {
        let canonical = crate::css::unaliased(&declaration.name);
        if canonical != declaration.name {
            declaration.name = canonical.to_owned();
        }
        if declaration.name.starts_with("animation")
            || declaration.name.starts_with("transition")
            || is_not_animatable(&declaration.name)
        {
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

fn interpolate_angle(from: &str, to: &str, t: f32) -> Option<String> {
    let a = parse_angle_rad(from)?.to_degrees();
    let b = parse_angle_rad(to)?.to_degrees();
    let v = a + (b - a) * t;
    let rounded = (v * 1000.).round() / 1000.;
    if (rounded - rounded.round()).abs() < 1e-4 {
        Some(format!("{}deg", rounded.round() as i64))
    } else {
        Some(format!("{rounded}deg"))
    }
}

#[derive(Clone, Copy)]
struct Stop<'a> {
    offset: f32,
    // None 表示用元素的底值补齐首尾。
    value: Option<&'a str>,
    easing: &'a Easing,
    composite: Composite,
}

impl Stop<'_> {
    fn needs_base(self) -> bool {
        self.value.is_none() || self.composite != Composite::Replace
    }

    fn resolve<'a>(
        &'a self,
        property: &str,
        font_size: f32,
        under: Option<&'a str>,
        allow_keywords: bool,
    ) -> Cow<'a, str> {
        let Some(raw) = self.value else {
            return Cow::Borrowed(under.expect("implicit stop requires a base"));
        };
        let value = computed_length_value(property, raw, font_size, || ROOT_FONT_SIZE);
        if self.composite != Composite::Replace
            && let Some(under) = under
        {
            Cow::Owned(composite_property_ex(
                property,
                under,
                &value,
                self.composite,
                allow_keywords,
            ))
        } else {
            value
        }
    }

    fn progress(self, end: f32, t: f32) -> f32 {
        let span = end - self.offset;
        if span <= f32::EPSILON {
            if t < self.offset { 0. } else { 1. }
        } else {
            self.easing.at((t - self.offset) / span)
        }
    }
}

/// 声明按偏移排序。只保留当前区间，恰好命中重复偏移时仍选最先到达的终点，
/// 越过两端时沿首段或末段外推。某个属性可能只出现在部分关键帧中。
fn segment<'a>(
    mut stops: impl Iterator<Item = Stop<'a>>,
    t: f32,
    has_base: bool,
    interval: &'a Easing,
) -> (Stop<'a>, Option<Stop<'a>>) {
    let implicit = |offset| Stop {
        offset,
        value: None,
        easing: interval,
        composite: Composite::Replace,
    };
    let mut last = stops.next().expect("property came from these keyframes");
    let mut previous = (last.offset > 0. && has_base).then(|| implicit(0.));
    for next in stops {
        if let Some(start) = previous
            && t <= last.offset
        {
            return (start, Some(last));
        }
        previous = Some(last);
        last = next;
    }
    if last.offset < 1. && has_base && (previous.is_none() || t > last.offset || t.is_nan()) {
        previous = Some(last);
        last = implicit(1.);
    }
    match previous {
        Some(start) if !t.is_nan() => (start, Some(last)),
        _ => (last, None),
    }
}

fn sample(
    property: &str,
    syntax: Option<&str>,
    from: &str,
    to: &str,
    along: f32,
    allow_keywords: bool,
) -> String {
    if property.starts_with("--") {
        if let Some(syn) = syntax {
            return interpolate_registered_custom(syn, from, to, along);
        }
        return if along < 0.5 { from } else { to }.to_owned();
    }
    interpolate_property_ex(property, from, to, along, allow_keywords)
}
