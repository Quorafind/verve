//! `getComputedStyle`: an element's style after the cascade, read as a `CSSStyleDeclaration`,
//! and `innerText`, which reads the same styles to know what is rendered.
//!
//! `getComputedStyle(element, '::before')` is about a part of the element that is no node, and
//! `getComputedStyle(element, '::nonsense')` about nothing, which has no values: what the
//! declaration is about is kept on its [`Handle`], where a script cannot reach it.

use std::borrow::Cow;
use std::sync::Arc;

use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, object::LegacyPlatformObject};
use verve::native::js_text;

use super::{Handle, Kind};
use crate::Document;
use crate::css::{PseudoElement, Style, style_of, style_of_part};
use crate::dom::{Dom, NodeId};
use crate::layout_provider::{BoxAnswer, BoxQuery, GridTracks, ResolvedLayout, fresh_unscrolled};
use crate::state::shared;

/// What a computed style declaration is about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    Element,
    /// A pseudo-element of the element.
    Part(PseudoElement),
    /// A pseudo-element that is not one: the declaration has no values.
    Nothing,
}

impl Target {
    /// What `getComputedStyle`'s second argument names: the element itself when there is none.
    pub fn named(pseudo: Option<&str>) -> Self {
        match pseudo.map(str::trim).filter(|name| !name.is_empty()) {
            None => Self::Element,
            Some(name) => PseudoElement::from_argument(name).map_or(Self::Nothing, Self::Part),
        }
    }
}

/// The element and the part a computed style declaration stands for.
fn computed_target_object(object: &JsObject) -> Option<(NodeId, Target)> {
    let handle = object.downcast_ref::<Handle>()?;
    (handle.kind == Kind::Computed).then_some((handle.id as NodeId, handle.target))
}

/// Whether `id` is in the document. Chromium (39.8.10) answers `""` for every property of an
/// element that is not, and `0` for its `length`: it has no style to read, however it was made
/// or what was set on it, and neither have the children of one that has none.
fn in_document(context: &Context, id: NodeId) -> bool {
    shared(context).borrow().dom.is_connected(id)
}

/// The style of `id`, or of the part of it `target` names, after the cascade.
fn style_of_target(context: &Context, id: NodeId, target: Target) -> Style {
    if !in_document(context, id) {
        return Style::new();
    }
    let _cause = verve::timing::cause_named("getComputedStyle");
    let _timed = verve::timing::style();
    // A node the document's cascade holds is read from it, brought up to date, as a layout read
    // is; working one out down from the root costs every ancestor's cascade on each read.
    let cached = (target == Target::Element)
        .then(|| crate::animation::cached_cascade(context, id))
        .flatten();
    let state = shared(context);
    let mut state = state.borrow_mut();
    let styler = state.styler();
    match target {
        Target::Element => {
            // What an animation drives is the value of the moment, over the cascade's.
            let mut style = match cached {
                Some(cascaded) => (*cascaded).clone(),
                None => style_of(&state.dom, &styler, id),
            };
            if let Some(animated) = state.animations.animated(id, state.now) {
                style.extend(animated);
            }
            drop(state);
            style.extend(crate::animation::inherited(context, id, &style));
            style
        }
        Target::Part(part) => {
            let mut style = style_of_part(&state.dom, &styler, id, part);
            if let Some(animated) = state.animations.animated_pseudo(id, part, state.now) {
                style.extend(animated);
            }
            style
        }
        Target::Nothing => Style::new(),
    }
}

/// Zero-clone view over a target's computed properties, borrowing cached `Arc<Style>` maps for
/// connected elements and only materializing an owned `Style` for pseudo-elements or cache misses.
enum ComputedSource {
    Borrowed {
        cascaded: Arc<Style>,
        shown: Option<Arc<Style>>,
        animated: Option<Style>,
    },
    Owned(Style),
}

impl ComputedSource {
    fn for_target(context: &Context, id: NodeId, target: Target) -> Self {
        if target == Target::Nothing || !in_document(context, id) {
            return Self::Owned(Style::new());
        }
        if target == Target::Element
            && let Some((cascaded, shown)) = crate::animation::cached_cascade_and_shown(context, id)
        {
            let animated = {
                let state = shared(context);
                let state = state.borrow();
                if state.animations.is_empty() {
                    None
                } else {
                    state.animations.animated(id, state.now)
                }
            };
            return Self::Borrowed {
                cascaded,
                shown,
                animated,
            };
        }
        Self::Owned(style_of_target(context, id, target))
    }

    fn raw(&self, property: &str) -> Option<&str> {
        match self {
            Self::Owned(style) => style.get(property).map(String::as_str),
            Self::Borrowed {
                cascaded,
                shown,
                animated,
            } => {
                let base = cascaded.get(property).map(String::as_str);
                let val = animated
                    .as_ref()
                    .and_then(|a| a.get(property))
                    .map(String::as_str)
                    .or(base);
                if let Some(shown) = shown
                    && (crate::css::is_inherited(property)
                        || cascaded.is_explicit_inherit(property))
                    && val == base
                    && let Some(shown_val) = shown.get(property).map(String::as_str)
                    && Some(shown_val) != base
                {
                    return Some(shown_val);
                }
                val
            }
        }
    }
}

fn root_font_size(context: &Context) -> f32 {
    let html = shared(context).borrow().dom.html;
    ComputedSource::for_target(context, html, Target::Element)
        .raw("font-size")
        .and_then(|size| crate::css::length(size, crate::css::ROOT_FONT_SIZE))
        .unwrap_or(crate::css::ROOT_FONT_SIZE)
}

