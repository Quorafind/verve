//! `chrome.storage` (`local`, `sync`, `session`, `managed`, `onChanged`) JS bindings.

use std::collections::BTreeMap;

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, closure, text_of};

use crate::api::bridge::{
    Capture, current_ext, finish_call, js_to_json, json_to_js, make_event, take_callback,
};
use crate::ipc::{StorageOp, StorageReply};
use crate::sandbox::ApiPermission;
use crate::storage::{
    LOCAL_QUOTA_BYTES, SESSION_QUOTA_BYTES, SYNC_MAX_ITEMS, SYNC_QUOTA_BYTES,
    SYNC_QUOTA_BYTES_PER_ITEM, StorageAccessLevel, StorageAreaKind,
};

/// Builds the `chrome.storage` namespace object.
pub fn build(context: &mut Context, is_content_script: bool) -> JsResult<JsObject> {
    let root = native::object(context);
    root.set(
        js_string!("local"),
        build_area(context, StorageAreaKind::Local, is_content_script)?,
        false,
        context,
    )?;
    root.set(
        js_string!("sync"),
        build_area(context, StorageAreaKind::Sync, is_content_script)?,
        false,
        context,
    )?;
    root.set(
        js_string!("session"),
        build_area(context, StorageAreaKind::Session, is_content_script)?,
        false,
        context,
    )?;
    root.set(
        js_string!("managed"),
        build_area(context, StorageAreaKind::Managed, is_content_script)?,
        false,
        context,
    )?;
    root.set(
        js_string!("onChanged"),
        make_event(context, "storage.onChanged")?,
        false,
        context,
    )?;
    Ok(root)
}

fn build_area(
    context: &mut Context,
    area: StorageAreaKind,
    is_content_script: bool,
) -> JsResult<JsObject> {
    let obj = native::object(context);
    set_area_quotas(context, &obj, area)?;

    let get_fn = closure(
        context,
        "get",
        1,
        |_, args, area: &Capture<StorageAreaKind>, cx| storage_get(args, area.0, cx),
        Capture(area),
    );
    let set_fn = closure(
        context,
        "set",
        1,
        |_, args, area: &Capture<StorageAreaKind>, cx| storage_set(args, area.0, cx),
        Capture(area),
    );
    let remove_fn = closure(
        context,
        "remove",
        1,
        |_, args, area: &Capture<StorageAreaKind>, cx| storage_remove(args, area.0, cx),
        Capture(area),
    );
    let clear_fn = closure(
        context,
        "clear",
        0,
        |_, args, area: &Capture<StorageAreaKind>, cx| storage_clear(args, area.0, cx),
        Capture(area),
    );
    let bytes_fn = closure(
        context,
        "getBytesInUse",
        1,
        |_, args, area: &Capture<StorageAreaKind>, cx| storage_bytes_in_use(args, area.0, cx),
        Capture(area),
    );
    let keys_fn = closure(
        context,
        "getKeys",
        0,
        |_, args, area: &Capture<StorageAreaKind>, cx| storage_get_keys(args, area.0, cx),
        Capture(area),
    );
    obj.set(js_string!("get"), get_fn, false, context)?;
    obj.set(js_string!("set"), set_fn, false, context)?;
    obj.set(js_string!("remove"), remove_fn, false, context)?;
    obj.set(js_string!("clear"), clear_fn, false, context)?;
    obj.set(js_string!("getBytesInUse"), bytes_fn, false, context)?;
    obj.set(js_string!("getKeys"), keys_fn, false, context)?;

    if area == StorageAreaKind::Session && !is_content_script {
        let access_fn = native::function(context, "setAccessLevel", 1, storage_set_access_level);
        obj.set(js_string!("setAccessLevel"), access_fn, false, context)?;
    }
    obj.set(
        js_string!("onChanged"),
        make_event(context, "storage.onChanged")?,
        false,
        context,
    )?;
    Ok(obj)
}

fn set_area_quotas(context: &mut Context, obj: &JsObject, area: StorageAreaKind) -> JsResult<()> {
    match area {
        StorageAreaKind::Local => {
            obj.set(
                js_string!("QUOTA_BYTES"),
                JsValue::from(LOCAL_QUOTA_BYTES as i64),
                false,
                context,
            )?;
        }
        StorageAreaKind::Sync => {
            obj.set(
                js_string!("QUOTA_BYTES"),
                JsValue::from(SYNC_QUOTA_BYTES as i64),
                false,
                context,
            )?;
            obj.set(
                js_string!("QUOTA_BYTES_PER_ITEM"),
                JsValue::from(SYNC_QUOTA_BYTES_PER_ITEM as i64),
                false,
                context,
            )?;
            obj.set(
                js_string!("MAX_ITEMS"),
                JsValue::from(SYNC_MAX_ITEMS as i64),
                false,
                context,
            )?;
            obj.set(
                js_string!("MAX_WRITE_OPERATIONS_PER_HOUR"),
                JsValue::from(1_800),
                false,
                context,
            )?;
            obj.set(
                js_string!("MAX_WRITE_OPERATIONS_PER_MINUTE"),
                JsValue::from(120),
                false,
                context,
            )?;
        }
        StorageAreaKind::Session => {
            obj.set(
                js_string!("QUOTA_BYTES"),
                JsValue::from(SESSION_QUOTA_BYTES as i64),
                false,
                context,
            )?;
        }
        StorageAreaKind::Managed => {}
    }
    Ok(())
}

