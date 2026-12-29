//! `Element`, `HTMLElement` and the classes under them — the fields, links, tables, templates,
//! media, dialogs — and `SVGElement`'s; with what an element hands out: its `classList`, its
//! `style`, its `dataset`, its `attributes`.
//!
//! Where an element is and how big, it answers from what the drawer last painted (see
//! [`crate::Document::set_layout`]): `getBoundingClientRect`, `scrollWidth`…; `client*` and
//! `offset*` are `geometry`'s.

use boa_engine::heap::HeapVal;
use boa_engine::{Context, JsResult, JsValue, js_string};
use verve::native::{self, arg, arg_text, closure, get, js_text};

use super::geometry::{self, Part};
use super::node::{read_dom, with_dom, wrap, wrap_opt};
use super::{Accessor, Method, dom_error, node_id, node_of, opt_string};
use crate::dom::{Dom, NodeId, NodeKind, ShadowMode};
use crate::state::shared;
use crate::{Align, Rect};

mod install;
pub use install::install;

mod reflect;
pub(crate) use form::form_of;
use reflect::parse_integer;
pub(crate) use reflect::{parse_float, parse_non_negative};

mod reflected;

mod class_list;
use class_list::*;

mod style;
use style::{STYLE_ACCESSORS, STYLE_METHODS, dataset_proxy};
pub use style::{declaration_proxy, style_proxy};

mod form;
use form::{
    BUTTON_ACCESSORS, FIELD_ACCESSORS, FIELD_METHODS, FORM_ACCESSORS, FORM_METHODS,
    INPUT_ACCESSORS, LABEL_ACCESSORS, OPTION_ACCESSORS, SELECT_ACCESSORS, SELECT_METHODS,
    TEXTAREA_ACCESSORS,
};
pub use form::{ensure_draft, input_type, label_control, option_selected, set_option_selected};
pub(crate) use form::{form_controls, form_elements};

mod widgets;
use widgets::*;

mod anchor;
pub use anchor::url_parts;
use anchor::{ANCHOR_ACCESSORS, ANCHOR_METHODS};

mod popover;
pub(crate) use popover::{activate_popover_target, light_dismiss_escape, light_dismiss_pointer};

mod table;
use table::*;

/// The class of an HTML element, by its tag.
pub fn html_class(tag: &str) -> &'static str {
    match tag {
        "input" => "HTMLInputElement",
        "textarea" => "HTMLTextAreaElement",
        "select" => "HTMLSelectElement",
        "button" => "HTMLButtonElement",
        "option" => "HTMLOptionElement",
        "optgroup" => "HTMLOptGroupElement",
        "a" => "HTMLAnchorElement",
        "area" => "HTMLAreaElement",
        "template" => "HTMLTemplateElement",
        "div" => "HTMLDivElement",
        "span" => "HTMLSpanElement",
        "img" => "HTMLImageElement",
        "video" => "HTMLVideoElement",
        "audio" => "HTMLAudioElement",
        "source" => "HTMLSourceElement",
        "canvas" => "HTMLCanvasElement",
        "iframe" => "HTMLIFrameElement",
        "form" => "HTMLFormElement",
        "label" => "HTMLLabelElement",
        "fieldset" => "HTMLFieldSetElement",
        "legend" => "HTMLLegendElement",
        "p" => "HTMLParagraphElement",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "HTMLHeadingElement",
        "ul" => "HTMLUListElement",
        "ol" => "HTMLOListElement",
        "li" => "HTMLLIElement",
        "dl" => "HTMLDListElement",
        "table" => "HTMLTableElement",
        "tr" => "HTMLTableRowElement",
        "thead" | "tbody" | "tfoot" => "HTMLTableSectionElement",
        "caption" => "HTMLTableCaptionElement",
        "td" | "th" => "HTMLTableCellElement",
        "col" | "colgroup" => "HTMLTableColElement",
        "pre" | "listing" | "xmp" => "HTMLPreElement",
        "br" => "HTMLBRElement",
        "hr" => "HTMLHRElement",
        "style" => "HTMLStyleElement",
        "script" => "HTMLScriptElement",
        "link" => "HTMLLinkElement",
        "meta" => "HTMLMetaElement",
        "title" => "HTMLTitleElement",
        "base" => "HTMLBaseElement",
        "details" => "HTMLDetailsElement",
        "dialog" => "HTMLDialogElement",
        "progress" => "HTMLProgressElement",
        "meter" => "HTMLMeterElement",
        "output" => "HTMLOutputElement",
        "body" => "HTMLBodyElement",
        "head" => "HTMLHeadElement",
        "html" => "HTMLHtmlElement",
        "slot" => "HTMLSlotElement",
        "picture" => "HTMLPictureElement",
        "time" => "HTMLTimeElement",
        "data" => "HTMLDataElement",
        "blockquote" | "q" => "HTMLQuoteElement",
        "ins" | "del" => "HTMLModElement",
        "embed" => "HTMLEmbedElement",
        "object" => "HTMLObjectElement",
        "map" => "HTMLMapElement",
        "track" => "HTMLTrackElement",
        "menu" => "HTMLMenuElement",
        "datalist" => "HTMLDataListElement",
        "param" => "HTMLParamElement",
        "marquee" => "HTMLMarqueeElement",
        "frameset" => "HTMLFrameSetElement",
        "frame" => "HTMLFrameElement",
        "dir" => "HTMLDirectoryElement",
        "font" => "HTMLFontElement",
        "applet" | "bgsound" | "blink" | "isindex" | "keygen" | "multicol" | "nextid"
        | "spacer" => "HTMLUnknownElement",
        _ => "HTMLElement",
    }
}

