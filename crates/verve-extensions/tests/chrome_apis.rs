#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use url::Url;
use verve::browser_net::ResourceType;
use verve_extensions::{
    ContextMenuClickInfo, ExtensionHost, ExtensionId, ExtensionManager, InMemoryExtensionHost,
    MessageSender, ResourceQuota, TabCreateProps, WebRequestDetails,
};

const FULL_MANIFEST: &str = r#"{
    "manifest_version": 3,
    "name": "__MSG_extName__",
    "version": "2.1.0",
    "default_locale": "en",
    "permissions": [
        "storage",
        "tabs",
        "activeTab",
        "scripting",
        "declarativeNetRequest",
        "declarativeNetRequestFeedback",
        "alarms",
        "cookies",
        "contextMenus",
        "webRequest",
        "webRequestBlocking"
    ],
    "optional_permissions": ["notifications"],
    "host_permissions": ["https://example.test/*", "https://api.example.test/*"],
    "optional_host_permissions": ["https://opt.test/*"],
    "background": { "service_worker": "sw.js" },
    "action": {
        "default_title": "Demo Action",
        "default_popup": "popup.html"
    },
    "options_ui": { "page": "options.html", "open_in_tab": true },
    "declarative_net_request": {
        "rule_resources": [{
            "id": "static_ads",
            "enabled": true,
            "path": "rules.json"
        }]
    }
}"#;

const FULL_RULES: &str = r#"[
    {
        "id": 1,
        "priority": 1,
        "action": { "type": "block" },
        "condition": { "urlFilter": "||ads.example.test^", "resourceTypes": ["script"] }
    },
    {
        "id": 2,
        "priority": 2,
        "action": { "type": "allow" },
        "condition": { "urlFilter": "||ads.example.test/safe.js" }
    }
]"#;

const FULL_SW: &str = r#"
globalThis.events = { installed: null, storage: [], alarms: [], clicks: 0, menuClicks: [] };
chrome.runtime.onInstalled.addListener((d) => { globalThis.events.installed = d.reason; });
chrome.storage.onChanged.addListener((changes, area) => {
    globalThis.events.storage.push({ changes, area });
});
chrome.alarms.onAlarm.addListener((alarm) => {
    globalThis.events.alarms.push(alarm.name);
});
chrome.action.onClicked.addListener(() => { globalThis.events.clicks += 1; });
chrome.contextMenus.onClicked.addListener((info) => {
    globalThis.events.menuClicks.push(info.menuItemId);
});
chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
    if (msg && msg.echo !== undefined) {
        sendResponse({ echoed: msg.echo, from: chrome.runtime.id });
    }
});
chrome.runtime.onConnect.addListener((port) => {
    port.onMessage.addListener((msg) => {
        port.postMessage({ pong: msg.ping, portName: port.name });
    });
});
"#;

fn make_full_extension() -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([
        ("manifest.json".into(), FULL_MANIFEST.as_bytes().to_vec()),
        ("rules.json".into(), FULL_RULES.as_bytes().to_vec()),
        ("sw.js".into(), FULL_SW.as_bytes().to_vec()),
        ("injected.js".into(), b"40 + 2".to_vec()),
        ("style.css".into(), b"body { color: green; }".to_vec()),
    ])
}

