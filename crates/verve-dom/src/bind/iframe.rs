//! `HTMLIFrameElement`'s browsing context: the document a connected `<iframe>` shows (its own
//! `NodeKind::Document`), what puts it there, its `load`, and its `contentDocument` and
//! `contentWindow` (the frame's `WindowProxy`, see `window_proxy`).

use boa_engine::{Context, JsResult, JsValue};

use super::events;
use super::node::{read_dom, with_dom, wrap_opt};
use super::{node_of, queue_microtask};
use crate::dom::NodeId;
use crate::state::shared;

/// Initializes any blank `<iframe>` elements inside newly connected subtrees and queues their
/// initial `about:blank` `load` events.
pub(crate) fn on_connected(context: &mut Context, roots: &[NodeId]) {
    let mut loaded = Vec::new();
    let should_queue = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let mut iframes = Vec::new();
        // A root may be inside another: each frame is read once.
        for &root in roots {
            for id in state.dom.shadow_including_tree(root) {
                if iframes.contains(&id) || loaded.contains(&id) {
                    continue;
                }
                if state.dom.is_blank_iframe(id) {
                    iframes.push(id);
                } else if state.dom.is_connected_iframe(id) {
                    loaded.push(id);
                }
            }
        }
        // Each is a frame of the page, made now.
        for &id in iframes.iter().chain(&loaded) {
            state.frame_number(id);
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
                (Some(srcdoc), _) => {
                    Some((srcdoc, None, encoding_rs::UTF_8, "about:srcdoc".to_owned()))
                }
                (None, Some(src)) if src.trim_ascii_start().starts_with("blob:") => {
                    let src = src.trim_ascii().to_owned();
                    let parent = state.dom.encoding_of(iframe);
                    verve::blob::object_url(&src, context).map(|(bytes, mime)| {
                        let mime_opt = (!mime.is_empty()).then_some(mime.as_str());
                        if crate::load::is_xml_mime(mime_opt) {
                            let (markup, encoding) = crate::charset::read_xml(&bytes, mime_opt);
                            let essence = mime_opt
                                .map(crate::load::mime_essence)
                                .unwrap_or_else(|| "application/xml".into());
                            (markup, Some(essence), encoding, src)
                        } else {
                            let (markup, encoding) =
                                crate::charset::read_document(&bytes, mime_opt, true, Some(parent));
                            (markup, None, encoding, src)
                        }
                    })
                }
                _ => None,
            }
        };
        let Some((markup, xml_type, encoding, url)) = markup else {
            crate::load::navigate_frame(context, iframe);
            continue;
        };
        crate::load::frames::clear_remote_if_needed(context, iframe);
        let address = url.clone();
        let url = url::Url::parse(&url).ok();
        let (doc, reads) = match xml_type {
            Some(content_type) => crate::load::begin_xml_frame(
                context,
                iframe,
                &markup,
                &content_type,
                encoding,
                url.clone(),
            ),
            None => crate::load::begin_frame(context, iframe, &markup, encoding, url.clone()),
        };
        if let Some(url) = url {
            crate::load::frame_shown(context, iframe, doc, url);
        }
        shared(context)
            .borrow_mut()
            .frame_navigated(iframe, doc, &address, 200);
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
        }) {
            if let Err(error) = events::fire_at(context, id, "Event", "load", &[], true) {
                verve::report(context, &error);
            }
            shared(context).borrow_mut().frame_loaded(id);
        }
    }
    Ok(JsValue::undefined())
}

/// `HTMLIFrameElement.prototype.contentDocument`: the frame's document, for code of its
/// origin.
pub(crate) fn content_document(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    if read_dom(context, |dom| dom.is_remote_iframe(id)) {
        return Ok(JsValue::null());
    }
    let doc = with_dom(context, |dom| dom.ensure_iframe_document(id));
    let doc = doc.filter(|doc| super::frames::may_reach(context, *doc));
    Ok(wrap_opt(context, doc))
}

/// `HTMLIFrameElement.prototype.contentWindow`: the frame's `WindowProxy`, the same object
/// whatever the frame shows; `null` for an `<iframe>` that shows nothing.
pub(crate) fn content_window(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    if !read_dom(context, |dom| dom.is_connected_iframe(id)) {
        return Ok(JsValue::null());
    }
    if !read_dom(context, |dom| dom.is_remote_iframe(id)) {
        let _ = with_dom(context, |dom| dom.ensure_iframe_document(id));
    }
    Ok(super::window_proxy::proxy(context, super::window_proxy::Browsing::Frame(id)).into())
}
