//! `chrome.declarativeNetRequest` JS bindings (`updateDynamicRules`, `getDynamicRules`,
//! `updateSessionRules`, `getSessionRules`, `updateEnabledRulesets`, `getEnabledRulesets`,
//! `getMatchedRules`, `isRegexSupported`).

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg};

use crate::api::bridge::{current_ext, finish_call, js_to_json, json_to_js, take_callback};
use crate::dnr::{DnrEngine, DnrRule, MAX_DYNAMIC_RULES, MAX_SESSION_RULES};
use crate::sandbox::ApiPermission;

/// Builds the `chrome.declarativeNetRequest` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("updateDynamicRules", 1, dnr_update_dynamic),
            ("getDynamicRules", 1, dnr_get_dynamic),
            ("updateSessionRules", 1, dnr_update_session),
            ("getSessionRules", 1, dnr_get_session),
            ("updateEnabledRulesets", 1, dnr_update_rulesets),
            ("getEnabledRulesets", 0, dnr_get_rulesets),
            ("getMatchedRules", 1, dnr_get_matched),
            ("isRegexSupported", 1, dnr_is_regex_supported),
        ],
    )?;
    obj.set(
        js_string!("MAX_NUMBER_OF_DYNAMIC_RULES"),
        JsValue::from(MAX_DYNAMIC_RULES as i64),
        false,
        context,
    )?;
    obj.set(
        js_string!("MAX_NUMBER_OF_SESSION_RULES"),
        JsValue::from(MAX_SESSION_RULES as i64),
        false,
        context,
    )?;
    Ok(obj)
}

fn require_dnr(ext: &crate::api::bridge::ExtensionContext) -> Result<(), String> {
    if ext.policy.capabilities.has_dnr_api() {
        Ok(())
    } else {
        ext.require_api(ApiPermission::DeclarativeNetRequest)
    }
}

fn parse_update_options(raw: &Value) -> Result<(Vec<u32>, Vec<DnrRule>), String> {
    let remove_ids: Vec<u32> = raw
        .get("removeRuleIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                .collect()
        })
        .unwrap_or_default();
    let add_rules: Vec<DnrRule> = match raw.get("addRules") {
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let rule: DnrRule = serde_json::from_value(item.clone())
                    .map_err(|e| format!("Invalid rule: {e}"))?;
                out.push(rule);
            }
            out
        }
        _ => Vec::new(),
    };
    Ok((remove_ids, add_rules))
}

fn dnr_update_dynamic(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    dnr_update_bucket(args, false, context)
}

fn dnr_update_session(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    dnr_update_bucket(args, true, context)
}

fn dnr_update_bucket(args: &[JsValue], session: bool, context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = require_dnr(&ext).and_then(|()| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let (remove_ids, add_rules) = parse_update_options(&json)?;
        if session {
            ext.dnr
                .update_session_rules(&ext.id, &remove_ids, add_rules)?;
        } else {
            ext.dnr
                .update_dynamic_rules(&ext.id, &remove_ids, add_rules)?;
        }
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn dnr_get_dynamic(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = require_dnr(&ext).and_then(|()| {
        let rules = ext.dnr.dynamic_rules(&ext.id);
        let val = serde_json::to_value(&rules).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}

fn dnr_get_session(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = require_dnr(&ext).and_then(|()| {
        let rules = ext.dnr.session_rules(&ext.id);
        let val = serde_json::to_value(&rules).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}

fn dnr_update_rulesets(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = require_dnr(&ext).and_then(|()| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let enable: Vec<String> = json
            .get("enableRulesetIds")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let disable: Vec<String> = json
            .get("disableRulesetIds")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        ext.dnr
            .update_enabled_rulesets(&ext.id, &enable, &disable)?;
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn dnr_get_rulesets(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = require_dnr(&ext).and_then(|()| {
        let ids = ext.dnr.enabled_rulesets(&ext.id);
        let val = serde_json::to_value(&ids).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}

fn dnr_get_matched(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = ext
        .require_api(ApiPermission::DeclarativeNetRequestFeedback)
        .and_then(|()| {
            let matched = ext.dnr.matched_rules(&ext.id);
            let val = serde_json::json!({ "rulesMatchedInfo": matched });
            json_to_js(&val, context).map_err(|e| e.to_string())
        });
    finish_call(context, cb, outcome)
}

fn dnr_is_regex_supported(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let pattern = json
            .get("regex")
            .and_then(Value::as_str)
            .ok_or("isRegexSupported requires 'regex'.")?;
        let cs = json
            .get("isCaseSensitive")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let result = match DnrEngine::is_regex_supported(pattern, cs) {
            Ok(()) => serde_json::json!({ "isSupported": true }),
            Err(reason) => serde_json::json!({ "isSupported": false, "reason": reason }),
        };
        json_to_js(&result, context).map_err(|e| e.to_string())
    })();
    finish_call(context, cb, outcome)
}
