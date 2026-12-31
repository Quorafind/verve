//! Supporting Chrome extension compatibility namespaces (`chrome.commands`, `chrome.windows`,
//! `chrome.webNavigation`, `chrome.privacy`) required by real-world extensions such as uBlock
//! Origin and uBlock Origin Lite.

use serde_json::{Value, json};
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg};

use crate::api::bridge::{
    ExtensionContext, current_ext, finish_call, js_to_json, json_to_js, make_event, take_callback,
};
use crate::ipc::{TabCreateProps, TabQuery};

/// Installs all supporting compatibility namespaces (`commands`, `windows`, `webNavigation`,
/// `privacy`) onto `chrome`.
pub fn install_all(context: &mut Context, chrome: &JsObject) -> JsResult<()> {
    chrome.set(
        js_string!("commands"),
        build_commands(context)?,
        false,
        context,
    )?;
    chrome.set(
        js_string!("windows"),
        build_windows(context)?,
        false,
        context,
    )?;
    chrome.set(
        js_string!("webNavigation"),
        build_web_navigation(context)?,
        false,
        context,
    )?;
    chrome.set(
        js_string!("privacy"),
        build_privacy(context)?,
        false,
        context,
    )?;
    Ok(())
}

/// Builds `chrome.commands`.
pub fn build_commands(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(context, &obj, &[("getAll", 0, commands_get_all)])?;
    obj.set(
        js_string!("onCommand"),
        make_event(context, "commands.onCommand")?,
        false,
        context,
    )?;
    Ok(obj)
}

