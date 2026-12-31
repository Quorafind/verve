//! Events in the tree: the classes a page's events are made of, all on Verve's own `Event`
//! (`MouseEvent` ← `UIEvent` ← `Event`); the path a dispatch takes, which Verve asks of
//! [`parent`]; and what the document itself does with events — focus moving, a click ticking a
//! box, choosing a radio button, pressing a label's control, submitting a form.
//!
//! An event the host dispatches for what a person did is trusted (`isTrusted`), and for the
//! length of its dispatch it is `window.event`, as React reads it to tell how urgent an update
//! is.

use boa_engine::{
    Context, JsObject, JsResult, JsStr, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer, string::StaticString,
};
use verve::dom_events::FieldDefault as F;
use verve::native::{self, arg, arg_text, js_text, type_error};

use super::node::{read_dom, with_dom, wrap};
use super::window::Place;
use super::{Method, dom_error, node_id};
use crate::dom::{Dom, NodeId, NodeKind};
use crate::state::shared;

/// The next target on an event's path from `target`: a node's parent, the window from its
/// document, a shadow root's host — for an event that crosses shadow boundaries (`composed`).
pub fn parent(
    target: &JsValue,
    event: &JsObject,
    context: &mut Context,
) -> JsResult<Option<JsValue>> {
    let Some(id) = node_id(target) else {
        return Ok(None);
    };
    let composed = verve::dom_events::is_composed(event);
    let (main, framed) = read_dom(context, |dom| {
        (id == dom.document, dom.iframe_host(id).is_some())
    });
    // DOM: a document's parent is null for a `load` event, so an image's, a script's or a
    // stylesheet's `load` never reaches the window, not even its capturing listeners. The
    // window's own `load` is fired at the window. (A capturing window `load` listener that adds
    // itself again until `readyState` is `complete`, as web-vitals' does, otherwise doubled its
    // listeners with every image that loaded and pegged a core.)
    if (main || framed) && verve::dom_events::event_type(&event.clone().into())? == "load" {
        return Ok(None);
    }
    if main {
        // The window's, seen from a frame's world; the running world's own global otherwise,
        // which an isolated world's listeners find their counterpart of.
        let window = if super::frames::in_frame(context) {
            verve::world_global(context, verve::MAIN_WORLD)
        } else {
            Some(context.global_object())
        };
        return Ok(window.map(JsValue::from));
    }
    // A frame's document is heard by its window, which code sees through its `WindowProxy`; a
    // window never made has no listener.
    if framed {
        let host = {
            let state = shared(context);
            let state = state.borrow();
            state
                .load
                .frames
                .world_of(id)
                .and(state.dom.iframe_host(id))
        };
        return Ok(host.map(|iframe| {
            super::window_proxy::proxy(context, super::window_proxy::Browsing::Frame(iframe)).into()
        }));
    }
    let origin = verve::dom_events::event_target(event).and_then(|v| node_id(&v));
    let next = {
        let state = shared(context);
        let state = state.borrow();
        // A slotted node is heard by its slot before the host it is drawn in.
        match state.dom.assigned_slot(id).or_else(|| state.dom.parent(id)) {
            Some(parent) => Some(parent),
            None if composed => state.dom.shadow_host(id),
            // WHATWG DOM: a non-composed event dispatched at a slotted light-DOM node crosses out
            // of the shadow root it was slotted into, because the shadow root is not a
            // shadow-including ancestor of the event's original target.
            None if origin.is_some_and(|o| !state.dom.shadow_including_contains(id, o)) => {
                state.dom.shadow_host(id)
            }
            None => None,
        }
    };
    Ok(next.map(|n| wrap(context, n)))
}

/// What a listener on `node` sees an event's `target` (or `relatedTarget`) as: the host, for
/// one inside a shadow tree `node` is outside of.
fn retarget(node: &JsValue, target: &JsValue, context: &mut Context) -> JsValue {
    let Some(id) = node_id(target) else {
        return target.clone();
    };
    let seen = read_dom(context, |dom| dom.retarget(id, node_id(node)));
    if seen == id {
        target.clone()
    } else {
        wrap(context, seen)
    }
}

/// Whether `composedPath()` called from a listener on `node` lists `item`: not what is inside
/// a closed shadow tree `node` is outside of.
fn visible(node: &JsValue, item: &JsValue, context: &mut Context) -> bool {
    let Some(item) = node_id(item) else {
        return true;
    };
    read_dom(context, |dom| dom.is_visible_from(item, node_id(node)))
}

const UI_BASE: &[(&str, F)] = &[("view", F::Null), ("detail", F::Number(0.))];
const UI_WHICH: &[(&str, F)] = &[("which", F::Number(0.))];

const MODIFIERS: &[(&str, F)] = &[
    ("ctrlKey", F::Bool(false)),
    ("shiftKey", F::Bool(false)),
    ("altKey", F::Bool(false)),
    ("metaKey", F::Bool(false)),
];

const MOUSE_OWN: &[(&str, F)] = &[
    ("screenX", F::Number(0.)),
    ("screenY", F::Number(0.)),
    ("clientX", F::Number(0.)),
    ("clientY", F::Number(0.)),
    ("pageX", F::Number(0.)),
    ("pageY", F::Number(0.)),
    ("offsetX", F::Number(0.)),
    ("offsetY", F::Number(0.)),
    ("layerX", F::Number(0.)),
    ("layerY", F::Number(0.)),
    ("movementX", F::Number(0.)),
    ("movementY", F::Number(0.)),
    ("button", F::Number(0.)),
    ("buttons", F::Number(0.)),
    ("relatedTarget", F::Null),
];