/// The classes under `HTMLElement` with nothing of their own beyond what is reflected.
const PLAIN_HTML_CLASSES: &[&str] = &[
    "HTMLDivElement",
    "HTMLSpanElement",
    "HTMLParagraphElement",
    "HTMLHeadingElement",
    "HTMLUListElement",
    "HTMLOListElement",
    "HTMLLIElement",
    "HTMLDListElement",
    "HTMLTableCaptionElement",
    "HTMLTableColElement",
    "HTMLPreElement",
    "HTMLBRElement",
    "HTMLHRElement",
    "HTMLScriptElement",
    "HTMLLinkElement",
    "HTMLMetaElement",
    "HTMLBaseElement",
    "HTMLBodyElement",
    "HTMLHeadElement",
    "HTMLHtmlElement",
    "HTMLPictureElement",
    "HTMLTimeElement",
    "HTMLDataElement",
    "HTMLQuoteElement",
    "HTMLModElement",
    "HTMLEmbedElement",
    "HTMLObjectElement",
    "HTMLMapElement",
    "HTMLTrackElement",
    "HTMLMenuElement",
    "HTMLDataListElement",
    "HTMLParamElement",
    "HTMLMarqueeElement",
    "HTMLFrameSetElement",
    "HTMLFrameElement",
    "HTMLDirectoryElement",
    "HTMLFontElement",
    "HTMLUnknownElement",
    "HTMLSourceElement",
    "HTMLOptGroupElement",
    "HTMLFieldSetElement",
    "HTMLLegendElement",
    "HTMLOutputElement",
    "HTMLMeterElement",
    "HTMLAreaElement",
    "HTMLIFrameElement",
    "HTMLSlotElement",
    "HTMLTitleElement",
];

/// SVG's element classes, and the tag each stands for.
pub const SVG_CLASSES: &[(&str, &str)] = &[
    ("svg", "SVGSVGElement"),
    ("g", "SVGGElement"),
    ("path", "SVGPathElement"),
    ("circle", "SVGCircleElement"),
    ("ellipse", "SVGEllipseElement"),
    ("rect", "SVGRectElement"),
    ("line", "SVGLineElement"),
    ("polyline", "SVGPolylineElement"),
    ("polygon", "SVGPolygonElement"),
    ("text", "SVGTextElement"),
    ("tspan", "SVGTSpanElement"),
    ("use", "SVGUseElement"),
    ("defs", "SVGDefsElement"),
    ("symbol", "SVGSymbolElement"),
    ("image", "SVGImageElement"),
    ("foreignObject", "SVGForeignObjectElement"),
    ("mask", "SVGMaskElement"),
    ("clipPath", "SVGClipPathElement"),
    ("linearGradient", "SVGLinearGradientElement"),
    ("radialGradient", "SVGRadialGradientElement"),
    ("stop", "SVGStopElement"),
    ("pattern", "SVGPatternElement"),
    ("marker", "SVGMarkerElement"),
    ("filter", "SVGFilterElement"),
    ("title", "SVGTitleElement"),
    ("desc", "SVGDescElement"),
    ("a", "SVGAElement"),
    ("textPath", "SVGTextPathElement"),
    ("style", "SVGStyleElement"),
    ("script", "SVGScriptElement"),
    ("metadata", "SVGMetadataElement"),
    ("animate", "SVGAnimateElement"),
    ("animateMotion", "SVGAnimateMotionElement"),
    ("animateTransform", "SVGAnimateTransformElement"),
    ("set", "SVGSetElement"),
    ("feBlend", "SVGFEBlendElement"),
    ("feColorMatrix", "SVGFEColorMatrixElement"),
    ("feComposite", "SVGFECompositeElement"),
    ("feFlood", "SVGFEFloodElement"),
    ("feGaussianBlur", "SVGFEGaussianBlurElement"),
    ("feMerge", "SVGFEMergeElement"),
    ("feMergeNode", "SVGFEMergeNodeElement"),
    ("feOffset", "SVGFEOffsetElement"),
    ("feDropShadow", "SVGFEDropShadowElement"),
    ("feTurbulence", "SVGFETurbulenceElement"),
];

/// The class of an SVG element by its tag.
pub fn svg_class(tag: &str) -> Option<&'static str> {
    SVG_CLASSES
        .iter()
        .find(|(t, _)| t.eq_ignore_ascii_case(tag))
        .map(|(_, c)| *c)
}

// ─── Where it was painted ───────────────────────────────────────────────────────────────────

/// Where `id` was last painted: its own box when the drawer measured it, else the box round
/// what of it was measured, else (for the root and the body) the viewport; nothing otherwise.
pub fn painted(context: &Context, id: NodeId) -> Rect {
    painted_in(&crate::layout_provider::fresh(context), id)
}

/// [`painted`] for what only the size of the box matters to: a scroll moves the box and leaves
/// its size, so the layout is not asked again for it.
pub(crate) fn painted_size(context: &Context, id: NodeId) -> Rect {
    painted_in(&crate::layout_provider::fresh_unscrolled(context), id)
}

