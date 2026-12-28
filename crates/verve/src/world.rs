//! Worlds: more than one realm of the one context, each with its own built-ins and its own
//! copy of the runtime's web globals, over the one event loop, timer queue and job queue.
//!
//! An embedder that runs trusted script beside a page's — Electron's preload, in the isolated
//! world of a page — makes a world with [`Runtime::create_world`], enters it to run that script
//! and enters the first one again after. What a realm keeps for the web classes (the event
//! classes, `fetch`'s) is kept in the realm itself, so a native function finds the classes of
//! the world it was made in, whichever world calls it.

use std::cell::RefCell;

use boa_engine::context::snapshot::CompiledRealmSnapshot;
use boa_engine::object::JsData;
use boa_engine::realm::Realm;
use boa_engine::{Context, JsObject, JsResult};
use boa_heap::Trace;

use crate::{Runtime, globals};

/// A world: the first (the one every runtime starts with, a page's) is [`MAIN_WORLD`].
pub type WorldId = u32;

/// The world a runtime starts with.
pub const MAIN_WORLD: WorldId = 0;

/// The realms made, the first being the runtime's own; `None` where a world was discarded, so
/// that the others keep their ids.
struct Worlds(RefCell<Vec<Option<(Realm, JsObject)>>>);

/// What a realm keeps of the host's. The collector traces into it, so the handles inside are
/// the realm's own and not roots: a realm that kept them as roots would never be freed.
#[derive(Trace)]
pub(crate) struct Held<T: Trace + 'static>(pub T);

impl<T: Trace + 'static> JsData for Held<T> {}

/// The worlds made, each with its global object (`None` for one discarded); the first is the
/// running realm's when none was made.
fn list(context: &Context) -> Vec<Option<(Realm, JsObject)>> {
    match context.get_data::<Worlds>() {
        Some(worlds) => worlds.0.borrow().clone(),
        None => vec![Some((context.realm().clone(), context.global_object()))],
    }
}

/// The world the running code belongs to: that of the function being run, whatever world called
/// it. [`MAIN_WORLD`] for a realm that is none of the worlds made.
pub fn current_world(context: &Context) -> WorldId {
    let Some(worlds) = context.get_data::<Worlds>() else {
        return MAIN_WORLD;
    };
    let worlds = worlds.0.borrow();
    worlds
        .iter()
        .position(|world| {
            world
                .as_ref()
                .is_some_and(|(realm, _)| realm == context.realm())
        })
        .map_or(MAIN_WORLD, |at| at as WorldId)
}

/// The world of the code that called the native function now running
/// ([`Context::caller_realm`]): a frame's, when its script calls its parent window's
/// `postMessage`. [`current_world`] when it is called from its own world.
pub fn caller_world(context: &Context) -> WorldId {
    let Some(worlds) = context.get_data::<Worlds>() else {
        return MAIN_WORLD;
    };
    let caller = context.caller_realm();
    let worlds = worlds.0.borrow();
    worlds
        .iter()
        .position(|world| world.as_ref().is_some_and(|(realm, _)| realm == caller))
        .map_or_else(|| current_world(context), |at| at as WorldId)
}

/// Runs `f` with `realm` as the running one, and the one that was running again after.
pub fn in_realm<R>(context: &mut Context, realm: &Realm, f: impl FnOnce(&mut Context) -> R) -> R {
    let outer = context.enter_realm(realm.clone());
    let out = f(context);
    context.enter_realm(outer);
    out
}

/// Runs `f` with `world` the running one; with the running one still, if there is no such world.
pub fn in_world<R>(context: &mut Context, world: WorldId, f: impl FnOnce(&mut Context) -> R) -> R {
    match world_realm(context, world) {
        Some(realm) => in_realm(context, &realm, f),
        None => f(context),
    }
}