const POINTER_OWN: &[(&str, F)] = &[
    ("pointerId", F::Number(1.)),
    ("width", F::Number(1.)),
    ("height", F::Number(1.)),
    ("pressure", F::Number(0.)),
    ("tangentialPressure", F::Number(0.)),
    ("tiltX", F::Number(0.)),
    ("tiltY", F::Number(0.)),
    ("twist", F::Number(0.)),
    ("altitudeAngle", F::Number(std::f64::consts::FRAC_PI_2)),
    ("azimuthAngle", F::Number(0.)),
    ("pointerType", F::Text("mouse")),
    ("isPrimary", F::Bool(true)),
];

const WHEEL_OWN: &[(&str, F)] = &[
    ("deltaX", F::Number(0.)),
    ("deltaY", F::Number(0.)),
    ("deltaZ", F::Number(0.)),
    ("deltaMode", F::Number(0.)),
];

const DRAG_OWN: &[(&str, F)] = &[("dataTransfer", F::Null)];

const KEYBOARD_OWN: &[(&str, F)] = &[
    ("key", F::Text("")),
    ("code", F::Text("")),
    ("location", F::Number(0.)),
    ("repeat", F::Bool(false)),
    ("isComposing", F::Bool(false)),
    ("charCode", F::Number(0.)),
    ("keyCode", F::Number(0.)),
];

const FOCUS_OWN: &[(&str, F)] = &[("relatedTarget", F::Null)];

const INPUT_OWN: &[(&str, F)] = &[
    ("data", F::Null),
    ("inputType", F::Text("")),
    ("isComposing", F::Bool(false)),
    ("dataTransfer", F::Null),
];

const COMPOSITION_OWN: &[(&str, F)] = &[("data", F::Text(""))];

const TOUCH_OWN: &[(&str, F)] = &[
    ("touches", F::Undefined),
    ("targetTouches", F::Undefined),
    ("changedTouches", F::Undefined),
];