fn painted_in(state: &crate::state::Shared, id: NodeId) -> Rect {
    let (box_hook, svg_hook) = {
        let state = state.borrow();
        if let Some(rect) = state.rects.get(&id) {
            return *rect;
        }
        if !state.dom.is_connected(id) {
            return Rect::default();
        }
        let svg = state
            .dom
            .get(id)
            .is_some_and(|n| n.namespace == crate::dom::Namespace::Svg && n.tag() != Some("svg"))
            .then(|| state.svg_hook.clone())
            .flatten();
        (state.box_query_hook.clone(), svg)
    };
    if let Some(hook) = &box_hook
        && let crate::BoxAnswer::Rect(Some(rect)) = hook(crate::BoxQuery::Rect(id))
    {
        return rect;
    }
    if let Some(hook) = svg_hook
        && let Some(rect) = hook(id).client
    {
        return rect;
    }
    if let Some(hook) = &box_hook
        && let crate::BoxAnswer::Rect(Some(rect)) = hook(crate::BoxQuery::BoundingRect(id))
    {
        return rect;
    }
    let state = state.borrow();
    if box_hook.is_none() {
        let mut out: Option<Rect> = None;
        for (node, rect) in &state.rects {
            if state.dom.contains(id, *node) {
                out = Some(match out {
                    None => *rect,
                    Some(o) => o.union(rect),
                });
            }
        }
        if let Some(out) = out {
            return out;
        }
    }
    if id == state.dom.body || id == state.dom.html {
        return Rect {
            x: 0.,
            y: 0.,
            width: state.env.width,
            height: state.env.height,
        };
    }
    Rect::default()
}

/// `getBoundingClientRect`'s answer: a `DOMRect`, relative to the viewport.
pub fn rect_object(context: &mut Context, rect: Rect) -> JsResult<JsValue> {
    super::platform::make_rect(
        context,
        [
            f64::from(rect.x),
            f64::from(rect.y),
            f64::from(rect.width),
            f64::from(rect.height),
        ],
    )
}

fn scrolled(this: &JsValue, context: &mut Context, axis: usize) -> JsResult<JsValue> {
    let id = node_of(this)?;
    Ok(geometry::scroll_offset(context, id, axis).into())
}

/// A scroll asked for from code: kept for the drawer, which does it and says where things are
/// scrolled to (see [`crate::Document::set_scroll_offsets`]). Setting a box to where it is
/// already scrolled asks for nothing.
pub fn request_scroll(context: &mut Context, request: crate::ScrollRequest) {
    let moved = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(moved) = apply_local_scroll(&mut state, &request) else {
            return;
        };
        state.requests.push(crate::Request::Scroll(request));
        state.touch();
        moved
    };
    // Where it is scrolled to reads at once; `scroll` is heard a task later.
    if let Some(node) = moved {
        let target = wrap(context, node);
        let fire = closure(
            context,
            "scroll",
            0,
            |_, _, node: &HeapVal, cx| {
                let node = node.to_js_value();
                let Some(id) = node_id(&node) else {
                    return Ok(JsValue::undefined());
                };
                let root = read_dom(cx, |dom| dom.html);
                if id == root {
                    let document = cx.global_object().get(js_string!("document"), cx)?;
                    super::events::fire(
                        cx,
                        &document,
                        "Event",
                        "scroll",
                        &[("bubbles", true.into())],
                    )?;
                } else {
                    super::events::fire(
                        cx,
                        &node,
                        "Event",
                        "scroll",
                        &[("bubbles", false.into())],
                    )?;
                }
                Ok(JsValue::undefined())
            },
            HeapVal::from_js_value(target),
        );
        verve::set_timeout(context, fire.into(), 0., false, Vec::new());
    }
}

/// Applies immediate scroll offset updates to `state`; returns `None` when a `To` request is a
/// no-op, `Some(None)` when deferred to layout/glide, or `Some(Some(node))` when `scroll` fires.
fn apply_local_scroll(
    state: &mut crate::state::State,
    request: &crate::ScrollRequest,
) -> Option<Option<NodeId>> {
    // A box that runs the other way (`rtl`, `row-reverse`) scrolls to what is before its start,
    // at a negative offset. The layout, if there is one, holds this to what can be reached.
    let least = if state.layout_hook.is_some() {
        f32::NEG_INFINITY
    } else {
        0.
    };
    match request {
        crate::ScrollRequest::To { node, left, top }
        | crate::ScrollRequest::SmoothTo { node, left, top } => {
            if matches!(request, crate::ScrollRequest::SmoothTo { .. })
                && state.layout_hook.is_some()
            {
                return Some(None);
            }
            let at = state.scroll_offsets.get(node).copied().unwrap_or([0., 0.]);
            if left.is_none_or(|l| l == at[0]) && top.is_none_or(|t| t == at[1]) {
                return None;
            }
            let to = [
                left.unwrap_or(at[0]).max(least),
                top.unwrap_or(at[1]).max(least),
            ];
            state.scroll_offsets.insert(*node, to);
            Some(Some(*node))
        }
        crate::ScrollRequest::By { node, left, top }
        | crate::ScrollRequest::SmoothBy { node, left, top } => {
            if matches!(request, crate::ScrollRequest::SmoothBy { .. })
                && state.layout_hook.is_some()
            {
                return Some(None);
            }
            let at = state.scroll_offsets.get(node).copied().unwrap_or([0., 0.]);
            state
                .scroll_offsets
                .insert(*node, [(at[0] + left).max(least), (at[1] + top).max(least)]);
            Some(Some(*node))
        }
        crate::ScrollRequest::Reveal { .. } => Some(None),
    }
}

/// A number `scrollLeft` or `scrollTop` is set to, an offset: 0 for one that is not finite (CSSOM
/// View §5, "normalize non-finite values").
fn scroll_position(number: f64) -> f32 {
    if number.is_finite() {
        number as f32
    } else {
        0.
    }
}

