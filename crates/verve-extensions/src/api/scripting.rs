//! `chrome.scripting` MV3 JS bindings (`executeScript`, `insertCSS`, `removeCSS`,
//! `registerContentScripts`, `unregisterContentScripts`, `getRegisteredContentScripts`,
//! `updateContentScripts`).

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, js_text, text_of};

use crate::api::bridge::{
    ExtensionContext, current_ext, finish_async_json_call, finish_call, js_to_json, json_to_js,
    take_callback,
};
use crate::api::tabs::{parse_tab_id, require_tab_host_access};
use crate::ipc::{CssInjection, DynamicScriptInjection, RegisteredContentScript};
use crate::manifest::{ExecutionWorld, RunAt};
use crate::match_pattern::MatchPattern;
use crate::sandbox::ApiPermission;

/// Builds the `chrome.scripting` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("executeScript", 1, scripting_execute_script),
            ("insertCSS", 1, scripting_insert_css),
            ("removeCSS", 1, scripting_remove_css),
            ("registerContentScripts", 1, scripting_register_scripts),
            ("unregisterContentScripts", 1, scripting_unregister_scripts),
            ("getRegisteredContentScripts", 1, scripting_get_scripts),
            ("updateContentScripts", 1, scripting_update_scripts),
        ],
    )?;
    let world_enum = native::object(context);
    world_enum.set(js_string!("ISOLATED"), js_text("ISOLATED"), false, context)?;
    world_enum.set(js_string!("MAIN"), js_text("MAIN"), false, context)?;
    obj.set(js_string!("ExecutionWorld"), world_enum, false, context)?;
    Ok(obj)
}

fn scripting_execute_script(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let prep = ext.require_api(ApiPermission::Scripting).and_then(|()| {
        let spec = arg(rest, 0);
        let Some(spec_obj) = spec.as_object() else {
            return Err("scripting.executeScript requires an injection object.".to_owned());
        };
        let tab_id = extract_target_tab_id(&spec_obj, context)?;
        require_tab_host_access(&ext, tab_id)?;
        let world = extract_world(&spec_obj, context);
        let payload = extract_script_payload(&ext, &spec_obj, context)?;
        Ok((
            tab_id,
            DynamicScriptInjection {
                extension_id: ext.id.clone(),
                manifest_raw: ext.manifest.raw.clone(),
                permissions: ext.policy.capabilities.snapshot().permissions,
                world,
                files: payload.files,
                func_source: payload.func_source,
                args: payload.args,
                ui_locale: ext.i18n.ui_language().to_owned(),
                i18n_messages: ext.i18n.resolved_messages(),
            },
        ))
    });
    let (tab_id, injection) = match prep {
        Ok(p) => p,
        Err(err) => return finish_call(context, cb, Err(err)),
    };
    if ext.host.is_remote() {
        let host = std::sync::Arc::clone(&ext.host);
        return finish_async_json_call(context, cb, move || {
            let results = host.execute_script_in_tab(tab_id, injection)?;
            let wrapped: Vec<Value> = results
                .into_iter()
                .map(|r| serde_json::json!({ "frameId": 0, "result": r }))
                .collect();
            Ok(Some(Value::Array(wrapped)))
        });
    }
    let outcome = ext
        .host
        .execute_script_in_tab(tab_id, injection)
        .and_then(|results| {
            let wrapped: Vec<Value> = results
                .into_iter()
                .map(|r| serde_json::json!({ "frameId": 0, "result": r }))
                .collect();
            json_to_js(&Value::Array(wrapped), context).map_err(|e| e.to_string())
        });
    finish_call(context, cb, outcome)
}

fn scripting_insert_css(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let prep = ext.require_api(ApiPermission::Scripting).and_then(|()| {
        let spec = arg(rest, 0);
        let Some(spec_obj) = spec.as_object() else {
            return Err("scripting.insertCSS requires an injection object.".to_owned());
        };
        let tab_id = extract_target_tab_id(&spec_obj, context)?;
        require_tab_host_access(&ext, tab_id)?;
        let (key, css, user_origin) = extract_css_spec(&ext, &spec_obj, context)?;
        Ok((
            tab_id,
            CssInjection {
                extension_id: ext.id.clone(),
                key,
                css,
                user_origin,
            },
        ))
    });
    let (tab_id, css_inj) = match prep {
        Ok(p) => p,
        Err(err) => return finish_call(context, cb, Err(err)),
    };
    if ext.host.is_remote() {
        let host = std::sync::Arc::clone(&ext.host);
        return finish_async_json_call(context, cb, move || {
            host.insert_css_in_tab(tab_id, css_inj).map(|()| None)
        });
    }
    let outcome = ext
        .host
        .insert_css_in_tab(tab_id, css_inj)
        .map(|()| JsValue::undefined());
    finish_call(context, cb, outcome)
}

