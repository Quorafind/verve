//! `chrome.cookies` JS bindings (`get`, `getAll`, `set`, `remove`, `getAllCookieStores`,
//! `onChanged`), strictly gated by both `cookies` API permission and host permissions for every
//! target URL/domain.

use serde_json::Value;
use url::Url;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg};

use crate::api::bridge::{
    ExtensionContext, current_ext, finish_call, js_to_json, json_to_js, make_event, take_callback,
};
use crate::ipc::{CookieFilter, CookieRecord, CookieSetDetails};
use crate::sandbox::ApiPermission;

/// Builds the `chrome.cookies` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("get", 1, cookies_get),
            ("getAll", 1, cookies_get_all),
            ("set", 1, cookies_set),
            ("remove", 1, cookies_remove),
            ("getAllCookieStores", 0, cookies_get_stores),
        ],
    )?;
    obj.set(
        js_string!("onChanged"),
        make_event(context, "cookies.onChanged")?,
        false,
        context,
    )?;
    Ok(obj)
}

fn cookie_permitted(ext: &ExtensionContext, record: &CookieRecord) -> bool {
    let scheme = if record.secure { "https" } else { "http" };
    let host = record.domain.trim_start_matches('.');
    let synthetic = format!("{scheme}://{host}{}", record.path);
    Url::parse(&synthetic).is_ok_and(|u| ext.policy.capabilities.allows_host(&u, None))
}

fn cookies_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Cookies).and_then(|()| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let url_str = json
            .get("url")
            .and_then(Value::as_str)
            .ok_or("cookies.get requires 'url'.")?;
        let name = json
            .get("name")
            .and_then(Value::as_str)
            .ok_or("cookies.get requires 'name'.")?;
        let parsed = Url::parse(url_str).map_err(|e| format!("Invalid cookie URL: {e}"))?;
        ext.require_host(&parsed, None)?;
        let filter = CookieFilter {
            url: Some(url_str.to_owned()),
            name: Some(name.to_owned()),
            store_id: json
                .get("storeId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            ..Default::default()
        };
        let found = ext
            .host
            .cookies_query(&filter)?
            .into_iter()
            .find(|c| cookie_permitted(&ext, c));
        match found {
            Some(c) => {
                let val = serde_json::to_value(&c).map_err(|e| e.to_string())?;
                json_to_js(&val, context).map_err(|e| e.to_string())
            }
            None => Ok(JsValue::null()),
        }
    });
    finish_call(context, cb, outcome)
}

fn cookies_get_all(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Cookies).and_then(|()| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let filter: CookieFilter = if json.is_object() {
            serde_json::from_value(json).map_err(|e| e.to_string())?
        } else {
            CookieFilter::default()
        };
        if let Some(ref url_str) = filter.url {
            let parsed = Url::parse(url_str).map_err(|e| format!("Invalid cookie URL: {e}"))?;
            ext.require_host(&parsed, None)?;
        }
        let filtered: Vec<CookieRecord> = ext
            .host
            .cookies_query(&filter)?
            .into_iter()
            .filter(|c| cookie_permitted(&ext, c))
            .collect();
        let val = serde_json::to_value(&filtered).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}

fn cookies_set(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Cookies).and_then(|()| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let details: CookieSetDetails =
            serde_json::from_value(json).map_err(|e| format!("Invalid cookie details: {e}"))?;
        let parsed = Url::parse(&details.url).map_err(|e| format!("Invalid cookie URL: {e}"))?;
        ext.require_host(&parsed, None)?;
        let saved = ext.host.cookies_set(details)?;
        let val = serde_json::to_value(&saved).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}

fn cookies_remove(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Cookies).and_then(|()| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let url_str = json
            .get("url")
            .and_then(Value::as_str)
            .ok_or("cookies.remove requires 'url'.")?;
        let name = json
            .get("name")
            .and_then(Value::as_str)
            .ok_or("cookies.remove requires 'name'.")?;
        let parsed = Url::parse(url_str).map_err(|e| format!("Invalid cookie URL: {e}"))?;
        ext.require_host(&parsed, None)?;
        match ext.host.cookies_remove(url_str, name)? {
            Some((u, n)) => {
                let val = serde_json::json!({ "url": u, "name": n, "storeId": "0" });
                json_to_js(&val, context).map_err(|e| e.to_string())
            }
            None => Ok(JsValue::null()),
        }
    });
    finish_call(context, cb, outcome)
}

fn cookies_get_stores(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Cookies).and_then(|()| {
        let tab_ids: Vec<u64> = ext
            .host
            .query_tabs(&Default::default())
            .into_iter()
            .map(|t| t.id)
            .collect();
        let val = serde_json::json!([{ "id": "0", "tabIds": tab_ids }]);
        json_to_js(&val, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}
