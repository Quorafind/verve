#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use url::Url;
use verve::Runtime;
use verve_dom::Options as DomOptions;
use verve_extensions::{
    ContentScriptBundle, ContentScriptHost, ExecutionWorld, ExtensionHost, ExtensionId,
    ExtensionManager, ExtensionVfs, Manifest, OsSandbox, PlatformOsSandbox, ResourceQuota, RunAt,
    SandboxError, extension_os_policy,
};

fn build_manifest(extra: &str) -> Vec<u8> {
    format!(
        r#"{{
            "manifest_version": 3,
            "name": "Security Probe",
            "version": "1.0.0",
            {extra}
        }}"#
    )
    .into_bytes()
}

const ISOLATION_PROBE_JS: &str = r#"
window.extOnlySecret = "top-secret-token";
document.getElementById("report").setAttribute("data-result", JSON.stringify({
    pageGlobalVisible: typeof window.pageSecret,
    arrClean: Array.prototype.hijacked === undefined,
    hasRuntime: typeof chrome === "object" && typeof chrome.runtime.id === "string",
    hasStorage: typeof chrome.storage === "object",
    noTabs: typeof chrome.tabs === "undefined",
    noCookies: typeof chrome.cookies === "undefined",
    noNode: typeof process === "undefined" && typeof require === "undefined"
}));
"#;

#[test]
fn isolated_world_prevents_page_tampering_and_hides_chrome_apis_from_page() {
    let (mgr, _host) = ExtensionManager::in_memory();
    let files = BTreeMap::from([
        (
            "manifest.json".to_owned(),
            build_manifest(
                r#"
                "permissions": ["storage", "tabs", "cookies"],
                "host_permissions": ["https://victim.test/*"],
                "content_scripts": [{
                    "matches": ["https://victim.test/*"],
                    "js": ["content.js"],
                    "run_at": "document_end"
                }]
            "#,
            ),
        ),
        (
            "content.js".to_owned(),
            ISOLATION_PROBE_JS.as_bytes().to_vec(),
        ),
    ]);
    let summary = mgr.install_in_memory(None, files).unwrap();

    let mut runtime = Runtime::new_web();
    let doc = verve_dom::install(&mut runtime, DomOptions::default()).unwrap();
    doc.load_html(
        &mut runtime,
        "https://victim.test/page",
        r#"<!doctype html><div id="report"></div><script>
            window.pageSecret = "page-value";
            Array.prototype.hijacked = true;
        </script>"#,
    );

    let url = Url::parse("https://victim.test/page").unwrap();
    let mut cs_host = ContentScriptHost::new(1, url.as_str());
    for (bundle, ctx) in mgr.content_scripts_for_url(&url) {
        cs_host.schedule_bundle(bundle, Some(ctx));
    }
    let results = cs_host.run_stage(&mut runtime, RunAt::DocumentEnd);
    assert_eq!(results.len(), 1);
    assert!(results[0].is_ok(), "{:?}", results[0]);

    let report_json = runtime
        .eval("document.getElementById('report').getAttribute('data-result')")
        .unwrap()
        .as_string()
        .unwrap()
        .to_std_string_lossy();
    let report: serde_json::Value = serde_json::from_str(&report_json).unwrap();
    assert_eq!(report["pageGlobalVisible"], json!("undefined"));
    assert_eq!(report["arrClean"], json!(true));
    assert_eq!(report["hasRuntime"], json!(true));
    assert_eq!(report["hasStorage"], json!(true));
    assert_eq!(report["noTabs"], json!(true));
    assert_eq!(report["noCookies"], json!(true));
    assert_eq!(report["noNode"], json!(true));

    let page_sees_ext = runtime
        .eval("JSON.stringify({ secret: typeof window.extOnlySecret, chrome: typeof window.chrome, browser: typeof window.browser })")
        .unwrap()
        .as_string()
        .unwrap()
        .to_std_string_lossy();
    let page_view: serde_json::Value = serde_json::from_str(&page_sees_ext).unwrap();
    assert_eq!(page_view["secret"], json!("undefined"));
    assert_eq!(page_view["chrome"], json!("undefined"));
    assert_eq!(page_view["browser"], json!("undefined"));
    assert!(cs_host.world_of(&summary.id).is_some());
}