/// `scrollTo(x, y)`, `scrollTo({ left, top, behavior })`, and `scrollBy` the same way, for an
/// element or (`node` the root) the window.
pub fn scroll_to(
    node: NodeId,
    args: &[JsValue],
    context: &mut Context,
    by: bool,
) -> JsResult<JsValue> {
    let first = arg(args, 0);
    let number = |value: JsValue, context: &mut Context| -> JsResult<Option<f32>> {
        if value.is_undefined() {
            return Ok(None);
        }
        let n = value.to_number(context)?;
        Ok(n.is_finite().then_some(n as f32))
    };
    let (left, top, explicit_smooth) = if first.is_object() {
        let behavior = get(&first, "behavior", context)?;
        let smooth = if behavior.is_undefined() {
            None
        } else {
            let name = native::text_of(&behavior, context)?;
            match name.as_str() {
                "smooth" => Some(true),
                "instant" => Some(false),
                "auto" => None,
                other => {
                    let method = if by { "scrollBy" } else { "scrollTo" };
                    return Err(native::type_error(format!(
                        "Failed to execute '{method}': The provided value '{other}' is not a valid enum value of type ScrollBehavior."
                    )));
                }
            }
        };
        (
            number(get(&first, "left", context)?, context)?,
            number(get(&first, "top", context)?, context)?,
            smooth,
        )
    } else {
        (
            number(first, context)?,
            number(arg(args, 1), context)?,
            None,
        )
    };
    let smooth = explicit_smooth.unwrap_or_else(|| scroll_behavior_smooth(context, node));
    let request = match (by, smooth) {
        (true, true) => crate::ScrollRequest::SmoothBy {
            node,
            left: left.unwrap_or(0.),
            top: top.unwrap_or(0.),
        },
        (true, false) => crate::ScrollRequest::By {
            node,
            left: left.unwrap_or(0.),
            top: top.unwrap_or(0.),
        },
        (false, true) => crate::ScrollRequest::SmoothTo { node, left, top },
        (false, false) => crate::ScrollRequest::To { node, left, top },
    };
    request_scroll(context, request);
    Ok(JsValue::undefined())
}

fn scroll_behavior_smooth(context: &Context, node: NodeId) -> bool {
    if let Some(cascaded) = crate::animation::cached_cascade(context, node) {
        return cascaded
            .get("scroll-behavior")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("smooth"));
    }
    let state = shared(context);
    let mut state = state.borrow_mut();
    if !state.dom.is_connected(node) {
        return false;
    }
    let styler = state.styler();
    crate::css::style_of(&state.dom, &styler, node)
        .get("scroll-behavior")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("smooth"))
}

// ─── Reflected attributes ───────────────────────────────────────────────────────────────────

/// `value` resolved against the document's address, its query in the document's encoding; as
/// written when it cannot be.
pub(crate) fn absolute_url(context: &Context, node: NodeId, value: String) -> String {
    let parsed = shared(context).borrow().parse_url_for(node, &value);
    parsed.map_or(value, |url| url.to_string())
}

// ─── Element ────────────────────────────────────────────────────────────────────────────────

fn tag_of(context: &Context, id: NodeId) -> Option<String> {
    read_dom(context, |dom| {
        dom.get(id).and_then(|n| n.tag()).map(str::to_owned)
    })
}

