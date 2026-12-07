//! The window as an event target: the global object's listeners are kept on a target of the
//! realm's own. Every isolated world's window is the first world's, and shares its listeners; a
//! frame's window (`crate::world::make_frame_world`) is one of its own.

use boa_engine::heap::HeapObj;
use boa_engine::{Context, JsObject, JsResult, JsValue};
use boa_heap::Trace;

use super::{Kind, TargetData, classes};
use crate::world::{
    MAIN_WORLD, current_world, is_frame_world, realm_data, realm_data_of, set_realm_data,
    world_of_global, world_realm,
};

/// The window's own listeners, once a host made the global object a target; see
/// [`install_window_target`].
#[derive(Clone, Trace)]
struct WindowTarget(HeapObj);

/// The running realm's window's target, if it has one.
pub(super) fn running(context: &Context) -> Option<JsObject> {
    realm_data::<WindowTarget>(context).map(|w| w.0.to_js_object())
}

/// The target of the window whose global object `object` is: the running realm's, or another's
/// (a frame's window, reached from its parent's code or by an event its document heard). A
/// host's `WindowProxy` stands for the window it shows now (see [`set_window_proxies`]).
pub(super) fn of(object: &JsObject, context: &Context) -> Option<JsObject> {
    if JsObject::equals(object, &context.global_object()) {
        return running(context);
    }
    let world = match world_of_global(context, object) {
        Some(world) => world,
        None => {
            let window = context.get_data::<WindowProxies>()?.0(object, context)?;
            world_of_global(context, &window)?
        }
    };
    let realm = world_realm(context, world)?;
    realm_data_of::<WindowTarget>(&realm).map(|w| w.0.to_js_object())
}

/// What code sees of `target`: a frame's window (its world's global object) is seen through its
/// `WindowProxy`, as `this`, `target` and `currentTarget` of what is heard there.
pub(super) fn exposed(target: &JsValue, context: &Context) -> JsValue {
    let Some(object) = target.as_object() else {
        return target.clone();
    };
    world_of_global(context, &object)
        .filter(|world| *world != MAIN_WORLD)
        .and_then(|world| crate::world::window_proxy_of(context, world))
        .map_or_else(|| target.clone(), JsValue::from)
}

/// How a host finds the window a `WindowProxy` of its own shows now.
struct WindowProxies(fn(&JsObject, &Context) -> Option<JsObject>);

/// Lets `window_of` say which window (global object) an object that stands for one shows now,
/// as a host's `WindowProxy` does: `addEventListener` and `dispatchEvent` called on it reach that
/// window's listeners. `None` for any other object.
pub fn set_window_proxies(
    context: &mut Context,
    window_of: fn(&JsObject, &Context) -> Option<JsObject>,
) {
    context.insert_data(WindowProxies(window_of));
}

/// Makes the global object an event target — the window: `addEventListener` called on it (or
/// bare) keeps its listeners on a target of the realm's own, which a dispatch whose path reaches
/// the global object calls, with `this` and `currentTarget` the global object. Answers that
/// target. The methods themselves are the host's to put where the window finds them (on its
/// prototype, as a browser's `Window.prototype` inherits them from `EventTarget`).
pub fn install_window_target(context: &mut Context) -> JsResult<JsObject> {
    if let Some(window) = running(context) {
        return Ok(window);
    }
    let prototype = classes(context)?.event_target.1;
    // Every world's window is the one window: its listeners are one list. A frame's is a window
    // of its own.
    let world = current_world(context);
    let main = world_realm(context, MAIN_WORLD)
        .and_then(|realm| realm_data_of::<WindowTarget>(&realm))
        .filter(|_| world != MAIN_WORLD && !is_frame_world(context, world));
    let shared = main
        .as_ref()
        .and_then(|main| main.0.downcast_ref::<TargetData>())
        .map(|main| main.sharing(Kind::Plain));
    let data = shared.unwrap_or_else(|| TargetData::new(Kind::Plain, context.heap_mut()));
    let target = JsObject::from_proto_and_data_in(prototype, data, context.heap_mut());
    set_realm_data(context, WindowTarget(HeapObj::from(target.clone())));
    Ok(target)
}