/// A position as `getComputedStyle` writes it, a list of layers having one each: distances from
/// the top left corner. `None` for what is no position, or none that is worked out here.
fn computed_places(source: &ComputedSource, property: &str, value: &str) -> Option<String> {
    let axis = property.strip_prefix("background-position-");
    if axis.is_none()
        && !matches!(
            property,
            "object-position" | "perspective-origin" | "background-position" | "mask-position"
        )
    {
        return None;
    }
    let wm = source.raw("writing-mode").unwrap_or("horizontal-tb");
    let dir = source.raw("direction").unwrap_or("ltr");
    let layers: Option<Vec<String>> = crate::css::split_outside(value, ',')
        .into_iter()
        .map(|layer| match axis {
            Some(axis) => crate::css::computed_edge(&layer, axis, wm, dir),
            None => crate::css::computed_position(&layer, wm, dir),
        })
        .collect();
    Some(layers?.join(", "))
}

/// The computed value of a border's shorthand: all three of its parts, even those a declaration
/// leaves out (`0px none rgb(0, 0, 0)`), the colour of an outline first; of `border`, nothing
/// when its sides differ. `None` for any other property.
fn border_shorthand(property: &str, value: &mut dyn FnMut(&str) -> String) -> Option<String> {
    let mut parts =
        |name: &str, order: [&str; 3]| order.map(|part| value(&format!("{name}-{part}"))).join(" ");
    const BORDER: [&str; 3] = ["width", "style", "color"];
    Some(match property {
        "border-top" | "border-right" | "border-bottom" | "border-left" | "column-rule" => {
            parts(property, BORDER)
        }
        "outline" => parts(property, ["color", "style", "width"]),
        "border" => {
            let top = parts("border-top", BORDER);
            let same = ["border-right", "border-bottom", "border-left"]
                .iter()
                .all(|side| parts(side, BORDER) == top);
            if same { top } else { String::new() }
        }
        _ => return None,
    })
}

/// A node's — or one of its parts' — computed value of `property`: the cascade over every
/// sheet, `var()` resolved, and the property's initial value when nothing set it.
///
/// Addresses are whole and quoted, as those of the document's own sheets are relative to it.
pub fn computed_value(context: &Context, id: NodeId, target: Target, property: &str) -> String {
    let value = value_of(context, id, target, property);
    if property.starts_with("--") {
        return value;
    }
    let resolve = |address: String| {
        if crate::css::is_local_or_whole(&address) {
            address
        } else {
            super::element::absolute_url(context, id, address)
        }
    };
    crate::css::with_urls(&value, &resolve).unwrap_or(value)
}

/// [`computed_value`], its addresses as they were declared.
fn value_of(context: &Context, id: NodeId, target: Target, property: &str) -> String {
    if target == Target::Nothing || !in_document(context, id) {
        return String::new();
    }
    let _cause = verve::timing::cause_named("getComputedStyle");
    let _timed = verve::timing::style();
    let property = crate::css::unaliased(property);
    let source = ComputedSource::for_target(context, id, target);
    let font_size = source
        .raw("font-size")
        .and_then(|size| crate::css::length(size, crate::css::ROOT_FONT_SIZE))
        .unwrap_or(crate::css::ROOT_FONT_SIZE);
    // A part has no tag of its own to take initial values from: `::before` is inline.
    let tag = match target {
        Target::Element => shared(context)
            .borrow()
            .dom
            .get(id)
            .and_then(|node| node.tag().map(str::to_owned)),
        Target::Part(_) | Target::Nothing => None,
    };
    let mut cached_root: Option<f32> = None;
    let mut cached_resolved: Option<Option<ResolvedLayout>> = None;
    let layout_query_id = match target {
        Target::Element => Some(id),
        Target::Part(part) => crate::dom::pseudo_node(id, part),
        Target::Nothing => None,
    };
    let mut resolve_one = |prop: &str| -> Cow<'_, str> {
        if let Some(qid) = layout_query_id
            && is_layout_resolved_property(prop)
            && let Some(resolved) = cached_resolved
                .get_or_insert_with(|| query_resolved_layout(context, qid))
                .as_ref()
            && let Some(formatted) = format_resolved_property(prop, resolved, &source, font_size)
        {
            return Cow::Owned(formatted);
        }
        if target != Target::Nothing && prop == "display" {
            let base = source
                .raw("display")
                .or_else(|| crate::css::initial_value("display", tag.as_deref()))
                .unwrap_or("inline");
            let canon = crate::css::computed_text("display", base);
            let effective = canon.as_deref().unwrap_or(base);
            if let Some(blockified) = blockify_display(context, id, target, &source, effective) {
                return Cow::Borrowed(blockified);
            }
            return match canon {
                Some(s) => Cow::Owned(s),
                None => Cow::Borrowed(base),
            };
        }
        match source.raw(prop) {
            Some(raw) => crate::css::computed_length_value(prop, raw, font_size, || {
                *cached_root.get_or_insert_with(|| root_font_size(context))
            }),
            None if crate::css::starts_at_current_color(prop) => {
                Cow::Borrowed(source.raw("color").unwrap_or("rgb(0, 0, 0)"))
            }
            None => Cow::Borrowed(
                crate::css::unset_line_width(prop, |name| source.raw(name))
                    .or_else(|| crate::css::initial_value(prop, tag.as_deref()))
                    .unwrap_or(""),
            ),
        }
    };
    resolve_property(
        context,
        id,
        target,
        &source,
        property,
        font_size,
        &mut resolve_one,
    )
}

