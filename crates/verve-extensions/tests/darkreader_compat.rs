#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use url::Url;
use verve_extensions::{
    BackgroundEvent, ExtensionHost, ExtensionManager, InMemoryExtensionHost, MessageSender,
    ResourceQuota, TabCreateProps,
};

const DR_LIKE_MANIFEST: &[u8] = br#"{
    "manifest_version": 3,
    "name": "DarkReader-like MV3",
    "version": "1.0.0",
    "permissions": ["alarms", "fontSettings", "scripting", "storage"],
    "host_permissions": ["*://*/*"],
    "background": { "service_worker": "background/index.js" },
    "content_scripts": [
        {
            "matches": ["<all_urls>"],
            "js": ["inject/proxy.js"],
            "run_at": "document_start",
            "world": "MAIN"
        },
        {
            "matches": ["<all_urls>"],
            "js": ["inject/index.js"],
            "run_at": "document_start",
            "world": "ISOLATED"
        }
    ],
    "content_security_policy": {
        "extension_pages": "default-src 'none'; script-src 'self'; style-src 'self'; connect-src *; object-src 'none'"
    }
}"#;

const DR_LIKE_BG_JS: &[u8] = br#"
globalThis.__drReady = false;
globalThis.__drErr = null;
(async () => {
    try {
        const fonts = await chrome.fontSettings.getFontList();
        const fileAccess = await new Promise(r => chrome.extension.isAllowedFileSchemeAccess(r));
        await chrome.runtime.setUninstallURL('https://darkreader.org/goodbye/');
        const cfgResp = await fetch('/config/theme.json');
        const cfg = await cfgResp.json();
        globalThis.__drFontsCount = fonts.length;
        globalThis.__drFileAccess = fileAccess;
        globalThis.__drBgColor = cfg.bg;
        chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
            if (msg && msg.type === 'get-theme') {
                sendResponse({ bg: cfg.bg, fg: cfg.fg });
                return false;
            }
        });
        globalThis.__drReady = true;
    } catch (e) {
        globalThis.__drErr = String(e);
    }
})();
"#;

