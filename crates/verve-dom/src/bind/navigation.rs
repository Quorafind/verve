//! The Navigation API (`window.navigation`): `Navigation`, `NavigationHistoryEntry`,
//! `NavigationDestination`, and `NavigateEvent` dispatch on document navigations.

use boa_engine::object::builtins::JsPromise;
use boa_engine::property::Attribute;
use boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, arg_text, get, illegal_constructor, js_text, text_of};

use super::{Accessor, Kind, Method, WebIdlClass, native_instance, set, webidl_class};
use crate::state::shared;

/// Distinguishes `Navigation` / `NavigationHistoryEntry` host targets from DOM nodes (bit 40)
/// and animations (bit 41).
const NAV_TAG: u64 = 1 << 42;
const ENTRY_TAG: u64 = 1 << 43;

const NAV_HANDLER_EVENTS: &[&str] = &[
    "navigate",
    "navigatesuccess",
    "navigateerror",
    "currententrychange",
];

fn entry_id(index: usize) -> String {
    format!("nav-id-{index}")
}

fn entry_key(index: usize) -> String {
    format!("nav-key-{index}")
}

fn make_entry(
    context: &mut Context,
    index: usize,
    url: &str,
    state: JsValue,
) -> JsResult<JsObject> {
    let prototype = crate::state::class_prototype(context, "NavigationHistoryEntry");
    let object = verve::dom_events::host_target_in(
        prototype,
        ENTRY_TAG | (index as u64),
        context.heap_mut(),
    );
    set(&object, "id", js_text(&entry_id(index)), context)?;
    set(&object, "key", js_text(&entry_key(index)), context)?;
    set(&object, "url", js_text(url), context)?;
    set(&object, "index", index as i32, context)?;
    set(&object, "sameDocument", true, context)?;
    set(&object, "__state", state, context)?;
    Ok(object)
}

fn current_entry(context: &mut Context) -> JsResult<JsObject> {
    let (index, url, state) = {
        let shared = shared(context);
        let shared = shared.borrow();
        let index = shared.history_at;
        let (state, url) = shared
            .history
            .get(index)
            .cloned()
            .unwrap_or_else(|| (JsValue::undefined(), shared.url.to_string()));
        (index, url, state)
    };
    make_entry(context, index, &url, state)
}

fn make_destination(
    context: &mut Context,
    url: &str,
    same_document: bool,
    index: i64,
    key: Option<&str>,
    id: Option<&str>,
    state: JsValue,
) -> JsResult<JsObject> {
    let dest = native_instance(context, "NavigationDestination", Kind::Plain, 0);
    set(&dest, "url", js_text(url), context)?;
    set(
        &dest,
        "key",
        key.map_or_else(|| js_text(""), js_text),
        context,
    )?;
    set(
        &dest,
        "id",
        id.map_or_else(|| js_text(""), js_text),
        context,
    )?;
    set(&dest, "index", index as f64, context)?;
    set(&dest, "sameDocument", same_document, context)?;
    set(&dest, "__state", state, context)?;
    Ok(dest)
}

fn nav_result(context: &mut Context, entry: JsObject) -> JsResult<JsValue> {
    let value: JsValue = entry.into();
    let committed = JsPromise::resolve(value.clone(), context)?;
    let finished = JsPromise::resolve(value, context)?;
    let result = native::object(context);
    set(&result, "committed", committed, context)?;
    set(&result, "finished", finished, context)?;
    Ok(result.into())
}

fn abort_signal(context: &mut Context) -> JsValue {
    let Ok(ctor) = context
        .global_object()
        .get(js_string!("AbortController"), context)
    else {
        return JsValue::null();
    };
    let Some(ctor) = ctor.as_object() else {
        return JsValue::null();
    };
    let Ok(controller) = ctor.construct(&[], None, context) else {
        return JsValue::null();
    };
    controller
        .get(js_string!("signal"), context)
        .unwrap_or_else(|_| JsValue::null())
}

/// Dispatches a cancelable `NavigateEvent` on `window.navigation`. Answers `true` when the
/// navigation may proceed (`preventDefault()` was not called).
pub fn fire_navigate(
    context: &mut Context,
    url: &str,
    navigation_type: &str,
    same_document: bool,
    hash_change: bool,
    info: JsValue,
) -> JsResult<bool> {
    let nav = context
        .global_object()
        .get(js_string!("navigation"), context)?;
    if nav.is_null_or_undefined() {
        return Ok(true);
    }
    let destination = make_destination(
        context,
        url,
        same_document,
        -1,
        None,
        None,
        JsValue::undefined(),
    )?;
    let signal = abort_signal(context);
    let init = [
        ("bubbles", false.into()),
        ("cancelable", true.into()),
        ("navigationType", js_text(navigation_type)),
        ("destination", destination.into()),
        ("canIntercept", same_document.into()),
        ("userInitiated", false.into()),
        ("hashChange", hash_change.into()),
        ("signal", signal),
        ("formData", JsValue::null()),
        ("downloadRequest", JsValue::null()),
        ("info", info),
        ("hasUAVisualTransition", false.into()),
    ];
    let (allowed, _) =
        super::events::fire_event(context, &nav, "NavigateEvent", "navigate", &init, true)?;
    Ok(allowed)
}

