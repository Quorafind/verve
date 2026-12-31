//! HTML's `WindowProxy`, and the `Location` of a window of another origin (`docs/frames.md`,
//! step 5).
//!
//! A frame's browsing context has one `WindowProxy`, kept as long as its `<iframe>` is: its
//! `contentWindow`, `frames[i]` and `window[i]`, a message's `source`, `document.defaultView`, and
//! inside the frame its own `window`, `self`, `frames`, `globalThis` and global `this`. It stands
//! for whatever window the frame shows now, so a reference taken before the frame navigated
//! reaches the document it shows after. Code of the origin of that window's document reaches it
//! whole: every operation is forwarded to the window (a Boa host exotic object, so no `Proxy`
//! invariant gets in the way). Code of another origin reaches only what HTML lets cross:
//! `window`, `self`, `frames`, `length`, `top`, `parent`, `opener`, `closed`, `close`, `focus`,
//! `blur`, `postMessage`, the frame's own frames by index and by name, and `location`, whose
//! `href` can be set and whose `replace` called. Anything else throws a `SecurityError` that names
//! both origins and says what reaches across.
//!
//! Once a frame is discarded (its `<iframe>` left the document), its `WindowProxy` stands for the
//! last window it showed, as HTML's `[[Window]]` does: code of that window's origin still reads
//! its `document`, its `status` and the rest, `closed` is `true` and `parent` is `null`. An
//! `<iframe>` put back is a browsing context of its own, with a `WindowProxy` of its own.
//!
//! The window's own browsing context has a `WindowProxy` too, handed to code of a frame of another
//! origin (its `parent`, its `top`, a message's `source`); code of the window's origin is handed
//! the window's global object itself.

use boa_engine::heap::{HeapObj, HeapRefCell, HeapWeakObj};
use boa_engine::object::{HostExotic, JsPrototype};
use boa_engine::property::{PropertyDescriptor, PropertyKey};
use boa_engine::{Context, JsData, JsError, JsObject, JsResult, JsString, JsSymbol, JsValue};
use boa_heap::Trace;
use verve::native::{arg, closure, text_of};
use verve::{MAIN_WORLD, WorldId};

use super::dom_error;
use super::node::read_dom;
use crate::dom::NodeId;
use crate::state::{State, shared};

/// What a `WindowProxy` stands for: the window's own browsing context, a local frame's, or a
/// cross-process remote ancestor/frame's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Browsing {
    Top,
    Frame(NodeId),
    Remote(crate::FrameToken),
}

impl Browsing {
    /// The `<iframe>` of a frame's.
    pub(crate) fn iframe(self) -> Option<NodeId> {
        match self {
            Self::Frame(iframe) => Some(iframe),
            Self::Top | Self::Remote(_) => None,
        }
    }
}

/// Which function of a cross-origin property: its getter, its setter, or the method itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Part {
    Get,
    Set,
    Value,
}