#[test]
fn two_extensions_on_same_page_have_isolated_worlds() {
    let mut runtime = Runtime::new_web();
    let doc = verve_dom::install(&mut runtime, DomOptions::default()).unwrap();
    doc.load_html(
        &mut runtime,
        "https://example.test/",
        "<div id='out'></div>",
    );

    let id_a = ExtensionId::from_bytes(b"ext-a");
    let id_b = ExtensionId::from_bytes(b"ext-b");
    let manifest_raw = json!({ "manifest_version": 3, "name": "E", "version": "1.0" });

    let mut host = ContentScriptHost::new(1, "https://example.test/");
    host.schedule_bundle(
        ContentScriptBundle {
            extension_id: id_a.clone(),
            manifest_raw: manifest_raw.clone(),
            permissions: vec![],
            run_at: RunAt::DocumentEnd,
            world: ExecutionWorld::Isolated,
            css: vec![],
            js: vec![(
                "a.js".into(),
                "window.onlyA = chrome.runtime.id; document.getElementById('out').setAttribute('data-a', chrome.runtime.id);".into(),
            )],
            ui_locale: "en-US".into(),
            i18n_messages: BTreeMap::new(),
        },
        None,
    );
    host.schedule_bundle(
        ContentScriptBundle {
            extension_id: id_b.clone(),
            manifest_raw,
            permissions: vec![],
            run_at: RunAt::DocumentEnd,
            world: ExecutionWorld::Isolated,
            css: vec![],
            js: vec![(
                "b.js".into(),
                "document.getElementById('out').setAttribute('data-b', typeof window.onlyA + ':' + chrome.runtime.id);".into(),
            )],
            ui_locale: "en-US".into(),
            i18n_messages: BTreeMap::new(),
        },
        None,
    );
    for res in host.run_stage(&mut runtime, RunAt::DocumentEnd) {
        assert!(res.is_ok(), "{res:?}");
    }
    assert_ne!(host.world_of(&id_a), host.world_of(&id_b));
    let seen_by_b = runtime
        .eval("document.getElementById('out').getAttribute('data-b')")
        .unwrap()
        .as_string()
        .unwrap()
        .to_std_string_lossy();
    assert_eq!(seen_by_b, format!("undefined:{id_b}"));
}

#[test]
fn mv3_csp_blocks_eval_and_remote_script_sources_in_background_sandbox() {
    // Reject forbidden MV3 CSP in manifest.
    let bad_manifest = r#"{
        "manifest_version": 3,
        "name": "Bad CSP",
        "version": "1.0",
        "content_security_policy": {
            "extension_pages": "script-src 'self' 'unsafe-eval'"
        }
    }"#;
    let parsed = Manifest::parse(bad_manifest).unwrap();
    let bad_policy = verve_extensions::SandboxPolicy::from_manifest(
        ExtensionId::from_bytes(b"bad-csp"),
        &parsed,
        verve_extensions::SandboxContextKind::BackgroundWorker,
        ResourceQuota::default(),
    );
    assert!(bad_policy.is_err());

    // Valid MV3 background isolate blocks runtime eval() and new Function() and has zero Node globals.
    let (mgr, _host) = ExtensionManager::in_memory();
    let mut files = BTreeMap::new();
    files.insert(
        "manifest.json".into(),
        build_manifest(r#""background": { "service_worker": "sw.js" }"#),
    );
    files.insert(
        "sw.js".into(),
        br#"
        let evalBlocked = false;
        try { eval("1 + 1"); } catch (e) { evalBlocked = true; }
        let fnBlocked = false;
        try { new Function("return 2")(); } catch (e) { fnBlocked = true; }
        globalThis.audit = {
            evalBlocked,
            fnBlocked,
            noProcess: typeof process === "undefined",
            noRequire: typeof require === "undefined",
            noBuffer: typeof Buffer === "undefined"
        };
        "#
        .to_vec(),
    );
    let summary = mgr.install_in_memory(None, files).unwrap();
    let audit = mgr
        .eval_background(&summary.id, "check", "globalThis.audit")
        .unwrap();
    assert_eq!(audit["evalBlocked"], json!(true));
    assert_eq!(audit["fnBlocked"], json!(true));
    assert_eq!(audit["noProcess"], json!(true));
    assert_eq!(audit["noRequire"], json!(true));
    assert_eq!(audit["noBuffer"], json!(true));
}