#[test]
fn runtime_and_storage_apis_enforce_quotas_and_route_messages() {
    let (mgr, _host) = ExtensionManager::in_memory();
    let id = mgr
        .install_in_memory(None, make_full_extension())
        .unwrap()
        .id;

    let rt_check = mgr
        .eval_background(
            &id,
            "runtime",
            r#"({
                sameAlias: chrome === browser,
                id: chrome.runtime.id,
                url: chrome.runtime.getURL("popup.html"),
                version: chrome.runtime.getManifest().version,
                installed: globalThis.events.installed
            })"#,
        )
        .unwrap();
    assert_eq!(rt_check["sameAlias"], json!(true));
    assert_eq!(rt_check["id"], json!(id.as_str()));
    assert_eq!(rt_check["url"], json!(id.url_for("popup.html")));
    assert_eq!(rt_check["version"], json!("2.1.0"));
    assert_eq!(rt_check["installed"], json!("install"));

    let reply = mgr
        .route_runtime_message(
            &id,
            MessageSender {
                id: Some(id.as_str().to_owned()),
                ..Default::default()
            },
            json!({ "echo": "hello-verve" }),
        )
        .unwrap();
    assert_eq!(reply["echoed"], json!("hello-verve"));

    let storage_res = mgr
        .eval_background(
            &id,
            "storage",
            r#"
            let readBack = null, bytes = 0, syncQuotaErr = null, managedErr = null;
            chrome.storage.local.set({ theme: "dark", count: 7 }, () => {
                chrome.storage.local.get({ theme: "light", missing: 99 }, (items) => { readBack = items; });
                chrome.storage.local.getBytesInUse(["theme"], (b) => { bytes = b; });
            });
            chrome.storage.sync.set({ big: "x".repeat(9000) }, () => {
                syncQuotaErr = chrome.runtime.lastError && chrome.runtime.lastError.message;
            });
            chrome.storage.managed.set({ x: 1 }, () => {
                managedErr = chrome.runtime.lastError && chrome.runtime.lastError.message;
            });
            ({ readBack, bytes, syncQuotaErr, managedErr });
            "#,
        )
        .unwrap();
    assert_eq!(storage_res["readBack"]["theme"], json!("dark"));
    assert_eq!(storage_res["readBack"]["missing"], json!(99));
    assert!(storage_res["bytes"].as_u64().unwrap() > 0);
    assert!(
        storage_res["syncQuotaErr"]
            .as_str()
            .unwrap()
            .contains("QUOTA_BYTES_PER_ITEM")
    );
    assert!(
        storage_res["managedErr"]
            .as_str()
            .unwrap()
            .contains("read-only")
    );
}

#[test]
fn tabs_action_context_menus_and_scripting_work_end_to_end() {
    let (mgr, host) = ExtensionManager::in_memory();
    let id = mgr
        .install_in_memory(None, make_full_extension())
        .unwrap()
        .id;

    let tabs_res = mgr
        .eval_background(
            &id,
            "tabs-action-menus",
            r#"
            let created = null, queried = null, badge = null;
            chrome.tabs.create({ url: "https://example.test/home", active: true }, (t) => { created = t; });
            chrome.tabs.query({ active: true }, (list) => { queried = list; });
            chrome.action.setBadgeText({ text: "42" }, () => {
                chrome.action.getBadgeText({}, (txt) => { badge = txt; });
            });
            const menuId = chrome.contextMenus.create({ id: "open-item", title: "Inspect" });
            ({ created, count: queried.length, badge, menuId });
            "#,
        )
        .unwrap();
    assert_eq!(
        tabs_res["created"]["url"],
        json!("https://example.test/home")
    );
    assert_eq!(tabs_res["count"], json!(1));
    assert_eq!(tabs_res["badge"], json!("42"));
    assert_eq!(tabs_res["menuId"], json!("open-item"));
    assert_eq!(mgr.action_state(&id, None).unwrap().badge_text, "42");
    assert_eq!(host.context_menus(&id).len(), 1);

    let tab_id = tabs_res["created"]["id"].as_u64().unwrap();
    mgr.trigger_action_click(&id, host.tab_by_id(tab_id).unwrap());
    mgr.trigger_context_menu_click(
        &id,
        ContextMenuClickInfo {
            menu_item_id: "open-item".into(),
            page_url: Some("https://example.test/home".into()),
            link_url: None,
            selection_text: None,
        },
        host.tab_by_id(tab_id),
    );
    let clicks = mgr
        .eval_background(
            &id,
            "clicks",
            "({ c: globalThis.events.clicks, m: globalThis.events.menuClicks })",
        )
        .unwrap();
    assert_eq!(clicks["c"], json!(1));
    assert_eq!(clicks["m"], json!(["open-item"]));

    let script_res = mgr
        .eval_background(
            &id,
            "scripting",
            &format!(
                r#"
                let registered = null;
                chrome.scripting.insertCSS({{ target: {{ tabId: {tab_id} }}, files: ["style.css"] }}, () => {{}});
                chrome.scripting.registerContentScripts([{{
                    id: "dyn-1",
                    matches: ["https://example.test/*"],
                    js: ["injected.js"]
                }}], () => {{
                    chrome.scripting.getRegisteredContentScripts({{}}, (list) => {{ registered = list; }});
                }});
                ({{ count: registered.length, firstId: registered[0].id }});
                "#
            ),
        )
        .unwrap();
    assert_eq!(script_res["count"], json!(1));
    assert_eq!(script_res["firstId"], json!("dyn-1"));
    assert!(
        host.injected_css(tab_id, &id, "style.css")
            .unwrap()
            .contains("color: green")
    );
}

