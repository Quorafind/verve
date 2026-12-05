//! Same-origin `about:blank` browsing contexts for `HTMLIFrameElement`.
//!
//! A connected blank `<iframe>` owns a lightweight subdocument (`NodeKind::Document`) and a
//! same-origin `contentWindow` object that forwards common constructors and timing helpers from
//! the host window while keeping per-frame properties (`document`, `frameElement`,
//! `onbeforeunload`, …) isolated.

use boa_engine::{Context, JsObject, JsResult, JsValue, js_string, property::PropertyDescriptor};
use verve::native::{self, js_text};

use super::events;
use super::node::{read_dom, with_dom, wrap, wrap_opt};
use super::{Accessor, node_of, queue_microtask};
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

/// Initializes any blank `<iframe>` elements inside newly connected subtrees and queues their
/// initial `about:blank` `load` events.
pub(crate) fn on_connected(context: &mut Context, roots: &[NodeId]) {
    let mut loaded = Vec::new();
    let should_queue = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let mut iframes = Vec::new();
        for &root in roots {
            for id in state.dom.shadow_including_tree(root) {
                if state.dom.is_blank_iframe(id) {
                    iframes.push(id);
                } else if state.dom.is_connected_iframe(id) {
                    loaded.push(id);
                }
            }
        }
        if iframes.is_empty() {
            drop(state);
            if !loaded.is_empty() {
                navigate(context, &loaded);
            }
            return;
        }
        for id in iframes {
            let _ = state.dom.ensure_iframe_document(id);
            if !state.pending_iframe_loads.contains(&id) {
                state.pending_iframe_loads.push(id);
            }
        }
        let queue = !state.iframe_load_queued;
        state.iframe_load_queued = true;
        queue
    };
    if should_queue {
        queue_microtask(context, "iframeLoad", deliver_loads);
    }
    if !loaded.is_empty() {
        navigate(context, &loaded);
    }
}

/// Gives each of `iframes` the document its `srcdoc` or its `blob:` `src` holds, and queues its
/// `load`. A frame that names another place is sent there: the loader brings its document.
pub(crate) fn navigate(context: &mut Context, iframes: &[NodeId]) {
    let mut queued = false;
    for &iframe in iframes {
        let markup = {
            let state = shared(context);
            let state = state.borrow();
            if !state.dom.is_connected_iframe(iframe) {
                continue;
            }
            match (
                state.dom.get_attr(iframe, "srcdoc"),
                state.dom.get_attr(iframe, "src"),
            ) {
                // A `srcdoc` is text already, UTF-8; a blob's bytes say what they are in, else
                // are in the encoding of the document that made the blob's URL.
                (Some(srcdoc), _) => Some((srcdoc, encoding_rs::UTF_8, "about:srcdoc".to_owned())),
                (None, Some(src)) if src.trim_ascii_start().starts_with("blob:") => {
                    let src = src.trim_ascii().to_owned();
                    let parent = state.dom.encoding_of(iframe);
                    verve::blob::object_url_bytes(&src, context).map(|bytes| {
                        let (markup, encoding) =
                            crate::charset::read_document(&bytes, None, true, Some(parent));
                        (markup, encoding, src)
                    })
                }
                _ => None,
            }
        };
        let Some((markup, encoding, url)) = markup else {
            crate::load::navigate_frame(context, iframe);
            continue;
        };
        let url = url::Url::parse(&url).ok();
        let (doc, reads) =
            crate::load::begin_frame(context, iframe, &markup, encoding, url.clone());
        if let Some(url) = url {
            crate::load::frame_shown(context, iframe, doc, url);
        }
        // A frame's own parser fires its `load` once it is in; one read at once hears it soon.
        if !reads {
            let state = shared(context);
            let mut state = state.borrow_mut();
            if !state.pending_iframe_loads.contains(&iframe) {
                state.pending_iframe_loads.push(iframe);
            }
            if !state.iframe_load_queued {
                state.iframe_load_queued = true;
                queued = true;
            }
        }
    }
    if queued {
        queue_microtask(context, "iframeLoad", deliver_loads);
    }
}

