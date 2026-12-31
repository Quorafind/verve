//! A realm per frame (`docs/frames.md`): the window of a frame's document is the global object of
//! a world of its own, made when the document first needs one (a script to run, a handler to
//! compile, its `contentWindow` asked for), with the window's classes and its own `document`,
//! `location`, `parent`, `top`, `frameElement` and `name`. The page's realms (the window's and its
//! frames') share one object per node, made of the classes of the realm of the node's document;
//! an isolated world (Electron's preload) keeps objects of its own. A frame's world is discarded
//! when its document is no longer shown.

use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, js_text};
use verve::{MAIN_WORLD, WorldId};

use super::node::{read_dom, wrap_opt};
use super::window_proxy::Browsing;
use crate::dom::NodeId;
use crate::install_classes;
use crate::state::{State, shared};

/// The document of the running world's window: a frame's own, else the window's.
pub(crate) fn window_document(context: &Context) -> NodeId {
    let world = verve::current_world(context);
    let state = shared(context);
    let state = state.borrow();
    state
        .load
        .frames
        .document_of_world(world)
        .unwrap_or(state.dom.document)
}

/// What the running world's window resolves addresses against: its document's base URL.
pub(crate) fn window_base(context: &Context) -> url::Url {
    let doc = window_document(context);
    shared(context).borrow().document_base(doc)
}

/// The top-left origin of `doc`'s viewport in top-level CSS pixels (accumulated across enclosing
/// `<iframe>` boxes). `(0.0, 0.0)` for the top-level document.
pub(crate) fn frame_viewport_origin(state: &State, doc: NodeId) -> (f32, f32) {
    if doc == state.dom.document {
        return (0.0, 0.0);
    }
    let mut ox = 0.0f32;
    let mut oy = 0.0f32;
    let mut cur = doc;
    let mut depth = 0usize;
    while let Some(iframe) = state.dom.iframe_host(cur) {
        let rect = state.rects.get(&iframe).copied().or_else(|| {
            state.box_query_hook.as_ref().and_then(|hook| {
                match hook(crate::BoxQuery::Rect(iframe)) {
                    crate::BoxAnswer::Rect(r) => r,
                    _ => None,
                }
            })
        });
        if let Some(rect) = rect {
            ox += rect.x;
            oy += rect.y;
        }
        let parent_doc = state.dom.node_document(iframe);
        if parent_doc == cur || depth >= 32 {
            break;
        }
        cur = parent_doc;
        depth += 1;
    }
    (ox, oy)
}

/// The CSS pixel viewport `(width, height)` of the running world's window: top-level viewport for
/// the main document, or the hosting `<iframe>`'s box (falling back to HTML attributes / 300x150).
pub(crate) fn frame_viewport_size(context: &Context) -> (f32, f32) {
    let doc = window_document(context);
    let (iframe, fallback) = {
        let state = shared(context);
        let state = state.borrow();
        if doc == state.dom.document {
            return (state.env.width, state.env.height);
        }
        let iframe = state.dom.iframe_host(doc);
        let attr_num = |name: &str, default: f32| {
            iframe
                .and_then(|id| state.dom.get_attr(id, name))
                .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(default)
        };
        (
            iframe,
            (attr_num("width", 300.0), attr_num("height", 150.0)),
        )
    };
    if let Some(iframe) = iframe {
        let rect = super::element::painted_size(context, iframe);
        if rect.width > 0.0 || rect.height > 0.0 {
            return (rect.width, rect.height);
        }
    }
    fallback
}

/// WHATWG Secure Contexts: a document is a secure context only when both its own origin URL and
/// every ancestor browsing context's origin URL are potentially trustworthy.
pub(crate) fn is_secure_document(state: &State, mut doc: NodeId) -> bool {
    let mut depth = 0usize;
    loop {
        let origin_doc = state.origin_document(doc);
        if !state.schemes.is_secure(&state.document_url(origin_doc)) {
            return false;
        }
        let Some(iframe) = state.dom.iframe_host(doc) else {
            return true;
        };
        let parent_doc = state.dom.node_document(iframe);
        if parent_doc == doc || depth >= 32 {
            return true;
        }
        doc = parent_doc;
        depth += 1;
    }
}

/// Whether code of the running world may reach the document `doc`: whether it has the origin of
/// the running window's document.
pub(crate) fn may_reach(context: &Context, doc: NodeId) -> bool {
    let viewer = window_document(context);
    shared(context).borrow().same_origin_documents(viewer, doc)
}

/// Whether the running world is a frame's.
pub(crate) fn in_frame(context: &Context) -> bool {
    let world = verve::current_world(context);
    shared(context)
        .borrow()
        .load
        .frames
        .document_of_world(world)
        .is_some()
}