/// What a function made for a cross-origin property is kept by: the world of the code that asked,
/// the browsing context and the document it showed, the property and the part of it. HTML's
/// cross-origin property descriptor map, of every window at once.
pub(crate) type CrossKey = (WorldId, Browsing, NodeId, &'static str, Part);

/// A `WindowProxy`.
#[derive(Trace, JsData)]
struct ProxyData {
    #[boa_heap(ignore)]
    browsing: Browsing,
    /// The last window the frame showed: what the proxy stands for once the frame is discarded.
    last: HeapRefCell<Option<Last>>,
    /// Whether the frame was discarded.
    #[boa_heap(ignore)]
    discarded: std::cell::Cell<bool>,
}

/// A document a frame showed, and its window, if it was made.
#[derive(Clone, Trace)]
struct Last {
    window: Option<Held>,
    #[boa_heap(ignore)]
    doc: NodeId,
}

/// How a proxy keeps a window: weakly while its frame is there (the window of a document the
/// frame went away from is collected when no code holds it), strongly once the frame is
/// discarded (the proxy stands for that window for good).
#[derive(Clone, Trace)]
enum Held {
    Weak(HeapWeakObj),
    Strong(HeapObj),
}

impl Last {
    /// The window, while it is alive.
    fn window(&self) -> Option<JsObject> {
        match self.window.as_ref()? {
            Held::Weak(window) => window.upgrade(),
            Held::Strong(window) => Some(window.to_js_object()),
        }
    }
}

/// The `Location` of a browsing context, as code of another origin holds it: of the window its
/// `WindowProxy` stands for.
#[derive(Trace, JsData)]
struct LocationData(HeapObj);

/// The `WindowProxy` of `browsing`, made the first time it is asked for.
pub(crate) fn proxy(context: &mut Context, browsing: Browsing) -> JsObject {
    if let Some(made) = shared(context).borrow().window_proxies.get(&browsing) {
        return made.clone();
    }
    let data = ProxyData {
        browsing,
        last: HeapRefCell::new(None),
        discarded: std::cell::Cell::new(false),
    };
    let made = JsObject::from_proto_and_data_host_exotic_in::<WindowMethods, _, _>(
        None,
        data,
        context.heap_mut(),
    );
    (shared(context).borrow_mut().window_proxies).insert(browsing, made.clone());
    made
}

/// The frame of the `WindowProxy` `proxy` shows `window`, the window of the document `doc`, made
/// just now.
pub(crate) fn showed(proxy: &JsObject, window: JsObject, doc: NodeId) {
    // `downcast_mut` records the write for the generational collector.
    if let Some(data) = proxy.downcast_mut::<ProxyData>() {
        let held = if data.discarded.get() {
            Held::Strong(HeapObj::from(window))
        } else {
            Held::Weak(HeapWeakObj::from_js_object(&window))
        };
        *data.last.borrow_mut() = Some(Last {
            window: Some(held),
            doc,
        });
    }
}

/// The frame of `iframe`, which showed the document `doc` (whose window is `window`, if it was
/// made), is discarded: its `WindowProxy` stands for that window from now on, and the `<iframe>`
/// put back has a new one.
pub(crate) fn discard(context: &Context, iframe: NodeId, doc: NodeId, window: Option<JsObject>) {
    let browsing = Browsing::Frame(iframe);
    let proxy = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.location_proxies.remove(&browsing);
        state
            .cross_origin_functions
            .retain(|(_, of, ..), _| *of != browsing);
        state.window_proxies.remove(&browsing)
    };
    // `downcast_mut` records the write for the generational collector.
    let Some(data) = proxy
        .as_ref()
        .and_then(|proxy| proxy.downcast_mut::<ProxyData>())
    else {
        return;
    };
    data.discarded.set(true);
    let mut last = data.last.borrow_mut();
    // A window made for another document than the one shown last is not the frame's last.
    let window = window.or_else(|| {
        last.as_ref()
            .filter(|last| last.doc == doc)
            .and_then(Last::window)
    });
    *last = Some(Last {
        window: window.map(|window| Held::Strong(HeapObj::from(window))),
        doc,
    });
}

/// Discards the `WindowProxy` of a remote `<iframe>` that was removed from the DOM.
pub(crate) fn discard_remote(context: &Context, iframe: NodeId) {
    let browsing = Browsing::Frame(iframe);
    let proxy = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.location_proxies.remove(&browsing);
        state
            .cross_origin_functions
            .retain(|(_, of, ..), _| *of != browsing);
        state.window_proxies.remove(&browsing)
    };
    if let Some(data) = proxy
        .as_ref()
        .and_then(|proxy| proxy.downcast_mut::<ProxyData>())
    {
        data.discarded.set(true);
    }
}

/// The `Location` of the window `window` (a `WindowProxy`) stands for, as code of another origin
/// holds it, made the first time.
fn location(context: &mut Context, window: &JsObject) -> JsObject {
    let browsing = browsing_of(window);
    if let Some(made) = shared(context).borrow().location_proxies.get(&browsing) {
        return made.clone();
    }
    let made = JsObject::from_proto_and_data_host_exotic_in::<LocationMethods, _, _>(
        None,
        LocationData(HeapObj::from(window.clone())),
        context.heap_mut(),
    );
    (shared(context).borrow_mut().location_proxies).insert(browsing, made.clone());
    made
}

/// The window of the document `doc` as the code of the window of the document `viewer` sees it:
/// the window's own global object for code of its origin, else its `WindowProxy`; a frame's
/// `WindowProxy` always. `null` for a document no window shows.
pub(crate) fn seen_by(context: &mut Context, viewer: NodeId, doc: NodeId) -> JsValue {
    let (main, host, reach) = {
        let state = shared(context);
        let state = state.borrow();
        (
            doc == state.dom.document,
            state.dom.iframe_host(doc),
            state.same_origin_documents(viewer, doc),
        )
    };
    if main {
        if reach && let Some(window) = verve::world_global(context, MAIN_WORLD) {
            return window.into();
        }
        return proxy(context, Browsing::Top).into();
    }
    match host {
        Some(iframe) => proxy(context, Browsing::Frame(iframe)).into(),
        None => JsValue::null(),
    }
}

