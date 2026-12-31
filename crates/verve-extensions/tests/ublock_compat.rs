#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use url::Url;
use verve::browser_net::ResourceType;
use verve_extensions::{
    BackgroundEvent, DnrDecision, ExtensionId, ExtensionManager, InMemoryExtensionHost,
    MessageSender, ResourceQuota, WebRequestDetails, build_stored_zip,
};

const UBOL_LIKE_MANIFEST: &[u8] = br#"{
    "manifest_version": 3,
    "name": "uBOL-like MV3 Blocker",
    "version": "1.0.0",
    "permissions": ["declarativeNetRequest", "scripting", "storage", "alarms"],
    "host_permissions": ["<all_urls>"],
    "background": { "service_worker": "/js/background.js", "type": "module" },
    "declarative_net_request": {
        "rule_resources": [
            { "id": "default-ads", "enabled": true, "path": "/rulesets/default.json" },
            { "id": "extra-region", "enabled": false, "path": "/rulesets/extra.json" }
        ]
    }
}"#;

const UBOL_LIKE_DEFAULT_RULES: &[u8] = br#"[
    {
        "id": 1, "priority": 10, "action": { "type": "block" },
        "condition": { "urlFilter": "||doubleclick.net^", "resourceTypes": ["script", "xmlhttprequest"] }
    },
    {
        "id": 2, "priority": 10,
        "action": { "type": "redirect", "redirect": { "transform": { "queryTransform": { "removeParams": ["utm_source", "fbclid"] } } } },
        "condition": { "urlFilter": "||shop.example.test/", "resourceTypes": ["main_frame"] }
    },
    {
        "id": 3, "priority": 10, "action": { "type": "block" },
        "condition": { "urlFilter": "||ping.example.test/beacon", "requestMethods": ["post"] }
    }
]"#;

const UBOL_LIKE_BG_JS: &[u8] = br#"
import { webext, loadDetails } from './helper.js';
globalThis.__bootDone = false;
globalThis.__bootErr = null;
webext.commands.onCommand.addListener(() => {});
(async () => {
    try {
        globalThis.__details = await loadDetails();
        await webext.storage.local.set({ k1: 1, k2: 2 });
        globalThis.__keys = await webext.storage.local.getKeys();
        await webext.declarativeNetRequest.updateDynamicRules({
            addRules: [{
                id: 500, priority: 5,
                action: { type: 'allowAllRequests' },
                condition: { resourceTypes: ['main_frame'], requestDomains: ['trusted.example.test'] }
            }]
        });
        globalThis.__filteredDyn = await webext.declarativeNetRequest.getDynamicRules({ ruleIds: [500] });
        globalThis.__avail = await webext.declarativeNetRequest.getAvailableStaticRuleCount();
        globalThis.__maxEnabled = webext.declarativeNetRequest.MAX_NUMBER_OF_ENABLED_STATIC_RULESETS;
        globalThis.__bootDone = true;
    } catch (e) {
        globalThis.__bootErr = String(e);
    }
})();
"#;

fn ubol_like_fixture_files() -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([
        ("manifest.json".into(), UBOL_LIKE_MANIFEST.to_vec()),
        (
            "rulesets/default.json".into(),
            UBOL_LIKE_DEFAULT_RULES.to_vec(),
        ),
        (
            "rulesets/extra.json".into(),
            br#"[{"id": 100, "priority": 10, "action": { "type": "block" }, "condition": { "urlFilter": "||regional-ad.example.test^" }}]"#.to_vec(),
        ),
        (
            "rulesets/details.json".into(),
            br#"{"version":"ubol-sim","lists":["default-ads","extra-region"]}"#.to_vec(),
        ),
        (
            "js/helper.js".into(),
            br#"export const webext = self.browser || self.chrome;
export async function loadDetails() {
    const resp = await fetch('/rulesets/details.json');
    return resp.json();
}"#.to_vec(),
        ),
        ("js/background.js".into(), UBOL_LIKE_BG_JS.to_vec()),
    ])
}

