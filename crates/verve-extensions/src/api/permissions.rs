//! `chrome.permissions` JS bindings (`contains`, `getAll`, `request`, `remove`, `onAdded`,
//! `onRemoved`).

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg};

use crate::api::bridge::{
    current_ext, dispatch_event, finish_call, js_to_json, json_to_js, make_event, take_callback,
};

/// Builds the `chrome.permissions` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("contains", 1, permissions_contains),
            ("getAll", 0, permissions_get_all),
            ("request", 1, permissions_request),
            ("remove", 1, permissions_remove),
        ],
    )?;
    obj.set(
        js_string!("onAdded"),
        make_event(context, "permissions.onAdded")?,
        false,
        context,
    )?;
    obj.set(
        js_string!("onRemoved"),
        make_event(context, "permissions.onRemoved")?,
        false,
        context,
    )?;
    Ok(obj)
}

fn parse_perm_request(val: &Value) -> (Vec<String>, Vec<String>) {
    let permissions = val
        .get("permissions")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let origins = val
        .get("origins")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    (permissions, origins)
}

fn permissions_contains(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let (perms, origins) = parse_perm_request(&json);
        let ok = ext.policy.capabilities.contains(&perms, &origins)?;
        Ok(JsValue::from(ok))
    })();
    finish_call(context, cb, outcome)
}

fn permissions_get_all(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = (|| {
        let snap = ext.policy.capabilities.snapshot();
        let val = serde_json::to_value(&snap).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn permissions_request(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let (perms, origins) = parse_perm_request(&json);
        let added = ext.policy.capabilities.grant_optional(&perms, &origins)?;
        if !added.permissions.is_empty() || !added.origins.is_empty() {
            let ev_val = serde_json::to_value(&added).unwrap_or(Value::Null);
            if let Ok(js_added) = json_to_js(&ev_val, context) {
                dispatch_event(context, "permissions.onAdded", &[js_added]);
            }
        }
        Ok(JsValue::from(true))
    })();
    finish_call(context, cb, outcome)
}

fn permissions_remove(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let (perms, origins) = parse_perm_request(&json);
        let removed = ext.policy.capabilities.remove_optional(&perms, &origins)?;
        let did_remove = !removed.permissions.is_empty() || !removed.origins.is_empty();
        if did_remove {
            let ev_val = serde_json::to_value(&removed).unwrap_or(Value::Null);
            if let Ok(js_removed) = json_to_js(&ev_val, context) {
                dispatch_event(context, "permissions.onRemoved", &[js_removed]);
            }
        }
        Ok(JsValue::from(did_remove))
    })();
    finish_call(context, cb, outcome)
}