/// The world of the window that shows `doc`: the first for the window's document, a frame's own
/// (made now if it has none yet) for a frame's; `None` for a document no window shows.
pub(crate) fn world_for(context: &mut Context, doc: NodeId) -> JsResult<Option<WorldId>> {
    let (main, shown, existing) = {
        let state = shared(context);
        let state = state.borrow();
        (
            doc == state.dom.document,
            state.dom.iframe_host(doc).is_some(),
            state.load.frames.world_of(doc),
        )
    };
    if main {
        return Ok(Some(MAIN_WORLD));
    }
    if !shown {
        return Ok(None);
    }
    match existing {
        Some(world) => Ok(Some(world)),
        None => {
            let iframe = read_dom(context, |dom| dom.iframe_host(doc)).expect("a frame's document");
            let proxy = super::window_proxy::proxy(context, Browsing::Frame(iframe));
            make(context, doc, &proxy).map(Some)
        }
    }
}

/// The window of `doc`, a document the frame of the `WindowProxy` `proxy` showed when it was
/// discarded and whose window was never made: made now, for code of its origin that holds the
/// proxy still. It is discarded as soon as the tree next changes, but kept by the proxy.
pub(crate) fn window_of_discarded(
    context: &mut Context,
    doc: NodeId,
    proxy: &JsObject,
) -> JsResult<Option<JsObject>> {
    let world = make(context, doc, proxy)?;
    Ok(verve::world_global(context, world))
}

/// The window of `doc`: its world's global object.
pub(crate) fn window_of(context: &mut Context, doc: NodeId) -> JsResult<Option<JsObject>> {
    Ok(world_for(context, doc)?.and_then(|world| verve::world_global(context, world)))
}

/// The world a new object for the node `id` is made in, for code of the running world: the
/// world of the window of the node's document, for one of the page's realms; else, and for a
/// node of a document no window shows, the running one.
pub(crate) fn class_world(context: &mut Context, id: NodeId) -> WorldId {
    let world = verve::current_world(context);
    // An isolated world's objects are its own.
    if verve::object_world(context, world) != MAIN_WORLD {
        return world;
    }
    let doc = read_dom(context, |dom| dom.node_document(id));
    match world_for(context, doc) {
        Ok(Some(home)) => home,
        _ => world,
    }
}

/// Makes the world of the frame's document `doc`, whose global `this` is its frame's
/// `WindowProxy`, `proxy`.
fn make(context: &mut Context, doc: NodeId, proxy: &JsObject) -> JsResult<WorldId> {
    let world = verve::make_frame_world(context, proxy.clone())?;
    if let Some(window) = verve::world_global(context, world) {
        super::window_proxy::showed(proxy, window, doc);
    }
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.worlds = state.worlds.max(world + 1);
        state.load.frames.attach_world(doc, world);
    }
    let realm = verve::world_realm(context, world).expect("the world was just made");
    verve::in_realm(context, &realm, |context| {
        // A frame never has Node, whatever the window's realm has (Electron's
        // `nodeIntegrationInSubFrames` is off by default).
        let global = context.global_object();
        for name in verve::NODE_GLOBALS {
            global.delete_property_or_throw(boa_engine::JsString::from(name), context)?;
        }
        install_classes(context)?;
        install_frame_window(context, proxy, doc)
    })?;
    Ok(world)
}