fn assert_ubol_like_dnr(mgr: &ExtensionManager, id: &ExtensionId) {
    let dnr = mgr.dnr();
    assert!(matches!(
        dnr.evaluate(
            &Url::parse("https://ad.doubleclick.net/tag.js").unwrap(),
            Some(&Url::parse("https://news.example.test/").unwrap()),
            ResourceType::Script,
            1
        ),
        Some(DnrDecision::Block { rule_id: 1, .. })
    ));
    let transformed = dnr.evaluate(
        &Url::parse("https://shop.example.test/item?id=42&utm_source=ad&fbclid=abc").unwrap(),
        None,
        ResourceType::MainFrame,
        1,
    );
    assert_eq!(
        transformed,
        Some(DnrDecision::Redirect {
            extension_id: id.clone(),
            rule_id: 2,
            target: "https://shop.example.test/item?id=42".to_owned(),
        })
    );
    let ping = Url::parse("https://ping.example.test/beacon").unwrap();
    assert!(
        dnr.evaluate_with_method(&ping, "GET", None, ResourceType::Xhr, 1)
            .is_none()
    );
    assert!(matches!(
        dnr.evaluate_with_method(&ping, "POST", None, ResourceType::Xhr, 1),
        Some(DnrDecision::Block { rule_id: 3, .. })
    ));
    let reg_url = Url::parse("https://regional-ad.example.test/ad.js").unwrap();
    assert!(
        dnr.evaluate(&reg_url, None, ResourceType::Script, 1)
            .is_none()
    );
    dnr.update_enabled_rulesets(id, &["extra-region".into()], &[])
        .unwrap();
    assert!(matches!(
        dnr.evaluate(&reg_url, None, ResourceType::Script, 1),
        Some(DnrDecision::Block { rule_id: 100, .. })
    ));
}

#[test]
fn es_module_service_worker_relative_fetch_lazy_dnr_and_url_transform_work() {
    let (mgr, _host) = ExtensionManager::in_memory();
    let id = mgr
        .install_in_memory(None, ubol_like_fixture_files())
        .unwrap()
        .id;
    for _ in 0..40 {
        if mgr
            .eval_background(&id, "poll-boot", "globalThis.__bootDone === true")
            .unwrap()
            == json!(true)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let errors: Vec<_> = mgr
        .background_events(&id)
        .into_iter()
        .filter(|e| matches!(e, BackgroundEvent::Error(_)))
        .collect();
    assert!(errors.is_empty(), "unexpected boot errors: {errors:?}");

    let state = mgr
        .eval_background(
            &id,
            "inspect-boot",
            "({ done: __bootDone, err: __bootErr, details: __details, keys: __keys, dyn: __filteredDyn, avail: __avail, maxEnabled: __maxEnabled })",
        )
        .unwrap();
    assert_eq!(state["done"], json!(true), "state: {state}");
    assert_eq!(state["err"], json!(null));
    assert_eq!(state["details"]["version"], json!("ubol-sim"));
    assert_eq!(state["keys"], json!(["k1", "k2"]));
    assert_eq!(state["dyn"][0]["id"], json!(500));
    assert!(state["avail"].as_u64().unwrap() >= 29_000);
    assert_eq!(state["maxEnabled"], json!(50));

    assert_ubol_like_dnr(&mgr, &id);
}

#[test]
fn wrapped_single_root_zip_archive_unwraps_and_runs_mv2_module_background_page() {
    let tmp = tempfile::tempdir().unwrap();
    let zip_path = tmp.path().join("uBlock0.chromium.zip");
    let zip_bytes = build_stored_zip(&[
        (
            "uBlock0.chromium/manifest.json",
            br#"{
                "manifest_version": 2,
                "name": "Wrapped MV2 Ext",
                "version": "1.0.0",
                "background": { "page": "background.html" }
            }"#,
        ),
        (
            "uBlock0.chromium/background.html",
            br#"<!doctype html><html><body>
                <script src="js/vapi.js"></script>
                <script src="js/start.js" type="module"></script>
            </body></html>"#,
        ),
        (
            "uBlock0.chromium/js/vapi.js",
            b"globalThis.vAPI = { ready: true };",
        ),
        (
            "uBlock0.chromium/js/mod.js",
            b"export const TAG = 'ubo-mv2-esm';",
        ),
        (
            "uBlock0.chromium/js/start.js",
            b"import { TAG } from './mod.js'; globalThis.__mv2Boot = vAPI.ready + ':' + TAG;",
        ),
    ])
    .unwrap();
    std::fs::write(&zip_path, zip_bytes).unwrap();

    let host = Arc::new(InMemoryExtensionHost::new());
    let mgr = ExtensionManager::new(
        host,
        Some(tmp.path().join("profile")),
        ResourceQuota::default(),
        None,
    );
    let summary = mgr.install_from_path(&zip_path).unwrap();
    let val = mgr
        .eval_background(&summary.id, "check-mv2", "globalThis.__mv2Boot")
        .unwrap();
    assert_eq!(val, json!("true:ubo-mv2-esm"));
}