/// The window a `WindowProxy` stands for now, for `addEventListener` and `dispatchEvent` called
/// on it (`verve::dom_events::set_window_proxies`): `None` for any other object, and for a
/// frame whose window was never made.
pub(crate) fn window_of_proxy(object: &JsObject, context: &Context) -> Option<JsObject> {
    let data = object.downcast_ref::<ProxyData>()?;
    let Some(doc) = showing(context, object) else {
        // A frame discarded, or between two documents: its last window.
        return data.last.borrow().as_ref().and_then(Last::window);
    };
    let world = match data.browsing {
        Browsing::Top => MAIN_WORLD,
        Browsing::Frame(_) => shared(context).borrow().load.frames.world_of(doc)?,
        Browsing::Remote(_) => return None,
    };
    verve::world_global(context, world)
}

/// The last document `object` (a `WindowProxy`) stood for, and its window.
fn last_of(object: &JsObject) -> Option<Last> {
    object
        .downcast_ref::<ProxyData>()
        .and_then(|data| data.last.borrow().clone())
}

/// The document of the window `object` (a `WindowProxy`) stands for: the one its frame shows, or
/// the last one it showed.
pub(crate) fn document_of(context: &Context, object: &JsObject) -> Option<NodeId> {
    showing(context, object).or_else(|| last_of(object).map(|last| last.doc))
}

/// The document the browsing context of `object` (a `WindowProxy`) shows now; `None` once its
/// frame is discarded, and while it is between two documents.
fn showing_in(state: &State, object: &JsObject) -> Option<NodeId> {
    let data = object.downcast_ref::<ProxyData>()?;
    if data.discarded.get() {
        return None;
    }
    match data.browsing {
        Browsing::Top => Some(state.dom.document),
        Browsing::Frame(iframe) => state.dom.iframe_document(iframe),
        Browsing::Remote(_) => None,
    }
}

fn showing(context: &Context, object: &JsObject) -> Option<NodeId> {
    showing_in(&shared(context).borrow(), object)
}

/// Whether the frame of `object` (a `WindowProxy`) was discarded.
fn is_discarded(object: &JsObject) -> bool {
    object
        .downcast_ref::<ProxyData>()
        .is_some_and(|data| data.discarded.get())
}

/// The document of the window whose code runs now (HTML's current settings object).
fn viewer(context: &Context) -> NodeId {
    super::frames::window_document(context)
}

/// The window `object` (a `WindowProxy`) stands for, for code of the running world that may
/// reach it: the window's own code, and code of its document's origin. `None` for code of another
/// origin.
fn reached(context: &mut Context, object: &JsObject) -> JsResult<Option<JsObject>> {
    let browsing = browsing_of(object);
    if matches!(browsing, Browsing::Remote(_)) {
        return Ok(None);
    }
    let running = verve::current_world(context);
    let (doc, world, reach) = {
        let state = shared(context);
        let state = state.borrow();
        if browsing
            .iframe()
            .is_some_and(|iframe| state.dom.is_remote_iframe(iframe))
        {
            return Ok(None);
        }
        let Some(doc) = showing_in(&state, object) else {
            // A frame discarded or between two documents: its last window, for code of that
            // window's origin.
            let last = last_of(object).filter(|last| {
                let viewer = (state.load.frames)
                    .document_of_world(running)
                    .unwrap_or(state.dom.document);
                state.same_origin_documents(viewer, last.doc)
            });
            drop(state);
            let Some(last) = last else {
                return Ok(None);
            };
            return match last.window() {
                Some(window) => Ok(Some(window)),
                // The window of a document the frame showed when it was discarded, never made.
                None if is_discarded(object) => {
                    super::frames::window_of_discarded(context, last.doc, object)
                }
                None => Ok(None),
            };
        };
        let world = match browsing {
            Browsing::Top => Some(MAIN_WORLD),
            Browsing::Frame(_) => state.load.frames.world_of(doc),
            Browsing::Remote(_) => None,
        };
        // The window's own code reaches it at once.
        let reach = world == Some(running) || {
            let viewer = (state.load.frames)
                .document_of_world(running)
                .unwrap_or(state.dom.document);
            state.same_origin_documents(viewer, doc)
        };
        (doc, world, reach)
    };
    if !reach {
        return Ok(None);
    }
    match world {
        Some(world) => Ok(verve::world_global(context, world)),
        // A frame's window is made the first time it is reached.
        None => super::frames::window_of(context, doc),
    }
}

/// The `SecurityError` of code of the running window's origin doing `what` to the window showing
/// `doc`, of another: it names both origins and says what reaches across.
fn blocked(context: &mut Context, doc: Option<NodeId>, what: &str) -> JsError {
    let (mine, theirs) = {
        let state = shared(context);
        let state = state.borrow();
        let theirs = doc.map_or_else(|| "null".to_owned(), |doc| state.document_origin(doc));
        (state.document_origin(viewer(context)), theirs)
    };
    let message = format!(
        "Blocked a frame with origin \"{mine}\" from accessing a cross-origin frame with origin \
         \"{theirs}\": {what} is not allowed across origins. A window of another origin offers \
         only postMessage(), location (to send it elsewhere), closed, frames, length, parent, top, \
         opener, focus(), blur() and close(): post it a message, and listen for its answer."
    );
    dom_error(context, &message, "SecurityError")
}