/// The realm of `world`, if there is one.
pub fn world_realm(context: &Context, world: WorldId) -> Option<Realm> {
    let Some(worlds) = context.get_data::<Worlds>() else {
        return (world == MAIN_WORLD).then(|| context.realm().clone());
    };
    let worlds = worlds.0.borrow();
    let (realm, _) = worlds.get(world as usize)?.as_ref()?;
    Some(realm.clone())
}

/// The global object of `world`, if there is one.
pub fn world_global(context: &Context, world: WorldId) -> Option<JsObject> {
    let Some(worlds) = context.get_data::<Worlds>() else {
        return (world == MAIN_WORLD).then(|| context.global_object());
    };
    let worlds = worlds.0.borrow();
    let (_, global) = worlds.get(world as usize)?.as_ref()?;
    Some(global.clone())
}

/// The world whose global object `object` is.
pub fn world_of_global(context: &Context, object: &JsObject) -> Option<WorldId> {
    let at = list(context).iter().position(|world| {
        world
            .as_ref()
            .is_some_and(|(_, global)| JsObject::equals(global, object))
    })?;
    Some(at as WorldId)
}

/// The worlds there are, but for those discarded.
pub fn live_worlds(context: &Context) -> Vec<WorldId> {
    let worlds = list(context);
    let live = worlds
        .iter()
        .enumerate()
        .filter(|(_, world)| world.is_some());
    live.map(|(at, _)| at as WorldId).collect()
}

/// What the running world kept as a `T`.
pub(crate) fn realm_data<T: Clone + Trace + 'static>(context: &Context) -> Option<T> {
    realm_data_of(context.realm())
}

/// What `realm` kept as a `T`.
pub(crate) fn realm_data_of<T: Clone + Trace + 'static>(realm: &Realm) -> Option<T> {
    let kept = realm.host_defined();
    kept.get::<Held<T>>().map(|held| held.0.clone())
}

/// Keeps `value` in the running world, as what [`realm_data`] answers.
pub(crate) fn set_realm_data<T: Trace + 'static>(context: &Context, value: T) {
    context.realm().host_defined_mut().insert(Held(value));
}

/// What every world kept as a `T`, the first world's first.
pub(crate) fn every_world<T: Clone + Trace + 'static>(context: &Context) -> Vec<T> {
    list(context)
        .iter()
        .flatten()
        .filter_map(|(realm, _)| realm_data_of::<T>(realm))
        .collect()
}

/// Makes a world, from code that has only the context: see [`Runtime::create_world`].
///
/// # Errors
///
/// A global that could not be installed.
pub fn make_world(context: &mut Context) -> JsResult<WorldId> {
    make_world_with(context, None)
}

/// [`make_world`], the realm's global `this` being `global_this` when it is given.
fn make_world_with(context: &mut Context, global_this: Option<JsObject>) -> JsResult<WorldId> {
    if context.get_data::<Worlds>().is_none() {
        let first = (context.realm().clone(), context.global_object());
        context.insert_data(Worlds(RefCell::new(vec![Some(first)])));
    }
    let realm = match CompiledRealmSnapshot::try_default_realm()? {
        Some(blueprint) => context.create_realm_from_snapshot(&blueprint, global_this)?,
        None => context.create_realm_with_this(global_this)?,
    };
    let previous = context.enter_realm(realm.clone());
    // Made one of the worlds before the globals are installed, so that what the install makes
    // from the world's built-ins (`events` for `process`) is this world's, not the page's.
    let world = {
        let worlds = context.get_data::<Worlds>().expect("the worlds are kept");
        let mut worlds = worlds.0.borrow_mut();
        worlds.push(Some((realm, context.global_object())));
        (worlds.len() - 1) as WorldId
    };
    let installed = globals::install(context);
    context.enter_realm(previous);
    if let Err(error) = installed {
        let worlds = context.get_data::<Worlds>().expect("the worlds are kept");
        worlds.0.borrow_mut().pop();
        crate::modules::forget_world(context, world);
        return Err(error);
    }
    Ok(world)
}