const ELEMENT_ACCESSORS: &[Accessor] = &[
    (
        "tagName",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                crate::html::qualified_name(dom, id, true)
            })))
        }),
        None,
    ),
    (
        "localName",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                crate::html::local_name(dom, id)
            })))
        }),
        None,
    ),
    (
        "namespaceURI",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.namespace_uri(id).map(str::to_owned))
                .map_or(JsValue::null(), |uri| js_text(&uri)))
        }),
        None,
    ),
    (
        "prefix",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.prefix(id).map(str::to_owned))
                .map_or(JsValue::null(), |prefix| js_text(&prefix)))
        }),
        None,
    ),
    (
        "id",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                dom.get_attr(id, "id").unwrap_or_default()
            })))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "id", &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "className",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                dom.get_attr(id, "class").unwrap_or_default()
            })))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "class", &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "classList",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            super::live::same_object(this, "classList", cx, |cx| class_list(cx, id))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "class", &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "slot",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                dom.get_attr(id, "slot").unwrap_or_default()
            })))
        }),
        None,
    ),
    (
        "innerHTML",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| crate::html::inner(dom, id))))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let markup = opt_string(args, 0, cx)?.unwrap_or_default();
            set_inner_html(cx, id, &markup);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "outerHTML",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| crate::html::outer(dom, id))))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let markup = arg_text(args, 0, cx)?;
            let replaced = with_dom(cx, |dom| {
                let parent = dom.parent(id)?;
                let fragment = dom.create_fragment();
                crate::html::parse_fragment(dom, fragment, parent, &markup);
                let next = dom.sibling(id, 1, false);
                dom.detach(id);
                dom.insert_before(parent, fragment, next);
                Some(())
            });
            if replaced.is_none() {
                return Err(dom_error(
                    cx,
                    "Failed to set the 'outerHTML' property on 'Element': This element has no parent node.",
                    "NoModificationAllowedError",
                ));
            }
            Ok(JsValue::undefined())
        }),
    ),
    (
        "scrollTop",
        Some(|this, _, cx| scrolled(this, cx, 1)),
        Some(|this, args, cx| {
            let node = node_of(this)?;
            let top = scroll_position(arg(args, 0).to_number(cx)?);
            request_scroll(
                cx,
                crate::ScrollRequest::To {
                    node,
                    left: None,
                    top: Some(top),
                },
            );
            Ok(JsValue::undefined())
        }),
    ),
    (
        "scrollLeft",
        Some(|this, _, cx| scrolled(this, cx, 0)),
        Some(|this, args, cx| {
            let node = node_of(this)?;
            let left = scroll_position(arg(args, 0).to_number(cx)?);
            request_scroll(
                cx,
                crate::ScrollRequest::To {
                    node,
                    left: Some(left),
                    top: None,
                },
            );
            Ok(JsValue::undefined())
        }),
    ),
    (
        "scrollHeight",
        Some(|this, _, cx| geometry::scroll(this, cx, 1)),
        None,
    ),
    (
        "scrollWidth",
        Some(|this, _, cx| geometry::scroll(this, cx, 0)),
        None,
    ),
    (
        "clientWidth",
        Some(|this, _, cx| geometry::client(this, cx, Part::Width)),
        None,
    ),
    (
        "clientHeight",
        Some(|this, _, cx| geometry::client(this, cx, Part::Height)),
        None,
    ),
    (
        "clientTop",
        Some(|this, _, cx| geometry::client(this, cx, Part::Top)),
        None,
    ),
    (
        "clientLeft",
        Some(|this, _, cx| geometry::client(this, cx, Part::Left)),
        None,
    ),
    (
        "attributes",
        Some(|this, _, cx| super::platform::attributes(this, cx)),
        None,
    ),
    (
        "shadowRoot",
        Some(|this, _, cx| {
            let host = node_of(this)?;
            let root = read_dom(cx, |dom| {
                dom.shadow_root(host).filter(|root| {
                    dom.shadow(*root)
                        .is_some_and(|s| s.mode == ShadowMode::Open)
                })
            });
            Ok(wrap_opt(cx, root))
        }),
        None,
    ),
    (
        "assignedSlot",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let slot = read_dom(cx, |dom| dom.open_assigned_slot(id));
            Ok(wrap_opt(cx, slot))
        }),
        None,
    ),
];

/// `innerHTML = markup`: what was there taken out, `markup` read in. A `<template>`'s goes to
/// its content.
pub fn set_inner_html(context: &mut Context, id: NodeId, markup: &str) {
    let target = super::template::template_target(context, id).unwrap_or(id);
    with_dom(context, |dom| {
        dom.empty(target);
        let fragment = dom.create_fragment();
        // A template's markup is read as the inside of the template, into its content.
        crate::html::parse_fragment(dom, fragment, id, markup);
        dom.append(target, fragment);
    });
}

/// `insertAdjacent…`'s four places: before `id`, as its first child, its last, or after it.
fn insert_adjacent(
    context: &mut Context,
    id: NodeId,
    place: &str,
    child: NodeId,
) -> JsResult<bool> {
    let place = place.to_ascii_lowercase();
    if !matches!(
        place.as_str(),
        "beforebegin" | "afterbegin" | "beforeend" | "afterend"
    ) {
        return Err(dom_error(
            context,
            &format!(
                "Failed to execute 'insertAdjacent' on 'Element': The value provided ('{place}') is not one of 'beforeBegin', 'afterBegin', 'beforeEnd', or 'afterEnd'."
            ),
            "SyntaxError",
        ));
    }
    Ok(with_dom(context, |dom| match place.as_str() {
        "beforebegin" => match dom.parent(id) {
            Some(parent) => dom.insert_before(parent, child, Some(id)),
            None => false,
        },
        "afterbegin" => {
            let first = dom.children(id).first().copied();
            dom.insert_before(id, child, first)
        }
        "beforeend" => dom.append(id, child),
        _ => match dom.parent(id) {
            Some(parent) => {
                let next = dom.sibling(id, 1, false);
                dom.insert_before(parent, child, next)
            }
            None => false,
        },
    }))
}

fn selector_list(
    args: &[JsValue],
    context: &mut Context,
    method: &str,
) -> JsResult<std::sync::Arc<crate::css::SelectorList>> {
    let selector = arg_text(args, 0, context)?;
    crate::dom::parse_selector_cached(&selector).map_err(|error| {
        dom_error(
            context,
            &format!("Failed to execute '{method}' on 'Element': {}", error.0),
            "SyntaxError",
        )
    })
}