#[test]
fn json_parse_preserves_parent_keys_under_nested_shape_cache_eviction() {
    let mut rt = verve::Runtime::new_web();
    let ok = rt
        .eval(
            r#"(() => {
                const items = [];
                for (let i = 0; i < 40; i++) {
                    const cond = {};
                    cond['k' + i] = i;
                    cond['m' + (i % 7)] = 'v' + i;
                    cond.regexFilter = '^https://example.test/' + i;
                    items.push({ action: { type: 'block' }, condition: cond, id: i + 1, priority: 10 });
                }
                const parsed = JSON.parse(JSON.stringify(items));
                return parsed.length === 40 && parsed.every((r, i) =>
                    r && r.action && r.action.type === 'block'
                    && r.condition && r.condition.regexFilter === '^https://example.test/' + i
                    && r.id === i + 1 && r.priority === 10
                );
            })()"#,
        )
        .unwrap();
    assert_eq!(ok.as_boolean(), Some(true));
}

#[test]
fn real_ublock_packages_smoke_test_when_fixture_dir_is_provided() {
    let Ok(dir) = std::env::var("VERVE_UBLOCK_DIR") else {
        return;
    };
    let base = PathBuf::from(dir);
    let tmp = tempfile::tempdir().unwrap();

    let ubol_zip = base.join("uBOLite.chromium.zip");
    if ubol_zip.is_file() {
        verify_real_ubol(&ubol_zip, tmp.path());
    }
    for fname in ["uBlock0.chromium.zip", "uBlock0.chromium.crx"] {
        let pkg = base.join(fname);
        if pkg.is_file() {
            verify_real_ubo_mv2(&pkg, fname, tmp.path());
        }
    }
}