fn resolve_property<'a>(
    context: &Context,
    id: NodeId,
    target: Target,
    source: &ComputedSource,
    property: &str,
    font_size: f32,
    resolve_one: &mut impl FnMut(&str) -> Cow<'a, str>,
) -> String {
    // A logical name reads the physical values its element's direction maps it to.
    if let Some(value) =
        crate::css::logical_computed(property, |p| source.raw(p), |p| resolve_one(p).into_owned())
    {
        return resolved_min_size(context, id, target, source, property, value);
    }
    if let Some(value) = computed_shorthand(source, property, font_size, resolve_one) {
        return value;
    }
    if let Some(axis) = property.strip_prefix("background-position-")
        && source.raw(property).is_none()
    {
        let (x, y) = crate::css::layers::axes(&resolve_one("background-position"));
        let value = if axis == "x" { x } else { y };
        return computed_places(source, property, &value).unwrap_or(value);
    }
    if property == "background" {
        return crate::css::layers::computed_background(&mut |longhand| {
            value_of(context, id, target, longhand)
        })
        .unwrap_or_default();
    }
    // `legacy` is what an ancestor said with it, and otherwise `normal` (CSS Box Alignment 3
    // §6.2).
    if property == "justify-items"
        && target == Target::Element
        && source
            .raw(property)
            .is_none_or(|own| own.eq_ignore_ascii_case("legacy"))
    {
        let parent = shared(context).borrow().dom.parent_element(id);
        return parent
            .map(|parent| value_of(context, parent, target, property))
            .filter(|value| value.starts_with("legacy "))
            .unwrap_or_else(|| "normal".to_owned());
    }
    // A colour that is the text's goes without saying.
    if property == "text-decoration" {
        return crate::cssom::shorthand::serialize_shorthand_from_fn(property, &mut |longhand| {
            if longhand == "text-decoration-color"
                && source
                    .raw(longhand)
                    .is_none_or(|color| color.eq_ignore_ascii_case("currentcolor"))
            {
                return "currentcolor".to_owned();
            }
            value_of(context, id, target, longhand)
        })
        .unwrap_or_default();
    }
    if let Some(value) = serialize_longhands(property, resolve_one) {
        return value;
    }
    let value = resolve_one(property);
    format_computed_value(context, id, target, source, property, value)
}

fn computed_shorthand<'a>(
    source: &ComputedSource,
    property: &str,
    font_size: f32,
    resolve_one: &mut impl FnMut(&str) -> Cow<'a, str>,
) -> Option<String> {
    // A box shorthand is what its four longhands are, which an animation may be moving.
    if let Some(sides) = crate::css::box_sides(property) {
        let v0 = resolve_one(sides[0]).into_owned();
        let v1 = resolve_one(sides[1]).into_owned();
        let v2 = resolve_one(sides[2]).into_owned();
        let v3 = resolve_one(sides[3]).into_owned();
        let values = [v0.as_str(), v1.as_str(), v2.as_str(), v3.as_str()];
        if values.iter().all(|v| !v.is_empty()) {
            return Some(crate::css::sides_text(values));
        }
    }
    // `contain-intrinsic-size` shorthand computed value combines width & height longhands.
    if property == "contain-intrinsic-size" {
        let w = resolve_one("contain-intrinsic-width").into_owned();
        let h = resolve_one("contain-intrinsic-height").into_owned();
        return Some(if w == h { w } else { format!("{w} {h}") });
    }
    if property == "font-synthesis" {
        return Some(computed_font_synthesis(resolve_one));
    }
    if matches!(property, "font-stretch" | "font-width") {
        let raw = source
            .raw(property)
            .or_else(|| {
                let alias = if property == "font-width" {
                    "font-stretch"
                } else {
                    "font-width"
                };
                source.raw(alias)
            })
            .unwrap_or("100%");
        return Some(crate::css::font_stretch_computed(raw));
    }
    if property == "font" {
        return font_shorthand(source, font_size, resolve_one);
    }
    if property == "animation-range"
        && (source.raw("animation-range-start").is_some()
            || source.raw("animation-range-end").is_some())
    {
        let start = resolve_one("animation-range-start").into_owned();
        let end = resolve_one("animation-range-end").into_owned();
        if let Some(synth) =
            crate::cssom::shorthand::serialize_shorthand_from_fn("animation-range", &mut |lh| {
                if lh == "animation-range-start" {
                    start.clone()
                } else {
                    end.clone()
                }
            })
        {
            return Some(synth);
        }
    }
    if property == "font-variant" {
        if let Some(raw) = source.raw("font-variant") {
            return Some(raw.to_owned());
        }
        if let Some(synth) =
            crate::cssom::shorthand::serialize_shorthand_from_fn("font-variant", &mut |lh| {
                resolve_one(lh).into_owned()
            })
        {
            return Some(synth);
        }
    }
    None
}

fn computed_font_synthesis<'a>(resolve_one: &mut impl FnMut(&str) -> Cow<'a, str>) -> String {
    let w = resolve_one("font-synthesis-weight");
    let s = resolve_one("font-synthesis-style");
    let c = resolve_one("font-synthesis-small-caps");
    let p = resolve_one("font-synthesis-position");
    let mut parts = Vec::new();
    if w != "none" {
        parts.push("weight");
    }
    if s == "oblique-only" {
        parts.push("oblique-only");
    } else if s != "none" {
        parts.push("style");
    }
    if c != "none" {
        parts.push("small-caps");
    }
    if p != "none" {
        parts.push("position");
    }
    if parts.is_empty() {
        "none".to_owned()
    } else {
        parts.join(" ")
    }
}