fn scripting_remove_css(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let prep = ext.require_api(ApiPermission::Scripting).and_then(|()| {
        let spec = arg(rest, 0);
        let Some(spec_obj) = spec.as_object() else {
            return Err("scripting.removeCSS requires an injection object.".to_owned());
        };
        let tab_id = extract_target_tab_id(&spec_obj, context)?;
        require_tab_host_access(&ext, tab_id)?;
        let (key, _, _) = extract_css_spec(&ext, &spec_obj, context)?;
        Ok((tab_id, key))
    });
    let (tab_id, key) = match prep {
        Ok(p) => p,
        Err(err) => return finish_call(context, cb, Err(err)),
    };
    if ext.host.is_remote() {
        let host = std::sync::Arc::clone(&ext.host);
        let ext_id = ext.id.clone();
        return finish_async_json_call(context, cb, move || {
            host.remove_css_in_tab(tab_id, &ext_id, &key).map(|()| None)
        });
    }
    let outcome = ext
        .host
        .remove_css_in_tab(tab_id, &ext.id, &key)
        .map(|()| JsValue::undefined());
    finish_call(context, cb, outcome)
}

fn scripting_register_scripts(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Scripting).and_then(|()| {
        let raw = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let scripts: Vec<RegisteredContentScript> = parse_registered_scripts(&raw)?;
        let mut guard = ext
            .dynamic_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for script in scripts {
            if guard.iter().any(|existing| existing.id == script.id) {
                return Err(format!("Duplicate content script id '{}'.", script.id));
            }
            guard.push(script);
        }
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn scripting_update_scripts(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Scripting).and_then(|()| {
        let raw = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let scripts = parse_registered_scripts(&raw)?;
        let mut guard = ext
            .dynamic_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for updated in scripts {
            let Some(slot) = guard.iter_mut().find(|s| s.id == updated.id) else {
                return Err(format!(
                    "No registered content script with id '{}'.",
                    updated.id
                ));
            };
            *slot = updated;
        }
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn scripting_unregister_scripts(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Scripting).and_then(|()| {
        let filter = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let ids: Option<Vec<String>> = filter.get("ids").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        });
        let mut guard = ext
            .dynamic_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match ids {
            Some(list) => guard.retain(|s| !list.contains(&s.id)),
            None => guard.clear(),
        }
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn scripting_get_scripts(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Scripting).and_then(|()| {
        let filter = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let ids: Option<Vec<String>> = filter.get("ids").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        });
        let guard = ext
            .dynamic_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let matched: Vec<RegisteredContentScript> = match ids {
            Some(list) => guard
                .iter()
                .filter(|s| list.contains(&s.id))
                .cloned()
                .collect(),
            None => guard.clone(),
        };
        let val = serde_json::to_value(&matched).map_err(|e| e.to_string())?;
        json_to_js(&val, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}

fn extract_target_tab_id(spec: &JsObject, context: &mut Context) -> Result<u64, String> {
    let target = spec
        .get(js_string!("target"), context)
        .map_err(|e| e.to_string())?;
    let Some(t_obj) = target.as_object() else {
        return Err("Injection target must be an object with tabId.".to_owned());
    };
    let tab_val = t_obj
        .get(js_string!("tabId"), context)
        .map_err(|e| e.to_string())?;
    parse_tab_id(&tab_val, context)
}

struct ScriptPayload {
    files: Vec<(String, String)>,
    func_source: Option<String>,
    args: Vec<Value>,
}

fn extract_world(spec: &JsObject, context: &mut Context) -> ExecutionWorld {
    let is_main = spec
        .get(js_string!("world"), context)
        .ok()
        .and_then(|v| v.as_string())
        .is_some_and(|s| s.to_std_string_lossy().eq_ignore_ascii_case("MAIN"));
    if is_main {
        ExecutionWorld::Main
    } else {
        ExecutionWorld::Isolated
    }
}

fn extract_script_payload(
    ext: &ExtensionContext,
    spec: &JsObject,
    context: &mut Context,
) -> Result<ScriptPayload, String> {
    let mut files = Vec::new();
    let files_val = spec
        .get(js_string!("files"), context)
        .map_err(|e| e.to_string())?;
    if !files_val.is_null_or_undefined() {
        for item in native::list_of(&files_val, context).map_err(|e| e.to_string())? {
            let path = text_of(&item, context).map_err(|e| e.to_string())?;
            let src = ext.vfs.read_utf8(&path).map_err(|e| e.to_string())?;
            files.push((path, src));
        }
    }
    let func_val = spec
        .get(js_string!("func"), context)
        .map_err(|e| e.to_string())?;
    let func_source = if func_val.as_object().is_some_and(|o| o.is_callable()) {
        Some(text_of(&func_val, context).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let mut call_args = Vec::new();
    let args_val = spec
        .get(js_string!("args"), context)
        .map_err(|e| e.to_string())?;
    if !args_val.is_null_or_undefined() {
        for item in native::list_of(&args_val, context).map_err(|e| e.to_string())? {
            call_args.push(js_to_json(&item, context).map_err(|e| e.to_string())?);
        }
    }
    if files.is_empty() && func_source.is_none() {
        return Err("executeScript requires either 'files' or 'func'.".to_owned());
    }
    Ok(ScriptPayload {
        files,
        func_source,
        args: call_args,
    })
}

fn extract_css_spec(
    ext: &ExtensionContext,
    spec: &JsObject,
    context: &mut Context,
) -> Result<(String, String, bool), String> {
    let json = js_to_json(&spec.clone().into(), context).map_err(|e| e.to_string())?;
    let user_origin = json
        .get("origin")
        .and_then(Value::as_str)
        .is_some_and(|o| o.eq_ignore_ascii_case("USER"));
    if let Some(css) = json.get("css").and_then(Value::as_str) {
        return Ok((format!("css:{}", css.len()), css.to_owned(), user_origin));
    }
    if let Some(arr) = json.get("files").and_then(Value::as_array) {
        let mut combined = String::new();
        let mut keys = Vec::new();
        for item in arr {
            if let Some(path) = item.as_str() {
                keys.push(path.to_owned());
                let text = ext.vfs.read_utf8(path).map_err(|e| e.to_string())?;
                combined.push_str(&text);
                combined.push('\n');
            }
        }
        if !keys.is_empty() {
            return Ok((keys.join(","), combined, user_origin));
        }
    }
    Err("CSS operation requires 'css' or 'files'.".to_owned())
}

fn string_array_field(entry: &Value, key: &str) -> Vec<String> {
    entry
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_one_registered_script(entry: &Value) -> Result<RegisteredContentScript, String> {
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("Registered content script requires non-empty 'id'.")?
        .to_owned();
    let matches = string_array_field(entry, "matches");
    for pat in &matches {
        MatchPattern::parse(pat)?;
    }
    let exclude_matches = string_array_field(entry, "excludeMatches");
    for pat in &exclude_matches {
        MatchPattern::parse(pat)?;
    }
    let run_at = match entry.get("runAt").and_then(Value::as_str) {
        Some("document_start") => RunAt::DocumentStart,
        Some("document_end") => RunAt::DocumentEnd,
        _ => RunAt::DocumentIdle,
    };
    let world = match entry.get("world").and_then(Value::as_str) {
        Some("MAIN") => ExecutionWorld::Main,
        _ => ExecutionWorld::Isolated,
    };
    Ok(RegisteredContentScript {
        id,
        matches,
        exclude_matches,
        js: string_array_field(entry, "js"),
        css: string_array_field(entry, "css"),
        all_frames: entry
            .get("allFrames")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        run_at,
        world,
        persist_across_sessions: entry
            .get("persistAcrossSessions")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    })
}

fn parse_registered_scripts(raw: &Value) -> Result<Vec<RegisteredContentScript>, String> {
    let arr = raw
        .as_array()
        .ok_or("Expected an array of RegisteredContentScript objects.")?;
    arr.iter().map(parse_one_registered_script).collect()
}