#[test]
fn darkreader_apis_csp_connect_star_and_dual_world_content_scripts_work() {
    let (mgr, _host) = ExtensionManager::in_memory();
    let files = BTreeMap::from([
        ("manifest.json".into(), DR_LIKE_MANIFEST.to_vec()),
        ("background/index.js".into(), DR_LIKE_BG_JS.to_vec()),
        (
            "config/theme.json".into(),
            br##"{"bg":"#181a1b","fg":"#e8e6e3"}"##.to_vec(),
        ),
        (
            "inject/proxy.js".into(),
            b"globalThis.__mainProxyRan = true;".to_vec(),
        ),
        (
            "inject/index.js".into(),
            br#"
                globalThis.__hasDomApi = typeof chrome.dom.openOrClosedShadowRoot === 'function';
                chrome.runtime.sendMessage({ type: 'get-theme' }, (theme) => {
                    if (theme && typeof document !== 'undefined') {
                        const style = document.createElement('style');
                        style.className = 'darkreader darkreader--sync';
                        style.textContent = `html { background-color: ${theme.bg}; color: ${theme.fg}; }`;
                        (document.head || document.documentElement).appendChild(style);
                    }
                });
            "#
            .to_vec(),
        ),
    ]);

    let summary = mgr.install_in_memory(None, files).unwrap();
    for _ in 0..40 {
        if mgr
            .eval_background(&summary.id, "poll", "globalThis.__drReady === true")
            .unwrap()
            == json!(true)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let state = mgr
        .eval_background(
            &summary.id,
            "state",
            "({ ready: __drReady, err: __drErr, fonts: __drFontsCount, fileAccess: __drFileAccess, bg: __drBgColor })",
        )
        .unwrap();
    assert_eq!(state["ready"], json!(true), "state={state}");
    assert_eq!(state["err"], json!(null));
    assert!(state["fonts"].as_u64().unwrap() >= 5);
    assert_eq!(state["fileAccess"], json!(false));
    assert_eq!(state["bg"], json!("#181a1b"));

    #[cfg(feature = "dom")]
    {
        let page = Url::parse("https://bright.example.test/").unwrap();
        let mut rt = verve::Runtime::new_web();
        let doc = verve_dom::install(&mut rt, verve_dom::Options::default()).unwrap();
        doc.load_html(
            &mut rt,
            page.as_str(),
            "<!doctype html><html><head><title>Bright</title></head><body><h1>Hello</h1></body></html>",
        );
        let mut cs_host = verve_extensions::ContentScriptHost::new(1, page.as_str());
        for (bundle, ctx) in mgr.content_scripts_for_url(&page) {
            cs_host.schedule_bundle(bundle, Some(ctx));
        }
        for res in cs_host.run_stage(&mut rt, verve_extensions::RunAt::DocumentStart) {
            res.unwrap();
        }
        let main_ran = rt.eval("globalThis.__mainProxyRan === true").unwrap();
        assert_eq!(main_ran.as_boolean(), Some(true));
        let injected = rt
            .eval("document.querySelector('style.darkreader--sync')?.textContent || ''")
            .unwrap();
        let text = injected.as_string().unwrap().to_std_string_lossy();
        assert!(
            text.contains("#181a1b"),
            "expected injected dark style, got '{text}'"
        );
    }
}

#[test]
fn real_darkreader_mv3_boot_and_inject_when_fixture_dir_is_provided() {
    let Ok(dir) = std::env::var("VERVE_DARKREADER_DIR") else {
        return;
    };
    let zip_path = PathBuf::from(dir).join("darkreader-chrome-mv3.zip");
    if !zip_path.is_file() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let host = Arc::new(InMemoryExtensionHost::new());
    let tab = host
        .create_tab(TabCreateProps {
            url: Some("https://example.com/article".to_owned()),
            active: Some(true),
            window_id: Some(1),
            ..Default::default()
        })
        .unwrap();
    let mgr = ExtensionManager::new(
        host.clone(),
        Some(tmp.path().join("profile")),
        ResourceQuota::default(),
        None,
    );
    let t0 = Instant::now();
    let summary = mgr.install_from_path(&zip_path).unwrap();
    println!(
        "[DarkReader] installed id={} name='{}' v={} in {}ms",
        summary.id,
        summary.name,
        summary.version,
        t0.elapsed().as_millis()
    );

    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(50));
        let _ = mgr.eval_background(&summary.id, "pump", "true");
    }
    let errors: Vec<_> = mgr
        .background_events(&summary.id)
        .into_iter()
        .filter(|e| matches!(e, BackgroundEvent::Error(_)))
        .collect();
    assert!(errors.is_empty(), "Dark Reader boot errors: {errors:?}");

    let data_reply = mgr
        .route_runtime_message(
            &summary.id,
            MessageSender {
                id: Some(summary.id.as_str().to_owned()),
                url: Some(summary.id.url_for("ui/popup/index.html")),
                origin: Some(summary.id.origin()),
                ..Default::default()
            },
            json!({ "type": "ui-bg-get-data", "id": 1 }),
        )
        .unwrap();
    assert_eq!(data_reply["data"]["isEnabled"], json!(true));
    assert_eq!(
        data_reply["data"]["settings"]["theme"]["engine"],
        json!("dynamicTheme")
    );

    #[cfg(feature = "dom")]
    verify_darkreader_dom_transform(&mgr, &host, &summary.id, tab.id);

    let mem = mgr.memory_snapshot(&summary.id).unwrap();
    assert!(mem.total_bytes < mem.limit_bytes);
}