fn verify_real_ubol(ubol_zip: &Path, tmp: &Path) {
    let host = Arc::new(InMemoryExtensionHost::new());
    let mgr = ExtensionManager::new(
        host,
        Some(tmp.join("profile")),
        ResourceQuota::default(),
        None,
    );
    let t0 = Instant::now();
    let summary = mgr.install_from_path(ubol_zip).unwrap();
    let rule_count = mgr.dnr().compiled_rule_count();
    println!(
        "[uBOLite] installed id={} name='{}' v={} in {}ms, active DNR rules={}",
        summary.id,
        summary.name,
        summary.version,
        t0.elapsed().as_millis(),
        rule_count
    );
    assert!(
        rule_count > 10_000,
        "expected >10k active uBOLite DNR rules"
    );

    std::thread::sleep(Duration::from_millis(600));
    let _ = mgr.eval_background(&summary.id, "pump", "true");
    let events = mgr.background_events(&summary.id);
    assert!(events.is_empty(), "uBOLite boot errors: {events:?}");

    verify_real_ubol_dnr(&mgr, &summary.id);
    verify_real_ubol_runtime_and_content_scripts(&mgr, &summary.id);

    // Verify compressed DNR footprint & MV3 idle suspension on real uBlock Origin Lite!
    let active_mem = mgr.memory_snapshot(&summary.id).unwrap();
    println!(
        "[uBOLite memory] active: total={:.2} MiB (worker={:.2} MiB, dnr={:.2} MiB across {} unique domains, storage={:.2} MiB), cap={:.0} MiB",
        active_mem.total_bytes as f64 / (1024.0 * 1024.0),
        active_mem.worker_rss_bytes as f64 / (1024.0 * 1024.0),
        active_mem.host_dnr_bytes as f64 / (1024.0 * 1024.0),
        mgr.dnr().unique_domain_count(),
        active_mem.host_storage_bytes as f64 / (1024.0 * 1024.0),
        active_mem.limit_bytes as f64 / (1024.0 * 1024.0),
    );
    assert!(
        active_mem.host_dnr_bytes < 12 * 1024 * 1024,
        "expected uBOLite compressed DNR index < 12 MiB for 20k rules & 127k domains, got {} bytes",
        active_mem.host_dnr_bytes
    );

    let suspended = mgr.suspend_idle_workers(Duration::ZERO);
    assert!(!suspended.is_empty());
    let idle_mem = mgr.memory_snapshot(&summary.id).unwrap();
    assert!(idle_mem.worker_suspended);
    assert_eq!(idle_mem.worker_rss_bytes, 0);
    println!(
        "[uBOLite memory] idle-suspended: total={:.2} MiB (worker=0 MiB, dnr={:.2} MiB)",
        idle_mem.total_bytes as f64 / (1024.0 * 1024.0),
        idle_mem.host_dnr_bytes as f64 / (1024.0 * 1024.0),
    );
    // Even while suspended at 0 worker RAM, uBOLite DNR still blocks ads and strips fbclid!
    verify_real_ubol_dnr(&mgr, &summary.id);
}

fn verify_real_ubol_dnr(mgr: &ExtensionManager, id: &ExtensionId) {
    let page = Url::parse("https://www.example.com/article").unwrap();
    let cases = [
        (
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            true,
        ),
        ("https://securepubads.g.doubleclick.net/tag/js/gpt.js", true),
        ("https://www.google-analytics.com/analytics.js", true),
        ("https://www.googletagmanager.com/gtm.js?id=GTM-XXXX", true),
        ("https://github.com/assets/app.js", false),
        ("https://www.example.com/main.js", false),
    ];
    let eval_start = Instant::now();
    for (raw, expect_intercepted) in cases {
        let u = Url::parse(raw).unwrap();
        let dec = mgr.dnr().evaluate(&u, Some(&page), ResourceType::Script, 1);
        if expect_intercepted {
            assert!(
                matches!(
                    dec,
                    Some(DnrDecision::Block { .. } | DnrDecision::Redirect { .. })
                ),
                "expected uBOLite to block/redirect {raw}, got {dec:?}"
            );
        } else {
            assert!(
                !matches!(dec, Some(DnrDecision::Block { .. })),
                "expected uBOLite NOT to block {raw}, got {dec:?}"
            );
        }
    }
    println!(
        "[uBOLite DNR] 6 evaluations over {} rules took {:?}",
        mgr.dnr().compiled_rule_count(),
        eval_start.elapsed()
    );

    let tracked = Url::parse("https://www.example.com/article?id=99&fbclid=IwAR123456").unwrap();
    let stripped = mgr
        .dnr()
        .evaluate(&tracked, Some(&page), ResourceType::MainFrame, 1);
    assert_eq!(
        stripped,
        Some(DnrDecision::Redirect {
            extension_id: id.clone(),
            rule_id: 4628,
            target: "https://www.example.com/article?id=99".to_owned(),
        })
    );
}