fn font_shorthand<'a>(
    source: &ComputedSource,
    font_size: f32,
    resolve_one: &mut impl FnMut(&str) -> Cow<'a, str>,
) -> Option<String> {
    // CSS Fonts 4 / CSSOM: any non-initial reset-only font subproperty, non-small-caps
    // variant, or non-keyword stretch prevents the `font` shorthand from serializing.
    for &(lh, init) in crate::cssom::shorthand::FONT_RESET_ONLY {
        let v = resolve_one(lh);
        if !v.is_empty() && !v.eq_ignore_ascii_case(init) {
            return Some(String::new());
        }
    }
    let caps = resolve_one("font-variant-caps");
    let variant_v = match caps.to_ascii_lowercase().as_str() {
        "" | "normal" => {
            // Also check legacy `font-variant` if set directly without expanding.
            let fv = resolve_one("font-variant");
            match fv.to_ascii_lowercase().as_str() {
                "" | "normal" => None,
                "small-caps" => Some("small-caps".to_owned()),
                _ => return Some(String::new()),
            }
        }
        "small-caps" => Some("small-caps".to_owned()),
        _ => return Some(String::new()),
    };
    let stretch_raw = source
        .raw("font-stretch")
        .or_else(|| source.raw("font-width"))
        .unwrap_or("100%");
    let Some(stretch_kw) = crate::cssom::shorthand::font_stretch_to_shorthand_keyword(stretch_raw)
    else {
        return Some(String::new());
    };
    let stretch_v = (!stretch_kw.is_empty()).then(|| stretch_kw.to_owned());
    let style_raw = resolve_one("font-style");
    let style_v = match style_raw.to_ascii_lowercase().as_str() {
        "" | "normal" => None,
        "italic" | "oblique" => Some(style_raw.to_ascii_lowercase()),
        _ if style_raw.to_ascii_lowercase().starts_with("oblique ") => {
            Some(style_raw.to_ascii_lowercase())
        }
        _ => return Some(String::new()),
    };
    let weight_raw = resolve_one("font-weight");
    let weight_v = match weight_raw.to_ascii_lowercase().as_str() {
        "" | "normal" | "400" => None,
        _ => Some(weight_raw.into_owned()),
    };
    let lh_raw = resolve_one("line-height");
    let line_h =
        (!lh_raw.is_empty() && !lh_raw.eq_ignore_ascii_case("normal")).then(|| lh_raw.into_owned());
    let family_v = resolve_one("font-family").into_owned();
    if !family_v.is_empty() {
        let mut out: Vec<String> = [style_v, variant_v, weight_v, stretch_v]
            .into_iter()
            .flatten()
            .collect();
        out.push(fmt_px(font_size));
        if let Some(lh) = line_h {
            out.push("/".to_owned());
            out.push(lh);
        }
        out.push(family_v);
        return Some(out.join(" "));
    }
    None
}

fn serialize_longhands<'a>(
    property: &str,
    resolve_one: &mut impl FnMut(&str) -> Cow<'a, str>,
) -> Option<String> {
    if let Some(text) = border_shorthand(property, &mut |part| {
        let value = resolve_one(part).into_owned();
        crate::css::computed_text(part, &value).unwrap_or(value)
    }) {
        return Some(text);
    }
    if matches!(
        property,
        "flex"
            | "flex-flow"
            | "grid-row"
            | "grid-column"
            | "grid-area"
            | "grid-template"
            | "grid"
            | "text-wrap"
            | "white-space"
            | "transition"
            | "animation"
            | "overflow"
            | "gap"
            | "place-items"
            | "place-content"
            | "place-self"
            | "columns"
            | "container"
            | "mask"
            | "scroll-margin"
            | "scroll-padding"
            | "list-style"
            | "border-radius"
    ) {
        return crate::cssom::shorthand::serialize_shorthand_from_fn(property, &mut |lh| {
            let v = resolve_one(lh).into_owned();
            let v = crate::css::computed_text(lh, &v).unwrap_or(v);
            if lh == "flex-grow" || lh == "flex-shrink" {
                if let Ok(n) = v.trim().parse::<f32>()
                    && n < 0.
                {
                    return "0".to_owned();
                }
            } else if lh == "flex-basis"
                && let Some(px) = v
                    .trim()
                    .strip_suffix("px")
                    .and_then(|s| s.parse::<f32>().ok())
                && px < 0.
            {
                return "0px".to_owned();
            }
            v
        });
    }
    None
}

fn format_computed_value(
    context: &Context,
    id: NodeId,
    target: Target,
    source: &ComputedSource,
    property: &str,
    value: Cow<'_, str>,
) -> String {
    let current_color = source.raw("color").unwrap_or("rgb(0, 0, 0)");
    // The caret is drawn in the text's colour until it is given one of its own.
    if property == "caret-color" && value.eq_ignore_ascii_case("auto") {
        return current_color.to_owned();
    }
    let value =
        crate::css::computed_shadows(property, &value, current_color).map_or(value, Cow::Owned);
    if property.starts_with("--") {
        return value.into_owned();
    }
    if value.contains("gradient(") || value.contains("image-set(") {
        let dark = source.raw("color-scheme").is_some_and(|scheme| {
            crate::css::takes_dark(scheme, shared(context).borrow().env.dark)
        });
        if let Some(text) = crate::css::computed_images(&value, current_color, dark) {
            return text;
        }
    }
    if property == "hyphenate-limit-chars"
        && let Some(canon) = crate::css::canonical_hyphenate_limit_chars(&value)
    {
        return canon;
    }
    if let Some(text) = computed_places(source, property, &value) {
        return text;
    }
    // Shorthands and keyword lists are written as CSSOM has them: `flex: none` is `0 0 auto`.
    let value = crate::css::computed_text(property, &value).unwrap_or_else(|| value.into_owned());
    resolved_min_size(context, id, target, source, property, value)
}

