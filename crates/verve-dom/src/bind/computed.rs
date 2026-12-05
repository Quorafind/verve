//! `getComputedStyle`: an element's style after the cascade, read as a `CSSStyleDeclaration`,
//! and `innerText`, which reads the same styles to know what is rendered.
//!
//! `getComputedStyle(element, '::before')` is about a part of the element that is no node, and
//! `getComputedStyle(element, '::nonsense')` about nothing, which has no values: what the
//! declaration is about is kept on its [`Handle`], where a script cannot reach it.

use boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{arg, arg_text, function, get, js_text, type_error};

use super::{Handle, Kind, Method, native_instance};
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
fn computed_target(value: &JsValue) -> Option<(NodeId, Target)> {
    let object = value.as_object()?;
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
        Target::Part(part) => style_of_part(&state.dom, &styler, id, part),
        Target::Nothing => Style::new(),
    }
}

/// A node's — or one of its parts' — computed value of `property`: the cascade over every
/// sheet, `var()` resolved, and the property's initial value when nothing set it.
pub fn computed_value(context: &Context, id: NodeId, target: Target, property: &str) -> String {
    if target == Target::Nothing || !in_document(context, id) {
        return String::new();
    }
    // The `-webkit-mask-*` names are the `mask-*` ones.
    let property = property
        .strip_prefix("-webkit-")
        .filter(|rest| rest.starts_with("mask"))
        .unwrap_or(property);
    let mut style = style_of_target(context, id, target);
    // Lengths are read as pixels, as the browser's computed values are: `1em` is `16px`.
    crate::css::computed_lengths(&mut style, || {
        let html = shared(context).borrow().dom.html;
        style_of_target(context, html, Target::Element)
            .get("font-size")
            .and_then(|size| crate::css::length(size, crate::css::ROOT_FONT_SIZE))
            .unwrap_or(crate::css::ROOT_FONT_SIZE)
    });
    // A part has no tag of its own to take initial values from: `::before` is inline.
    let tag = match target {
        Target::Element => shared(context)
            .borrow()
            .dom
            .get(id)
            .and_then(|node| node.tag().map(str::to_owned)),
        Target::Part(_) | Target::Nothing => None,
    };
    // A logical name reads the physical values its element's direction maps it to.
    if let Some(value) = crate::css::logical_computed(&style, property, tag.as_deref()) {
        return resolved_min_size(context, id, target, &style, property, value);
    }
    // A box shorthand is what its four longhands are, which an animation may be moving.
    if let Some(sides) = crate::css::box_sides(property) {
        let side = |at: usize| crate::css::value_or_initial(&style, sides[at], tag.as_deref());
        let values = [side(0), side(1), side(2), side(3)];
        if values.iter().all(|v| !v.is_empty()) {
            return crate::css::sides_text(values);
        }
    }
    let value = crate::css::value_or_initial(&style, property, tag.as_deref());
    // Shorthands and keyword lists are written as CSSOM has them: `flex: none` is `0 0 auto`.
    let value = crate::css::computed_text(property, value).unwrap_or_else(|| value.to_owned());
    resolved_min_size(context, id, target, &style, property, value)
}