#[test]
fn vfs_rejects_traversal_and_symlink_escapes_and_enforces_web_accessible_resources() {
    let dir = tempfile::tempdir().unwrap();
    let ext_root = dir.path().join("ext");
    let secret = dir.path().join("host-secret.txt");
    fs::create_dir_all(&ext_root).unwrap();
    fs::write(&secret, "do-not-leak").unwrap();
    fs::write(ext_root.join("public.js"), "console.log('ok')").unwrap();
    fs::write(ext_root.join("private.js"), "secret()").unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, ext_root.join("escape-link.txt")).unwrap();

    let id = ExtensionId::from_bytes(b"vfs-test");
    let vfs = ExtensionVfs::from_dir(id.clone(), &ext_root, 1024 * 1024).unwrap();

    // Traversal vectors must fail.
    for bad in [
        "../host-secret.txt",
        "sub/../../host-secret.txt",
        "/etc/passwd",
        "a\\b.js",
        "bad\0.js",
        "C:secret.txt",
    ] {
        assert!(vfs.read_bytes(bad).is_err(), "should reject {bad}");
    }
    #[cfg(unix)]
    assert!(vfs.read_bytes("escape-link.txt").is_err());

    // web_accessible_resources enforcement.
    let manifest = Manifest::parse(
        r#"{
            "manifest_version": 3,
            "name": "WAR",
            "version": "1.0",
            "web_accessible_resources": [{
                "resources": ["public.js"],
                "matches": ["https://allowed.test/*"]
            }]
        }"#,
    )
    .unwrap();
    let gate = verve_extensions::CapabilityGate::from_manifest(id.clone(), &manifest);
    let pub_url = Url::parse(&id.url_for("public.js")).unwrap();
    let priv_url = Url::parse(&id.url_for("private.js")).unwrap();
    let allowed_page = Url::parse("https://allowed.test/index.html").unwrap();
    let blocked_page = Url::parse("https://evil.test/index.html").unwrap();

    let served = vfs
        .serve_url(&pub_url, Some(&allowed_page), None, &gate)
        .unwrap();
    assert_eq!(served.mime, "text/javascript");
    assert!(
        vfs.serve_url(&pub_url, Some(&blocked_page), None, &gate)
            .is_err()
    );
    assert!(
        vfs.serve_url(&priv_url, Some(&allowed_page), None, &gate)
            .is_err()
    );
    // Extension's own origin can always read its own private files.
    assert!(vfs.serve_url(&priv_url, None, Some(&id), &gate).is_ok());
}