/// A minimum size of `auto` as `getComputedStyle` resolves it: `auto` on a flex or grid item,
/// whose automatic minimum it is, and `0px` on any other box (css-sizing-3, `auto`).
fn resolved_min_size(
    context: &Context,
    id: NodeId,
    target: Target,
    source: &ComputedSource,
    property: &str,
    value: String,
) -> String {
    let min_size = matches!(
        property,
        "min-width" | "min-height" | "min-inline-size" | "min-block-size"
    );
    if !min_size || value != "auto" {
        return value;
    }
    let own = |name: &str| source.raw(name).map(|v| v.trim().to_ascii_lowercase());
    let out_of_flow = matches!(own("position").as_deref(), Some("absolute" | "fixed"));
    let no_box = matches!(own("display").as_deref(), Some("none" | "contents")) || {
        // Per CSS Sizing 3 / csswg-drafts#11716, `min-width/min-height: auto` resolves to `0px`
        // whenever no box is generated (including inside a `display: none` ancestor subtree).
        let mut anc = match target {
            Target::Element => shared(context).borrow().dom.parent(id),
            Target::Part(_) => Some(id),
            Target::Nothing => None,
        };
        let mut hidden = false;
        while let Some(p) = anc {
            let ps = ComputedSource::for_target(context, p, Target::Element);
            if ps
                .raw("display")
                .is_some_and(|d| d.trim().eq_ignore_ascii_case("none"))
            {
                hidden = true;
                break;
            }
            anc = shared(context).borrow().dom.parent(p);
        }
        hidden
    };
    if no_box {
        return "0px".to_owned();
    }
    let has_aspect_ratio = own("aspect-ratio").is_some_and(|v| !v.is_empty() && v != "auto");
    if has_aspect_ratio {
        return value;
    }
    let parent = match target {
        Target::Element => shared(context).borrow().dom.parent(id),
        Target::Part(_) => Some(id),
        Target::Nothing => None,
    };
    let in_flex_or_grid = parent.is_some_and(|parent| {
        let parent_source = ComputedSource::for_target(context, parent, Target::Element);
        let display = parent_source
            .raw("display")
            .map(|v| v.trim().to_ascii_lowercase())
            .unwrap_or_default();
        display
            .split_whitespace()
            .any(|word| matches!(word, "flex" | "inline-flex" | "grid" | "inline-grid"))
    });
    if in_flex_or_grid && !out_of_flow {
        value
    } else {
        "0px".to_owned()
    }
}

/// Whether `property` uses post-layout resolved values under CSSOM §4.3.2 when the element is
/// rendered and a layout provider is installed.
fn is_layout_resolved_property(property: &str) -> bool {
    matches!(
        property,
        "width"
            | "height"
            | "margin-top"
            | "margin-right"
            | "margin-bottom"
            | "margin-left"
            | "padding-top"
            | "padding-right"
            | "padding-bottom"
            | "padding-left"
            | "top"
            | "right"
            | "bottom"
            | "left"
            | "transform"
            | "transform-origin"
            | "perspective-origin"
            | "grid-template-columns"
            | "grid-template-rows"
    )
}

fn query_resolved_layout(context: &Context, id: NodeId) -> Option<ResolvedLayout> {
    shared(context).borrow().box_query_hook.as_ref()?;
    let state = fresh_unscrolled(context);
    let hook = state.borrow().box_query_hook.clone()?;
    match hook(BoxQuery::ResolvedStyle(id)) {
        BoxAnswer::ResolvedStyle(resolved) => resolved,
        _ => None,
    }
}

fn fmt_px(v: f32) -> String {
    let clean = if v.abs() < 1e-4 { 0.0 } else { v };
    let rounded = (clean * 1000.0).round() / 1000.0;
    if (rounded - rounded.round()).abs() < 1e-4 {
        format!("{}px", rounded.round() as i64)
    } else {
        format!("{rounded}px")
    }
}

fn fmt_matrix_num(v: f32) -> String {
    let clean = if v.abs() < 1e-6 { 0.0 } else { v };
    let rounded = (clean * 1_000_000.0).round() / 1_000_000.0;
    if (rounded - rounded.round()).abs() < 1e-6 {
        format!("{}", rounded.round() as i64)
    } else {
        format!("{rounded}")
    }
}

/// Counts track tokens (non-`[line-name]` tokens) inside a flat track list fragment.
fn count_flat_tracks(raw: &str) -> usize {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut count = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'[' {
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
        } else {
            let mut depth = 0i32;
            while i < bytes.len() {
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    b'[' if depth == 0 => break,
                    c if c.is_ascii_whitespace() && depth == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            count += 1;
        }
    }
    count
}

