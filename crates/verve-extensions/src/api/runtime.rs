//! `chrome.runtime` and MV2 compatibility `chrome.extension` bindings.

use serde_json::Value;
use verve::boa_engine::{Context, JsObject, JsResult, JsValue, js_string};
use verve::native::{self, arg, js_text, text_of};

use crate::api::bridge::{
    current_ext, current_last_error, define_getter, finish_async_json_call, finish_call,
    js_to_json, json_to_js, make_event, make_port_object, take_callback,
};
use crate::id::ExtensionId;
use crate::ipc::PortDescriptor;

/// Builds the `chrome.runtime` namespace object.
pub fn build(context: &mut Context, is_content_script: bool) -> JsResult<JsObject> {
    let rt = native::object(context);
    let ext = current_ext(context)?;
    rt.set(js_string!("id"), js_text(ext.id.as_str()), false, context)?;
    define_getter(context, &rt, "lastError", runtime_last_error)?;

    native::exports(
        context,
        &rt,
        &[
            ("getURL", 1, runtime_get_url),
            ("getManifest", 0, runtime_get_manifest),
            ("getPlatformInfo", 0, runtime_get_platform_info),
            ("sendMessage", 2, runtime_send_message),
            ("connect", 1, runtime_connect),
        ],
    )?;

    if !is_content_script {
        native::exports(
            context,
            &rt,
            &[
                ("openOptionsPage", 0, runtime_open_options_page),
                ("reload", 0, runtime_reload),
                ("getContexts", 1, runtime_get_contexts),
                ("setUninstallURL", 1, runtime_set_uninstall_url),
            ],
        )?;
        rt.set(
            js_string!("onInstalled"),
            make_event(context, "runtime.onInstalled")?,
            false,
            context,
        )?;
        rt.set(
            js_string!("onStartup"),
            make_event(context, "runtime.onStartup")?,
            false,
            context,
        )?;
        rt.set(
            js_string!("onSuspend"),
            make_event(context, "runtime.onSuspend")?,
            false,
            context,
        )?;
    }

    rt.set(
        js_string!("onMessage"),
        make_event(context, "runtime.onMessage")?,
        false,
        context,
    )?;
    rt.set(
        js_string!("onMessageExternal"),
        make_event(context, "runtime.onMessageExternal")?,
        false,
        context,
    )?;
    rt.set(
        js_string!("onConnect"),
        make_event(context, "runtime.onConnect")?,
        false,
        context,
    )?;
    rt.set(
        js_string!("onConnectExternal"),
        make_event(context, "runtime.onConnectExternal")?,
        false,
        context,
    )?;
    Ok(rt)
}

/// Builds the legacy MV2 `chrome.extension` compatibility object (`getURL`, `inIncognitoContext`,
/// `isAllowedFileSchemeAccess`, `isAllowedIncognitoAccess`).
pub fn build_extension_compat(context: &mut Context) -> JsResult<JsObject> {
    let obj = native::object(context);
    native::exports(
        context,
        &obj,
        &[
            ("getURL", 1, runtime_get_url),
            ("isAllowedFileSchemeAccess", 1, extension_is_allowed_false),
            ("isAllowedIncognitoAccess", 1, extension_is_allowed_false),
        ],
    )?;
    obj.set(
        js_string!("inIncognitoContext"),
        JsValue::from(false),
        false,
        context,
    )?;
    Ok(obj)
}

fn extension_is_allowed_false(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (_, cb) = take_callback(args);
    finish_call(context, cb, Ok(JsValue::from(false)))
}

fn runtime_last_error(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let Some(msg) = current_last_error(context) else {
        return Ok(JsValue::undefined());
    };
    let obj = native::object(context);
    obj.set(js_string!("message"), js_text(&msg), false, context)?;
    Ok(obj.into())
}

fn runtime_get_url(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let path = text_of(&arg(args, 0), context)?;
    Ok(js_text(&ext.id.url_for(&path)))
}

fn runtime_get_manifest(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    json_to_js(&ext.manifest.raw, context)
}