#[cfg(feature = "dom")]
fn verify_darkreader_dom_transform(
    mgr: &ExtensionManager,
    host: &Arc<InMemoryExtensionHost>,
    ext_id: &verve_extensions::ExtensionId,
    tab_id: u64,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    host.set_tab_message_handler(Arc::new(move |tid, msg| {
        let _ = tx.send((tid, msg));
        Ok(serde_json::Value::Null)
    }));
    let page = Url::parse("https://example.com/article").unwrap();
    let mut rt = verve::Runtime::new_web();
    let doc = verve_dom::install(&mut rt, verve_dom::Options::default()).unwrap();
    doc.load_html(
        &mut rt,
        page.as_str(),
        r#"<!doctype html><html><head><title>Bright Article</title>
        <style>html, body { background-color: #ffffff; color: #111111; }
        .card { background: #f5f5f5; border: 1px solid #dddddd; }</style></head>
        <body><main class="card"><h1>Bright White Page</h1>
        <p>Testing official Dark Reader v4.9.138 MV3 in Verve.</p></main></body></html>"#,
    );
    let mut cs_host = verve_extensions::ContentScriptHost::new(tab_id, page.as_str());
    let matched = mgr.content_scripts_for_url(&page);
    assert_eq!(matched.len(), 3);
    for (bundle, ctx) in matched {
        cs_host.schedule_bundle(bundle, Some(ctx));
    }
    for stage in [
        verve_extensions::RunAt::DocumentStart,
        verve_extensions::RunAt::DocumentEnd,
        verve_extensions::RunAt::DocumentIdle,
    ] {
        for res in cs_host.run_stage(&mut rt, stage) {
            res.unwrap();
        }
        rt.run_due();
    }
    let mut delivered = 0usize;
    for _ in 0..30 {
        let _ = mgr.eval_background(ext_id, "pump-cs", "true");
        while let Ok((_tid, msg)) = rx.try_recv() {
            delivered += 1;
            let _ = cs_host.deliver_message(&mut rt, &msg);
        }
        rt.run_due();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        delivered >= 1,
        "expected Dark Reader background to push theme"
    );
    let diag = rt
        .eval(
            r#"(() => {
                const styles = Array.from(document.querySelectorAll('style.darkreader'));
                const css = styles.map(s => s.textContent || '').join('\n');
                return JSON.stringify({
                    count: styles.length,
                    hasDarkBg: css.includes('#181a1b'),
                    htmlMode: document.documentElement.getAttribute('data-darkreader-mode'),
                    htmlScheme: document.documentElement.getAttribute('data-darkreader-scheme'),
                });
            })()"#,
        )
        .unwrap();
    let parsed: serde_json::Value =
        serde_json::from_str(&diag.as_string().unwrap().to_std_string_lossy()).unwrap();
    assert!(parsed["count"].as_u64().unwrap() >= 5);
    assert_eq!(parsed["htmlMode"], json!("dynamic"));
    assert_eq!(parsed["htmlScheme"], json!("dark"));
    assert_eq!(parsed["hasDarkBg"], json!(true));
}

#[cfg(feature = "dom")]
fn force_moving_gc_cycles(rt: &mut verve::Runtime) {
    for _ in 0..4 {
        rt.trim_idle_memory();
        let _ = rt.eval(
            "(() => { let a = []; for (let i = 0; i < 2000; i++) a.push({ i, x: 's' + i }); return a.length; })()",
        );
    }
}

#[cfg(feature = "dom")]
const GC_LISTENER_SCRIPT: &[u8] = br#"
globalThis.__received = [];
globalThis.__portReceived = [];
for (let i = 0; i < 4000; i++) { void { idx: i, text: 'nursery-' + i }; }
chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    globalThis.__received.push(msg.seq);
    sendResponse({ ack: msg.seq });
});
chrome.runtime.onConnect.addListener((port) => {
    port.onMessage.addListener((msg) => globalThis.__portReceived.push(msg.n));
});
for (let r = 0; r < 6; r++) {
    let churn = [];
    for (let i = 0; i < 3000; i++) churn.push({ r, i, s: 'gc-' + r + '-' + i });
    churn = null;
}
"#;

