//! `chrome.contextMenus` JS bindings (`create`, `update`, `remove`, `removeAll`, `onClicked`).

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, js_text, text_of};

use crate::api::bridge::{
    current_ext, finish_call, js_to_json, make_event, set_last_error, take_callback,
};
use crate::ipc::ContextMenuItem;
use crate::sandbox::ApiPermission;

static NEXT_MENU_ID: AtomicU64 = AtomicU64::new(1);

/// Builds the `chrome.contextMenus` namespace object.
pub fn build(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("create", 2, menus_create),
            ("update", 3, menus_update),
            ("remove", 2, menus_remove),
            ("removeAll", 1, menus_remove_all),
        ],
    )?;
    obj.set(
        js_string!("onClicked"),
        make_event(context, "contextMenus.onClicked")?,
        false,
        context,
    )?;
    Ok(obj)
}

fn menus_create(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let result = ext.require_api(ApiPermission::ContextMenus).and_then(|()| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let id = json
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("menu-{}", NEXT_MENU_ID.fetch_add(1, Ordering::Relaxed)));
        let title = json
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let contexts: Vec<String> = json
            .get("contexts")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty())
            .unwrap_or_else(|| vec!["page".to_owned()]);
        let document_url_patterns: Vec<String> = json
            .get("documentUrlPatterns")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let item = ContextMenuItem {
            id: id.clone(),
            title,
            contexts,
            enabled: json.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            visible: json.get("visible").and_then(Value::as_bool).unwrap_or(true),
            parent_id: json
                .get("parentId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            document_url_patterns,
        };
        let snapshot = {
            let mut guard = ext.context_menus.lock().unwrap_or_else(|e| e.into_inner());
            if guard.iter().any(|existing| existing.id == item.id) {
                return Err(format!(
                    "Cannot create item with duplicate id '{}'.",
                    item.id
                ));
            }
            guard.push(item);
            guard.clone()
        };
        ext.host.on_context_menus_changed(&ext.id, &snapshot);
        Ok(id)
    });
    // `chrome.contextMenus.create` synchronously returns the item ID (and invokes optional callback).
    match result {
        Ok(id) => {
            if let Some(callback) = cb {
                set_last_error(context, None);
                let _ = callback.call(&JsValue::undefined(), &[], context);
            }
            Ok(js_text(&id))
        }
        Err(err) => {
            if let Some(callback) = cb {
                set_last_error(context, Some(err));
                let _ = callback.call(&JsValue::undefined(), &[], context);
                set_last_error(context, None);
                Ok(JsValue::undefined())
            } else {
                Err(native::error(&err))
            }
        }
    }
}

fn menus_update(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::ContextMenus).and_then(|()| {
        let id = text_of(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let json = js_to_json(&arg(rest, 1), context).map_err(|e| e.to_string())?;
        let snapshot = {
            let mut guard = ext.context_menus.lock().unwrap_or_else(|e| e.into_inner());
            let Some(item) = guard.iter_mut().find(|i| i.id == id) else {
                return Err(format!("Cannot find menu item with id '{id}'."));
            };
            if let Some(t) = json.get("title").and_then(Value::as_str) {
                item.title = t.to_owned();
            }
            if let Some(en) = json.get("enabled").and_then(Value::as_bool) {
                item.enabled = en;
            }
            if let Some(vis) = json.get("visible").and_then(Value::as_bool) {
                item.visible = vis;
            }
            guard.clone()
        };
        ext.host.on_context_menus_changed(&ext.id, &snapshot);
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn menus_remove(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::ContextMenus).and_then(|()| {
        let id = text_of(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let snapshot = {
            let mut guard = ext.context_menus.lock().unwrap_or_else(|e| e.into_inner());
            let before = guard.len();
            guard.retain(|i| i.id != id);
            if guard.len() == before {
                return Err(format!("Cannot find menu item with id '{id}'."));
            }
            guard.clone()
        };
        ext.host.on_context_menus_changed(&ext.id, &snapshot);
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn menus_remove_all(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::ContextMenus).map(|()| {
        ext.context_menus
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        ext.host.on_context_menus_changed(&ext.id, &[]);
        JsValue::undefined()
    });
    finish_call(context, cb, outcome)
}