/// Expands integer `repeat(N, ...)` and auto `repeat(auto-fill|auto-fit, ...)` clauses inside a
/// declared track list string (using `total_tracks` to infer the single auto-repeat count) so line
/// names can be matched 1-to-1 against resolved pixel track sizes.
fn expand_declared_repeats(raw: &str, total_tracks: usize) -> String {
    // First pass: expand integer repeats, leaving at most one `repeat(auto-fill|auto-fit, ...)`
    // marker so we can infer its exact repetition count from `total_tracks`.
    let mut fixed_out = String::with_capacity(raw.len());
    let mut auto_marker: Option<(usize, String)> = None;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if crate::css::stands_at(raw, i, "repeat(")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let start = i + 7;
            let mut depth = 1i32;
            let mut j = start;
            while j < bytes.len() && depth > 0 {
                match bytes[j] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                let inner = &raw[start..j - 1];
                if let Some((cnt, body)) = inner.split_once(',') {
                    let cnt_trimmed = cnt.trim();
                    let body = body.trim();
                    if let Ok(n) = cnt_trimmed.parse::<usize>()
                        && (1..=1000).contains(&n)
                    {
                        for k in 0..n {
                            if k > 0 || (!fixed_out.is_empty() && !fixed_out.ends_with(' ')) {
                                fixed_out.push(' ');
                            }
                            fixed_out.push_str(body);
                        }
                        i = j;
                        continue;
                    }
                    if auto_marker.is_none()
                        && (cnt_trimmed.eq_ignore_ascii_case("auto-fill")
                            || cnt_trimmed.eq_ignore_ascii_case("auto-fit"))
                    {
                        if !fixed_out.is_empty() && !fixed_out.ends_with(' ') {
                            fixed_out.push(' ');
                        }
                        auto_marker = Some((fixed_out.len(), body.to_owned()));
                        i = j;
                        continue;
                    }
                }
            }
        }
        fixed_out.push(bytes[i] as char);
        i += 1;
    }
    let Some((pos, body)) = auto_marker else {
        return fixed_out;
    };
    let fixed_tracks = count_flat_tracks(&fixed_out);
    let unit_tracks = count_flat_tracks(&body);
    if unit_tracks == 0
        || total_tracks < fixed_tracks
        || !(total_tracks - fixed_tracks).is_multiple_of(unit_tracks)
    {
        return raw.to_owned();
    }
    let reps = (total_tracks - fixed_tracks) / unit_tracks;
    let mut expanded = String::with_capacity(fixed_out.len() + reps * (body.len() + 1));
    expanded.push_str(&fixed_out[..pos]);
    for k in 0..reps {
        if k > 0 {
            expanded.push(' ');
        }
        expanded.push_str(&body);
    }
    let tail = &fixed_out[pos..];
    if !tail.is_empty() && !expanded.ends_with(' ') && !tail.starts_with(' ') {
        expanded.push(' ');
    }
    expanded.push_str(tail);
    expanded
}

/// A grid container's tracks as `grid-template-columns` / `-rows` resolve to (CSS Grid 1
/// §7.2.5): every track's used size, the implicit ones among them, with the `[line-name]`s
/// `declared` gives the explicit grid's lines.
fn format_grid_tracks(tracks: &GridTracks, declared: Option<&str>) -> String {
    if tracks.sizes.is_empty() {
        return "none".to_owned();
    }
    let names = declared
        .and_then(|declared| declared_line_names(declared, tracks.explicit))
        .unwrap_or_default();
    let name = |line: usize| {
        let line = line.checked_sub(tracks.explicit_start)?;
        names.get(line).filter(|names| !names.is_empty())
    };
    let mut parts = Vec::with_capacity(tracks.sizes.len() + names.len());
    for (at, &size) in tracks.sizes.iter().enumerate() {
        parts.extend(name(at).map(|names| format!("[{}]", names.join(" "))));
        parts.push(fmt_px(size));
    }
    parts.extend(name(tracks.sizes.len()).map(|names| format!("[{}]", names.join(" "))));
    parts.join(" ")
}

/// The names of each of the `explicit + 1` lines the track list `declared` makes, or `None` when
/// it names none or does not come to that many tracks.
fn declared_line_names(declared: &str, explicit: usize) -> Option<Vec<Vec<String>>> {
    if !declared.contains('[') {
        return None;
    }
    let expanded = if declared.to_ascii_lowercase().contains("repeat(") {
        expand_declared_repeats(declared, explicit)
    } else {
        declared.to_owned()
    };
    let mut lines = vec![Vec::new()];
    let mut rest = expanded.trim_start();
    while !rest.is_empty() {
        if let Some(group) = rest.strip_prefix('[') {
            let (names, after) = group.split_once(']').unwrap_or((group, ""));
            let line = lines.last_mut()?;
            line.extend(names.split_whitespace().map(str::to_owned));
            rest = after.trim_start();
            continue;
        }
        // One track: up to the next space or name outside its parentheses.
        let mut depth = 0i32;
        let end = rest
            .find(|c: char| {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
                depth == 0 && (c == '[' || c.is_whitespace())
            })
            .unwrap_or(rest.len());
        lines.push(Vec::new());
        rest = rest[end..].trim_start();
    }
    (lines.len() == explicit + 1).then_some(lines)
}