/// What marks a frame's world: its window is one of its own, and the page's node objects are
/// its as much as the first world's. Keeps the frame's `WindowProxy`, its global `this`.
#[derive(Clone, Trace)]
struct FrameRealm(boa_engine::heap::HeapObj);

/// Makes a world for a frame's document, as [`make_world`] does, but one of the page's own
/// realms rather than an isolated world beside it: its window keeps listeners of its own, and an
/// event of the page reaches its listeners as it is, not mirrored (see [`object_world`]). Its
/// global `this` is `window_proxy`, the host's `WindowProxy` for the frame: what `this` at the
/// top of a script, `globalThis` and a sloppy function's `this` are.
///
/// # Errors
///
/// What the world's globals could not be installed for.
pub fn make_frame_world(context: &mut Context, window_proxy: JsObject) -> JsResult<WorldId> {
    let world = make_world_with(context, Some(window_proxy.clone()))?;
    if let Some(realm) = world_realm(context, world) {
        realm
            .host_defined_mut()
            .insert(Held(FrameRealm(window_proxy.into())));
    }
    Ok(world)
}

/// The `WindowProxy` of the frame's world `world` (see [`make_frame_world`]): what code sees of
/// its window. `None` for any other world.
pub fn window_proxy_of(context: &Context, world: WorldId) -> Option<JsObject> {
    let realm = world_realm(context, world)?;
    realm_data_of::<FrameRealm>(&realm).map(|frame| frame.0.to_js_object())
}

/// Whether `world` is a frame's, made by [`make_frame_world`].
pub fn is_frame_world(context: &Context, world: WorldId) -> bool {
    world != MAIN_WORLD
        && world_realm(context, world)
            .is_some_and(|realm| realm_data_of::<FrameRealm>(&realm).is_some())
}

/// The world whose objects the code of `world` sees the page's nodes as: the first world's for
/// a frame's, its own for any other.
pub fn object_world(context: &Context, world: WorldId) -> WorldId {
    if is_frame_world(context, world) {
        MAIN_WORLD
    } else {
        world
    }
}

/// Discards `world`, which no code is to run in again (the realm of a frame whose document went):
/// its timers are cleared, its modules forgotten, and its realm is let go of, to be collected
/// once nothing holds its objects. Its id is not given to another. The first world is never
/// discarded.
pub fn discard_world(context: &mut Context, world: WorldId) {
    if world == MAIN_WORLD {
        return;
    }
    let gone = context.get_data::<Worlds>().and_then(|worlds| {
        let mut worlds = worlds.0.borrow_mut();
        worlds.get_mut(world as usize).and_then(Option::take)
    });
    if gone.is_none() {
        return;
    }
    crate::timers::clear_world(context, world);
    crate::modules::forget_world(context, world);
}

impl Runtime {
    /// Makes a world: a realm with its own built-ins (`Array.prototype` is its own) and the
    /// runtime's web globals, `console`, the timers, `fetch`, `URL` and the rest, made anew in
    /// it. The event loop, the timer queue and the job queue are the runtime's, shared by every
    /// world; so are the host's module sources (the text); a module itself is one of each world.
    ///
    /// # Errors
    ///
    /// A global that could not be installed.
    pub fn create_world(&mut self) -> JsResult<WorldId> {
        make_world(&mut self.context)
    }

    /// Makes `world` the one that runs from now on, answering the one that did, which
    /// `enter_world` takes back. Code a native function runs belongs to the function's own
    /// world, so this is for the host's own calls: evaluating, requiring, dispatching.
    ///
    /// # Panics
    ///
    /// `world` was not made by [`Runtime::create_world`].
    pub fn enter_world(&mut self, world: WorldId) -> WorldId {
        let realm = world_realm(&self.context, world).expect("a world that was made");
        let previous = current_world(&self.context);
        self.context.enter_realm(realm);
        previous
    }

    /// The global object of `world`.
    pub fn world_global(&self, world: WorldId) -> Option<JsObject> {
        world_global(&self.context, world)
    }
}
