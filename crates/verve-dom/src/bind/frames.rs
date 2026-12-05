//! A realm per frame (`docs/frames.md`): the window of a frame's document is the global object of
//! a world of its own, made when the document first needs one (a script to run, a handler to
//! compile, its `contentWindow` asked for), with the window's classes and its own `document`,
//! `location`, `parent`, `top`, `frameElement` and `name`. The page's realms (the window's and its
//! frames') share one object per node, made of the classes of the realm of the node's document;
//! an isolated world (Electron's preload) keeps objects of its own. A frame's world is discarded
//! when its document is no longer shown.

use boa_engine::native_function::NativeFunctionPointer;
use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, js_text};
use verve::{MAIN_WORLD, WorldId};

use super::node::{read_dom, wrap_opt};
use crate::dom::NodeId;
use crate::state::{State, shared};
use crate::{Options, install_classes};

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
        None => make(context, doc).map(Some),
    }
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

/// Makes the world of the frame's document `doc`.
fn make(context: &mut Context, doc: NodeId) -> JsResult<WorldId> {
    let world = verve::make_frame_world(context)?;
    let options = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.worlds = state.worlds.max(world + 1);
        state.load.frames.attach_world(doc, world);
        let (user_agent, language) = state.navigator.clone();
        Options {
            user_agent,
            language,
            ..Options::default()
        }
    };
    let realm = verve::world_realm(context, world).expect("the world was just made");
    verve::in_realm(context, &realm, |context| {
        // A frame never has Node, whatever the window's realm has (Electron's
        // `nodeIntegrationInSubFrames` is off by default).
        let global = context.global_object();
        for name in verve::NODE_GLOBALS {
            global.delete_property_or_throw(boa_engine::JsString::from(name), context)?;
        }
        install_classes(context, &options)?;
        install_frame_window(context)
    })?;
    Ok(world)
}

/// What a frame's window says of where it is, over what the window's classes gave it.
fn install_frame_window(context: &mut Context) -> JsResult<()> {
    let global = context.global_object();
    let accessors: [(&str, NativeFunctionPointer); 4] = [
        ("parent", parent),
        ("top", top),
        ("frameElement", frame_element),
        ("name", name),
    ];
    for (key, getter) in accessors {
        let getter = native::function(context, key, 0, getter);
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

/// The `<iframe>` showing the running world's document, if it is a frame's.
fn host_iframe(context: &Context) -> Option<NodeId> {
    let doc = window_document(context);
    read_dom(context, |dom| dom.iframe_host(doc))
}

/// A frame's `parent`: the window of the document its `<iframe>` is in.
fn parent(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(iframe) = host_iframe(context) else {
        return Ok(context.global_object().into());
    };
    let doc = read_dom(context, |dom| dom.node_document(iframe));
    Ok(window_of(context, doc)?.map_or(JsValue::null(), JsValue::from))
}

/// A frame's `top`: the window's.
fn top(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Ok(verve::world_global(context, MAIN_WORLD).map_or(JsValue::null(), JsValue::from))
}

/// A frame's `frameElement`: its `<iframe>`, when the document that holds it has the frame's
/// origin; else `null`.
fn frame_element(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let doc = window_document(context);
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
fn name(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let iframe = host_iframe(context);
    let name = iframe.and_then(|iframe| read_dom(context, |dom| dom.get_attr(iframe, "name")));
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