fn format_resolved_property(
    property: &str,
    r: &ResolvedLayout,
    source: &ComputedSource,
    font_size: f32,
) -> Option<String> {
    match property {
        "width" | "height" if !r.is_inline_non_replaced => {
            let size = if source
                .raw("box-sizing")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("border-box"))
            {
                &r.border_box
            } else {
                &r.content_box
            };
            Some(fmt_px(if property == "width" {
                size.width
            } else {
                size.height
            }))
        }
        "margin-top" if !r.is_inline_non_replaced => Some(fmt_px(r.margin[0])),
        "margin-right" if !r.is_inline_non_replaced => Some(fmt_px(r.margin[1])),
        "margin-bottom" if !r.is_inline_non_replaced => Some(fmt_px(r.margin[2])),
        "margin-left" if !r.is_inline_non_replaced => Some(fmt_px(r.margin[3])),
        "padding-top" if !r.is_inline_non_replaced => Some(fmt_px(r.padding[0])),
        "padding-right" if !r.is_inline_non_replaced => Some(fmt_px(r.padding[1])),
        "padding-bottom" if !r.is_inline_non_replaced => Some(fmt_px(r.padding[2])),
        "padding-left" if !r.is_inline_non_replaced => Some(fmt_px(r.padding[3])),
        "top" => r.insets.map(|ins| format_inset(ins[0])),
        "right" => r.insets.map(|ins| format_inset(ins[1])),
        "bottom" => r.insets.map(|ins| format_inset(ins[2])),
        "left" => r.insets.map(|ins| format_inset(ins[3])),
        "transform" => resolved_transform(r, source, font_size),
        "transform-origin" if !r.is_inline_non_replaced => {
            Some(resolved_transform_origin(r, source, font_size))
        }
        "perspective-origin" if !r.is_inline_non_replaced => {
            let raw = source.raw("perspective-origin").unwrap_or("50% 50%");
            let wm = source.raw("writing-mode").unwrap_or("horizontal-tb");
            let dir = source.raw("direction").unwrap_or("ltr");
            let pos = crate::css::computed_position(raw, wm, dir)?;
            let parts = crate::css::words(&pos);
            let [tx, ty] = parts.as_slice() else {
                return None;
            };
            let env = crate::css::Environment::default();
            let eval_axis = |tok: &str, basis: f32| -> Option<f32> {
                let c = crate::css::length_calc(tok, font_size, crate::css::ROOT_FONT_SIZE, &env)?;
                Some(c.px + c.percent / 100. * basis)
            };
            let ox = eval_axis(tx, r.border_box.width)?;
            let oy = eval_axis(ty, r.border_box.height)?;
            Some(format!("{} {}", fmt_px(ox), fmt_px(oy)))
        }
        "grid-template-columns" => r
            .grid_columns
            .as_ref()
            .map(|tracks| format_grid_tracks(tracks, source.raw("grid-template-columns"))),
        "grid-template-rows" => r
            .grid_rows
            .as_ref()
            .map(|tracks| format_grid_tracks(tracks, source.raw("grid-template-rows"))),
        _ => None,
    }
}

fn format_inset(value: f32) -> String {
    if value.is_nan() {
        "auto".to_owned()
    } else {
        fmt_px(value)
    }
}

fn resolved_transform(
    r: &ResolvedLayout,
    source: &ComputedSource,
    font_size: f32,
) -> Option<String> {
    if let Some(raw) = source.raw("transform")
        && !raw.trim().eq_ignore_ascii_case("none")
        && let Some(m) = crate::css::eval_transform_4x4(
            raw,
            Some([
                f64::from(r.border_box.width),
                f64::from(r.border_box.height),
            ]),
            font_size,
            crate::css::ROOT_FONT_SIZE,
        )
    {
        return Some(crate::css::format_mat4(m));
    }
    let m = r.transform?;
    Some(format!(
        "matrix({}, {}, {}, {}, {}, {})",
        fmt_matrix_num(m[0]),
        fmt_matrix_num(m[1]),
        fmt_matrix_num(m[2]),
        fmt_matrix_num(m[3]),
        fmt_matrix_num(m[4]),
        fmt_matrix_num(m[5]),
    ))
}

fn resolved_transform_origin(
    r: &ResolvedLayout,
    source: &ComputedSource,
    font_size: f32,
) -> String {
    if let Some(raw) = source.raw("transform-origin")
        && let Some([tx, ty, tz]) = crate::css::parse_transform_origin_triple(raw)
    {
        let env = crate::css::Environment::default();
        let eval_axis = |tok: &str, basis: f32| -> Option<f32> {
            let c = crate::css::length_calc(tok, font_size, crate::css::ROOT_FONT_SIZE, &env)?;
            Some(c.px + c.percent / 100. * basis)
        };
        if let (Some(ox), Some(oy), Some(oz)) = (
            eval_axis(&tx, r.border_box.width),
            eval_axis(&ty, r.border_box.height),
            eval_axis(&tz, 0.),
        ) {
            return if oz.abs() > 1e-4 {
                format!("{} {} {}", fmt_px(ox), fmt_px(oy), fmt_px(oz))
            } else {
                format!("{} {}", fmt_px(ox), fmt_px(oy))
            };
        }
    }
    format!(
        "{} {}",
        fmt_px(r.transform_origin[0]),
        fmt_px(r.transform_origin[1])
    )
}

/// CSS Display 3 §2.7 blockification of `display` for root, floated, out-of-flow positioned,
/// and flex/grid child boxes (including generated pseudo-elements inside flex/grid parents).
fn blockify_display(
    context: &Context,
    id: NodeId,
    target: Target,
    source: &ComputedSource,
    raw: &str,
) -> Option<&'static str> {
    let trimmed = raw.trim();
    if matches!(
        trimmed,
        "none" | "contents" | "block" | "flow-root" | "flex" | "grid" | "table" | "list-item"
    ) {
        return None;
    }
    let is_root =
        target == Target::Element && shared(context).borrow().dom.is_window_document_root(id);
    let is_float = source
        .raw("float")
        .is_some_and(|v| !v.trim().eq_ignore_ascii_case("none"));
    let is_oof = source
        .raw("position")
        .is_some_and(|v| matches!(v.trim(), "absolute" | "fixed"));
    let in_flex_or_grid = !is_root && !is_oof && {
        let parent = match target {
            Target::Element => shared(context).borrow().dom.parent(id),
            Target::Part(_) => Some(id),
            Target::Nothing => None,
        };
        parent.is_some_and(|p| {
            let ps = ComputedSource::for_target(context, p, Target::Element);
            ps.raw("display").is_some_and(|d| {
                matches!(d.trim(), "flex" | "inline-flex" | "grid" | "inline-grid")
            })
        })
    };
    // A legend is a block wherever it is (HTML §15.3.13; Chromium shows it in the computed style).
    let is_legend = target == Target::Element && {
        let state = shared(context);
        let dom = &state.borrow().dom;
        dom.get(id).and_then(|node| node.tag()) == Some("legend")
    };
    if !(is_root || is_float || is_oof || in_flex_or_grid || is_legend) {
        return None;
    }
    Some(match trimmed {
        "inline-flex" => "flex",
        "inline-grid" => "grid",
        "inline-table" => "table",
        "inline"
        | "inline-block"
        | "inline-list-item"
        | "table-row-group"
        | "table-header-group"
        | "table-footer-group"
        | "table-row"
        | "table-column-group"
        | "table-column"
        | "table-cell"
        | "table-caption"
        | "ruby"
        | "ruby-base"
        | "ruby-text"
        | "ruby-base-container"
        | "ruby-text-container" => "block",
        _ => return None,
    })
}

