//! Same-origin `about:blank` browsing contexts for `HTMLIFrameElement`.
//!
//! A connected blank `<iframe>` owns a lightweight subdocument (`NodeKind::Document`) and a
//! same-origin `contentWindow` object that forwards common constructors and timing helpers from
//! the host window while keeping per-frame properties (`document`, `frameElement`,
//! `onbeforeunload`, …) isolated.

use boa_engine::{Context, JsObject, JsResult, JsValue, js_string, property::PropertyDescriptor};
use verve::native::{self, js_text};

use super::node::{read_dom, with_dom, wrap, wrap_opt};
use super::{Accessor, node_of};
use crate::dom::NodeId;
use crate::state::shared;

/// Globals copied onto a blank iframe's `contentWindow` so scripts that read constructors or
/// helpers from the child window find the same host implementations.
const SHARED_GLOBALS: &[&str] = &[
    "Object",
    "Array",
    "Uint8Array",
    "Float32Array",
    "Int32Array",
    "Uint32Array",
    "ArrayBuffer",
    "DataView",
    "Map",
    "Set",
    "Promise",
    "Event",
    "CustomEvent",
    "UIEvent",
    "MouseEvent",
    "PointerEvent",
    "TouchEvent",
    "KeyboardEvent",
    "WheelEvent",
    "FocusEvent",
    "Node",
    "Element",
    "HTMLElement",
    "HTMLCanvasElement",
    "HTMLIFrameElement",
    "Document",
    "CanvasRenderingContext2D",
    "Image",
    "DOMMatrix",
    "DOMRect",
    "setTimeout",
    "clearTimeout",
    "setInterval",
    "clearInterval",
    "requestAnimationFrame",
    "cancelAnimationFrame",
    "queueMicrotask",
    "getComputedStyle",
    "addEventListener",
    "removeEventListener",
    "dispatchEvent",
    "performance",
    "console",
];

/// `HTMLIFrameElement.prototype.contentDocument`.
pub(crate) fn content_document(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let doc = with_dom(context, |dom| dom.ensure_iframe_document(id));
    Ok(wrap_opt(context, doc))
}

/// `HTMLIFrameElement.prototype.contentWindow`.
pub(crate) fn content_window(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let Some(doc) = with_dom(context, |dom| dom.ensure_iframe_document(id)) else {
        return Ok(JsValue::null());
    };
    Ok(window_for_document(doc, context)?.into())
}

/// Returns (creating on demand) the `contentWindow` object associated with an iframe's
/// subdocument `doc`, or `None` if `doc` is not hosted by an iframe.
pub(crate) fn window_for_iframe_doc(doc: NodeId, context: &mut Context) -> JsResult<JsValue> {
    let is_iframe = read_dom(context, |dom| dom.iframe_host(doc).is_some());
    if !is_iframe {
        return Ok(JsValue::null());
    }
    Ok(window_for_document(doc, context)?.into())
}

fn window_for_document(doc: NodeId, context: &mut Context) -> JsResult<JsObject> {
    if let Some(existing) = shared(context).borrow().iframe_windows.get(&doc).cloned() {
        return Ok(existing);
    }
    let host_iframe = read_dom(context, |dom| dom.iframe_host(doc));
    let win = native::object(context);
    let host_global = context.global_object();
    let doc_value = wrap(context, doc);
    let frame_value = wrap_opt(context, host_iframe);

    for (key, value) in [
        ("document", doc_value),
        ("window", win.clone().into()),
        ("self", win.clone().into()),
        ("parent", host_global.clone().into()),
        ("top", host_global.clone().into()),
        ("frameElement", frame_value),
        ("onbeforeunload", JsValue::null()),
        ("onload", JsValue::null()),
        ("name", js_text("")),
    ] {
        win.set(js_string!(key), value, false, context)?;
    }

    for name in SHARED_GLOBALS {
        let key = js_string!(*name);
        if host_global.has_property(key.clone(), context)? {
            let value = host_global.get(key.clone(), context)?;
            win.set(key, value, false, context)?;
        }
    }

    let accessors: &[Accessor] = &[
        (
            "devicePixelRatio",
            Some(|_, _, cx| Ok(JsValue::from(shared(cx).borrow().env.device_pixel_ratio))),
            None,
        ),
        (
            "innerWidth",
            Some(|_, _, cx| Ok(JsValue::from(shared(cx).borrow().env.width))),
            None,
        ),
        (
            "innerHeight",
            Some(|_, _, cx| Ok(JsValue::from(shared(cx).borrow().env.height))),
            None,
        ),
    ];
    for &(name, get, set) in accessors {
        let mut desc = PropertyDescriptor::builder()
            .enumerable(true)
            .configurable(true);
        if let Some(getter) = get {
            desc = desc.get(native::function(context, name, 0, getter));
        }
        if let Some(setter) = set {
            desc = desc.set(native::function(context, name, 1, setter));
        }
        win.define_property_or_throw(js_string!(name), desc.build(), context)?;
    }
    win.define_property_or_throw(
        js_string!("closed"),
        PropertyDescriptor::builder()
            .value(false)
            .writable(false)
            .enumerable(true)
            .configurable(true)
            .build(),
        context,
    )?;
    shared(context)
        .borrow_mut()
        .iframe_windows
        .insert(doc, win.clone());
    Ok(win)
}