/// `key` as a message writes it.
fn key_text(key: &PropertyKey) -> String {
    match key {
        PropertyKey::String(name) => format!("'{}'", name.to_std_string_escaped()),
        PropertyKey::Index(index) => index.get().to_string(),
        PropertyKey::Symbol(symbol) => symbol.descriptive_string().to_std_string_escaped(),
    }
}

/// `key` as a name, when it is a string.
fn name_of(key: &PropertyKey) -> Option<String> {
    match key {
        PropertyKey::String(name) => Some(name.to_std_string_escaped()),
        _ => None,
    }
}

/// Whether `key` is one of HTML's `CrossOriginPropertyFallback` keys: `then`, `@@toStringTag`,
/// `@@hasInstance` and `@@isConcatSpreadable`, which read as `undefined` across origins.
fn is_fallback(key: &PropertyKey) -> bool {
    match key {
        PropertyKey::String(name) => name.to_std_string_escaped() == "then",
        PropertyKey::Symbol(symbol) => [
            JsSymbol::to_string_tag(),
            JsSymbol::has_instance(),
            JsSymbol::is_concat_spreadable(),
        ]
        .contains(symbol),
        PropertyKey::Index(_) => false,
    }
}

fn fallback_keys() -> [PropertyKey; 4] {
    [
        JsString::from("then").into(),
        JsSymbol::to_string_tag().into(),
        JsSymbol::has_instance().into(),
        JsSymbol::is_concat_spreadable().into(),
    ]
}

fn fallback_desc() -> PropertyDescriptor {
    PropertyDescriptor::builder()
        .value(JsValue::undefined())
        .writable(false)
        .enumerable(false)
        .configurable(true)
        .build()
}

/// How a property reaches across origins: read only, read and set, set only, or a method of so
/// many arguments.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cross {
    Get,
    GetSet,
    Set,
    Method(usize),
}

/// HTML's `CrossOriginProperties` of a `Window`, in its order.
const WINDOW_CROSS: &[(&str, Cross)] = &[
    ("window", Cross::Get),
    ("self", Cross::Get),
    ("location", Cross::GetSet),
    ("close", Cross::Method(0)),
    ("closed", Cross::Get),
    ("focus", Cross::Method(0)),
    ("blur", Cross::Method(0)),
    ("frames", Cross::Get),
    ("length", Cross::Get),
    ("top", Cross::Get),
    ("opener", Cross::Get),
    ("parent", Cross::Get),
    ("postMessage", Cross::Method(1)),
];

/// HTML's `CrossOriginProperties` of a `Location`.
const LOCATION_CROSS: &[(&str, Cross)] = &[("href", Cross::Set), ("replace", Cross::Method(1))];

/// What a function made for a cross-origin property keeps: the object it is a property of, what
/// that stands for, and which function of which property it is.
#[derive(Clone, Trace)]
struct Holder {
    object: HeapObj,
    #[boa_heap(ignore)]
    browsing: Browsing,
    #[boa_heap(ignore)]
    name: &'static str,
    #[boa_heap(ignore)]
    part: Part,
}

type Steps = fn(&JsValue, &[JsValue], &Holder, &mut Context) -> JsResult<JsValue>;