#[cfg(feature = "dom")]
#[test]
fn event_and_port_listeners_survive_generational_gc() {
    let tmp = tempfile::tempdir().unwrap();
    let host = Arc::new(InMemoryExtensionHost::new());
    let tab = host
        .create_tab(TabCreateProps {
            url: Some("https://example.com/gc".to_owned()),
            active: Some(true),
            window_id: Some(1),
            ..Default::default()
        })
        .unwrap();
    let mgr = ExtensionManager::new(
        host,
        Some(tmp.path().join("profile")),
        ResourceQuota::default(),
        None,
    );
    let mut files = BTreeMap::new();
    files.insert("manifest.json".to_owned(), DR_LIKE_MANIFEST.to_vec());
    files.insert(
        "background/index.js".to_owned(),
        b"globalThis.__ok = true;".to_vec(),
    );
    files.insert(
        "inject/proxy.js".to_owned(),
        b"globalThis.__proxy = true;".to_vec(),
    );
    files.insert("inject/index.js".to_owned(), GC_LISTENER_SCRIPT.to_vec());
    let summary = mgr.install_in_memory(None, files).unwrap();
    let page = Url::parse("https://example.com/gc").unwrap();
    let mut rt = verve::Runtime::new_web();
    let doc = verve_dom::install(&mut rt, verve_dom::Options::default()).unwrap();
    doc.load_html(
        &mut rt,
        page.as_str(),
        "<!doctype html><html><body></body></html>",
    );

    let mut cs_host = verve_extensions::ContentScriptHost::new(tab.id, page.as_str());
    for (bundle, ctx) in mgr.content_scripts_for_url(&page) {
        cs_host.schedule_bundle(bundle, Some(ctx));
    }
    for res in cs_host.run_stage(&mut rt, verve_extensions::RunAt::DocumentStart) {
        res.unwrap();
    }
    force_moving_gc_cycles(&mut rt);

    let reply = cs_host
        .deliver_message(
            &mut rt,
            &verve_extensions::ExtensionMessage {
                request_id: 1,
                extension_id: summary.id.clone(),
                sender: MessageSender {
                    id: Some(summary.id.as_str().to_owned()),
                    ..Default::default()
                },
                payload: json!({ "seq": 42 }),
            },
        )
        .unwrap();
    assert_eq!(reply, json!({ "ack": 42 }));
    assert_port_survives_gc(&mut cs_host, &mut rt, &summary.id);
}

#[cfg(feature = "dom")]
fn assert_port_survives_gc(
    cs_host: &mut verve_extensions::ContentScriptHost,
    rt: &mut verve::Runtime,
    ext_id: &verve_extensions::ExtensionId,
) {
    cs_host.deliver_port(
        rt,
        ext_id,
        &verve_extensions::PortPacket::Connect(Box::new(verve_extensions::PortDescriptor {
            port_id: 99,
            extension_id: ext_id.clone(),
            name: "gc-port".to_owned(),
            sender: MessageSender::default(),
        })),
    );
    force_moving_gc_cycles(rt);
    cs_host.deliver_port(
        rt,
        ext_id,
        &verve_extensions::PortPacket::Message {
            port_id: 99,
            payload: json!({ "n": 77 }),
        },
    );
    let world = cs_host.world_of(ext_id).unwrap();
    let check = verve::in_world(rt.context(), world, |cx| {
        cx.eval(verve::boa_engine::Source::from_bytes(
            "JSON.stringify({ msg: globalThis.__received, port: globalThis.__portReceived })",
        ))
        .unwrap()
        .as_string()
        .unwrap()
        .to_std_string_lossy()
    });
    assert_eq!(check, r#"{"msg":[42],"port":[77]}"#);
}