/// `innerText` of `id`: see [`crate::inner_text`].
pub fn rendered_text(context: &Context, id: NodeId) -> String {
    match Document::at(context) {
        Some(document) => {
            document.with_styles(|dom, style_of| crate::inner_text::inner_text(dom, id, style_of))
        }
        None => String::new(),
    }
}

impl Document {
    /// Gives `read` the document and each node's style, from the cascade where it holds the node.
    fn with_styles<R>(&self, read: impl FnOnce(&Dom, &dyn Fn(NodeId) -> Arc<Style>) -> R) -> R {
        self.absorb();
        let mut state = self.state.borrow_mut();
        let styler = state.styler();
        let (dom, view) = (&state.dom, self.view.borrow());
        read(dom, &|node| {
            // The cascade may still hold the last style of a node that has left the document.
            let held = dom.is_connected(node).then(|| view.computed.cascaded(node));
            (held.flatten()).unwrap_or_else(|| Arc::new(style_of(dom, &styler, node)))
        })
    }

    /// The selected text as it is rendered: what `Selection.toString()` reads.
    pub fn selection_text(&self) -> String {
        let selection = self.dom().selection();
        selection.map_or_else(String::new, |(range, _)| {
            self.with_styles(|dom, style_of| crate::inner_text::range_text(dom, range, style_of))
        })
    }
}

struct ComputedStyleProperties;

impl LegacyPlatformObject for ComputedStyleProperties {
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const NAMED: bool = true;
    const NAMED_SETTER: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        let Some((id, target)) = computed_target_object(object) else {
            return Ok(0);
        };
        Ok(u32::try_from(computed_len(context, id, target)).unwrap_or(u32::MAX))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        let Some((id, target)) = computed_target_object(object) else {
            return Ok(JsValue::undefined());
        };
        Ok(property_at(context, id, target, index as usize)
            .map_or(JsValue::undefined(), |n| js_text(&n)))
    }

    fn supports_name(
        _object: &JsObject,
        name: &JsString,
        _context: &mut Context,
    ) -> JsResult<bool> {
        Ok(is_known_css_property(&name.to_std_string_escaped()))
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let Some((id, target)) = computed_target_object(object) else {
            return Ok(None);
        };
        let name = name.to_std_string_escaped();
        let property = if name.contains('-') {
            name
        } else {
            crate::dom::css_name(&name)
        };
        Ok(Some(js_text(
            computed_value(context, id, target, &property).trim(),
        )))
    }

    fn set_named(
        _object: &JsObject,
        _name: &JsString,
        _value: JsValue,
        _context: &mut Context,
    ) -> JsResult<()> {
        Ok(())
    }
}

/// Number of computed properties on `(id, target)` (used by `CSSStyleDeclaration.prototype.length`).
pub(crate) fn computed_len(context: &Context, id: NodeId, target: Target) -> usize {
    if target == Target::Nothing || !in_document(context, id) {
        return 0;
    }
    let own = custom_names(&style_of_target(context, id, target)).len();
    crate::css::supports::longhands().len() + own
}

/// The custom properties `style` has, which are listed after the longhands.
fn custom_names(style: &Style) -> Vec<&String> {
    let mut names: Vec<&String> = style.keys().filter(|k| k.starts_with("--")).collect();
    names.sort_unstable();
    names
}

/// `getComputedStyle(element[, pseudo])`: the element's — or one of its parts' — style after
/// the cascade, backed directly by [`LegacyPlatformObject`] on `CSSStyleDeclaration.prototype`
/// (no `Proxy` wrapper and no per-access method `.bind()`).
pub fn computed_style(context: &mut Context, id: NodeId, target: Target) -> JsResult<JsValue> {
    let prototype = crate::state::class_prototype(context, "CSSStyleDeclaration");
    let object = JsObject::from_proto_and_data_legacy_platform_in::<ComputedStyleProperties, _, _>(
        prototype,
        Handle {
            kind: Kind::Computed,
            id,
            target,
            serial: 0,
        },
        context.heap_mut(),
    );
    Ok(object.into())
}

/// Whether `name` is a known CSS property supported on a computed declaration, by its CSS name
/// (`grid-template-columns`) or its camel-cased name (`gridTemplateColumns`).
fn is_known_css_property(name: &str) -> bool {
    if name.starts_with("--") || name.is_empty() {
        return false;
    }
    let property = if name.contains('-') {
        name.to_owned()
    } else {
        crate::dom::css_name(name)
    };
    property
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && crate::css::supports::is_known_property(&property)
}

/// The name of the `at`th property of the declaration, in the order `item()` gives them.
pub(crate) fn property_at(
    context: &Context,
    id: NodeId,
    target: Target,
    at: usize,
) -> Option<String> {
    if target == Target::Nothing || !in_document(context, id) {
        return None;
    }
    let longhands = crate::css::supports::longhands();
    if let Some(name) = longhands.get(at) {
        return Some((*name).to_owned());
    }
    let style = style_of_target(context, id, target);
    let name = *custom_names(&style).get(at - longhands.len())?;
    Some(name.clone())
}