fn runtime_get_platform_info(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (_, cb) = take_callback(args);
    let os = if cfg!(target_os = "macos") {
        "mac"
    } else if cfg!(target_os = "windows") {
        "win"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "openbsd"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "x86-64"
    } else {
        "x86-32"
    };
    let info = serde_json::json!({
        "os": os,
        "arch": arch,
        "nacl_arch": arch,
    });
    let js = json_to_js(&info, context)?;
    finish_call(context, cb, Ok(js))
}

fn runtime_send_message(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (rest, cb) = take_callback(args);
    let (target_id, msg_val) = parse_send_message_args(rest, &ext.id, context)?;
    let payload = js_to_json(&msg_val, context)?;
    if ext.router.is_remote() {
        let router = std::sync::Arc::clone(&ext.router);
        let sender = ext.sender.clone();
        return finish_async_json_call(context, cb, move || {
            router
                .send_runtime_message(&target_id, sender, payload)
                .map(Some)
        });
    }
    let outcome = ext
        .router
        .send_runtime_message(&target_id, ext.sender.clone(), payload)
        .and_then(|val| json_to_js(&val, context).map_err(|e| e.to_string()));
    finish_call(context, cb, outcome)
}

fn parse_send_message_args(
    args: &[JsValue],
    own_id: &ExtensionId,
    context: &mut Context,
) -> JsResult<(ExtensionId, JsValue)> {
    // Signature: sendMessage([extensionId,] message[, options])
    if args.len() >= 2
        && let Some(first) = args[0].as_string()
        && let Ok(parsed) = ExtensionId::parse(&first.to_std_string_lossy())
    {
        return Ok((parsed, args[1].clone()));
    }
    let _ = context;
    Ok((own_id.clone(), arg(args, 0)))
}

fn runtime_connect(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let mut target_id = ext.id.clone();
    let mut name = String::new();
    let first = arg(args, 0);
    let info_arg = if let Some(s) = first.as_string()
        && let Ok(parsed) = ExtensionId::parse(&s.to_std_string_lossy())
    {
        target_id = parsed;
        arg(args, 1)
    } else {
        first
    };
    if let Some(obj) = info_arg.as_object() {
        let name_val = obj.get(js_string!("name"), context)?;
        if !name_val.is_undefined() {
            name = text_of(&name_val, context)?;
        }
    }
    let port_id = ext.allocate_port_id();
    let descriptor = PortDescriptor {
        port_id,
        extension_id: target_id,
        name,
        sender: ext.sender.clone(),
    };
    let port = make_port_object(context, &descriptor)?;
    ext.router
        .open_port(None, descriptor)
        .map_err(native::error)?;
    Ok(port.into())
}

fn runtime_open_options_page(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let outcome = match &ext.manifest.options_ui {
        Some(ui) => ext
            .host
            .open_options_page(&ext.id, &ext.id.url_for(&ui.page))
            .map(|()| JsValue::undefined()),
        None => Err("Extension does not declare an options_ui or options_page.".to_owned()),
    };
    finish_call(context, cb, outcome)
}

fn runtime_reload(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    ext.router.reload_extension(&ext.id);
    Ok(JsValue::undefined())
}

fn runtime_get_contexts(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ext = current_ext(context)?;
    let (_, cb) = take_callback(args);
    let ctx_info = Value::Array(vec![serde_json::json!({
        "contextType": "BACKGROUND",
        "contextId": ext.id.as_str(),
        "documentOrigin": ext.id.origin(),
        "incognito": false
    })]);
    let js = json_to_js(&ctx_info, context)?;
    finish_call(context, cb, Ok(js))
}

fn runtime_set_uninstall_url(
    _: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let (rest, cb) = take_callback(args);
    let outcome = (|| {
        let raw = arg(rest, 0);
        if raw.is_undefined() || raw.is_null() {
            return Ok(JsValue::undefined());
        }
        let text = text_of(&raw, context).map_err(|e| e.to_string())?;
        if !text.is_empty() {
            let parsed =
                url::Url::parse(&text).map_err(|_| format!("Invalid uninstall URL '{text}'."))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(format!(
                    "Uninstall URL must use http or https scheme, got '{}'.",
                    parsed.scheme()
                ));
            }
        }
        Ok(JsValue::undefined())
    })();
    finish_call(context, cb, outcome)
}