/// The function `part` of the cross-origin property `name` of `object`, for code of the running
/// world: the same one each time that code asks while the same document is shown, as HTML's
/// cross-origin property descriptor map keeps them. Made in the running realm.
fn cross_function(
    context: &mut Context,
    object: &JsObject,
    (browsing, doc): (Browsing, NodeId),
    (name, part, length): (&'static str, Part, usize),
    steps: Steps,
) -> JsObject {
    let key = (verve::current_world(context), browsing, doc, name, part);
    if let Some(made) = shared(context).borrow().cross_origin_functions.get(&key) {
        return made.clone();
    }
    let label = match part {
        Part::Get => format!("get {name}"),
        Part::Set => format!("set {name}"),
        Part::Value => name.to_owned(),
    };
    let holder = Holder {
        object: HeapObj::from(object.clone()),
        browsing,
        name,
        part,
    };
    let made = closure(context, &label, length, steps, holder);
    (shared(context).borrow_mut().cross_origin_functions).insert(key, made.clone());
    made
}

/// HTML's `CrossOriginGetOwnPropertyHelper` for `key` among `properties`: the descriptor of a
/// property that reaches across, made of functions of the running realm.
fn cross_desc(
    context: &mut Context,
    object: &JsObject,
    at: (Browsing, NodeId),
    properties: &[(&'static str, Cross)],
    key: &PropertyKey,
    steps: Steps,
) -> Option<PropertyDescriptor> {
    let name = name_of(key)?;
    let &(name, cross) = properties.iter().find(|(known, _)| *known == name)?;
    let mut make = |part, length| cross_function(context, object, at, (name, part, length), steps);
    let desc = match cross {
        Cross::Method(length) => PropertyDescriptor::builder()
            .value(make(Part::Value, length))
            .writable(false),
        Cross::Get => PropertyDescriptor::builder()
            .get(make(Part::Get, 0))
            .set(JsValue::undefined()),
        Cross::GetSet => {
            let get = make(Part::Get, 0);
            PropertyDescriptor::builder()
                .get(get)
                .set(make(Part::Set, 1))
        }
        Cross::Set => PropertyDescriptor::builder()
            .get(JsValue::undefined())
            .set(make(Part::Set, 1)),
    };
    Some(desc.enumerable(false).configurable(true).build())
}

/// HTML's `CrossOriginGet`: the value of `key` through its cross-origin descriptor.
fn cross_get(
    desc: Option<PropertyDescriptor>,
    key: &PropertyKey,
    receiver: JsValue,
    doc: Option<NodeId>,
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(desc) = desc else {
        return Ok(JsValue::undefined());
    };
    if desc.is_data_descriptor() {
        return Ok(desc.expect_value().clone());
    }
    match desc.get().and_then(JsValue::as_object) {
        Some(getter) => getter.call(&receiver, &[], context),
        None => Err(blocked(context, doc, &format!("reading {}", key_text(key)))),
    }
}

/// HTML's `CrossOriginSet`: `key` set through its cross-origin setter.
fn cross_set(
    desc: Option<PropertyDescriptor>,
    key: &PropertyKey,
    value: JsValue,
    receiver: JsValue,
    doc: Option<NodeId>,
    context: &mut Context,
) -> JsResult<bool> {
    let setter = desc
        .filter(PropertyDescriptor::is_accessor_descriptor)
        .and_then(|desc| desc.set().and_then(JsValue::as_object));
    if let Some(setter) = setter {
        setter.call(&receiver, &[value], context)?;
        return Ok(true);
    }
    Err(blocked(context, doc, &format!("setting {}", key_text(key))))
}

/// `SetImmutablePrototype`: whether `prototype` is the one `now` has.
fn same_prototype(now: JsPrototype, prototype: &JsPrototype) -> bool {
    match (now, prototype) {
        (Some(a), Some(b)) => JsObject::equals(&a, b),
        (None, None) => true,
        _ => false,
    }
}

/// The frames of the document `doc`, in order: what its window's indices are.
fn child_frames(context: &Context, doc: NodeId) -> Vec<NodeId> {
    super::frames::child_frames(&shared(context).borrow(), doc)
}

/// The first of the frames of `doc` whose `<iframe>` names it `name`.
fn frame_named(context: &Context, doc: NodeId, name: &str) -> Option<NodeId> {
    let state = shared(context);
    let state = state.borrow();
    super::frames::child_frames(&state, doc)
        .into_iter()
        .find(|iframe| state.dom.get_attr(*iframe, "name").as_deref() == Some(name))
}

fn frame_desc(context: &mut Context, iframe: NodeId, enumerable: bool) -> PropertyDescriptor {
    PropertyDescriptor::builder()
        .value(proxy(context, Browsing::Frame(iframe)))
        .writable(false)
        .enumerable(enumerable)
        .configurable(true)
        .build()
}

// ─── The window ─────────────────────────────────────────────────────────────────────────────

struct WindowMethods;

fn browsing_of(object: &JsObject) -> Browsing {
    object
        .downcast_ref::<ProxyData>()
        .map_or(Browsing::Top, |data| data.browsing)
}

impl HostExotic for WindowMethods {
    fn forward_to(object: &JsObject, context: &mut Context) -> JsResult<Option<JsObject>> {
        reached(context, object)
    }

    fn get_prototype_of(_: &JsObject, _: &mut Context) -> JsResult<JsPrototype> {
        Ok(None)
    }

    fn set_prototype_of(
        object: &JsObject,
        prototype: JsPrototype,
        context: &mut Context,
    ) -> JsResult<bool> {
        let now = reached(context, object)?.and_then(|window| window.prototype());
        Ok(same_prototype(now, &prototype))
    }

    fn is_extensible(_: &JsObject, _: &mut Context) -> JsResult<bool> {
        Ok(true)
    }

    fn prevent_extensions(_: &JsObject, _: &mut Context) -> JsResult<bool> {
        Ok(false)
    }

    fn get_own_property(
        object: &JsObject,
        key: &PropertyKey,
        context: &mut Context,
    ) -> JsResult<Option<PropertyDescriptor>> {
        let browsing = browsing_of(object);
        let doc = showing(context, object);
        if let PropertyKey::Index(index) = key {
            let frames = doc
                .map(|doc| child_frames(context, doc))
                .unwrap_or_default();
            if let Some(&iframe) = frames.get(index.get() as usize) {
                return Ok(Some(frame_desc(context, iframe, true)));
            }
        }
        // A frame that is gone keeps what reaches across, as its last window would.
        let at = (browsing, doc.unwrap_or_default());
        if let Some(desc) = cross_desc(context, object, at, WINDOW_CROSS, key, window_steps) {
            return Ok(Some(desc));
        }
        if let (Some(doc), Some(name)) = (doc, name_of(key))
            && let Some(iframe) = frame_named(context, doc, &name)
        {
            return Ok(Some(frame_desc(context, iframe, false)));
        }
        if is_fallback(key) {
            return Ok(Some(fallback_desc()));
        }
        let doc = document_of(context, object);
        Err(blocked(context, doc, &format!("reading {}", key_text(key))))
    }

    fn define_own_property(
        object: &JsObject,
        key: &PropertyKey,
        _: PropertyDescriptor,
        context: &mut Context,
    ) -> JsResult<bool> {
        if matches!(key, PropertyKey::Index(_)) {
            return Ok(false);
        }
        let doc = document_of(context, object);
        Err(blocked(
            context,
            doc,
            &format!("defining {}", key_text(key)),
        ))
    }

    fn has_property(object: &JsObject, key: &PropertyKey, context: &mut Context) -> JsResult<bool> {
        Ok(Self::get_own_property(object, key, context)?.is_some())
    }

    fn get(
        object: &JsObject,
        key: &PropertyKey,
        receiver: JsValue,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let doc = document_of(context, object);
        let desc = Self::get_own_property(object, key, context)?;
        cross_get(desc, key, receiver, doc, context)
    }

    fn set(
        object: &JsObject,
        key: PropertyKey,
        value: JsValue,
        receiver: JsValue,
        context: &mut Context,
    ) -> JsResult<bool> {
        let doc = document_of(context, object);
        let desc = Self::get_own_property(object, &key, context)?;
        cross_set(desc, &key, value, receiver, doc, context)
    }

    fn delete(object: &JsObject, key: &PropertyKey, context: &mut Context) -> JsResult<bool> {
        let doc = showing(context, object);
        if let PropertyKey::Index(index) = key {
            // An index is deleted only when there is no frame there.
            let frames = doc
                .map(|doc| child_frames(context, doc))
                .unwrap_or_default();
            return Ok(frames.get(index.get() as usize).is_none());
        }
        let doc = document_of(context, object);
        Err(blocked(
            context,
            doc,
            &format!("deleting {}", key_text(key)),
        ))
    }

    fn own_property_keys(object: &JsObject, context: &mut Context) -> JsResult<Vec<PropertyKey>> {
        let doc = showing(context, object);
        let frames = doc.map_or(0, |doc| child_frames(context, doc).len());
        let mut keys: Vec<PropertyKey> = (0..frames)
            .map(|index| PropertyKey::from(u32::try_from(index).unwrap_or(u32::MAX)))
            .collect();
        keys.extend(
            WINDOW_CROSS
                .iter()
                .map(|(name, _)| PropertyKey::from(JsString::from(*name))),
        );
        keys.extend(fallback_keys());
        Ok(keys)
    }
}

/// What the cross-origin functions of a window do.
fn window_steps(
    _: &JsValue,
    args: &[JsValue],
    holder: &Holder,
    context: &mut Context,
) -> JsResult<JsValue> {
    let browsing = holder.browsing;
    let doc = showing(context, &holder.object.to_js_object());
    match (holder.name, holder.part) {
        ("location", Part::Get) => Ok(location(context, &holder.object.to_js_object()).into()),
        ("location", Part::Set) => {
            let href = text_of(&arg(args, 0), context)?;
            go(context, &holder.object.to_js_object(), &href)?;
            Ok(JsValue::undefined())
        }
        ("window" | "self" | "frames", _) => Ok(holder.object.to_js_object().into()),
        ("closed", _) => {
            let closed = match browsing {
                Browsing::Remote(token) => shared(context)
                    .borrow()
                    .closed_remote_frames
                    .contains(&token),
                Browsing::Top | Browsing::Frame(_) => is_discarded(&holder.object.to_js_object()),
            };
            Ok(closed.into())
        }
        ("length", _) => {
            let count = doc.map_or(0, |doc| child_frames(context, doc).len());
            Ok(JsValue::from(u32::try_from(count).unwrap_or(u32::MAX)))
        }
        ("opener", _) => Ok(JsValue::null()),
        ("top", _) => {
            let remote_top = shared(context)
                .borrow()
                .remote_frame
                .as_ref()
                .map(|ctx| ctx.top_frame);
            if let Some(top_token) = remote_top {
                return Ok(proxy(context, Browsing::Remote(top_token)).into());
            }
            let live_remote_child = browsing
                .iframe()
                .is_some_and(|i| read_dom(context, |dom| dom.is_remote_iframe(i)));
            if doc.is_none() && !live_remote_child && !matches!(browsing, Browsing::Remote(_)) {
                return Ok(JsValue::null());
            }
            let main = read_dom(context, |dom| dom.document);
            Ok(seen_by(context, viewer(context), main))
        }
        ("parent", _) => match browsing {
            Browsing::Top => Ok(holder.object.to_js_object().into()),
            Browsing::Remote(token) => {
                let top_token = shared(context)
                    .borrow()
                    .remote_frame
                    .as_ref()
                    .map_or(token, |ctx| ctx.top_frame);
                Ok(proxy(context, Browsing::Remote(top_token)).into())
            }
            Browsing::Frame(iframe) => {
                let live_remote = read_dom(context, |dom| dom.is_remote_iframe(iframe));
                if doc.is_none() && !live_remote {
                    return Ok(JsValue::null());
                }
                let parent = read_dom(context, |dom| dom.node_document(iframe));
                Ok(seen_by(context, viewer(context), parent))
            }
        },
        ("postMessage", _) => {
            if let Browsing::Remote(token) = browsing {
                super::remote_window::post_remote_frame_message(
                    context,
                    crate::RemoteFrameTarget::Frame(token),
                    args,
                )?;
                return Ok(JsValue::undefined());
            }
            if let Browsing::Frame(iframe) = browsing
                && read_dom(context, |dom| dom.is_remote_iframe(iframe))
            {
                super::remote_window::post_remote_frame_message(
                    context,
                    crate::RemoteFrameTarget::Child(iframe),
                    args,
                )?;
                return Ok(JsValue::undefined());
            }
            let target = match (browsing, doc) {
                (Browsing::Top, _) => Some(MAIN_WORLD),
                (Browsing::Frame(_), Some(doc)) => {
                    shared(context).borrow().load.frames.world_of(doc)
                }
                (Browsing::Frame(_), None) | (Browsing::Remote(_), _) => None,
            };
            super::messages::post_across(context, target, args)?;
            Ok(JsValue::undefined())
        }
        // `close`, `focus`, `blur`: a frame is not a window a script opened, and a page is not
        // focused by a frame of another origin.
        _ => Ok(JsValue::undefined()),
    }
}

/// Sends the browsing context of `window` (a `WindowProxy`) to `href`, as code of another origin
/// may: a frame goes there, unless it was discarded. The window does not: a frame of another
/// origin may not send the page away (Chromium lets it with a user's gesture; Verve, with none).
fn go(context: &mut Context, window: &JsObject, href: &str) -> JsResult<()> {
    let browsing = browsing_of(window);
    let base = viewer(context);
    let url = shared(context).borrow().parse_url_for(base, href).ok();
    let Some(url) = url else {
        return Err(dom_error(
            context,
            &format!(
                "Failed to set the 'href' property on 'Location': '{href}' is not a valid URL."
            ),
            "SyntaxError",
        ));
    };
    match browsing {
        Browsing::Frame(iframe) => {
            if !is_discarded(window) {
                crate::load::frame_go(context, iframe, url);
            }
        }
        Browsing::Remote(token) => {
            let is_top = shared(context)
                .borrow()
                .remote_frame
                .as_ref()
                .is_some_and(|ctx| ctx.top_frame == token);
            if is_top {
                let activated = shared(context).borrow().has_activation();
                super::window::navigate_remote_top(context, &url, activated);
            } else {
                let mine = shared(context).borrow().document_origin(base);
                let message = format!(
                    "Unsafe attempt to navigate a cross-origin ancestor frame from origin '{mine}' to '{url}'."
                );
                verve::console_line(context, verve::Level::Error, message);
            }
        }
        Browsing::Top => {
            let (theirs, mine) = {
                let state = shared(context);
                let state = state.borrow();
                let theirs = state.document_origin(state.dom.document);
                (theirs, state.document_origin(base))
            };
            let message = format!(
                "Unsafe attempt to navigate the window of origin '{theirs}' from a frame of origin \
                 '{mine}' to '{url}': a frame of another origin may not send the page elsewhere. \
                 Post the window a message and let it go itself."
            );
            verve::console_line(context, verve::Level::Error, message);
        }
    }
    Ok(())
}

// ─── The location ───────────────────────────────────────────────────────────────────────────

struct LocationMethods;

/// The `WindowProxy` whose window's `Location` `object` is.
fn window_proxy_of(object: &JsObject) -> Option<JsObject> {
    object
        .downcast_ref::<LocationData>()
        .map(|data| data.0.to_js_object())
}

fn location_browsing(object: &JsObject) -> Browsing {
    window_proxy_of(object).map_or(Browsing::Top, |window| browsing_of(&window))
}

/// The document of the window whose `Location` `object` is.
fn location_document(context: &Context, object: &JsObject) -> Option<NodeId> {
    window_proxy_of(object).and_then(|window| document_of(context, &window))
}

/// The `location` of the window whose `Location` `object` is, for code that may reach it.
fn reached_location(context: &mut Context, object: &JsObject) -> JsResult<Option<JsObject>> {
    let Some(proxy) = window_proxy_of(object) else {
        return Ok(None);
    };
    let Some(window) = reached(context, &proxy)? else {
        return Ok(None);
    };
    Ok(window.get(JsString::from("location"), context)?.as_object())
}

impl HostExotic for LocationMethods {
    fn forward_to(object: &JsObject, context: &mut Context) -> JsResult<Option<JsObject>> {
        reached_location(context, object)
    }

    fn get_prototype_of(_: &JsObject, _: &mut Context) -> JsResult<JsPrototype> {
        Ok(None)
    }

    fn set_prototype_of(
        object: &JsObject,
        prototype: JsPrototype,
        context: &mut Context,
    ) -> JsResult<bool> {
        let now = reached_location(context, object)?.and_then(|location| location.prototype());
        Ok(same_prototype(now, &prototype))
    }

    fn is_extensible(_: &JsObject, _: &mut Context) -> JsResult<bool> {
        Ok(true)
    }

    fn prevent_extensions(_: &JsObject, _: &mut Context) -> JsResult<bool> {
        Ok(false)
    }

    fn get_own_property(
        object: &JsObject,
        key: &PropertyKey,
        context: &mut Context,
    ) -> JsResult<Option<PropertyDescriptor>> {
        let browsing = location_browsing(object);
        let doc = location_document(context, object);
        let at = (browsing, doc.unwrap_or_default());
        if let Some(desc) = cross_desc(context, object, at, LOCATION_CROSS, key, location_steps) {
            return Ok(Some(desc));
        }
        if is_fallback(key) {
            return Ok(Some(fallback_desc()));
        }
        Err(blocked(
            context,
            doc,
            &format!("reading {} of its location", key_text(key)),
        ))
    }

    fn define_own_property(
        object: &JsObject,
        key: &PropertyKey,
        _: PropertyDescriptor,
        context: &mut Context,
    ) -> JsResult<bool> {
        let doc = location_document(context, object);
        Err(blocked(
            context,
            doc,
            &format!("defining {} on its location", key_text(key)),
        ))
    }

    fn has_property(object: &JsObject, key: &PropertyKey, context: &mut Context) -> JsResult<bool> {
        Ok(Self::get_own_property(object, key, context)?.is_some())
    }

    fn get(
        object: &JsObject,
        key: &PropertyKey,
        receiver: JsValue,
        context: &mut Context,
    ) -> JsResult<JsValue> {
        let doc = location_document(context, object);
        let desc = Self::get_own_property(object, key, context)?;
        cross_get(desc, key, receiver, doc, context)
    }

    fn set(
        object: &JsObject,
        key: PropertyKey,
        value: JsValue,
        receiver: JsValue,
        context: &mut Context,
    ) -> JsResult<bool> {
        let doc = location_document(context, object);
        let desc = Self::get_own_property(object, &key, context)?;
        cross_set(desc, &key, value, receiver, doc, context)
    }

    fn delete(object: &JsObject, key: &PropertyKey, context: &mut Context) -> JsResult<bool> {
        let doc = location_document(context, object);
        Err(blocked(
            context,
            doc,
            &format!("deleting {} of its location", key_text(key)),
        ))
    }

    fn own_property_keys(_: &JsObject, _: &mut Context) -> JsResult<Vec<PropertyKey>> {
        let mut keys: Vec<PropertyKey> = LOCATION_CROSS
            .iter()
            .map(|(name, _)| PropertyKey::from(JsString::from(*name)))
            .collect();
        keys.extend(fallback_keys());
        Ok(keys)
    }
}

/// What the cross-origin functions of a location do: `href`'s setter and `replace` send the
/// browsing context elsewhere.
fn location_steps(
    _: &JsValue,
    args: &[JsValue],
    holder: &Holder,
    context: &mut Context,
) -> JsResult<JsValue> {
    let href = text_of(&arg(args, 0), context)?;
    let Some(window) = window_proxy_of(&holder.object.to_js_object()) else {
        return Ok(JsValue::undefined());
    };
    go(context, &window, &href)?;
    Ok(JsValue::undefined())
}