/// Queues the `load` event of the frame holding `doc`, which a script has just closed after
/// writing it.
pub(crate) fn document_closed(context: &mut Context, doc: NodeId) {
    let queue = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(host) = state.dom.iframe_host(doc) else {
            return;
        };
        if !state.pending_iframe_loads.contains(&host) {
            state.pending_iframe_loads.push(host);
        }
        !std::mem::replace(&mut state.iframe_load_queued, true)
    };
    if queue {
        queue_microtask(context, "iframeLoad", deliver_loads);
    }
}

fn deliver_loads(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let pending = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.iframe_load_queued = false;
        std::mem::take(&mut state.pending_iframe_loads)
    };
    for id in pending {
        if read_dom(context, |dom| {
            dom.is_connected_iframe(id) && dom.iframe_document(id).is_some()
        }) && let Err(error) = events::fire_at(context, id, "Event", "load", &[], true)
        {
            verve::report(context, &error);
        }
    }
    Ok(JsValue::undefined())
}

/// `HTMLIFrameElement.prototype.contentDocument`.
pub(crate) fn content_document(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let doc = with_dom(context, |dom| dom.ensure_iframe_document(id));
    let doc = doc.filter(|doc| shared(context).borrow().may_reach(*doc));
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
    window_for_iframe_doc(doc, context)
}

/// The window of the frame's document `doc`: the global object of its realm, for a frame of the
/// window's origin; a stand-in with no document for one of another; `null` for a document no
/// frame shows.
pub(crate) fn window_for_iframe_doc(doc: NodeId, context: &mut Context) -> JsResult<JsValue> {
    let is_iframe = read_dom(context, |dom| dom.iframe_host(doc).is_some());
    if !is_iframe {
        return Ok(JsValue::null());
    }
    if shared(context).borrow().may_reach(doc) {
        let window = super::frames::window_of(context, doc)?;
        return Ok(window.map_or(JsValue::null(), JsValue::from));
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
    let (reachable, url) = {
        let state = shared(context);
        let state = state.borrow();
        (state.may_reach(doc), state.document_url(doc))
    };
    // A frame of another origin keeps its document to itself.
    let doc_value = if reachable {
        wrap(context, doc)
    } else {
        JsValue::null()
    };
    let location = location_of(&url, context)?;
    let frame_value = wrap_opt(context, host_iframe);

    for (key, value) in [
        ("document", doc_value),
        ("window", win.clone().into()),
        ("self", win.clone().into()),
        ("parent", host_global.clone().into()),
        ("top", host_global.clone().into()),
        ("frameElement", frame_value),
        ("location", location.into()),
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

    // A frame of another origin is reached by what is posted to it.
    let post = super::messages::forwarder(context, doc);
    win.set(js_string!("postMessage"), post, false, context)?;
    define_metrics(&win, context)?;
    shared(context)
        .borrow_mut()
        .iframe_windows
        .insert(doc, win.clone());
    Ok(win)
}

/// The window's size and density on a frame's window, and `closed`.
fn define_metrics(win: &JsObject, context: &mut Context) -> JsResult<()> {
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
    Ok(())
}

/// What a frame's `location` says of the address its document is at. It is read only: a frame
/// goes elsewhere when its `src` changes.
fn location_of(url: &url::Url, context: &mut Context) -> JsResult<JsObject> {
    let location = native::object(context);
    let port = url.port().map(|port| port.to_string()).unwrap_or_default();
    let host = match url.host_str() {
        Some(host) if port.is_empty() => host.to_owned(),
        Some(host) => format!("{host}:{port}"),
        None => String::new(),
    };
    let search = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    let hash = url
        .fragment()
        .filter(|f| !f.is_empty())
        .map(|f| format!("#{f}"))
        .unwrap_or_default();
    let origin = shared(context).borrow().schemes.origin_of(url);
    for (key, value) in [
        ("href", url.as_str().to_owned()),
        ("origin", origin),
        ("protocol", format!("{}:", url.scheme())),
        ("host", host),
        ("hostname", url.host_str().unwrap_or("").to_owned()),
        ("port", port),
        ("pathname", url.path().to_owned()),
        ("search", search),
        ("hash", hash),
    ] {
        location.set(js_string!(key), js_text(&value), false, context)?;
    }
    let to_string = native::function(context, "toString", 0, |this, _, cx| {
        verve::native::get(this, "href", cx)
    });
    location.set(js_string!("toString"), to_string, false, context)?;
    Ok(location)
}
