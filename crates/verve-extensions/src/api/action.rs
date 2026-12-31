//! `chrome.action` (and MV2 `chrome.browserAction` / `chrome.pageAction`) JS bindings.

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, js_text};

use crate::api::bridge::{current_ext, finish_call, js_to_json, make_event, take_callback};

/// Builds the `chrome.action` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("setTitle", 1, action_set_title),
            ("getTitle", 1, action_get_title),
            ("setBadgeText", 1, action_set_badge_text),
            ("getBadgeText", 1, action_get_badge_text),
            ("setBadgeBackgroundColor", 1, action_set_badge_bg),
            ("getBadgeBackgroundColor", 1, action_get_badge_bg),
            ("setBadgeTextColor", 1, action_set_badge_fg),
            ("getBadgeTextColor", 1, action_get_badge_fg),
            ("setIcon", 1, action_set_icon),
            ("setPopup", 1, action_set_popup),
            ("getPopup", 1, action_get_popup),
            ("enable", 1, action_enable),
            ("disable", 1, action_disable),
            ("isEnabled", 1, action_is_enabled),
        ],
    )?;
    obj.set(
        js_string!("onClicked"),
        make_event(context, "action.onClicked")?,
        false,
        context,
    )?;
    Ok(obj)
}

fn tab_id_field(val: &Value) -> Option<u64> {
    val.get("tabId").and_then(Value::as_u64)
}

fn parse_color_value(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) if arr.len() >= 3 => {
            let r = arr[0].as_u64().unwrap_or(0);
            let g = arr[1].as_u64().unwrap_or(0);
            let b = arr[2].as_u64().unwrap_or(0);
            let a = arr.get(3).and_then(Value::as_u64).unwrap_or(255);
            format!("rgba({r},{g},{b},{:.2})", a as f64 / 255.0)
        }
        _ => "#4688F1".to_owned(),
    }
}

fn action_set_title(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let title = json
            .get("title")
            .and_then(Value::as_str)
            .ok_or("action.setTitle requires 'title'.")?
            .to_owned();
        let tab_id = tab_id_field(&json);
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update(tab_id, |s| s.title = title);
        ext.host.on_action_changed(&ext.id, tab_id, &state);
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn action_get_title(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .effective(tab_id_field(&json));
        Ok(js_text(&state.title))
    })();
    finish_call(context, cb, outcome)
}

fn action_set_badge_text(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let text = json
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let tab_id = tab_id_field(&json);
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update(tab_id, |s| s.badge_text = text);
        ext.host.on_action_changed(&ext.id, tab_id, &state);
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn action_get_badge_text(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .effective(tab_id_field(&json));
        Ok(js_text(&state.badge_text))
    })();
    finish_call(context, cb, outcome)
}

fn action_set_badge_bg(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let color = json
            .get("color")
            .map(parse_color_value)
            .ok_or("setBadgeBackgroundColor requires 'color'.")?;
        let tab_id = tab_id_field(&json);
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update(tab_id, |s| s.badge_background_color = color);
        ext.host.on_action_changed(&ext.id, tab_id, &state);
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn action_get_badge_bg(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .effective(tab_id_field(&json));
        Ok(js_text(&state.badge_background_color))
    })();
    finish_call(context, cb, outcome)
}

fn action_set_badge_fg(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let color = json
            .get("color")
            .map(parse_color_value)
            .ok_or("setBadgeTextColor requires 'color'.")?;
        let tab_id = tab_id_field(&json);
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update(tab_id, |s| s.badge_text_color = color);
        ext.host.on_action_changed(&ext.id, tab_id, &state);
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn action_get_badge_fg(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .effective(tab_id_field(&json));
        Ok(js_text(&state.badge_text_color))
    })();
    finish_call(context, cb, outcome)
}

fn action_set_icon(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (_, cb) = take_callback(args);
    finish_call(context, cb, Ok(JsValue::undefined()))
}

fn action_set_popup(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let popup = json
            .get("popup")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let tab_id = tab_id_field(&json);
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .update(tab_id, |s| s.popup = popup);
        ext.host.on_action_changed(&ext.id, tab_id, &state);
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn action_get_popup(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let state = ext
            .actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .effective(tab_id_field(&json));
        Ok(js_text(&state.popup))
    })();
    finish_call(context, cb, outcome)
}

fn action_enable(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    set_enabled_state(args, true, context)
}

fn action_disable(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    set_enabled_state(args, false, context)
}

fn set_enabled_state(args: &[JsValue], enabled: bool, context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let tab_id = arg(rest, 0)
        .as_number()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n as u64);
    let state = ext
        .actions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .update(tab_id, |s| s.enabled = enabled);
    ext.host.on_action_changed(&ext.id, tab_id, &state);
    finish_call(context, cb, Ok(JsValue::undefined()))
}

fn action_is_enabled(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let tab_id = arg(rest, 0)
        .as_number()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n as u64);
    let enabled = ext
        .actions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .effective(tab_id)
        .enabled;
    finish_call(context, cb, Ok(JsValue::from(enabled)))
}