fn verify_real_ubol_runtime_and_content_scripts(mgr: &ExtensionManager, id: &ExtensionId) {
    let diag = mgr
        .eval_background(
            id,
            "check-ubol-state",
            r#"(() => {
                let scripts = null, dynRules = null, sessRules = null;
                chrome.scripting.getRegisteredContentScripts(s => { scripts = s; });
                chrome.declarativeNetRequest.getDynamicRules(r => { dynRules = r; });
                chrome.declarativeNetRequest.getSessionRules(r => { sessRules = r; });
                return {
                    scriptsCount: scripts ? scripts.length : -1,
                    dynCount: dynRules ? dynRules.length : -1,
                    sessCount: sessRules ? sessRules.length : -1,
                };
            })()"#,
        )
        .unwrap();
    assert!(diag["scriptsCount"].as_u64().unwrap() >= 4);
    assert!(diag["dynCount"].as_u64().unwrap() > 200);
    assert!(diag["sessCount"].as_u64().unwrap() > 500);

    let popup_reply = mgr
        .route_runtime_message(
            id,
            MessageSender {
                id: Some(id.as_str().to_owned()),
                url: Some(id.url_for("popup.html")),
                origin: Some(id.origin()),
                ..Default::default()
            },
            json!({
                "what": "popupPanelData",
                "origin": "https://www.example.com",
                "hostname": "www.example.com"
            }),
        )
        .unwrap();
    assert_eq!(popup_reply["level"], json!(2));

    let page = Url::parse("https://www.example.com/article").unwrap();
    let matched = mgr.content_scripts_for_url(&page);
    assert!(matched.len() >= 3);
    #[cfg(feature = "dom")]
    {
        let mut rt = verve::Runtime::new_web();
        let doc = verve_dom::install(&mut rt, verve_dom::Options::default()).unwrap();
        doc.load_html(
            &mut rt,
            page.as_str(),
            "<!doctype html><html><body><div class='ad-banner'>Ad</div><p id='ok'>Content</p></body></html>",
        );
        let mut cs_host = verve_extensions::ContentScriptHost::new(1, page.as_str());
        for (bundle, ctx) in matched {
            cs_host.schedule_bundle(bundle, Some(ctx));
        }
        for stage in [
            verve_extensions::RunAt::DocumentStart,
            verve_extensions::RunAt::DocumentEnd,
            verve_extensions::RunAt::DocumentIdle,
        ] {
            let _ = cs_host.run_stage(&mut rt, stage);
        }
    }
}

fn verify_real_ubo_mv2(pkg: &Path, fname: &str, tmp: &Path) {
    let sub_host = Arc::new(InMemoryExtensionHost::new());
    let ubo_quota = ResourceQuota {
        max_turn_duration: Duration::from_secs(30),
        ..Default::default()
    };
    let sub_mgr = ExtensionManager::new(
        sub_host,
        Some(tmp.join(format!("p-{fname}"))),
        ubo_quota,
        None,
    );
    let summary = sub_mgr.install_from_path(pkg).unwrap();
    #[cfg(not(debug_assertions))]
    for _ in 0..100 {
        if sub_mgr
            .eval_background(
                &summary.id,
                "poll-ubo",
                "typeof µBlock === 'object' && µBlock.readyToFilter === true",
            )
            .unwrap()
            == json!(true)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let status = sub_mgr
        .eval_background(
            &summary.id,
            "check-ubo",
            r#"(() => ({
                hasMu: typeof µBlock === 'object' && µBlock !== null,
                vapiReady: typeof vAPI === 'object' && vAPI !== null,
                hasWebReqListener: chrome.webRequest.onBeforeRequest.hasListeners(),
            }))()"#,
        )
        .unwrap();
    let events = sub_mgr.background_events(&summary.id);
    assert!(
        events.is_empty(),
        "uBlock0 ({fname}) boot errors: {events:?}"
    );
    assert_eq!(status["hasMu"], json!(true));
    assert_eq!(status["vapiReady"], json!(true));
    assert_eq!(status["hasWebReqListener"], json!(true));

    let _ = sub_mgr.inspect_request(
        "webRequest.onBeforeRequest",
        &WebRequestDetails {
            request_id: "1".into(),
            url: "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js".into(),
            method: "GET".into(),
            frame_id: 0,
            parent_frame_id: -1,
            tab_id: 1,
            resource_type: "script".into(),
            time_stamp: 1,
            initiator: Some("https://www.example.com".into()),
            request_headers: Vec::new(),
            response_headers: Vec::new(),
            status_code: None,
            error: None,
        },
        ResourceType::Script,
    );
}