const ELEMENT_METHODS: &[Method] = &[
    ("getAttribute", 1, |this, args, cx| {
        let id = node_of(this)?;
        let name = arg_text(args, 0, cx)?;
        Ok(read_dom(cx, |dom| dom.get_attr(id, &name)).map_or(JsValue::null(), |v| js_text(&v)))
    }),
    ("setAttribute", 2, |this, args, cx| {
        let id = node_of(this)?;
        let name = arg_text(args, 0, cx)?;
        let value = arg_text(args, 1, cx)?;
        if name.is_empty()
            || name.contains(|c: char| {
                c.is_whitespace()
                    || c == '<'
                    || c == '>'
                    || c == '"'
                    || c == '\''
                    || c == '/'
                    || c == '='
            })
        {
            return Err(dom_error(
                cx,
                &format!(
                    "Failed to execute 'setAttribute' on 'Element': '{name}' is not a valid attribute name."
                ),
                "InvalidCharacterError",
            ));
        }
        with_dom(cx, |dom| dom.set_attr(id, &name, &value));
        Ok(JsValue::undefined())
    }),
    ("removeAttribute", 1, |this, args, cx| {
        let id = node_of(this)?;
        let name = arg_text(args, 0, cx)?;
        with_dom(cx, |dom| dom.remove_attr(id, &name));
        Ok(JsValue::undefined())
    }),
    ("hasAttribute", 1, |this, args, cx| {
        let id = node_of(this)?;
        let name = arg_text(args, 0, cx)?;
        Ok(read_dom(cx, |dom| dom.get_attr(id, &name).is_some()).into())
    }),
    ("toggleAttribute", 2, |this, args, cx| {
        let id = node_of(this)?;
        let name = arg_text(args, 0, cx)?;
        let force = arg(args, 1);
        let on = with_dom(cx, |dom| {
            let has = dom.get_attr(id, &name).is_some();
            let on = if force.is_undefined() {
                !has
            } else {
                force.to_boolean()
            };
            if on && !has {
                dom.set_attr(id, &name, "")
            } else if !on && has {
                dom.remove_attr(id, &name)
            }
            on
        });
        Ok(on.into())
    }),
    ("matches", 1, |this, args, cx| {
        let id = node_of(this)?;
        let selector = selector_list(args, cx, "matches")?;
        Ok(read_dom(cx, |dom| selector.matches(dom, id)).into())
    }),
    ("webkitMatchesSelector", 1, |this, args, cx| {
        let id = node_of(this)?;
        let selector = selector_list(args, cx, "webkitMatchesSelector")?;
        Ok(read_dom(cx, |dom| selector.matches(dom, id)).into())
    }),
    ("closest", 1, |this, args, cx| {
        let id = node_of(this)?;
        let selector = selector_list(args, cx, "closest")?;
        let found = read_dom(cx, |dom| {
            let mut at = Some(id);
            while let Some(node) = at {
                if dom.get(node).is_some_and(|n| n.is_element()) && selector.matches(dom, node) {
                    return Some(node);
                }
                at = dom.parent_element(node);
            }
            None
        });
        Ok(wrap_opt(cx, found))
    }),
    ("insertAdjacentElement", 2, |this, args, cx| {
        let id = node_of(this)?;
        let place = arg_text(args, 0, cx)?;
        let node = arg(args, 1);
        let child = super::node_arg(args, 1, "insertAdjacentElement", "Element")?;
        let placed = insert_adjacent(cx, id, &place, child)?;
        Ok(if placed { node } else { JsValue::null() })
    }),
    ("insertAdjacentText", 2, |this, args, cx| {
        let id = node_of(this)?;
        let place = arg_text(args, 0, cx)?;
        let content = arg_text(args, 1, cx)?;
        let child = with_dom(cx, |dom| dom.create_text(&content));
        insert_adjacent(cx, id, &place, child)?;
        Ok(JsValue::undefined())
    }),
    ("insertAdjacentHTML", 2, |this, args, cx| {
        let id = node_of(this)?;
        let place = arg_text(args, 0, cx)?;
        let markup = arg_text(args, 1, cx)?;
        let outer = matches!(
            place.to_ascii_lowercase().as_str(),
            "beforebegin" | "afterend"
        );
        let ctx = if outer {
            // Beside the element is its parent's: no parent, or the document, takes nothing.
            let parent = read_dom(cx, |dom| {
                dom.parent(id).filter(|parent| {
                    !matches!(
                        dom.get(*parent).map(|n| &n.kind),
                        Some(crate::dom::NodeKind::Document)
                    )
                })
            });
            match parent {
                Some(parent) => parent,
                _ => {
                    return Err(dom_error(
                        cx,
                        "Failed to execute 'insertAdjacentHTML' on 'Element': The element has no parent.",
                        "NoModificationAllowedError",
                    ));
                }
            }
        } else {
            id
        };
        let fragment = with_dom(cx, |dom| {
            let fragment = dom.create_fragment();
            // Markup put beside `<body>` or `<head>`, or in a fragment, reads as in a `<body>`,
            // not as the start of a page.
            let ctx = match dom.get(ctx) {
                Some(node)
                    if !node.is_element()
                        || (node.tag() == Some("html")
                            && node.namespace == crate::dom::Namespace::Html) =>
                {
                    dom.create_element("body")
                }
                _ => ctx,
            };
            crate::html::parse_fragment(dom, fragment, ctx, &markup);
            fragment
        });
        insert_adjacent(cx, id, &place, fragment)?;
        Ok(JsValue::undefined())
    }),
    ("getBoundingClientRect", 0, |this, _, cx| {
        let id = node_of(this)?;
        let mut rect = painted(cx, id);
        let (ox, oy) = {
            let state = shared(cx);
            let state = state.borrow();
            super::frames::frame_viewport_origin(&state, state.dom.node_document(id))
        };
        if rect != Rect::default() {
            rect.x -= ox;
            rect.y -= oy;
        }
        rect_object(cx, rect)
    }),
    ("getClientRects", 0, |this, _, cx| {
        let id = node_of(this)?;
        let lines = crate::layout_provider::fragments_of(cx, id);
        let rects = lines.unwrap_or_else(|| vec![painted(cx, id)]);
        let (ox, oy) = {
            let state = shared(cx);
            let state = state.borrow();
            super::frames::frame_viewport_origin(&state, state.dom.node_document(id))
        };
        let items = rects
            .into_iter()
            .filter(|rect| *rect != Rect::default())
            .map(|mut rect| {
                rect.x -= ox;
                rect.y -= oy;
                rect_object(cx, rect)
            })
            .collect::<JsResult<_>>()?;
        Ok(native::array(cx, items))
    }),
    ("scrollIntoView", 1, |this, args, cx| {
        let node = node_of(this)?;
        let (block, inline, smooth) = super::reveal::reveal_options(&arg(args, 0), cx)?;
        let request = crate::ScrollRequest::Reveal {
            node,
            block,
            inline,
            smooth,
        };
        request_scroll(cx, request);
        Ok(JsValue::undefined())
    }),
    // Chromium's: centered unless `false` says to scroll only as far as needed.
    ("scrollIntoViewIfNeeded", 0, |this, args, cx| {
        let node = node_of(this)?;
        let centered = arg(args, 0).is_undefined() || arg(args, 0).to_boolean();
        let block = if centered {
            Align::Center
        } else {
            Align::Nearest
        };
        let request = crate::ScrollRequest::Reveal {
            node,
            block,
            inline: Align::Nearest,
            smooth: false,
        };
        request_scroll(cx, request);
        Ok(JsValue::undefined())
    }),
    ("scrollTo", 2, |this, args, cx| {
        scroll_to(node_of(this)?, args, cx, false)
    }),
    ("scroll", 2, |this, args, cx| {
        scroll_to(node_of(this)?, args, cx, false)
    }),
    ("scrollBy", 2, |this, args, cx| {
        scroll_to(node_of(this)?, args, cx, true)
    }),
    // The element is what `document.fullscreenElement` answers, enters the Top Layer with
    // `:fullscreen` matching, and hears `fullscreenchange`; the host makes the window fullscreen.
    ("requestFullscreen", 1, |this, _, cx| {
        request_fullscreen(this, cx, false)
    }),
    ("webkitRequestFullscreen", 1, |this, _, cx| {
        request_fullscreen(this, cx, true)
    }),
    ("webkitRequestFullScreen", 1, |this, _, cx| {
        request_fullscreen(this, cx, true)
    }),
    ("attachShadow", 1, |this, args, cx| {
        super::platform::attach_shadow(this, args, cx)
    }),
    ("setPointerCapture", 1, |_, _, _| Ok(JsValue::undefined())),
    ("releasePointerCapture", 1, |_, _, _| {
        Ok(JsValue::undefined())
    }),
    ("hasPointerCapture", 1, |_, _, _| Ok(false.into())),
    ("getAnimations", 0, super::animation::element_animations),
    ("animate", 2, super::animation::animate_element),
    ("checkVisibility", 0, |this, _, cx| {
        let id = node_of(this)?;
        Ok(read_dom(cx, |dom| dom.is_shown(id)).into())
    }),
    ("computedStyleMap", 0, |_, _, cx| {
        Ok(native::object(cx).into())
    }),
];