#[test]
fn dnr_and_permissions_apis_work_end_to_end() {
    let (mgr, _host) = ExtensionManager::in_memory();
    let id = mgr
        .install_in_memory(None, make_full_extension())
        .unwrap()
        .id;

    let filter = mgr.dnr().as_request_filter();
    assert!(filter.blocks(
        &Url::parse("https://ads.example.test/tracker.js").unwrap(),
        ResourceType::Script
    ));
    assert!(!filter.blocks(
        &Url::parse("https://ads.example.test/safe.js").unwrap(),
        ResourceType::Script
    ));
    mgr.eval_background(
        &id,
        "dnr-dynamic",
        r#"
        chrome.declarativeNetRequest.updateDynamicRules({
            addRules: [{
                id: 100,
                priority: 1,
                action: { type: "block" },
                condition: { urlFilter: "||blocked-dyn.test^" }
            }]
        }, () => {});
        "#,
    )
    .unwrap();
    assert!(filter.blocks(
        &Url::parse("https://blocked-dyn.test/pixel.png").unwrap(),
        ResourceType::Image
    ));

    let perm_res = mgr
        .eval_background(
            &id,
            "permissions",
            r#"
            let before = false, afterGrant = false, afterRemove = false, undeclaredErr = null;
            chrome.permissions.contains({ permissions: ["notifications"] }, (v) => { before = v; });
            chrome.permissions.request({ permissions: ["notifications"], origins: ["https://opt.test/*"] }, () => {
                chrome.permissions.contains({ permissions: ["notifications"], origins: ["https://opt.test/*"] }, (v) => { afterGrant = v; });
            });
            chrome.permissions.remove({ permissions: ["notifications"] }, () => {
                chrome.permissions.contains({ permissions: ["notifications"] }, (v) => { afterRemove = v; });
            });
            chrome.permissions.request({ permissions: ["downloads"] }, () => {
                undeclaredErr = chrome.runtime.lastError && chrome.runtime.lastError.message;
            });
            ({ before, afterGrant, afterRemove, undeclaredErr });
            "#,
        )
        .unwrap();
    assert_eq!(perm_res["before"], json!(false));
    assert_eq!(perm_res["afterGrant"], json!(true));
    assert_eq!(perm_res["afterRemove"], json!(false));
    assert!(
        perm_res["undeclaredErr"]
            .as_str()
            .unwrap()
            .contains("optional_permissions")
    );
}