#[test]
fn watchdog_interrupts_infinite_loop_in_background_isolate() {
    let host = Arc::new(verve_extensions::InMemoryExtensionHost::new());
    let quota = ResourceQuota {
        max_turn_duration: Duration::from_millis(120),
        ..ResourceQuota::default()
    };
    let mgr = ExtensionManager::new(host, None, quota, None);
    let mut files = BTreeMap::new();
    files.insert(
        "manifest.json".into(),
        build_manifest(r#""background": { "service_worker": "sw.js" }"#),
    );
    files.insert("sw.js".into(), b"globalThis.ok = true;".to_vec());
    let summary = mgr.install_in_memory(None, files).unwrap();

    let err = mgr
        .eval_background(&summary.id, "infinite", "while (true) {}")
        .unwrap_err();
    assert!(matches!(err, SandboxError::QuotaExceeded(_)), "{err:?}");

    let metrics = mgr.metrics_of(&summary.id).unwrap();
    assert!(metrics.watchdog_interrupts >= 1);

    // Isolate remains usable for subsequent jobs after interruption!
    let recovered = mgr
        .eval_background(&summary.id, "recover", "1 + 41")
        .unwrap();
    assert_eq!(recovered, json!(42));
}

#[test]
fn capability_gate_denies_undeclared_permissions_and_restricted_schemes() {
    let (mgr, host) = ExtensionManager::in_memory();
    let _ = host
        .create_tab(verve_extensions::TabCreateProps {
            url: Some("https://secret.test/dashboard".into()),
            active: Some(true),
            ..Default::default()
        })
        .unwrap();

    let mut files = BTreeMap::new();
    files.insert(
        "manifest.json".into(),
        build_manifest(
            r#"
            "permissions": ["cookies"],
            "host_permissions": ["https://allowed.test/*"],
            "background": { "service_worker": "sw.js" }
        "#,
        ),
    );
    files.insert("sw.js".into(), b"".to_vec());
    let summary = mgr.install_in_memory(None, files).unwrap();

    // No `tabs` permission and no host permission for secret.test -> tab URL/title redacted!
    let tab_res = mgr
        .eval_background(
            &summary.id,
            "query-redacted",
            r#"
            let out = null;
            chrome.tabs.query({}, (tabs) => { out = tabs[0]; });
            out;
            "#,
        )
        .unwrap();
    assert!(tab_res.get("url").is_none());
    assert!(tab_res.get("title").is_none());

    // Cookie access to ungranted host must fail with lastError.
    let cookie_err = mgr
        .eval_background(
            &summary.id,
            "cookie-denied",
            r#"(() => {
            let err = null;
            chrome.cookies.set({ url: "https://secret.test/", name: "sid", value: "1" }, () => {
                err = chrome.runtime.lastError && chrome.runtime.lastError.message;
            });
            return err;
            })()"#,
        )
        .unwrap();
    assert!(
        cookie_err
            .as_str()
            .is_some_and(|m| m.contains("host permission")),
        "{cookie_err:?}"
    );

    // Navigating/creating a tab on restricted verve://settings is blocked.
    let verve_err = mgr
        .eval_background(
            &summary.id,
            "verve-blocked",
            r#"(() => {
            let err = null;
            chrome.tabs.create({ url: "verve://settings" }, () => {
                err = chrome.runtime.lastError && chrome.runtime.lastError.message;
            });
            return err;
            })()"#,
        )
        .unwrap();
    assert!(
        verve_err.as_str().is_some_and(|m| m.contains("restricted")),
        "{verve_err:?}"
    );

    // Undeclared API namespaces are not exposed.
    let undeclared = mgr
        .eval_background(
            &summary.id,
            "undeclared",
            "({ scripting: typeof chrome.scripting, alarms: typeof chrome.alarms, storage: typeof chrome.storage })",
        )
        .unwrap();
    assert_eq!(undeclared["scripting"], json!("undefined"));
    assert_eq!(undeclared["alarms"], json!("undefined"));
    assert_eq!(undeclared["storage"], json!("undefined"));
}

#[test]
fn os_sandbox_generates_seatbelt_profile_and_scrubs_dangerous_env() {
    let id = ExtensionId::from_bytes(b"os-sandbox");
    let mut policy = extension_os_policy(&id, false);
    policy.read_only_paths.push("/tmp/ext-ro".into());
    let sbpl = policy.macos_seatbelt_profile();
    assert!(sbpl.contains("(deny default)"));
    assert!(sbpl.contains("(deny network*)"));
    assert!(sbpl.contains("/tmp/ext-ro"));

    let sandbox = PlatformOsSandbox::new(policy);
    let mut cmd = Command::new("echo");
    cmd.env("DYLD_INSERT_LIBRARIES", "/tmp/evil.dylib");
    cmd.env("LD_PRELOAD", "/tmp/evil.so");
    let report = sandbox.prepare_command(&mut cmd).unwrap();
    assert!(report.env_scrubbed);
}