// ─── HTMLElement ────────────────────────────────────────────────────────────────────────────

/// `style` and `dataset`, which SVG's elements share with HTML's.
const STYLED_ACCESSORS: &[Accessor] = &[
    (
        "style",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            super::live::same_object(this, "style", cx, |cx| style_proxy(cx, id))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "style", &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "dataset",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            super::live::same_object(this, "dataset", cx, |cx| dataset_proxy(cx, id))
        }),
        None,
    ),
];

/// What `focus()` and `blur()` do, on every HTML and SVG element.
const FOCUS_METHODS: &[Method] = &[
    ("focus", 1, |this, _, cx| {
        let id = node_of(this)?;
        let target = read_dom(cx, |dom| {
            let target = dom.focus_target(id, super::events::is_focusable);
            super::events::is_focusable(dom, target).then_some(target)
        });
        if target.is_some() {
            super::events::set_focus(cx, target)?;
        }
        Ok(JsValue::undefined())
    }),
    ("blur", 0, |this, _, cx| {
        let id = node_of(this)?;
        if read_dom(cx, |dom| dom.focused == Some(id)) {
            super::events::set_focus(cx, None)?;
        }
        Ok(JsValue::undefined())
    }),
];

const HTML_ELEMENT_ACCESSORS: &[Accessor] = &[
    (
        "innerText",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&super::computed::rendered_text(cx, id)))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = null_to_empty(args, cx)?;
            set_inner_text(cx, id, &value);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "outerText",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&super::computed::rendered_text(cx, id)))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = null_to_empty(args, cx)?;
            if !with_dom(cx, |dom| set_outer_text(dom, id, &value)) {
                return Err(dom_error(
                    cx,
                    "Failed to set the 'outerText' property on 'HTMLElement': The element has no parent.",
                    "NoModificationAllowedError",
                ));
            }
            Ok(JsValue::undefined())
        }),
    ),
    (
        "tabIndex",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| {
                let node = dom.get(id);
                node.and_then(|n| n.attr("tabindex"))
                    .and_then(parse_integer)
                    .and_then(|n| i32::try_from(n).ok())
                    .unwrap_or_else(|| {
                        let natural = node.and_then(|n| n.tag()).is_some_and(|t| {
                            matches!(
                                t,
                                "input" | "select" | "textarea" | "button" | "iframe" | "summary"
                            ) || (t == "a" && node.is_some_and(|n| n.attr("href").is_some()))
                        });
                        if natural { 0 } else { -1 }
                    })
            })
            .into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg(args, 0).to_i32(cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "tabindex", &value.to_string()));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "isContentEditable",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.is_editable(id)).into())
        }),
        None,
    ),
    (
        "contentEditable",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                let value = dom.get_attr(id, "contenteditable");
                match value.map(|v| v.to_ascii_lowercase()).as_deref() {
                    Some("" | "true") => "true".to_owned(),
                    Some("false") => "false".to_owned(),
                    Some("plaintext-only") => "plaintext-only".to_owned(),
                    _ => "inherit".to_owned(),
                }
            })))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?.to_ascii_lowercase();
            with_dom(cx, |dom| {
                if value == "inherit" {
                    dom.remove_attr(id, "contenteditable")
                } else {
                    dom.set_attr(id, "contenteditable", &value)
                }
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "offsetWidth",
        Some(|this, _, cx| geometry::offset(this, cx, Part::Width)),
        None,
    ),
    (
        "offsetHeight",
        Some(|this, _, cx| geometry::offset(this, cx, Part::Height)),
        None,
    ),
    (
        "offsetTop",
        Some(|this, _, cx| geometry::offset(this, cx, Part::Top)),
        None,
    ),
    (
        "offsetLeft",
        Some(|this, _, cx| geometry::offset(this, cx, Part::Left)),
        None,
    ),
    (
        "offsetParent",
        Some(|this, _, cx| geometry::offset_parent(this, cx)),
        None,
    ),
];

