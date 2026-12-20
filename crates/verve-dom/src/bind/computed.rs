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
use crate::css::{PseudoElement, Style, style_of, style_of_part};
use crate::dom::NodeId;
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
                    && crate::css::is_inherited(property)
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

    fn len(&self, context: &Context, id: NodeId, target: Target) -> usize {
        match self {
            Self::Borrowed {
                cascaded,
                shown: None,
                animated: None,
            } => cascaded.len(),
            Self::Owned(style) => style.len(),
            Self::Borrowed { .. } => style_of_target(context, id, target).len(),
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

/// A node's — or one of its parts' — computed value of `property`: the cascade over every
/// sheet, `var()` resolved, and the property's initial value when nothing set it.
pub fn computed_value(context: &Context, id: NodeId, target: Target, property: &str) -> String {
    if target == Target::Nothing || !in_document(context, id) {
        return String::new();
    }
    let _cause = verve::timing::cause_named("getComputedStyle");
    let _timed = verve::timing::style();
    let property = crate::css::unprefix_property(property);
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
    let mut resolve_one = |prop: &str| -> Cow<'_, str> {
        match source.raw(prop) {
            Some(raw) => crate::css::computed_length_value(prop, raw, font_size, || {
                *cached_root.get_or_insert_with(|| root_font_size(context))
            }),
            None => Cow::Borrowed(crate::css::initial_value(prop, tag.as_deref()).unwrap_or("")),
        }
    };
    // A logical name reads the physical values its element's direction maps it to.
    if let Some(value) =
        crate::css::logical_computed(property, |p| source.raw(p), |p| resolve_one(p).into_owned())
    {
        return resolved_min_size(context, id, target, &source, property, value);
    }
    // A box shorthand is what its four longhands are, which an animation may be moving.
    if let Some(sides) = crate::css::box_sides(property) {
        let v0 = resolve_one(sides[0]).into_owned();
        let v1 = resolve_one(sides[1]).into_owned();
        let v2 = resolve_one(sides[2]).into_owned();
        let v3 = resolve_one(sides[3]).into_owned();
        let values = [v0.as_str(), v1.as_str(), v2.as_str(), v3.as_str()];
        if values.iter().all(|v| !v.is_empty()) {
            return crate::css::sides_text(values);
        }
    }
    let value = resolve_one(property);
    // Shorthands and keyword lists are written as CSSOM has them: `flex: none` is `0 0 auto`.
    let value = crate::css::computed_text(property, &value).unwrap_or_else(|| value.into_owned());
    resolved_min_size(context, id, target, &source, property, value)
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
    let no_box = matches!(own("display").as_deref(), Some("none" | "contents"));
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
    if in_flex_or_grid && !out_of_flow && !no_box {
        value
    } else {
        "0px".to_owned()
    }
}

/// `innerText` of `id`: see [`crate::inner_text`].
pub fn rendered_text(context: &Context, id: NodeId) -> String {
    let state = shared(context);
    let mut state = state.borrow_mut();
    let styler = state.styler();
    let dom = &state.dom;
    crate::inner_text::inner_text(dom, id, &|node| style_of(dom, &styler, node))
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
    ComputedSource::for_target(context, id, target).len(context, id, target)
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
    let style = style_of_target(context, id, target);
    let mut names: Vec<&String> = style.keys().collect();
    names.sort();
    names.get(at).map(|name| (*name).clone())
}
