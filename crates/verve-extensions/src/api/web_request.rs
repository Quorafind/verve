//! `chrome.webRequest` JS bindings (`onBeforeRequest`, `onBeforeSendHeaders`, `onSendHeaders`,
//! `onHeadersReceived`, `onResponseStarted`, `onCompleted`, `onErrorOccurred`).
//!
//! Enforces `webRequest` permission (and `webRequestBlocking` whenever `"blocking"` appears in
//! `extraInfoSpec`) and parses URL filter + resource type filters cleanly.

use serde_json::Value;
use verve::boa_engine::heap::HeapObj;
use verve::boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};
use verve::native::{self, arg, closure, type_error};

use crate::api::bridge::{Capture, WebRequestSubscription, current_ext, js_to_json, with_bridge};
use crate::match_pattern::MatchPatternSet;
use crate::sandbox::ApiPermission;

const EVENTS: &[(&str, &str)] = &[
    ("onBeforeRequest", "webRequest.onBeforeRequest"),
    ("onBeforeSendHeaders", "webRequest.onBeforeSendHeaders"),
    ("onSendHeaders", "webRequest.onSendHeaders"),
    ("onHeadersReceived", "webRequest.onHeadersReceived"),
    ("onResponseStarted", "webRequest.onResponseStarted"),
    ("onCompleted", "webRequest.onCompleted"),
    ("onErrorOccurred", "webRequest.onErrorOccurred"),
];

/// Builds the `chrome.webRequest` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    for &(prop, event_name) in EVENTS {
        obj.set(
            JsString::from(prop),
            make_web_request_event(context, event_name)?,
            false,
            context,
        )?;
    }
    Ok(obj)
}

fn make_web_request_event(context: &mut Context, event_name: &'static str) -> JsResult<JsObject> {
    let ev = native::object(context);
    let add = closure(context, "addListener", 3, web_req_add, Capture(event_name));
    let remove = closure(
        context,
        "removeListener",
        1,
        web_req_remove,
        Capture(event_name),
    );
    let has = closure(context, "hasListener", 1, web_req_has, Capture(event_name));
    let has_any = closure(
        context,
        "hasListeners",
        0,
        web_req_has_any,
        Capture(event_name),
    );
    ev.set(js_string!("addListener"), add, false, context)?;
    ev.set(js_string!("removeListener"), remove, false, context)?;
    ev.set(js_string!("hasListener"), has, false, context)?;
    ev.set(js_string!("hasListeners"), has_any, false, context)?;
    Ok(ev)
}

fn web_req_add(
    _: &JsValue,
    args: &[JsValue],
    name: &Capture<&'static str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(cx)?;
    ext.require_api(ApiPermission::WebRequest)
        .map_err(native::error)?;
    let Some(callback) = arg(args, 0).as_object().filter(|o| o.is_callable()) else {
        return Err(type_error("webRequest listener must be a function."));
    };
    let filter_json = js_to_json(&arg(args, 1), cx)?;
    let urls_raw: Vec<String> = filter_json
        .get("urls")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .ok_or_else(|| type_error("webRequest filter must specify 'urls'."))?;
    let urls = MatchPatternSet::parse_all(&urls_raw).map_err(native::error)?;
    let types: Vec<String> = filter_json
        .get("types")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let extra = js_to_json(&arg(args, 2), cx)?;
    let blocking = extra
        .as_array()
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("blocking")));
    if blocking {
        ext.require_api(ApiPermission::WebRequestBlocking)
            .map_err(native::error)?;
    }
    let listener_index = with_bridge(cx, |bridge| {
        let mut events = bridge.events.borrow_mut();
        let list = events.entry(name.0.to_owned()).or_default();
        let idx = list.len();
        list.push(HeapObj::from_js_object(callback.clone()));
        idx
    })
    .unwrap_or(0);
    ext.web_request
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(WebRequestSubscription {
            event_name: name.0.to_owned(),
            urls,
            types,
            blocking,
            listener_index,
        });
    Ok(JsValue::undefined())
}

fn web_req_remove(
    _: &JsValue,
    args: &[JsValue],
    name: &Capture<&'static str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(cx)?;
    if let Some(callback) = arg(args, 0).as_object() {
        let removed_idx = with_bridge(cx, |bridge| {
            let mut events = bridge.events.borrow_mut();
            let list = events.get_mut(name.0)?;
            let pos = list
                .iter()
                .position(|h| JsObject::equals(&h.to_js_object(), &callback))?;
            list.remove(pos);
            Some(pos)
        })
        .flatten();
        if let Some(idx) = removed_idx {
            ext.web_request
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|s| !(s.event_name == name.0 && s.listener_index == idx));
        }
    }
    Ok(JsValue::undefined())
}

fn web_req_has(
    _: &JsValue,
    args: &[JsValue],
    name: &Capture<&'static str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let found = arg(args, 0)
        .as_object()
        .and_then(|cb| {
            with_bridge(cx, |bridge| {
                bridge.events.borrow().get(name.0).is_some_and(|list| {
                    list.iter()
                        .any(|h| JsObject::equals(&h.to_js_object(), &cb))
                })
            })
        })
        .unwrap_or(false);
    Ok(JsValue::from(found))
}

fn web_req_has_any(
    _: &JsValue,
    _: &[JsValue],
    name: &Capture<&'static str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let any = with_bridge(cx, |bridge| {
        bridge
            .events
            .borrow()
            .get(name.0)
            .is_some_and(|list| !list.is_empty())
    })
    .unwrap_or(false);
    Ok(JsValue::from(any))
}