#[test]
fn cookies_webrequest_and_alarms_work_end_to_end() {
    let (mgr, _host) = ExtensionManager::in_memory();
    let id = mgr
        .install_in_memory(None, make_full_extension())
        .unwrap()
        .id;

    let cookie_res = mgr
        .eval_background(
            &id,
            "cookies",
            r#"(() => {
            let got = null, removedVal = null;
            chrome.cookies.set({ url: "https://example.test/app", name: "token", value: "abc123" }, () => {
                chrome.cookies.get({ url: "https://example.test/app", name: "token" }, (c) => { got = c; });
                chrome.cookies.remove({ url: "https://example.test/app", name: "token" }, () => {
                    chrome.cookies.get({ url: "https://example.test/app", name: "token" }, (c) => { removedVal = c; });
                });
            });
            return { val: got && got.value, afterRemove: removedVal };
            })()"#,
        )
        .unwrap();
    assert_eq!(cookie_res["val"], json!("abc123"));
    assert_eq!(cookie_res["afterRemove"], json!(null));

    mgr.eval_background(
        &id,
        "webrequest",
        r#"
        chrome.webRequest.onBeforeRequest.addListener(
            (details) => details.url.includes("/cancel-me") ? { cancel: true } : {},
            { urls: ["https://api.example.test/*"] },
            ["blocking"]
        );
        "#,
    )
    .unwrap();
    let blocked = mgr.inspect_request(
        "webRequest.onBeforeRequest",
        &WebRequestDetails {
            request_id: "1".into(),
            url: "https://api.example.test/cancel-me".into(),
            method: "GET".into(),
            frame_id: 0,
            parent_frame_id: -1,
            tab_id: 1,
            resource_type: "xmlhttprequest".into(),
            time_stamp: 1,
            initiator: Some("https://example.test".into()),
            request_headers: vec![],
            response_headers: vec![],
            status_code: None,
            error: None,
        },
        ResourceType::Xhr,
    );
    assert!(blocked.cancel);

    mgr.eval_background(
        &id,
        "alarm",
        r#"chrome.alarms.create("tick-fast", { when: Date.now() + 20 });"#,
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let fired = mgr
        .eval_background(&id, "alarm-check", "globalThis.events.alarms")
        .unwrap();
    assert_eq!(fired, json!(["tick-fast"]));
}

#[test]
fn i18n_and_persistent_storage_survive_manager_restart() {
    let profile = tempfile::tempdir().unwrap();
    let ext_dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(ext_dir.path().join("_locales/en")).unwrap();
    fs::write(
        ext_dir.path().join("_locales/en/messages.json"),
        r#"{
            "extName": { "message": "Verve Helper" },
            "greet": {
                "message": "Hello $USER$, count=$2",
                "placeholders": { "user": { "content": "$1" } }
            }
        }"#,
    )
    .unwrap();
    fs::write(
        ext_dir.path().join("manifest.json"),
        r#"{
            "manifest_version": 3,
            "name": "__MSG_extName__",
            "version": "1.0.0",
            "default_locale": "en",
            "permissions": ["storage"],
            "background": { "service_worker": "sw.js" }
        }"#,
    )
    .unwrap();
    fs::write(ext_dir.path().join("sw.js"), "globalThis.ready = true;").unwrap();

    let host = Arc::new(InMemoryExtensionHost::new());
    let mgr1 = ExtensionManager::new(
        host.clone(),
        Some(profile.path().to_path_buf()),
        ResourceQuota::default(),
        None,
    );
    let summary = mgr1.install_from_path(ext_dir.path()).unwrap();
    assert_eq!(summary.name, "Verve Helper");

    let msg = mgr1
        .eval_background(
            &summary.id,
            "i18n",
            r#"({
                g: chrome.i18n.getMessage("greet", ["Alice", "3"]),
                id: chrome.i18n.getMessage("@@extension_id"),
                lang: chrome.i18n.getUILanguage()
            })"#,
        )
        .unwrap();
    assert_eq!(msg["g"], json!("Hello Alice, count=3"));
    assert_eq!(msg["id"], json!(summary.id.as_str()));
    assert_eq!(msg["lang"], json!("en-US"));

    let _ = mgr1
        .eval_background(
            &summary.id,
            "persist",
            r#"chrome.storage.local.set({ savedKey: "persisted-value" }, () => {});"#,
        )
        .unwrap();
    drop(mgr1);

    // Restart a fresh manager pointing at the same profile directory.
    let mgr2 = ExtensionManager::new(
        host,
        Some(profile.path().to_path_buf()),
        ResourceQuota::default(),
        None,
    );
    let warnings = mgr2.load_persisted();
    assert!(warnings.is_empty(), "{warnings:?}");
    let restored = mgr2
        .eval_background(
            &summary.id,
            "read-persisted",
            r#"
            let out = null;
            chrome.storage.local.get("savedKey", (v) => { out = v.savedKey; });
            out;
            "#,
        )
        .unwrap();
    assert_eq!(restored, json!("persisted-value"));
    let _ = ExtensionId::is_valid(summary.id.as_str());
    let _ = TabCreateProps::default();
}