fn storage_get(
    args: &[JsValue],
    area: StorageAreaKind,
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Storage).and_then(|()| {
        let filter = parse_get_keys(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let unlimited = ext
            .policy
            .capabilities
            .has_api(&ApiPermission::UnlimitedStorage);
        let reply = ext.storage.execute_op(
            &ext.id,
            area,
            StorageOp::Get(filter),
            unlimited,
            ext.is_content_script,
        )?;
        let items = match reply {
            StorageReply::Items(items) => items,
            _ => BTreeMap::new(),
        };
        let map = Value::Object(items.into_iter().collect());
        json_to_js(&map, context).map_err(|e| e.to_string())
    });
    finish_call(context, cb, outcome)
}

fn storage_set(
    args: &[JsValue],
    area: StorageAreaKind,
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Storage).and_then(|()| {
        let json = js_to_json(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let Value::Object(obj) = json else {
            return Err("storage.set requires a plain object.".to_owned());
        };
        let items: BTreeMap<String, Value> = obj.into_iter().collect();
        let unlimited = ext
            .policy
            .capabilities
            .has_api(&ApiPermission::UnlimitedStorage);
        ext.storage.execute_op(
            &ext.id,
            area,
            StorageOp::Set(items),
            unlimited,
            ext.is_content_script,
        )?;
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn storage_remove(
    args: &[JsValue],
    area: StorageAreaKind,
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Storage).and_then(|()| {
        let keys = parse_string_or_list(&arg(rest, 0), context).map_err(|e| e.to_string())?;
        let unlimited = ext
            .policy
            .capabilities
            .has_api(&ApiPermission::UnlimitedStorage);
        ext.storage.execute_op(
            &ext.id,
            area,
            StorageOp::Remove(keys),
            unlimited,
            ext.is_content_script,
        )?;
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn storage_clear(
    args: &[JsValue],
    area: StorageAreaKind,
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Storage).and_then(|()| {
        let unlimited = ext
            .policy
            .capabilities
            .has_api(&ApiPermission::UnlimitedStorage);
        ext.storage.execute_op(
            &ext.id,
            area,
            StorageOp::Clear,
            unlimited,
            ext.is_content_script,
        )?;
        Ok(JsValue::undefined())
    });
    finish_call(context, cb, outcome)
}

fn storage_bytes_in_use(
    args: &[JsValue],
    area: StorageAreaKind,
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Storage).and_then(|()| {
        let keys_arg = arg(rest, 0);
        let keys = if keys_arg.is_null_or_undefined() {
            None
        } else {
            Some(parse_string_or_list(&keys_arg, context).map_err(|e| e.to_string())?)
        };
        let unlimited = ext
            .policy
            .capabilities
            .has_api(&ApiPermission::UnlimitedStorage);
        let reply = ext.storage.execute_op(
            &ext.id,
            area,
            StorageOp::GetBytesInUse(keys),
            unlimited,
            ext.is_content_script,
        )?;
        let bytes = match reply {
            StorageReply::Bytes(b) => b,
            _ => 0,
        };
        Ok(JsValue::from(bytes as i64))
    });
    finish_call(context, cb, outcome)
}

fn storage_get_keys(
    args: &[JsValue],
    area: StorageAreaKind,
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = ext.require_api(ApiPermission::Storage).and_then(|()| {
        let unlimited = ext
            .policy
            .capabilities
            .has_api(&ApiPermission::UnlimitedStorage);
        let reply = ext.storage.execute_op(
            &ext.id,
            area,
            StorageOp::Get(None),
            unlimited,
            ext.is_content_script,
        )?;
        match reply {
            StorageReply::Items(items) => {
                let keys: Vec<Value> = items.into_keys().map(Value::String).collect();
                json_to_js(&Value::Array(keys), context).map_err(|e| e.to_string())
            }
            _ => Err("Unexpected storage response.".to_owned()),
        }
    });
    finish_call(context, cb, outcome)
}

fn storage_set_access_level(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let obj = arg(rest, 0);
        let level_str = if let Some(o) = obj.as_object() {
            let v = o
                .get(js_string!("accessLevel"), context)
                .map_err(|e| e.to_string())?;
            text_of(&v, context).map_err(|e| e.to_string())?
        } else {
            return Err("setAccessLevel requires { accessLevel }.".to_owned());
        };
        let level = match level_str.as_str() {
            "TRUSTED_CONTEXTS" => StorageAccessLevel::TrustedContexts,
            "TRUSTED_AND_UNTRUSTED_CONTEXTS" => StorageAccessLevel::TrustedAndUntrustedContexts,
            other => return Err(format!("Unknown accessLevel '{other}'.")),
        };
        ext.storage.set_session_access_level(&ext.id, level);
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}

fn parse_get_keys(
    value: &JsValue,
    context: &mut Context,
) -> JsResult<Option<BTreeMap<String, Option<Value>>>> {
    if value.is_null_or_undefined() {
        return Ok(None);
    }
    if let Some(s) = value.as_string() {
        let mut map = BTreeMap::new();
        map.insert(s.to_std_string_lossy(), None);
        return Ok(Some(map));
    }
    if let Some(obj) = value.as_object() {
        if obj.is_array() {
            let items = native::list_of(value, context)?;
            let mut map = BTreeMap::new();
            for item in items {
                map.insert(text_of(&item, context)?, None);
            }
            return Ok(Some(map));
        }
        let json = js_to_json(value, context)?;
        if let Value::Object(entries) = json {
            let map = entries.into_iter().map(|(k, v)| (k, Some(v))).collect();
            return Ok(Some(map));
        }
    }
    Ok(None)
}

fn parse_string_or_list(value: &JsValue, context: &mut Context) -> JsResult<Vec<String>> {
    if let Some(s) = value.as_string() {
        return Ok(vec![s.to_std_string_lossy()]);
    }
    let items = native::list_of(value, context)?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(text_of(&item, context)?);
    }
    Ok(out)
}