const ENTRY_METHODS: &[Method] = &[("getState", 0, |this, _, cx| {
    let state = get(this, "__state", cx)?;
    Ok(if state.is_null() {
        JsValue::undefined()
    } else {
        state
    })
})];

const DEST_METHODS: &[Method] = &[("getState", 0, |this, _, cx| get(this, "__state", cx))];

const NAVIGATE_EVENT_METHODS: &[Method] = &[
    ("intercept", 0, |_, _, _| Ok(JsValue::undefined())),
    ("scroll", 0, |_, _, _| Ok(JsValue::undefined())),
];

const NAVIGATION_METHODS: &[Method] = &[
    ("entries", 0, |_, _, cx| {
        let items: Vec<(JsValue, String)> = shared(cx).borrow().history.clone();
        let mut out = Vec::with_capacity(items.len());
        for (index, (state, url)) in items.into_iter().enumerate() {
            out.push(make_entry(cx, index, &url, state)?.into());
        }
        Ok(native::array(cx, out))
    }),
    ("updateCurrentEntry", 1, |_, args, cx| {
        let options = arg(args, 0);
        let state = get(&options, "state", cx)?;
        let shared = shared(cx);
        let mut shared = shared.borrow_mut();
        let at = shared.history_at;
        if let Some(slot) = shared.history.get_mut(at) {
            slot.0 = state;
        }
        Ok(JsValue::undefined())
    }),
    ("navigate", 1, |_, args, cx| {
        let href = arg_text(args, 0, cx)?;
        let options = arg(args, 1);
        let history = get(&options, "history", cx)?;
        let replace = !history.is_null_or_undefined() && text_of(&history, cx)? == "replace";
        super::window::navigate(cx, &href, replace)?;
        let entry = current_entry(cx)?;
        nav_result(cx, entry)
    }),
    ("reload", 0, |_, args, cx| {
        let options = arg(args, 0);
        let info = get(&options, "info", cx)?;
        let url = shared(cx).borrow().url.to_string();
        let source = super::window::script_source(cx);
        if fire_navigate(cx, &url, "reload", false, false, info)? {
            let shared = shared(cx);
            let mut shared = shared.borrow_mut();
            shared.requests.push_from(crate::Request::Reload, source);
            shared.touch();
        }
        let entry = current_entry(cx)?;
        nav_result(cx, entry)
    }),
    ("traverseTo", 1, |_, args, cx| {
        let key = arg_text(args, 0, cx)?;
        let target = key
            .strip_prefix("nav-key-")
            .and_then(|n| n.parse::<usize>().ok());
        if let Some(target) = target {
            let delta = target as i64 - shared(cx).borrow().history_at as i64;
            if delta != 0 {
                super::window::traverse(cx, delta)?;
            }
        }
        let entry = current_entry(cx)?;
        nav_result(cx, entry)
    }),
    ("back", 0, |_, _, cx| {
        super::window::traverse(cx, -1)?;
        let entry = current_entry(cx)?;
        nav_result(cx, entry)
    }),
    ("forward", 0, |_, _, cx| {
        super::window::traverse(cx, 1)?;
        let entry = current_entry(cx)?;
        nav_result(cx, entry)
    }),
];

const NAVIGATION_ACCESSORS: &[Accessor] = &[
    (
        "currentEntry",
        Some(|_, _, cx| Ok(current_entry(cx)?.into())),
        None,
    ),
    ("transition", Some(|_, _, _| Ok(JsValue::null())), None),
    (
        "canGoBack",
        Some(|_, _, cx| Ok((shared(cx).borrow().history_at > 0).into())),
        None,
    ),
    (
        "canGoForward",
        Some(|_, _, cx| {
            let shared = shared(cx);
            let shared = shared.borrow();
            Ok((shared.history_at + 1 < shared.history.len()).into())
        }),
        None,
    ),
];

pub fn install(context: &mut Context) -> JsResult<()> {
    let nav_event_proto = crate::state::class_prototype(context, "NavigateEvent");
    super::extend_prototype(context, &nav_event_proto, NAVIGATE_EVENT_METHODS, &[])?;

    webidl_class(
        context,
        WebIdlClass {
            name: "NavigationDestination",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: DEST_METHODS,
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;

    let (_, entry_proto) = webidl_class(
        context,
        WebIdlClass {
            name: "NavigationHistoryEntry",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: ENTRY_METHODS,
            accessors: &[],
            statics: &[],
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(context, &entry_proto, &["dispose"])?;

    let (_, nav_proto) = webidl_class(
        context,
        WebIdlClass {
            name: "Navigation",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: NAVIGATION_METHODS,
            accessors: NAVIGATION_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(context, &nav_proto, NAV_HANDLER_EVENTS)?;

    let navigation = verve::dom_events::host_target_in(nav_proto, NAV_TAG, context.heap_mut());
    context.register_global_property(js_string!("navigation"), navigation, Attribute::all())?;
    Ok(())
}
