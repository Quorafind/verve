//! `chrome.tabs` JS bindings (`query`, `get`, `create`, `update`, `remove`, `reload`, `duplicate`,
//! `sendMessage`, `connect`, legacy MV2 `insertCSS`/`removeCSS`/`executeScript`, and tab events).

use serde_json::Value;
use url::Url;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, text_of};

use crate::api::bridge::{
    ExtensionContext, current_ext, finish_call, js_to_json, json_to_js, make_event,
    make_port_object, take_callback,
};
use crate::ipc::{
    CssInjection, DynamicScriptInjection, PortDescriptor, TabCreateProps, TabQuery, TabSnapshot,
    TabUpdateProps,
};
use crate::manifest::ExecutionWorld;
use crate::sandbox::ApiPermission;

/// Builds the `chrome.tabs` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("query", 1, tabs_query),
            ("get", 1, tabs_get),
            ("create", 1, tabs_create),
            ("update", 2, tabs_update),
            ("remove", 1, tabs_remove),
            ("reload", 2, tabs_reload),
            ("duplicate", 1, tabs_duplicate),
            ("sendMessage", 2, tabs_send_message),
            ("connect", 2, tabs_connect),
            ("insertCSS", 2, tabs_insert_css),
            ("removeCSS", 2, tabs_remove_css),
            ("executeScript", 2, tabs_execute_script),
        ],
    )?;
    obj.set(js_string!("TAB_ID_NONE"), JsValue::from(-1), false, context)?;
    obj.set(
        js_string!("onCreated"),
        make_event(context, "tabs.onCreated")?,
        false,
        context,
    )?;
    obj.set(
        js_string!("onUpdated"),
        make_event(context, "tabs.onUpdated")?,
        false,
        context,
    )?;
    obj.set(
        js_string!("onRemoved"),
        make_event(context, "tabs.onRemoved")?,
        false,
        context,
    )?;
    obj.set(
        js_string!("onActivated"),
        make_event(context, "tabs.onActivated")?,
        false,
        context,
    )?;
    obj.set(
        js_string!("onReplaced"),
        make_event(context, "tabs.onReplaced")?,
        false,
        context,
    )?;
    Ok(obj)
}

fn sanitize_tab(ext: &ExtensionContext, tab: TabSnapshot) -> TabSnapshot {
    let visible = tab
        .url
        .as_deref()
        .and_then(|u| Url::parse(u).ok())
        .is_some_and(|u| {
            ext.policy
                .capabilities
                .can_read_tab_metadata(&u, Some(tab.id))
        });
    if visible { tab } else { tab.redacted() }
}