const HTML_ELEMENT_METHODS: &[Method] = &[
    ("click", 0, |this, _, cx| {
        let id = node_of(this)?;
        super::events::click(cx, id, &[], None)?;
        Ok(JsValue::undefined())
    }),
    ("attachInternals", 0, super::platform::attach_internals),
    ("showPopover", 0, popover::show_popover),
    ("hidePopover", 0, popover::hide_popover),
    ("togglePopover", 0, popover::toggle_popover),
];

fn request_fullscreen(this: &JsValue, cx: &mut Context, prefixed: bool) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let connected = {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        if !state.dom.is_connected(id) {
            false
        } else {
            state.dom.set_fullscreen(Some(id));
            state.fullscreen_prefixed = prefixed;
            state.requests.push(crate::Request::Fullscreen(Some(id)));
            true
        }
    };
    if !connected {
        return native::settled(Err(native::type_error("Element is not connected")), cx);
    }
    let event = if prefixed {
        "webkitfullscreenchange"
    } else {
        "fullscreenchange"
    };
    super::events::fire(
        cx,
        &this.clone(),
        "Event",
        event,
        &[("bubbles", true.into())],
    )?;
    native::settled(Ok(JsValue::undefined()), cx)
}

/// A `[LegacyNullToEmptyString] DOMString` argument: null is the empty string, anything else
/// (`undefined` too) its string.
fn null_to_empty(args: &[JsValue], context: &mut Context) -> JsResult<String> {
    let value = arg(args, 0);
    if value.is_null() {
        return Ok(String::new());
    }
    Ok(value.to_string(context)?.to_std_string_escaped())
}

/// HTML's "rendered text fragment": the lines of `text` as text nodes, with a `<br>` for each
/// line break in it (a CR LF pair, a CR, or a LF).
fn rendered_text_fragment(dom: &mut Dom, text: &str) -> NodeId {
    let fragment = dom.create_fragment();
    let mut rest = text;
    loop {
        let end = rest.find(['\r', '\n']).unwrap_or(rest.len());
        if end > 0 {
            let run = dom.create_text(&rest[..end]);
            dom.append(fragment, run);
        }
        rest = &rest[end..];
        if rest.is_empty() {
            return fragment;
        }
        rest = rest.strip_prefix("\r\n").unwrap_or(&rest[1..]);
        let br = dom.create_element("br");
        dom.append(fragment, br);
    }
}

fn set_inner_text(context: &mut Context, id: NodeId, value: &str) {
    with_dom(context, |dom| {
        dom.empty(id);
        if !value.is_empty() {
            let fragment = rendered_text_fragment(dom, value);
            dom.insert_before(id, fragment, None);
        }
    });
}

/// The `outerText` setter: `id` is replaced by the rendered text fragment of `value` (an empty
/// text when that has nothing), which joins the text nodes on either side. Answers whether
/// `id` had a parent to be replaced in.
fn set_outer_text(dom: &mut Dom, id: NodeId, value: &str) -> bool {
    let Some(parent) = dom.parent(id) else {
        return false;
    };
    let next = dom.sibling(id, 1, false);
    let previous = dom.sibling(id, -1, false);
    let fragment = rendered_text_fragment(dom, value);
    if dom.children(fragment).is_empty() {
        let empty = dom.create_text("");
        dom.append(fragment, empty);
    }
    dom.detach(id);
    dom.insert_before(parent, fragment, next);
    if let Some(before) = next.and_then(|next| dom.sibling(next, -1, false)) {
        merge_with_next_text(dom, before);
    }
    if let Some(previous) = previous {
        merge_with_next_text(dom, previous);
    }
    true
}

/// HTML's "merge with the next text node": when `node` and the node after it are both text,
/// the second's data joins the first's and the second goes.
fn merge_with_next_text(dom: &mut Dom, node: NodeId) {
    let is_text =
        |dom: &Dom, id: NodeId| matches!(dom.get(id).map(|n| &n.kind), Some(NodeKind::Text(_)));
    if !is_text(dom, node) {
        return;
    }
    let Some(next) = dom.sibling(node, 1, false).filter(|n| is_text(dom, *n)) else {
        return;
    };
    let data = dom.text_content(next);
    dom.replace_data(node, usize::MAX, 0, &data);
    dom.detach(next);
}
