//! `chrome.alarms` JS bindings (`create`, `get`, `getAll`, `clear`, `clearAll`, `onAlarm`).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, text_of};

use crate::api::bridge::{
    AlarmEntry, current_ext, finish_call, js_to_json, json_to_js, make_event, take_callback,
};
use crate::ipc::AlarmInfo;
use crate::sandbox::ApiPermission;

/// Builds the `chrome.alarms` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("create", 2, alarms_create),
            ("get", 1, alarms_get),
            ("getAll", 0, alarms_get_all),
            ("clear", 1, alarms_clear),
            ("clearAll", 0, alarms_clear_all),
        ],
    )?;
    obj.set(
        js_string!("onAlarm"),
        make_event(context, "alarms.onAlarm")?,
        false,
        context,
    )?;
    Ok(obj)
}

fn alarms_create(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Alarms).and_then(|()| {
        let (name, info_val) = if rest.len() >= 2 && rest[0].is_string() {
            (
                text_of(&rest[0], context).map_err(|e| e.to_string())?,
                rest[1].clone(),
            )
        } else {
            (String::new(), arg(rest, 0))
        };
        let json = js_to_json(&info_val, context).map_err(|e| e.to_string())?;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
        let period_min = json.get("periodInMinutes").and_then(Value::as_f64);
        let delay_ms = if let Some(when) = json.get("when").and_then(Value::as_f64) {
            (when - now_ms).max(0.0)
        } else if let Some(delay_min) = json.get("delayInMinutes").and_then(Value::as_f64) {
            (delay_min * 60_000.0).max(0.0)
        } else if let Some(period) = period_min {
            (period * 60_000.0).max(0.0)
        } else {
            return Err(
                "alarms.create requires when, delayInMinutes, or periodInMinutes.".to_owned(),
            );
        };
        let mut guard = ext.alarms.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(&name) && guard.len() >= ext.policy.quota.max_alarms {
            return Err(format!(
                "Maximum alarm count ({}) exceeded.",
                ext.policy.quota.max_alarms
            ));
        }
        let delay = Duration::from_secs_f64((delay_ms / 1000.0).max(0.0));
        let period = period_min.map(|m| Duration::from_secs_f64((m * 60.0).max(0.001)));
        let info = AlarmInfo {
            name: name.clone(),
            scheduled_time: now_ms + delay_ms,
            period_in_minutes: period_min,
        };
        guard.insert(
            name,
            AlarmEntry {
                info,
                next_fire: Instant::now() + delay,
                period,
            },
        );
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn alarms_get(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Alarms).and_then(|()| {
        let name = if rest.is_empty() || rest[0].is_null_or_undefined() {
            String::new()
        } else {
            text_of(&rest[0], context).map_err(|e| e.to_string())?
        };
        let guard = ext.alarms.lock().unwrap_or_else(|e| e.into_inner());
        match guard.get(&name) {
            Some(entry) => {
                let val = serde_json::to_value(&entry.info).map_err(|e| e.to_string())?;
                json_to_js(&val, context).map_err(|e| e.to_string())
            }
            None => Ok(JsValue::undefined()),
        }
    });
    finish_call(context, cb, outcome)
}

fn alarms_get_all(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Alarms).and_then(|()| {
        let list: Vec<AlarmInfo> = ext
            .alarms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|e| e.info.clone())
            .collect();
        let val = serde_json::to_value(&list).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}

fn alarms_clear(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Alarms).and_then(|()| {
        let name = if rest.is_empty() || rest[0].is_null_or_undefined() {
            String::new()
        } else {
            text_of(&rest[0], context).map_err(|e| e.to_string())?
        };
        let existed = ext
            .alarms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&name)
            .is_some();
        Ok(JsValue::from(existed))
    });
    finish_call(context, cb, outcome)
}

fn alarms_clear_all(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Alarms).map(|()| {
        let mut guard = ext.alarms.lock().unwrap_or_else(|e| e.into_inner());
        let had_any = !guard.is_empty();
        guard.clear();
        JsValue::from(had_any)
    });
    finish_call(context, cb, outcome)
}
