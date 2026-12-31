//! Chrome Extension (`chrome.*`) and WebExtension (`browser.*`) JavaScript API bindings.
//!
//! Every namespace enforces [`crate::sandbox::CapabilityGate`] permissions before invoking host
//! actions, supports MV3 dual callback + Promise return semantics, and scopes the exposed
//! namespaces strictly by execution context (content scripts receive only `runtime`, `storage`,
//! `i18n`, and `extension`; background workers and extension pages receive the full granted API).

pub mod action;
pub mod alarms;
pub mod bridge;
pub mod compat;
pub mod context_menus;
pub mod cookies;
pub mod dnr;
pub mod i18n;
pub mod permissions;
pub mod runtime;
pub mod scripting;
pub mod storage;
pub mod tabs;
pub mod web_request;

use std::sync::Arc;

use verve::boa_engine::{Context, JsObject, JsResult, js_string};
use verve::native;

use crate::api::bridge::{ExtensionContext, RealmBridge};
use crate::sandbox::{ApiPermission, CapabilityGate, SandboxContextKind};

/// Installs `globalThis.chrome` and `globalThis.browser` into the currently entered realm.
///
/// Sandboxed pages (`SandboxContextKind::SandboxedPage`) receive no Chrome extension APIs.
pub fn install_chrome_api(context: &mut Context, ext: Arc<ExtensionContext>) -> JsResult<()> {
    if ext.policy.context_kind == SandboxContextKind::SandboxedPage {
        return Ok(());
    }
    let is_content = ext.is_content_script;
    let caps = ext.policy.capabilities.clone();
    RealmBridge::attach(context, ext);

    let chrome = native::object(context);
    chrome.set(
        js_string!("runtime"),
        runtime::build(context, is_content)?,
        false,
        context,
    )?;
    chrome.set(
        js_string!("extension"),
        runtime::build_extension_compat(context)?,
        false,
        context,
    )?;
    chrome.set(js_string!("i18n"), i18n::build(context)?, false, context)?;
    chrome.set(
        js_string!("dom"),
        compat::build_dom(context)?,
        false,
        context,
    )?;

    if caps.has_api(&ApiPermission::Storage) {
        chrome.set(
            js_string!("storage"),
            storage::build(context, is_content)?,
            false,
            context,
        )?;
    }

    if !is_content {
        install_privileged_apis(context, &chrome, &caps)?;
    }

    let global = context.global_object();
    global.set(js_string!("chrome"), chrome.clone(), false, context)?;
    // WebExtension standard Promise-first alias (`browser.*` shares the MV3 Promise-returning API).
    global.set(js_string!("browser"), chrome, false, context)?;
    Ok(())
}

fn install_privileged_apis(
    context: &mut Context,
    chrome: &JsObject,
    caps: &CapabilityGate,
) -> JsResult<()> {
    chrome.set(js_string!("tabs"), tabs::build(context)?, false, context)?;
    chrome.set(
        js_string!("permissions"),
        permissions::build(context)?,
        false,
        context,
    )?;
    let action_obj = action::build(context)?;
    chrome.set(js_string!("action"), action_obj.clone(), false, context)?;
    // MV2 compatibility aliases
    chrome.set(
        js_string!("browserAction"),
        action_obj.clone(),
        false,
        context,
    )?;
    chrome.set(js_string!("pageAction"), action_obj, false, context)?;

    if caps.has_api(&ApiPermission::Scripting) {
        chrome.set(
            js_string!("scripting"),
            scripting::build(context)?,
            false,
            context,
        )?;
    }
    if caps.has_dnr_api() {
        chrome.set(
            js_string!("declarativeNetRequest"),
            dnr::build(context)?,
            false,
            context,
        )?;
    }
    if caps.has_api(&ApiPermission::Alarms) {
        chrome.set(
            js_string!("alarms"),
            alarms::build(context)?,
            false,
            context,
        )?;
    }
    if caps.has_api(&ApiPermission::Cookies) {
        chrome.set(
            js_string!("cookies"),
            cookies::build(context)?,
            false,
            context,
        )?;
    }
    if caps.has_api(&ApiPermission::ContextMenus) {
        chrome.set(
            js_string!("contextMenus"),
            context_menus::build(context)?,
            false,
            context,
        )?;
    }
    if caps.has_api(&ApiPermission::WebRequest) {
        chrome.set(
            js_string!("webRequest"),
            web_request::build(context)?,
            false,
            context,
        )?;
    }
    if caps.has_api(&ApiPermission::FontSettings) {
        chrome.set(
            js_string!("fontSettings"),
            compat::build_font_settings(context)?,
            false,
            context,
        )?;
    }
    compat::install_all(context, chrome)?;
    Ok(())
}