/// An event class: its name, its parent's, and composed field slices (the parent's included).
type EventClass = (
    &'static str,
    &'static str,
    &'static [&'static [(&'static str, F)]],
);

/// The event classes.
const CLASSES: &[EventClass] = &[
    ("UIEvent", "Event", &[UI_BASE, UI_WHICH]),
    (
        "MouseEvent",
        "UIEvent",
        &[UI_BASE, UI_WHICH, MODIFIERS, MOUSE_OWN],
    ),
    (
        "PointerEvent",
        "MouseEvent",
        &[UI_BASE, UI_WHICH, MODIFIERS, MOUSE_OWN, POINTER_OWN],
    ),
    (
        "WheelEvent",
        "MouseEvent",
        &[UI_BASE, UI_WHICH, MODIFIERS, MOUSE_OWN, WHEEL_OWN],
    ),
    (
        "DragEvent",
        "MouseEvent",
        &[UI_BASE, UI_WHICH, MODIFIERS, MOUSE_OWN, DRAG_OWN],
    ),
    (
        "KeyboardEvent",
        "UIEvent",
        &[UI_BASE, UI_WHICH, MODIFIERS, KEYBOARD_OWN],
    ),
    ("FocusEvent", "UIEvent", &[UI_BASE, FOCUS_OWN]),
    ("InputEvent", "UIEvent", &[UI_BASE, INPUT_OWN]),
    ("CompositionEvent", "UIEvent", &[UI_BASE, COMPOSITION_OWN]),
    ("TouchEvent", "UIEvent", &[UI_BASE, MODIFIERS, TOUCH_OWN]),
    (
        "AnimationEvent",
        "Event",
        &[&[
            ("animationName", F::Text("")),
            ("elapsedTime", F::Number(0.)),
            ("pseudoElement", F::Text("")),
        ]],
    ),
    (
        "TransitionEvent",
        "Event",
        &[&[
            ("propertyName", F::Text("")),
            ("elapsedTime", F::Number(0.)),
            ("pseudoElement", F::Text("")),
        ]],
    ),
    ("ClipboardEvent", "Event", &[&[("clipboardData", F::Null)]]),
    ("SubmitEvent", "Event", &[&[("submitter", F::Null)]]),
    ("FormDataEvent", "Event", &[&[("formData", F::Null)]]),
    (
        "HashChangeEvent",
        "Event",
        &[&[("oldURL", F::Text("")), ("newURL", F::Text(""))]],
    ),
    (
        "PopStateEvent",
        "Event",
        &[&[
            ("state", F::Null),
            ("hasUAVisualTransition", F::Bool(false)),
        ]],
    ),
    (
        "PageTransitionEvent",
        "Event",
        &[&[("persisted", F::Bool(false))]],
    ),
    (
        "BeforeUnloadEvent",
        "Event",
        &[&[("returnValue", F::Text(""))]],
    ),
    (
        "StorageEvent",
        "Event",
        &[&[
            ("key", F::Null),
            ("oldValue", F::Null),
            ("newValue", F::Null),
            ("url", F::Text("")),
            ("storageArea", F::Null),
        ]],
    ),
    (
        "ToggleEvent",
        "Event",
        &[&[
            ("oldState", F::Text("")),
            ("newState", F::Text("")),
            ("source", F::Null),
        ]],
    ),
    (
        "MediaQueryListEvent",
        "Event",
        &[&[("media", F::Text("")), ("matches", F::Bool(false))]],
    ),
    (
        "SecurityPolicyViolationEvent",
        "Event",
        &[&[
            ("violatedDirective", F::Text("")),
            ("blockedURI", F::Text("")),
        ]],
    ),
    (
        "NavigateEvent",
        "Event",
        &[&[
            ("navigationType", F::Text("push")),
            ("destination", F::Null),
            ("canIntercept", F::Bool(false)),
            ("userInitiated", F::Bool(false)),
            ("hashChange", F::Bool(false)),
            ("signal", F::Null),
            ("formData", F::Null),
            ("downloadRequest", F::Null),
            ("info", F::Undefined),
            ("hasUAVisualTransition", F::Bool(false)),
        ]],
    ),
    (
        "NavigationCurrentEntryChangeEvent",
        "Event",
        &[&[("navigationType", F::Null), ("from", F::Null)]],
    ),
];

const MODIFIER_METHODS: &[Method] = &[("getModifierState", 1, |this, args, cx| {
    let key = arg_text(args, 0, cx)?;
    let field = match key.as_str() {
        "Control" => "ctrlKey",
        "Shift" => "shiftKey",
        "Alt" => "altKey",
        "Meta" | "OS" => "metaKey",
        _ => return Ok(false.into()),
    };
    Ok(verve::dom_events::field_value(this, field)?
        .to_boolean()
        .into())
})];

pub fn install(context: &mut Context) -> JsResult<()> {
    register_base_events(context)?;
    define_event_classes(context)?;
    install_mouse_events(context)?;
    install_keyboard_and_ui_events(context)?;
    install_unload_event(context)?;
    install_hooks(context);
    Ok(())
}

pub(crate) fn register_base_events(context: &mut Context) -> JsResult<()> {
    let classes = verve::dom_events::classes(context)?;
    {
        let world = verve::current_world(context);
        let state = shared(context);
        let mut state = state.borrow_mut();
        state
            .classes
            .insert((world, "EventTarget"), classes.event_target.clone());
        state
            .classes
            .insert((world, "Event"), classes.event.clone());
        state
            .classes
            .insert((world, "CustomEvent"), classes.custom_event.clone());
    }
    // The runtime's own events beside those, for the document to fire too.
    for name in [
        "ProgressEvent",
        "MessageEvent",
        "ErrorEvent",
        "CloseEvent",
        "PromiseRejectionEvent",
    ] {
        let constructor = context.global_object().get(JsString::from(name), context)?;
        if let Some(constructor) = constructor.as_object() {
            let prototype = constructor
                .get(js_string!("prototype"), context)?
                .as_object();
            if let Some(prototype) = prototype {
                let world = verve::current_world(context);
                shared(context)
                    .borrow_mut()
                    .classes
                    .insert((world, name), (constructor, prototype));
            }
        }
    }
    Ok(())
}

fn define_event_classes(context: &mut Context) -> JsResult<()> {
    for (name, parent, field_groups) in CLASSES {
        let parent = crate::state::class_of(context, parent).expect("made first");
        let methods: &[Method] = if field_groups
            .iter()
            .flat_map(|group| group.iter())
            .any(|(f, _)| *f == "ctrlKey")
        {
            MODIFIER_METHODS
        } else {
            &[]
        };
        let made = verve::dom_events::define_event_class(
            context,
            name,
            (&parent.0, &parent.1),
            field_groups,
            methods,
        )?;
        let world = verve::current_world(context);
        shared(context)
            .borrow_mut()
            .classes
            .insert((world, name), made.clone());
        context.register_global_property(
            JsString::from(*name),
            made.0,
            boa_engine::property::Attribute::WRITABLE
                | boa_engine::property::Attribute::CONFIGURABLE,
        )?;
    }
    Ok(())
}

fn install_mouse_events(context: &mut Context) -> JsResult<()> {
    // `event.x` and `event.y` are `clientX` and `clientY`.
    let mouse = crate::state::class_prototype(context, "MouseEvent");
    super::extend_prototype(
        context,
        &mouse,
        &[("initMouseEvent", 15, |this, args, cx| {
            super::call_method(this, "initEvent", &args[..args.len().min(3)], cx)?;
            for (index, field) in [
                (5, "screenX"),
                (6, "screenY"),
                (7, "clientX"),
                (8, "clientY"),
                (9, "ctrlKey"),
                (10, "altKey"),
                (11, "shiftKey"),
                (12, "metaKey"),
                (13, "button"),
                (14, "relatedTarget"),
            ] {
                verve::dom_events::set_field_value(this, field, arg(args, index))?;
            }
            Ok(JsValue::undefined())
        })],
        &[
            (
                "x",
                Some(|this, _, _| verve::dom_events::field_value(this, "clientX")),
                None,
            ),
            (
                "y",
                Some(|this, _, _| verve::dom_events::field_value(this, "clientY")),
                None,
            ),
        ],
    )?;
    Ok(())
}

fn install_keyboard_and_ui_events(context: &mut Context) -> JsResult<()> {
    let keyboard = crate::state::class_prototype(context, "KeyboardEvent");
    for (key, value) in [
        ("DOM_KEY_LOCATION_STANDARD", 0),
        ("DOM_KEY_LOCATION_LEFT", 1),
        ("DOM_KEY_LOCATION_RIGHT", 2),
        ("DOM_KEY_LOCATION_NUMPAD", 3),
    ] {
        keyboard.set(JsString::from(key), value, false, context)?;
    }
    let ui = crate::state::class_prototype(context, "UIEvent");
    super::extend_prototype(
        context,
        &ui,
        &[("initUIEvent", 5, |this, args, cx| {
            super::call_method(this, "initEvent", &args[..args.len().min(3)], cx)?;
            verve::dom_events::set_field_value(this, "view", arg(args, 3))?;
            verve::dom_events::set_field_value(this, "detail", arg(args, 4))?;
            Ok(JsValue::undefined())
        })],
        &[],
    )?;
    Ok(())
}

fn install_unload_event(context: &mut Context) -> JsResult<()> {
    // `returnValue` of a `BeforeUnloadEvent` is a `DOMString` a handler may set: any text but the
    // empty one keeps the page (`false` is `"false"`), as the idiom in Electron's documentation
    // has it.
    let unload = crate::state::class_prototype(context, "BeforeUnloadEvent");
    super::extend_prototype(
        context,
        &unload,
        &[],
        &[(
            "returnValue",
            Some(|this, _, _| verve::dom_events::field_value(this, "returnValue")),
            Some(|this, args, cx| {
                let value = arg(args, 0).to_string(cx)?;
                verve::dom_events::set_field_value(this, "returnValue", value.into())?;
                Ok(JsValue::undefined())
            }),
        )],
    )?;
    Ok(())
}

/// Tells a dispatch what a node's parent is and what a shadow tree hides.
fn install_hooks(context: &mut Context) {
    verve::dom_events::set_event_parent(context, parent);
    let scope = verve::dom_events::EventScope { retarget, visible };
    verve::dom_events::set_event_scope(context, scope);
}

/// Whether `kind` bubbles and can be cancelled when the host dispatches it.
fn defaults(kind: &str) -> (bool, bool) {
    match kind {
        "mouseenter" | "mouseleave" | "pointerenter" | "pointerleave" | "focus" | "blur"
        | "load" | "unload" | "scroll" | "scrollend" | "resize" | "toggle" | "close" | "play"
        | "pause" | "invalid" | "storage" => (false, false),
        "beforetoggle" => (false, true),
        "input" | "change" | "focusin" | "focusout" | "select" | "selectionchange"
        | "compositionend" | "pointercancel" | "gotpointercapture" | "lostpointercapture"
        | "dragend" | "dragleave" => (true, false),
        _ => (true, true),
    }
}

/// Dispatches a fresh event of `class` and `kind` at `target`, with `init`'s fields over the
/// defaults for its kind: what the document does itself. Answers whether nothing prevented its
/// default.
pub fn fire(
    context: &mut Context,
    target: &JsValue,
    class: &str,
    kind: &str,
    init: &[(&str, JsValue)],
) -> JsResult<bool> {
    fire_event(context, target, class, kind, init, false).map(|(allowed, _)| allowed)
}

/// [`fire`], trusted when `trusted`: for what a person did. Answers the event too.
pub fn fire_event(
    context: &mut Context,
    target: &JsValue,
    class: &str,
    kind: &str,
    init: &[(&str, JsValue)],
    trusted: bool,
) -> JsResult<(bool, JsObject)> {
    fire_with(context, target, class, kind, init, trusted, |_, _| Ok(()))
}

/// [`fire_event`], with `prepare` given the event before it is dispatched: for what the event
/// carries that is no field of its class.
pub fn fire_with(
    context: &mut Context,
    target: &JsValue,
    class: &str,
    kind: &str,
    init: &[(&str, JsValue)],
    trusted: bool,
    prepare: impl FnOnce(&mut Context, &JsObject) -> JsResult<()>,
) -> JsResult<(bool, JsObject)> {
    let resource_error = class == "Event" && kind == "error";
    let (bubbles, cancelable) = if resource_error {
        (false, false)
    } else {
        defaults(kind)
    };
    let dict = native::object(context);
    dict.set(js_string!("bubbles"), bubbles, false, context)?;
    dict.set(js_string!("cancelable"), cancelable, false, context)?;
    // What the page itself does (a load, a change) stays where it happened; what a person did
    // crosses shadow boundaries.
    let composed = !resource_error
        && !matches!(
            kind,
            "load"
                | "change"
                | "scroll"
                | "scrollend"
                | "select"
                | "toggle"
                | "beforetoggle"
                | "invalid"
                | "cancel"
                | "storage"
        );
    dict.set(js_string!("composed"), composed, false, context)?;
    if class != "Event" && class != "CustomEvent" {
        let global = context.global_object();
        let view = global
            .get(js_string!("window"), context)
            .ok()
            .filter(|v| !v.is_null_or_undefined())
            .unwrap_or_else(|| global.into());
        dict.set(js_string!("view"), view, false, context)?;
    }
    for (key, value) in init {
        dict.set(JsString::from(*key), value.clone(), false, context)?;
    }
    let constructor = crate::state::class_of(context, class)
        .map(|(c, _)| c)
        .ok_or_else(|| type_error(format!("no event class {class}")))?;
    let event = constructor.construct(&[js_text(kind), dict.into()], None, context)?;
    verve::dom_events::set_trusted(&event.clone().into(), trusted)?;
    prepare(context, &event)?;
    // `window.event` is the event being dispatched; a worker has none.
    if crate::state::shared(context).borrow().worker {
        let outcome = verve::dom_events::dispatch_value(target, &event, context);
        return Ok((outcome?, event));
    }
    let global = context.global_object();
    let previous = global.get(js_string!("event"), context)?;
    global.set(js_string!("event"), event.clone(), false, context)?;
    let outcome = verve::dom_events::dispatch_value(target, &event, context);
    global.set(js_string!("event"), previous, false, context)?;
    Ok((outcome?, event))
}

/// [`fire`] at a node, automatically switching into the node's iframe realm when dispatching
/// into a framed document so `event instanceof MouseEvent` and `event.view` stay in the frame's
/// own realm without leaking the parent window.
pub fn fire_at(
    context: &mut Context,
    node: NodeId,
    class: &str,
    kind: &str,
    init: &[(&str, JsValue)],
    trusted: bool,
) -> JsResult<bool> {
    let (doc, is_main) = read_dom(context, |dom| {
        let d = dom.node_document(node);
        (d, d == dom.document)
    });
    if !is_main
        && let Some(world) = super::frames::world_for(context, doc)?
        && world != verve::current_world(context)
    {
        // Sanitize any cross-document `relatedTarget` before crossing into the child realm.
        let sanitized: Vec<(&str, JsValue)> = init
            .iter()
            .map(|(k, v)| {
                if *k == "relatedTarget"
                    && let Some(rel) = node_id(v)
                    && read_dom(context, |dom| dom.node_document(rel) != doc)
                {
                    return (*k, JsValue::null());
                }
                (*k, v.clone())
            })
            .collect();
        return verve::in_world(context, world, |cx| {
            let target = wrap(cx, node);
            fire_event(cx, &target, class, kind, &sanitized, trusted).map(|(allowed, _)| allowed)
        });
    }
    let target = wrap(context, node);
    fire_event(context, &target, class, kind, init, trusted).map(|(allowed, _)| allowed)
}

/// Whether `id` can take the focus: a field, a link, something with a `tabindex`, an editable
/// region — enabled, and in the document.
pub fn is_focusable(dom: &Dom, id: NodeId) -> bool {
    let Some(node) = dom.get(id) else {
        return false;
    };
    if !dom.is_connected(id) || !node.is_element() {
        return false;
    }
    if node.attr("tabindex").is_some() || dom.editing_host(id) == Some(id) {
        return true;
    }
    match node.tag() {
        Some("input") => {
            node.attr("type")
                .is_none_or(|t| !t.eq_ignore_ascii_case("hidden"))
                && !dom.is_disabled(id)
        }
        Some("select" | "textarea" | "button") => !dom.is_disabled(id),
        Some("a" | "area") => node.attr("href").is_some(),
        Some("iframe" | "summary") => true,
        Some("audio" | "video") => node.attr("controls").is_some(),
        _ => false,
    }
}

/// Whether focus moving to `id` shows its ring (`:focus-visible`), as Chromium decides it: after
/// the keyboard, or before any input, always; after the pointer, only for what takes text.
fn shows_focus_ring(dom: &Dom, id: NodeId) -> bool {
    match dom.last_input {
        crate::input::LastInput::Pointer => takes_text(dom, id),
        crate::input::LastInput::Keyboard | crate::input::LastInput::Nothing => true,
    }
}

/// Whether `id` is a field a person types in, or an editing host.
fn takes_text(dom: &Dom, id: NodeId) -> bool {
    let tag = dom.get(id).and_then(|node| node.tag());
    match tag {
        Some("textarea") => true,
        Some("input") => matches!(
            super::element::input_type(dom, id).as_str(),
            "text"
                | "search"
                | "tel"
                | "url"
                | "email"
                | "password"
                | "number"
                | "date"
                | "month"
                | "week"
                | "time"
                | "datetime-local"
        ),
        _ => dom.editing_host(id) == Some(id),
    }
}

/// 每帧重新核对焦点区域是否仍在渲染；DOM 移除另行同步清焦点，不派发 blur。
pub(super) fn fixup_focus(context: &mut Context) {
    let Some(document) = crate::Document::at(context) else {
        return;
    };
    let Some(focused) = document.state.borrow().dom.focused else {
        return;
    };
    document.absorb();
    let lost = {
        let state = document.state.borrow();
        let view = document.view.borrow();
        let dom = &state.dom;
        !dom.is_connected(focused)
            || std::iter::successors(Some(focused), |node| dom.focus_flat_parent(*node)).find(
                |node| *node == dom.document || view.computed.get(*node, "display") == Some("none"),
            ) != Some(dom.document)
    };
    if lost && let Err(error) = set_focus_from(context, None, true) {
        verve::report(context, &error);
    }
}

/// Focus moves to `id` (or away, with `None`), with the events that says.
pub fn set_focus(context: &mut Context, id: Option<NodeId>) -> JsResult<()> {
    set_focus_from(context, id, false)
}

pub fn set_focus_from(context: &mut Context, id: Option<NodeId>, trusted: bool) -> JsResult<()> {
    let before = read_dom(context, |dom| dom.focused);
    if before == id {
        return Ok(());
    }
    if let Some(before) = before.filter(|b| read_dom(context, |dom| dom.exists(*b))) {
        crate::ime::end_for_blur(context, before)?;
    }
    with_dom(context, |dom| {
        dom.focused = id;
        dom.focus_visible = id.is_some_and(|id| shows_focus_ring(dom, id));
        for node in [before, id].into_iter().flatten() {
            dom.mark_focus_subjects(node);
        }
    });
    // 与 Chromium 一致，`change` 先于 `blur`。
    if let Some(before) = before.filter(|b| read_dom(context, |dom| dom.exists(*b))) {
        crate::controls::field_input::commit_field(context, before)?;
    }
    let related_in_doc = |target_node: NodeId, other: Option<NodeId>, cx: &mut Context| {
        other
            .filter(|o| {
                read_dom(cx, |dom| {
                    dom.node_document(*o) == dom.node_document(target_node)
                })
            })
            .map_or(JsValue::null(), |o| wrap(cx, o))
    };
    if let Some(before) = before.filter(|b| read_dom(context, |dom| dom.exists(*b))) {
        let other = related_in_doc(before, id, context);
        fire_at(
            context,
            before,
            "FocusEvent",
            "blur",
            &[("relatedTarget", other.clone())],
            trusted,
        )?;
        fire_at(
            context,
            before,
            "FocusEvent",
            "focusout",
            &[("relatedTarget", other)],
            trusted,
        )?;
    }
    if let Some(id) = id {
        let other = related_in_doc(id, before, context);
        fire_at(
            context,
            id,
            "FocusEvent",
            "focus",
            &[("relatedTarget", other.clone())],
            trusted,
        )?;
        fire_at(
            context,
            id,
            "FocusEvent",
            "focusin",
            &[("relatedTarget", other)],
            trusted,
        )?;
    }
    Ok(())
}

/// Sets a checkbox's or radio button's `checked`, the others of a radio's group unchecked.
pub fn set_checked(context: &mut Context, id: NodeId, on: bool) {
    with_dom(context, |dom| {
        let radio = dom.get(id).is_some_and(|n| {
            n.attr("type")
                .is_some_and(|t| t.eq_ignore_ascii_case("radio"))
        });
        if let Some(node) = dom.get_mut(id) {
            node.set_checked(on);
            node.set_dirty_checked(true);
        }
        if radio && on {
            for other in dom.radio_group(id) {
                if other != id
                    && let Some(node) = dom.get_mut(other)
                {
                    node.set_checked(false);
                    node.set_dirty_checked(true);
                }
            }
        }
    });
}

/// What a click did to a checkbox or radio before it was heard: the tick of each box of the
/// group (a radio's group is all its buttons) and whether the checkbox was in the middle state.
type Ticked = (Vec<(NodeId, bool)>, bool);

/// The tick a click gives `node` before the click event, as HTML's legacy-pre-activation behaviour
/// has it: a checkbox is toggled and leaves the middle state (a radio has none), a radio is
/// checked. The click event hears the new state; a prevented click gives the old one back.
fn tick(context: &mut Context, node: NodeId, kind: Activation) -> Ticked {
    let radio = kind == Activation::Radio;
    let (was, dash) = read_dom(context, |dom| {
        let group: Vec<(NodeId, bool)> = if radio {
            dom.radio_group(node)
                .into_iter()
                .map(|n| (n, dom.get(n).is_some_and(|x| x.checked())))
                .collect()
        } else {
            vec![(node, dom.get(node).is_some_and(|x| x.checked()))]
        };
        (group, dom.get(node).is_some_and(|x| x.indeterminate()))
    });
    let on = radio || !was.iter().any(|(n, checked)| *n == node && *checked);
    set_checked(context, node, on);
    if !radio && dash {
        with_dom(context, |dom| {
            if let Some(found) = dom.get_mut(node) {
                found.set_indeterminate(false);
            }
            dom.mark(node);
        });
    }
    (was, dash)
}

/// What happens to a checkbox or radio once its click was heard: a prevented click puts the ticks
/// and the middle state back, and one that changed the tick fires `input` and then `change`.
fn untick_or_fire(
    context: &mut Context,
    activator: NodeId,
    (was, dash): Ticked,
    allowed: bool,
    trusted: bool,
) -> JsResult<()> {
    if !allowed {
        with_dom(context, |dom| {
            for (node, checked) in &was {
                if let Some(n) = dom.get_mut(*node) {
                    n.set_checked(*checked);
                }
            }
            if let Some(n) = dom.get_mut(activator) {
                n.set_indeterminate(dash);
            }
            dom.mark(activator);
        });
        return Ok(());
    }
    let changed = read_dom(context, |dom| {
        dom.get(activator).is_some_and(|n| {
            was.iter()
                .find(|(x, _)| *x == activator)
                .is_none_or(|(_, c)| *c != n.checked())
        })
    });
    if changed {
        fire_at(context, activator, "Event", "input", &[], trusted)?;
        fire_at(context, activator, "Event", "change", &[], trusted)?;
    }
    Ok(())
}

/// What a click does beyond its event: the behaviour of the element it lands on, or in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Activation {
    Checkbox,
    Radio,
    Submit,
    Reset,
    File,
    Picker,
    Label,
    Summary,
    Link,
    Popover,
}

/// The element whose activation behaviour runs for a click on `id`: the target, or what it is
/// inside.
fn activator_of(dom: &Dom, id: NodeId) -> Option<(NodeId, Activation)> {
    let mut at = Some(id);
    while let Some(node) = at {
        let n = dom.get(node);
        let kind = match n.and_then(|n| n.tag()) {
            Some("input") => match crate::bind::element::input_type(dom, node).as_str() {
                "checkbox" => Some(Activation::Checkbox),
                "radio" => Some(Activation::Radio),
                "submit" | "image" => Some(Activation::Submit),
                "reset" => Some(Activation::Reset),
                "file" => Some(Activation::File),
                "color" | "date" | "time" | "datetime-local" => Some(Activation::Picker),
                "button" if n.is_some_and(|n| n.attr("popovertarget").is_some()) => {
                    Some(Activation::Popover)
                }
                _ => None,
            },
            Some("button") => {
                if n.is_some_and(|n| n.attr("popovertarget").is_some()) {
                    Some(Activation::Popover)
                } else {
                    match dom
                        .get_attr(node, "type")
                        .map(|t| t.to_ascii_lowercase())
                        .as_deref()
                    {
                        Some("button") => None,
                        Some("reset") => Some(Activation::Reset),
                        _ => Some(Activation::Submit),
                    }
                }
            }
            Some("label") => Some(Activation::Label),
            Some("summary") => Some(Activation::Summary),
            Some("a") if n.is_some_and(|n| n.attr("href").is_some()) => Some(Activation::Link),
            _ => None,
        };
        if let Some(kind) = kind {
            return Some((node, kind));
        }
        at = dom.parent(node);
    }
    None
}

/// A click on `id`: the `click` the DOM dispatches, with its activation behaviour — a box
/// ticked first (and untouched again if the click was prevented), then its `input` and
/// `change`; a label pressing its control; a submit button submitting its form; a `<summary>`
/// opening its `<details>`.
pub fn click(
    context: &mut Context,
    id: NodeId,
    props: &[(&str, JsValue)],
    input: Option<crate::Modifiers>,
) -> JsResult<bool> {
    // 只有宿主的真实输入带修饰键，脚本 .click() 即使在用户激活期间也不能冒充它。
    let trusted = input.is_some();
    let disabled = read_dom(context, |dom| {
        dom.get(id).is_some_and(|n| {
            matches!(n.tag(), Some("input" | "button" | "select" | "textarea"))
                && dom.is_disabled(id)
        })
    });
    if disabled {
        return Ok(false);
    }
    let found = read_dom(context, |dom| activator_of(dom, id));
    // A checkbox's or radio's tick, before the click is heard.
    let before = match found {
        Some((node, kind @ (Activation::Checkbox | Activation::Radio))) => {
            Some(tick(context, node, kind))
        }
        _ => None,
    };
    let mut init: Vec<(&str, JsValue)> = vec![("detail", 1.into())];
    init.extend(props.iter().cloned());
    let allowed = fire_at(context, id, "PointerEvent", "click", &init, trusted)?;
    let Some((activator, kind)) = found else {
        return Ok(allowed);
    };
    match kind {
        Activation::Checkbox | Activation::Radio => {
            untick_or_fire(
                context,
                activator,
                before.unwrap_or_default(),
                allowed,
                trusted,
            )?;
        }
        _ if !allowed => {}
        Activation::Submit if read_dom(context, |dom| dom.is_connected(activator)) => {
            let form = form_of(context, activator);
            if let Some(form) = form {
                super::submission::submit(context, form, Some(activator))?;
            }
        }
        // The chooser opens for a person's click and for a script's inside a person's activation,
        // not for one from a timer without it (Electron 39.8.10, `p32f/act`).
        Activation::File if trusted || crate::state::shared(context).borrow().has_activation() => {
            crate::controls::file_input::ask(context, activator);
        }
        // Opens for the same clicks as the file chooser: a person's, or a script's in an activation.
        Activation::Picker
            if trusted || crate::state::shared(context).borrow().has_activation() =>
        {
            crate::controls::picker::ask(context, activator);
        }
        Activation::Reset => {
            if let Some(form) = form_of(context, activator) {
                let form = wrap(context, form);
                super::call_method(&form, "reset", &[], context)?;
            }
        }
        Activation::Label => press_label_control(context, activator, id, props, input)?,
        Activation::Summary => toggle_details(context, activator, trusted)?,
        Activation::Link => follow_link(context, activator, input)?,
        Activation::Popover => {
            crate::bind::element::activate_popover_target(context, activator)?;
        }
        _ => {}
    }
    Ok(allowed)
}

/// A click on a label (or inside it, at `id`) that did not land on its control: focuses the control
/// and clicks it.
fn press_label_control(
    context: &mut Context,
    label: NodeId,
    id: NodeId,
    props: &[(&str, JsValue)],
    input: Option<crate::Modifiers>,
) -> JsResult<()> {
    let control = read_dom(context, |dom| {
        crate::bind::element::label_control(dom, label)
    });
    // A click already on the control (or inside it) is the control's own.
    if let Some(control) = control.filter(|c| !read_dom(context, |dom| dom.contains(*c, id))) {
        if read_dom(context, |dom| is_focusable(dom, control)) {
            set_focus_from(context, Some(control), input.is_some())?;
        }
        click(context, control, props, input)?;
    }
    Ok(())
}

/// A click on a `<summary>`: its `<details>` opens or closes, and `toggle` is heard.
fn toggle_details(context: &mut Context, summary: NodeId, trusted: bool) -> JsResult<()> {
    let details = read_dom(context, |dom| {
        dom.parent(summary)
            .filter(|p| dom.get(*p).and_then(|n| n.tag()) == Some("details"))
    });
    if let Some(details) = details {
        with_dom(context, |dom| {
            if dom.get_attr(details, "open").is_some() {
                dom.remove_attr(details, "open")
            } else {
                dom.set_attr(details, "open", "")
            }
        });
        fire_at(context, details, "Event", "toggle", &[], trusted)?;
    }
    Ok(())
}

fn link_destination(context: &Context, link: NodeId) -> Place {
    let state = shared(context);
    let state = state.borrow();
    let target = state.dom.get_attr(link, "target");
    super::window::place_of(&state, link, target.as_deref())
}

/// A link activation may download, preview, open a new window or navigate in place.
fn follow_link(
    context: &mut Context,
    link: NodeId,
    input: Option<crate::Modifiers>,
) -> JsResult<()> {
    let Some(href) = read_dom(context, |dom| dom.get_attr(link, "href")) else {
        return Ok(());
    };
    let parsed = shared(context).borrow().parse_url_for(link, &href);
    // A link in a frame's document takes that frame (or the one its `target` names) along.
    let place = link_destination(context, link);
    let framed = matches!(place, Place::Frame(_));
    // 跳至父窗口、顶层窗口或新窗口时，来源仍是链接所在文档。
    let source = super::window::navigation_source(context, link, input.is_some());
    let download = read_dom(context, |dom| dom.get_attr(link, "download"));
    if download.is_none()
        && let Ok(url) = &parsed
    {
        // 使用 click 处理器运行后的地址。普通帧内跳转留在原帧，显式 Shift 可预览。
        if let Some(modifiers) = input
            && (!framed || modifiers.shift)
        {
            let shared = shared(context);
            let mut state = shared.borrow_mut();
            if state
                .link_preview_filter
                .as_ref()
                .is_some_and(|filter| filter(&state.url, url, modifiers))
            {
                let preview = crate::Request::Preview {
                    url: url.to_string(),
                };
                state.requests.push_from(preview, source);
                return Ok(());
            }
        }
        if let Place::Frame(iframe) = place {
            let trusted = input.is_some();
            crate::load::frame_go_from(context, iframe, url.clone(), link, trusted, None);
            return Ok(());
        }
    }
    let resolved = parsed.map(|u| u.to_string()).unwrap_or(href);
    if let Some(name) = download {
        let doc = read_dom(context, |dom| dom.node_document(link));
        if shared(context).borrow().sandboxed(doc, "allow-downloads") {
            verve::console_line(
                context,
                verve::Level::Error,
                "Blocked download because the frame is sandboxed and lacks 'allow-downloads'."
                    .to_owned(),
            );
            return Ok(());
        }
        let filename = (!name.is_empty()).then_some(name);
        let saves = shared(context).borrow().save_unshown;
        let blob = (saves && resolved.starts_with("blob:"))
            .then(|| verve::blob::object_url(&resolved, context))
            .flatten();
        let request = crate::Request::Download {
            url: resolved,
            filename,
            disposition: None,
            blob,
        };
        shared(context)
            .borrow_mut()
            .requests
            .push_from(request, source);
    } else if matches!(place, Place::RemoteTop) {
        let Ok(url) = url::Url::parse(&resolved) else {
            return Err(dom_error(context, "目标地址无效", "SyntaxError"));
        };
        super::window::navigate_remote_top(context, &url, source.user_activated);
    } else if let Place::Elsewhere(name) = place {
        super::window::open_window(context, &resolved, name, source);
    } else {
        let Ok(url) = url::Url::parse(&resolved) else {
            return Err(dom_error(context, "目标地址无效", "SyntaxError"));
        };
        if super::window::may_leave(context, link, &url, source.user_activated) {
            super::window::navigate_window(context, &url, false, source)?;
        }
    }
    Ok(())
}

/// The form `id` acts on: itself when it is one, else its form owner.
fn form_of(context: &Context, id: NodeId) -> Option<NodeId> {
    read_dom(context, |dom| {
        if dom.get(id).and_then(|n| n.tag()) == Some("form") {
            return Some(id);
        }
        dom.form_owner(id)
    })
}

// 多个原型、世界与进程共用只读名称。JS 函数和属性描述符仍逐个原型创建。
struct Handler {
    key: StaticString,
    get: (StaticString, NativeFunctionPointer),
    set: (StaticString, NativeFunctionPointer),
}

const fn event_key(name: &'static str) -> StaticString {
    assert!(name.is_ascii());
    StaticString::new(JsStr::latin1(name.as_bytes()))
}

macro_rules! handler_events {
    ($($kind:literal),+ $(,)?) => {
        &[$(Handler {
            key: event_key(concat!("on", $kind)),
            get: (event_key(concat!("get on", $kind)),
                |this, _, cx| verve::dom_events::handler_getter(this, $kind, cx)),
            set: (event_key(concat!("set on", $kind)),
                |this, args, cx| verve::dom_events::handler_setter(this, args, $kind, cx)),
        }),+]
    };
}

/// The events with an `on…` property on elements, the document and the window.
static HANDLER_EVENTS: &[Handler] = handler_events![
    "abort",
    "animationcancel",
    "animationend",
    "animationiteration",
    "animationstart",
    "auxclick",
    "beforeinput",
    "beforetoggle",
    "blur",
    "cancel",
    "canplay",
    "canplaythrough",
    "change",
    "click",
    "close",
    "contextmenu",
    "copy",
    "cuechange",
    "cut",
    "dblclick",
    "drag",
    "dragend",
    "dragenter",
    "dragleave",
    "dragover",
    "dragstart",
    "drop",
    "durationchange",
    "emptied",
    "ended",
    "error",
    "focus",
    "focusin",
    "focusout",
    "formdata",
    "fullscreenchange",
    "fullscreenerror",
    "webkitfullscreenchange",
    "webkitfullscreenerror",
    "gotpointercapture",
    "input",
    "invalid",
    "keydown",
    "keypress",
    "keyup",
    "load",
    "loadeddata",
    "loadedmetadata",
    "loadstart",
    "lostpointercapture",
    "mousedown",
    "mouseenter",
    "mouseleave",
    "mousemove",
    "mouseout",
    "mouseover",
    "mouseup",
    "paste",
    "pause",
    "play",
    "playing",
    "pointercancel",
    "pointerdown",
    "pointerenter",
    "pointerleave",
    "pointermove",
    "pointerout",
    "pointerover",
    "pointerup",
    "progress",
    "ratechange",
    "reset",
    "resize",
    "scroll",
    "scrollend",
    "securitypolicyviolation",
    "seeked",
    "seeking",
    "select",
    "selectionchange",
    "selectstart",
    "slotchange",
    "stalled",
    "submit",
    "suspend",
    "timeupdate",
    "toggle",
    "touchcancel",
    "touchend",
    "touchmove",
    "touchstart",
    "transitioncancel",
    "transitionend",
    "transitionrun",
    "transitionstart",
    "volumechange",
    "waiting",
    "wheel",
    "compositionstart",
    "compositionupdate",
    "compositionend",
];

/// What the window has beyond the elements' handlers.
static WINDOW_EVENTS: &[Handler] = handler_events![
    "afterprint",
    "beforeprint",
    "beforeunload",
    "hashchange",
    "languagechange",
    "message",
    "messageerror",
    "offline",
    "online",
    "pagehide",
    "pageshow",
    "popstate",
    "rejectionhandled",
    "storage",
    "unhandledrejection",
    "unload",
];

static DOCUMENT_EVENTS: &[Handler] = handler_events!["freeze", "resume"];

fn install_on(
    context: &mut Context,
    prototype: &JsObject,
    handlers: &'static [Handler],
) -> JsResult<()> {
    for Handler { key, get, set } in handlers {
        let getter = native::function_with_name(context, JsString::from_static(&get.0), 0, get.1);
        let setter = native::function_with_name(context, JsString::from_static(&set.0), 1, set.1);
        super::define_accessor(
            context,
            prototype,
            JsString::from_static(key),
            Some(getter),
            Some(setter),
        )?;
    }
    Ok(())
}

/// Puts the handler properties on the element and document prototypes and the window.
pub fn install_handlers(context: &mut Context) -> JsResult<()> {
    for owner in ["HTMLElement", "SVGElement", "MathMLElement", "Document"] {
        let prototype = crate::state::class_prototype(context, owner);
        install_on(context, &prototype, HANDLER_EVENTS)?;
    }
    let document = crate::state::class_prototype(context, "Document");
    install_on(context, &document, DOCUMENT_EVENTS)?;
    let window = crate::state::class_prototype(context, "Window");
    install_on(context, &window, HANDLER_EVENTS)?;
    install_on(context, &window, WINDOW_EVENTS)?;
    let _ = MODIFIERS;
    let _ = NodeKind::Fragment;
    Ok(())
}