fn commands_get_all(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let list: Vec<Value> = ext
        .manifest
        .raw
        .get("commands")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .map(|(name, spec)| {
                    json!({
                        "name": name,
                        "description": spec.get("description").and_then(Value::as_str).unwrap_or(""),
                        "shortcut": "",
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let js = json_to_js(&Value::Array(list), context)?;
    finish_call(context, cb, Ok(js))
}

/// Builds `chrome.windows`.
pub fn build_windows(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("get", 2, windows_get_current),
            ("getCurrent", 1, windows_get_current),
            ("getLastFocused", 1, windows_get_current),
            ("getAll", 1, windows_get_all),
            ("create", 1, windows_create),
            ("update", 2, windows_update),
        ],
    )?;
    obj.set(
        js_string!("WINDOW_ID_NONE"),
        JsValue::from(-1),
        false,
        context,
    )?;
    obj.set(
        js_string!("WINDOW_ID_CURRENT"),
        JsValue::from(-2),
        false,
        context,
    )?;
    for (prop, key) in [
        ("onCreated", "windows.onCreated"),
        ("onRemoved", "windows.onRemoved"),
        ("onFocusChanged", "windows.onFocusChanged"),
    ] {
        obj.set(js_string!(prop), make_event(context, key)?, false, context)?;
    }
    Ok(obj)
}

fn default_window_json(ext: &ExtensionContext) -> Value {
    let tabs = ext.host.query_tabs(&TabQuery::default());
    json!({
        "id": 1,
        "focused": true,
        "top": 0,
        "left": 0,
        "width": 1280,
        "height": 800,
        "incognito": false,
        "type": "normal",
        "state": "normal",
        "tabs": tabs,
    })
}

fn windows_get_current(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let win = default_window_json(&ext);
    let js = json_to_js(&win, context)?;
    finish_call(context, cb, Ok(js))
}

fn windows_get_all(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let list = Value::Array(vec![default_window_json(&ext)]);
    let js = json_to_js(&list, context)?;
    finish_call(context, cb, Ok(js))
}

fn windows_create(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let url = json
            .get("url")
            .and_then(|v| v.as_str().or_else(|| v.as_array()?.first()?.as_str()))
            .map(str::to_owned);
        let tab = ext.host.create_tab(TabCreateProps {
            url,
            active: Some(true),
            window_id: Some(1),
            ..Default::default()
        })?;
        let win = json!({
            "id": tab.window_id,
            "focused": true,
            "incognito": false,
            "type": json.get("type").and_then(Value::as_str).unwrap_or("normal"),
            "state": "normal",
            "tabs": [tab],
        });
        json_to_js(&win, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn windows_update(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let win = default_window_json(&ext);
    let js = json_to_js(&win, context)?;
    finish_call(context, cb, Ok(js))
}

/// Builds `chrome.webNavigation`.
pub fn build_web_navigation(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("getFrame", 1, webnav_get_frame),
            ("getAllFrames", 1, webnav_get_all_frames),
        ],
    )?;
    for (prop, key) in [
        ("onBeforeNavigate", "webNavigation.onBeforeNavigate"),
        ("onCommitted", "webNavigation.onCommitted"),
        ("onDOMContentLoaded", "webNavigation.onDOMContentLoaded"),
        ("onCompleted", "webNavigation.onCompleted"),
        (
            "onCreatedNavigationTarget",
            "webNavigation.onCreatedNavigationTarget",
        ),
        ("onErrorOccurred", "webNavigation.onErrorOccurred"),
        (
            "onHistoryStateUpdated",
            "webNavigation.onHistoryStateUpdated",
        ),
        (
            "onReferenceFragmentUpdated",
            "webNavigation.onReferenceFragmentUpdated",
        ),
    ] {
        obj.set(js_string!(prop), make_event(context, key)?, false, context)?;
    }
    Ok(obj)
}

fn webnav_get_frame(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let spec = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let tab_id = spec.get("tabId").and_then(Value::as_u64).unwrap_or(0);
        let frame_id = spec.get("frameId").and_then(Value::as_i64).unwrap_or(0);
        if frame_id != 0 {
            return Ok(JsValue::null());
        }
        let Some(tab) = ext.host.tab_by_id(tab_id) else {
            return Ok(JsValue::null());
        };
        let frame = json!({
            "errorOccurred": false,
            "parentFrameId": -1,
            "url": tab.url.unwrap_or_else(|| "about:blank".to_owned()),
            "documentId": format!("doc-{tab_id}-0"),
            "documentLifecycle": "active",
            "frameType": "outermost_frame",
        });
        json_to_js(&frame, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

fn webnav_get_all_frames(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let spec = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let tab_id = spec.get("tabId").and_then(Value::as_u64).unwrap_or(0);
        let list = match ext.host.tab_by_id(tab_id) {
            Some(tab) => vec![json!({
                "frameId": 0,
                "parentFrameId": -1,
                "errorOccurred": false,
                "url": tab.url.unwrap_or_else(|| "about:blank".to_owned()),
                "documentId": format!("doc-{tab_id}-0"),
                "documentLifecycle": "active",
                "frameType": "outermost_frame",
            })],
            None => Vec::new(),
        };
        json_to_js(&Value::Array(list), context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}

/// Builds `chrome.privacy` (`network`, `websites`, `services` ChromeSetting containers).
pub fn build_privacy(context: &mut Context) -> JsResult<JsObject> {
    let root = native::object(context);

    let network = native::object(context);
    for (name, val) in [
        ("networkPredictionEnabled", Value::Bool(true)),
        (
            "webRTCIPHandlingPolicy",
            Value::String("default".to_owned()),
        ),
    ] {
        network.set(
            js_string!(name),
            build_chrome_setting(context, val)?,
            false,
            context,
        )?;
    }
    root.set(js_string!("network"), network, false, context)?;

    let websites = native::object(context);
    for name in [
        "hyperlinkAuditingEnabled",
        "thirdPartyCookiesAllowed",
        "referrersEnabled",
        "doNotTrackEnabled",
    ] {
        websites.set(
            js_string!(name),
            build_chrome_setting(context, Value::Bool(true))?,
            false,
            context,
        )?;
    }
    root.set(js_string!("websites"), websites, false, context)?;

    let services = native::object(context);
    root.set(js_string!("services"), services, false, context)?;
    Ok(root)
}

fn build_chrome_setting(context: &mut Context, default_val: Value) -> JsResult<JsObject> {
    let obj = native::object(context);
    let get_fn = native::closure(
        context,
        "get",
        1,
        |_, args, val: &crate::api::bridge::Capture<Value>, cx| {
            let (_, cb) = take_callback(args);
            let res = json!({
                "value": val.0,
                "levelOfControl": "controllable_by_this_extension",
            });
            let js = json_to_js(&res, cx)?;
            finish_call(cx, cb, Ok(js))
        },
        crate::api::bridge::Capture(default_val),
    );
    let noop_fn = native::function(context, "set", 1, |_, args, cx| {
        let (_, cb) = take_callback(args);
        finish_call(cx, cb, Ok(JsValue::undefined()))
    });
    obj.set(js_string!("get"), get_fn, false, context)?;
    obj.set(js_string!("set"), noop_fn.clone(), false, context)?;
    obj.set(js_string!("clear"), noop_fn, false, context)?;
    obj.set(
        js_string!("onChange"),
        make_event(context, "privacy.onChange")?,
        false,
        context,
    )?;
    Ok(obj)
}

/// Builds `chrome.dom` (`openOrClosedShadowRoot`), exposed to both content scripts and extension
/// pages.
pub fn build_dom(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[("openOrClosedShadowRoot", 1, dom_open_or_closed_shadow_root)],
    )?;
    Ok(obj)
}

fn dom_open_or_closed_shadow_root(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let Some(el) = arg(args, 0).as_object() else {
        return Ok(JsValue::null());
    };
    let root = el.get(js_string!("shadowRoot"), context)?;
    if root.is_undefined() {
        Ok(JsValue::null())
    } else {
        Ok(root)
    }
}

/// Builds `chrome.fontSettings` (`getFontList`), gated by the `"fontSettings"` manifest
/// permission.
pub fn build_font_settings(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[("getFontList", 0, font_settings_get_font_list)],
    )?;
    Ok(obj)
}

fn font_settings_get_font_list(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = (|| {
        ext.require_api(crate::sandbox::ApiPermission::FontSettings)?;
        let fonts = json!([
            { "fontId": "Arial", "displayName": "Arial" },
            { "fontId": "Courier New", "displayName": "Courier New" },
            { "fontId": "Georgia", "displayName": "Georgia" },
            { "fontId": "Helvetica", "displayName": "Helvetica" },
            { "fontId": "Inter", "displayName": "Inter" },
            { "fontId": "Menlo", "displayName": "Menlo" },
            { "fontId": "Roboto", "displayName": "Roboto" },
            { "fontId": "SF Pro", "displayName": "SF Pro" },
            { "fontId": "Times New Roman", "displayName": "Times New Roman" },
            { "fontId": "Verdana", "displayName": "Verdana" },
            { "fontId": "sans-serif", "displayName": "sans-serif" },
            { "fontId": "serif", "displayName": "serif" },
            { "fontId": "monospace", "displayName": "monospace" },
        ]);
        json_to_js(&fonts, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}