/// A minimum size of `auto` as `getComputedStyle` resolves it: `auto` on a flex or grid item,
/// whose automatic minimum it is, and `0px` on any other box (css-sizing-3, `auto`).
fn resolved_min_size(
    context: &Context,
    id: NodeId,
    target: Target,
    style: &Style,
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
    let own = |name: &str| style.get(name).map(|v| v.trim().to_ascii_lowercase());
    let out_of_flow = matches!(own("position").as_deref(), Some("absolute" | "fixed"));
    let no_box = matches!(own("display").as_deref(), Some("none" | "contents"));
    let parent = match target {
        Target::Element => shared(context).borrow().dom.parent(id),
        Target::Part(_) => Some(id),
        Target::Nothing => None,
    };
    let in_flex_or_grid = parent.is_some_and(|parent| {
        let display = style_of_target(context, parent, Target::Element)
            .get("display")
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

const COMPUTED_METHODS: &[Method] = &[
    ("getPropertyValue", 1, |this, args, cx| {
        let (id, target) = computed_target(this).ok_or_else(|| type_error("Illegal invocation"))?;
        let property = arg_text(args, 0, cx)?;
        Ok(js_text(
            computed_value(cx, id, target, property.trim()).trim(),
        ))
    }),
    ("getPropertyPriority", 1, |_, _, _| Ok(js_text(""))),
    ("item", 1, |this, args, cx| {
        let (id, target) = computed_target(this).ok_or_else(|| type_error("Illegal invocation"))?;
        let at = arg(args, 0).to_number(cx)? as usize;
        Ok(property_at(cx, id, target, at).map_or(js_text(""), |n| js_text(&n)))
    }),
    ("setProperty", 2, |_, _, cx| {
        Err(super::dom_error(
            cx,
            "Failed to execute 'setProperty' on 'CSSStyleDeclaration': These styles are computed, and therefore read-only.",
            "NoModificationAllowedError",
        ))
    }),
    ("removeProperty", 1, |_, _, cx| {
        Err(super::dom_error(
            cx,
            "Failed to execute 'removeProperty' on 'CSSStyleDeclaration': These styles are computed, and therefore read-only.",
            "NoModificationAllowedError",
        ))
    }),
];

/// `getComputedStyle(element[, pseudo])`: the element's — or one of its parts' — style after
/// the cascade, read as properties — `style.color`, `style.getPropertyValue('--text-muted')`.
pub fn computed_style(context: &mut Context, id: NodeId, target: Target) -> JsResult<JsValue> {
    let declaration = native_instance(context, "CSSStyleDeclaration", Kind::Computed, id);
    if let Some(mut handle) = declaration.downcast_mut::<Handle>() {
        handle.target = target;
    }
    let proxy = boa_engine::object::builtins::JsProxyBuilder::new(declaration)
        .get(|_, args, cx| {
            let declaration = arg(args, 0);
            let key = arg(args, 1);
            let Some(name) = key.as_string().map(|n| n.to_std_string_escaped()) else {
                return Ok(JsValue::undefined());
            };
            if let Some((_, length, f)) = COMPUTED_METHODS.iter().find(|(m, ..)| *m == name) {
                let method = function(cx, &name, *length, *f);
                return super::call_method(&method.into(), "bind", &[declaration], cx);
            }
            let (id, target) = computed_target(&declaration).unwrap_or_default();
            match name.as_str() {
                "constructor" => return get(&declaration, "constructor", cx),
                "length" => return Ok(style_of_target(cx, id, target).len().into()),
                "cssText" => return Ok(js_text("")),
                "parentRule" => return Ok(JsValue::null()),
                _ => {}
            }
            if let Ok(at) = name.parse::<usize>() {
                return Ok(
                    property_at(cx, id, target, at).map_or(JsValue::undefined(), |n| js_text(&n))
                );
            }
            let property = if name.contains('-') {
                name
            } else {
                crate::dom::css_name(&name)
            };
            Ok(js_text(computed_value(cx, id, target, &property).trim()))
        })
        .set(|_, _, _| Ok(true.into()))
        .has(|_, args, cx| {
            let declaration = arg(args, 0);
            let key = arg(args, 1);
            if let Some(name) = key.as_string().map(|n| n.to_std_string_escaped()) {
                if is_member(&name) {
                    return Ok(true.into());
                }
                if let Ok(at) = name.parse::<usize>() {
                    let (id, target) = computed_target(&declaration).unwrap_or_default();
                    return Ok((at < style_of_target(cx, id, target).len()).into());
                }
            }
            // Whatever else the declaration's prototype has: `toString`, symbols.
            let Some(object) = declaration.as_object() else {
                return Ok(false.into());
            };
            let key = key.to_property_key(cx)?;
            Ok(object.has_property(key, cx)?.into())
        })
        .build(context)?;
    Ok(JsObject::from(proxy).into())
}

/// Whether `name` is a member every computed declaration has: a method, an attribute, or a
/// property the engine knows, by its CSS name (`grid-template-columns`) or its camel-cased one
/// (`gridTemplateColumns`). What `'color' in getComputedStyle(el)` answers, which is how pages
/// and tests find out whether a property is supported.
fn is_member(name: &str) -> bool {
    if COMPUTED_METHODS.iter().any(|(method, ..)| *method == name)
        || matches!(name, "length" | "cssText" | "parentRule" | "constructor")
    {
        return true;
    }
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
fn property_at(context: &Context, id: NodeId, target: Target, at: usize) -> Option<String> {
    let style = style_of_target(context, id, target);
    let mut names: Vec<&String> = style.keys().collect();
    names.sort();
    names.get(at).map(|name| (*name).clone())
}