fn tabs_query(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let query = parse_tab_query(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let tabs: Vec<TabSnapshot> = ext
            .host
            .query_tabs(&query)
            .into_iter()
            .map(|t| sanitize_tab(&ext, t))
            .collect();
        let val = serde_json::to_value(&tabs).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let tab_id = parse_tab_id(&arg(rest, 0), context)?;
        let tab = ext
            .host
            .tab_by_id(tab_id)
            .ok_or_else(|| format!("No tab with id {tab_id}."))?;
        let safe = sanitize_tab(&ext, tab);
        let val = serde_json::to_value(&safe).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_create(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let raw = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let props: TabCreateProps = if raw.is_object() {
            serde_json::from_value(raw).map_err(|e| e.to_string())?
        } else {
            TabCreateProps::default()
        };
        if let Some(ref url_str) = props.url
            && let Ok(parsed) = Url::parse(url_str)
            && crate::sandbox::capability::is_restricted_browser_url(&parsed)
        {
            return Err(format!("Cannot open restricted URL '{url_str}'."));
        }
        let tab = ext.host.create_tab(props)?;
        let safe = sanitize_tab(&ext, tab);
        let val = serde_json::to_value(&safe).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_update(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let (tab_id, props_val) = if rest.len() >= 2 && rest[0].is_number() {
            (parse_tab_id(&rest[0], context)?, rest[1].clone())
        } else {
            (active_tab_id(&ext)?, arg(rest, 0))
        };
        let raw = js_to_json(&props_val, context).map_err(|e| e.to_string())?;
        let props: TabUpdateProps = serde_json::from_value(raw).map_err(|e| e.to_string())?;
        if let Some(ref url_str) = props.url
            && let Ok(parsed) = Url::parse(url_str)
            && crate::sandbox::capability::is_restricted_browser_url(&parsed)
        {
            return Err(format!(
                "Cannot navigate tab to restricted URL '{url_str}'."
            ));
        }
        let tab = ext.host.update_tab(tab_id, props)?;
        let safe = sanitize_tab(&ext, tab);
        let val = serde_json::to_value(&safe).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_remove(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let first = arg(rest, 0);
        let ids = if first.as_object().is_some_and(|o| o.is_array()) {
            let list = native::list_of(&first, context).map_err(|e| e.to_string())?;
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                out.push(parse_tab_id(&item, context)?);
            }
            out
        } else {
            vec![parse_tab_id(&first, context)?]
        };
        ext.host.remove_tabs(&ids)?;
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_reload(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let (tab_id, props) = if !rest.is_empty() && rest[0].is_number() {
            (parse_tab_id(&rest[0], context)?, arg(rest, 1))
        } else {
            (active_tab_id(&ext)?, arg(rest, 0))
        };
        let bypass = props
            .as_object()
            .and_then(|o| o.get(js_string!("bypassCache"), context).ok())
            .and_then(|v| v.as_boolean())
            .unwrap_or(false);
        ext.host.reload_tab(tab_id, bypass)?;
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_duplicate(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let tab_id = parse_tab_id(&arg(rest, 0), context)?;
        let tab = ext.host.duplicate_tab(tab_id)?;
        let safe = sanitize_tab(&ext, tab);
        let val = serde_json::to_value(&safe).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_send_message(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let tab_id = parse_tab_id(&arg(rest, 0), context)?;
        let payload = js_to_json(&arg(rest, 1), context).map_err(|e| e.to_string())?;
        let reply = ext
            .router
            .send_tab_message(&ext.id, tab_id, ext.sender.clone(), payload)?;
        json_to_js(&reply, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_connect(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let tab_id = parse_tab_id(&arg(args, 0), context).map_err(native::error)?;
    let mut name = String::new();
    if let Some(obj) = arg(args, 1).as_object() {
        let n = obj.get(js_string!("name"), context)?;
        if !n.is_undefined() {
            name = text_of(&n, context)?;
        }
    }
    let descriptor = PortDescriptor {
        port_id: ext.allocate_port_id(),
        extension_id: ext.id.clone(),
        name,
        sender: ext.sender.clone(),
    };
    let port = make_port_object(context, &descriptor)?;
    ext.router
        .open_port(Some(tab_id), descriptor)
        .map_err(native::error)?;
    Ok(port.into())
}

fn tabs_insert_css(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let (tab_id, details) = split_optional_tab_arg(&ext, rest, context)?;
        require_tab_host_access(&ext, tab_id)?;
        let (key, css) = extract_css_source(&ext, &details, context)?;
        ext.host.insert_css_in_tab(
            tab_id,
            CssInjection {
                extension_id: ext.id.clone(),
                key,
                css,
                user_origin: false,
            },
        )?;
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_remove_css(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let (tab_id, details) = split_optional_tab_arg(&ext, rest, context)?;
        require_tab_host_access(&ext, tab_id)?;
        let (key, _) = extract_css_source(&ext, &details, context)?;
        ext.host.remove_css_in_tab(tab_id, &ext.id, &key)?;
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn tabs_execute_script(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let (tab_id, details) = split_optional_tab_arg(&ext, rest, context)?;
        require_tab_host_access(&ext, tab_id)?;
        let json = js_to_json(&details, context).map_err(|e| e.to_string())?;
        let mut files = Vec::new();
        if let Some(file) = json.get("file").and_then(Value::as_str) {
            let src = ext.vfs.read_utf8(file).map_err(|e| e.to_string())?;
            files.push((file.to_owned(), src));
        } else if let Some(code) = json.get("code").and_then(Value::as_str) {
            files.push(("inline.js".to_owned(), code.to_owned()));
        } else {
            return Err("tabs.executeScript requires 'file' or 'code'.".to_owned());
        }
        let injection = DynamicScriptInjection {
            extension_id: ext.id.clone(),
            manifest_raw: ext.manifest.raw.clone(),
            permissions: ext.policy.capabilities.snapshot().permissions,
            world: ExecutionWorld::Isolated,
            files,
            func_source: None,
            args: Vec::new(),
            ui_locale: ext.i18n.ui_language().to_owned(),
            i18n_messages: ext.i18n.resolved_messages(),
        };
        let results = ext.host.execute_script_in_tab(tab_id, injection)?;
        json_to_js(&Value::Array(results), context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn split_optional_tab_arg(
    ext: &ExtensionContext,
    rest: &[JsValue],
    context: &mut Context,
) -> Result<(u64, JsValue), String> {
    if rest.len() >= 2 && rest[0].is_number() {
        Ok((parse_tab_id(&rest[0], context)?, rest[1].clone()))
    } else {
        Ok((active_tab_id(ext)?, arg(rest, 0)))
    }
}

fn extract_css_source(
    ext: &ExtensionContext,
    details: &JsValue,
    context: &mut Context,
) -> Result<(String, String), String> {
    let json = js_to_json(details, context).map_err(|e| e.to_string())?;
    if let Some(file) = json.get("file").and_then(Value::as_str) {
        let css = ext.vfs.read_utf8(file).map_err(|e| e.to_string())?;
        return Ok((file.to_owned(), css));
    }
    if let Some(code) = json.get("code").and_then(Value::as_str) {
        return Ok((format!("inline:{}", code.len()), code.to_owned()));
    }
    Err("CSS operation requires 'file' or 'code'.".to_owned())
}

pub(crate) fn require_tab_host_access(ext: &ExtensionContext, tab_id: u64) -> Result<(), String> {
    let tab = ext
        .host
        .tab_by_id(tab_id)
        .ok_or_else(|| format!("No tab with id {tab_id}."))?;
    let raw_url = tab
        .url
        .as_deref()
        .ok_or_else(|| format!("Tab {tab_id} has no injectable URL."))?;
    let parsed = Url::parse(raw_url).map_err(|e| format!("Invalid tab URL: {e}"))?;
    if parsed.scheme() == "chrome-extension" {
        return Err("Cannot access a chrome-extension:// URL.".to_owned());
    }
    ext.require_host(&parsed, Some(tab_id))
}

pub(crate) fn parse_tab_id(val: &JsValue, context: &mut Context) -> Result<u64, String> {
    let num = val.to_number(context).map_err(|e| e.to_string())?;
    if !num.is_finite() || num < 0.0 {
        return Err("Invalid tabId.".to_owned());
    }
    Ok(num as u64)
}

fn active_tab_id(ext: &ExtensionContext) -> Result<u64, String> {
    ext.host
        .query_tabs(&TabQuery {
            active: Some(true),
            ..Default::default()
        })
        .first()
        .map(|t| t.id)
        .ok_or_else(|| "No active tab available.".to_owned())
}

fn parse_tab_query(val: &JsValue, context: &mut Context) -> JsResult<TabQuery> {
    if val.is_null_or_undefined() {
        return Ok(TabQuery::default());
    }
    let json = js_to_json(val, context)?;
    let Some(obj) = json.as_object() else {
        return Ok(TabQuery::default());
    };
    let mut url_list = Vec::new();
    match obj.get("url") {
        Some(Value::String(s)) => url_list.push(s.clone()),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    url_list.push(s.to_owned());
                }
            }
        }
        _ => {}
    }
    let _ = ApiPermission::Tabs;
    Ok(TabQuery {
        active: obj.get("active").and_then(Value::as_bool),
        pinned: obj.get("pinned").and_then(Value::as_bool),
        audible: obj.get("audible").and_then(Value::as_bool),
        discarded: obj.get("discarded").and_then(Value::as_bool),
        status: obj.get("status").and_then(Value::as_str).map(str::to_owned),
        title: obj.get("title").and_then(Value::as_str).map(str::to_owned),
        url: url_list,
        window_id: obj.get("windowId").and_then(Value::as_u64),
        current_window: obj.get("currentWindow").and_then(Value::as_bool),
        index: obj.get("index").and_then(Value::as_u64).map(|n| n as usize),
    })
}
