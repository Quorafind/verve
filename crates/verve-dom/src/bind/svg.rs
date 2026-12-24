//! The members SVG elements have beyond `Element`'s: `ownerSVGElement`, `getBBox`, `createSVGPoint`
//! and the rest, answered as a document without a renderer can (zero lengths, identity matrices).

use boa_engine::{Context, JsResult, JsValue, js_string, property::PropertyDescriptor};
use verve::native::{self, arg_text, closure, js_text};

use super::element::{painted, rect_object};
use super::node::{read_dom, with_dom, wrap_opt};
use super::{Accessor, Method, node_of, set};
use crate::Rect;
use crate::dom::{Namespace, NodeId};

pub const SVG_ACCESSORS: &[Accessor] = &[
    (
        "ownerSVGElement",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let owner = read_dom(cx, |dom| {
                let mut at = dom.parent(id);
                while let Some(node) = at {
                    if dom
                        .get(node)
                        .is_some_and(|n| n.tag() == Some("svg") && n.namespace == Namespace::Svg)
                    {
                        return Some(node);
                    }
                    at = dom.parent(node);
                }
                None
            });
            Ok(wrap_opt(cx, owner))
        }),
        None,
    ),
    ("viewportElement", Some(|_, _, _| Ok(JsValue::null())), None),
];

pub const SVG_GRAPHICS_METHODS: &[Method] = &[
    ("getBBox", 0, |this, _, cx| {
        let id = node_of(this)?;
        // The layout measured the drawing: the element's box in the drawing's own pixels.
        let state = crate::layout_provider::fresh(cx);
        let (measured, hook) = {
            let state = state.borrow();
            (state.svg_boxes.get(&id).copied(), state.svg_hook.clone())
        };
        if let Some(rect) = measured.or_else(|| hook.and_then(|hook| hook(id).bbox)) {
            return rect_object(cx, rect);
        }
        let rect = painted(cx, id);
        rect_object(
            cx,
            Rect {
                x: 0.,
                y: 0.,
                ..rect
            },
        )
    }),
    ("getCTM", 0, |_, _, cx| super::platform::identity_matrix(cx)),
    ("getScreenCTM", 0, |_, _, cx| {
        super::platform::identity_matrix(cx)
    }),
    ("getTotalLength", 0, |_, _, _| Ok(0.into())),
    ("getPointAtLength", 1, |_, _, cx| {
        let point = native::object(cx);
        set(&point, "x", 0, cx)?;
        set(&point, "y", 0, cx)?;
        Ok(point.into())
    }),
];

pub const SVG_SVG_METHODS: &[Method] = &[
    ("createSVGPoint", 0, |_, _, cx| {
        super::platform::new_point(cx)
    }),
    ("createSVGMatrix", 0, |_, _, cx| {
        super::platform::identity_matrix(cx)
    }),
    ("suspendRedraw", 1, |_, _, _| Ok(0.into())),
    ("unsuspendRedraw", 1, |_, _, _| Ok(JsValue::undefined())),
    ("forceRedraw", 0, |_, _, _| Ok(JsValue::undefined())),
];

/// Builds an `SVGAnimatedString`-shaped object synced with the SVG `<a>` element's `href`
/// (falling back to `xlink:href` on reads).
fn animated_href(id: NodeId, context: &mut Context) -> JsResult<JsValue> {
    let animated = native::object(context);
    let get_href =
        |_: &JsValue, _: &[JsValue], id: &NodeId, cx: &mut Context| -> JsResult<JsValue> {
            let value = read_dom(cx, |dom| {
                dom.get_attr(*id, "href")
                    .or_else(|| dom.get_attr_ns(*id, "http://www.w3.org/1999/xlink", "href"))
                    .or_else(|| dom.get_attr(*id, "xlink:href"))
                    .unwrap_or_default()
            });
            Ok(js_text(&value))
        };
    let set_href =
        |_: &JsValue, args: &[JsValue], id: &NodeId, cx: &mut Context| -> JsResult<JsValue> {
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(*id, "href", &value));
            Ok(JsValue::undefined())
        };
    let base_get = closure(context, "get baseVal", 0, get_href, id);
    let base_set = closure(context, "set baseVal", 1, set_href, id);
    let anim_get = closure(context, "get animVal", 0, get_href, id);
    animated.define_property_or_throw(
        js_string!("baseVal"),
        PropertyDescriptor::builder()
            .get(base_get)
            .set(base_set)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    animated.define_property_or_throw(
        js_string!("animVal"),
        PropertyDescriptor::builder()
            .get(anim_get)
            .enumerable(true)
            .configurable(true),
        context,
    )?;
    Ok(animated.into())
}

pub const SVG_A_ACCESSORS: &[Accessor] = &[(
    "href",
    Some(|this, _, cx| {
        let id = node_of(this)?;
        animated_href(id, cx)
    }),
    None,
)];