/// What a frame's window says of where it is, over what the window's classes gave it: it is its
/// `WindowProxy` to its own code, as `window`, `self` and `frames`; it is `closed` once its frame
/// shows its document `doc` no more.
fn install_frame_window(context: &mut Context, proxy: &JsObject, doc: NodeId) -> JsResult<()> {
    let global = context.global_object();
    for key in ["window", "self", "frames"] {
        global.define_property_or_throw(
            js_string!(key),
            PropertyDescriptor::builder()
                .value(proxy.clone())
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    // What says where the window is asks its own document, not the running world: code still
    // running in a window that was discarded is not the page's.
    let accessors: [(&str, ShownFn); 5] = [
        ("parent", parent),
        ("top", top),
        ("frameElement", frame_element),
        ("name", name),
        ("closed", closed),
    ];
    for (key, getter) in accessors {
        let getter = native::closure(context, key, 0, getter, Shown(doc));
        global.define_property_or_throw(
            js_string!(key),
            PropertyDescriptor::builder()
                .get(getter)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    Ok(())
}

/// The document a frame's window is of, kept by its getters.
#[derive(Clone, boa_heap::Trace)]
struct Shown(#[boa_heap(ignore)] NodeId);

type ShownFn = fn(&JsValue, &[JsValue], &Shown, &mut Context) -> JsResult<JsValue>;

/// A frame's window's `closed`: whether its frame shows its document no more.
fn closed(_: &JsValue, _: &[JsValue], shown: &Shown, context: &mut Context) -> JsResult<JsValue> {
    Ok(read_dom(context, |dom| dom.iframe_host(shown.0).is_none()).into())
}

/// A frame's `parent`: the window of the document its `<iframe>` is in, as the frame sees it;
/// `null` once its frame shows it no more.
fn parent(_: &JsValue, _: &[JsValue], shown: &Shown, context: &mut Context) -> JsResult<JsValue> {
    let Some(iframe) = read_dom(context, |dom| dom.iframe_host(shown.0)) else {
        return Ok(JsValue::null());
    };
    let parent = read_dom(context, |dom| dom.node_document(iframe));
    Ok(super::window_proxy::seen_by(context, shown.0, parent))
}

/// A frame's `top`: the window's, as the frame sees it; `null` once its frame shows it no more.
fn top(_: &JsValue, _: &[JsValue], shown: &Shown, context: &mut Context) -> JsResult<JsValue> {
    let (shown_now, main) = read_dom(context, |dom| {
        (dom.iframe_host(shown.0).is_some(), dom.document)
    });
    if !shown_now {
        return Ok(JsValue::null());
    }
    Ok(super::window_proxy::seen_by(context, shown.0, main))
}

/// A frame's `frameElement`: its `<iframe>`, when the document that holds it has the frame's
/// origin; else `null`.
fn frame_element(
    _: &JsValue,
    _: &[JsValue],
    shown: &Shown,
    context: &mut Context,
) -> JsResult<JsValue> {
    let doc = shown.0;
    let iframe = {
        let state = shared(context);
        let state = state.borrow();
        state.dom.iframe_host(doc).filter(|iframe| {
            let parent = state.dom.node_document(*iframe);
            state.same_origin_documents(doc, parent)
        })
    };
    Ok(wrap_opt(context, iframe))
}

/// A frame's `name`: its `<iframe>`'s.
fn name(_: &JsValue, _: &[JsValue], shown: &Shown, context: &mut Context) -> JsResult<JsValue> {
    let name = read_dom(context, |dom| {
        dom.iframe_host(shown.0)
            .and_then(|iframe| dom.get_attr(iframe, "name"))
    });
    Ok(js_text(&name.unwrap_or_default()))
}

/// The `<iframe>`s whose frames are the children of the window of `doc`: those of its own tree
/// (not of a shadow tree), in tree order.
pub(crate) fn child_frames(state: &State, doc: NodeId) -> Vec<NodeId> {
    state
        .dom
        .descendants(doc)
        .into_iter()
        .filter(|id| {
            state.dom.get(*id).is_some_and(|node| {
                node.namespace == crate::dom::Namespace::Html && node.tag() == Some("iframe")
            })
        })
        .collect()
}

/// `window.length`: how many frames the window's document holds.
pub(crate) fn length(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let doc = window_document(context);
    let count = child_frames(&shared(context).borrow(), doc).len();
    Ok(JsValue::from(u32::try_from(count).unwrap_or(u32::MAX)))
}

/// Discards the worlds of the frames' documents no frame shows any more: their timers stop, and
/// their realms can be collected.
pub(crate) fn retire(context: &mut Context) {
    // The frames whose `<iframe>` left: their `WindowProxy` keeps the window each showed.
    let (discarded, removed_remote, bridge) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let discarded = state.dom.take_discarded_frames();
        let removed_remote = state.dom.take_removed_remote_frames();
        let bridge = state.frame_bridge.clone();
        (discarded, removed_remote, bridge)
    };
    let iframes: Vec<NodeId> = discarded.iter().map(|(iframe, _)| *iframe).collect();
    shared(context).borrow_mut().frames_discarded(&iframes);
    for (iframe, doc) in discarded {
        let world = shared(context).borrow().load.frames.world_of(doc);
        let window = world.and_then(|world| verve::world_global(context, world));
        super::window_proxy::discard(context, iframe, doc, window);
    }
    for iframe in removed_remote {
        super::window_proxy::discard_remote(context, iframe);
        if let Some(bridge) = &bridge {
            bridge.remove_frame(iframe);
        }
    }
    let gone = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let state = &mut *state;
        let dom = &state.dom;
        let gone = state
            .load
            .frames
            .retire_worlds(|doc| dom.iframe_host(doc).is_some());
        for world in &gone {
            state.classes.retain(|(w, _), _| w != world);
            state.wrappers.retain(|(w, _), _| w != world);
            state.links.retain(|(w, _), _| w != world);
        }
        gone
    };
    for world in gone {
        verve::discard_world(context, world);
    }
}
