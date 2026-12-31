#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use serde_json::json;
use url::Url;
use verve::Runtime;
use verve_dom::Options as DomOptions;
use verve_extensions::{
    ContentScriptHost, CssInjection, DynamicScriptInjection, ExecutionWorld, ExtensionManager,
    ExtensionMessage, MessageSender, RunAt,
};

const LIFECYCLE_MANIFEST: &str = r#"{
    "manifest_version": 3,
    "name": "Content Script Lifecycle",
    "version": "1.0.0",
    "permissions": ["storage"],
    "background": { "service_worker": "sw.js" },
    "content_scripts": [
        {
            "matches": ["https://docs.test/*"],
            "js": ["start.js"],
            "css": ["theme.css"],
            "run_at": "document_start"
        },
        {
            "matches": ["https://docs.test/*"],
            "js": ["end.js"],
            "run_at": "document_end"
        },
        {
            "matches": ["https://docs.test/*"],
            "js": ["idle.js"],
            "run_at": "document_idle"
        }
    ]
}"#;

const LIFECYCLE_SW: &str = r#"
chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
    if (msg.cmd === "greet") {
        sendResponse({ reply: "bg-ack:" + msg.who + ":" + sender.tab.id });
    }
});
"#;

const LIFECYCLE_END_JS: &str = r#"
window.stageOrder.push('end');
chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (msg.ask === 'stages') {
        sendResponse({ stages: window.stageOrder });
    }
});
chrome.runtime.sendMessage({ cmd: "greet", who: "content" }, (resp) => {
    document.getElementById("greeting").textContent = resp.reply;
});
"#;

fn lifecycle_files() -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([
        (
            "manifest.json".into(),
            LIFECYCLE_MANIFEST.as_bytes().to_vec(),
        ),
        ("sw.js".into(), LIFECYCLE_SW.as_bytes().to_vec()),
        (
            "theme.css".into(),
            b"#banner { display: none !important; }".to_vec(),
        ),
        (
            "start.js".into(),
            b"window.stageOrder = ['start'];".to_vec(),
        ),
        ("end.js".into(), LIFECYCLE_END_JS.as_bytes().to_vec()),
        (
            "idle.js".into(),
            b"window.stageOrder.push('idle');".to_vec(),
        ),
    ])
}

fn eval_string(runtime: &mut Runtime, code: &str) -> String {
    runtime
        .eval(code)
        .unwrap()
        .as_string()
        .unwrap()
        .to_std_string_lossy()
}

#[test]
fn content_scripts_run_across_lifecycle_stages_and_exchange_messages_with_background() {
    let (mgr, _host) = ExtensionManager::in_memory();
    let summary = mgr.install_in_memory(None, lifecycle_files()).unwrap();

    let mut runtime = Runtime::new_web();
    let doc = verve_dom::install(&mut runtime, DomOptions::default()).unwrap();
    doc.load_html(
        &mut runtime,
        "https://docs.test/guide",
        "<!doctype html><div id='banner' style='display:block'>Ad</div><p id='greeting'>none</p>",
    );

    let url = Url::parse("https://docs.test/guide").unwrap();
    let mut cs_host = ContentScriptHost::new(7, url.as_str());
    for (bundle, ctx) in mgr.content_scripts_for_url(&url) {
        cs_host.schedule_bundle(bundle, Some(ctx));
    }

    for stage in [
        RunAt::DocumentStart,
        RunAt::DocumentEnd,
        RunAt::DocumentIdle,
    ] {
        for r in cs_host.run_stage(&mut runtime, stage) {
            assert!(r.is_ok(), "{stage:?}: {r:?}");
        }
    }

    assert_eq!(
        eval_string(
            &mut runtime,
            "getComputedStyle(document.getElementById('banner')).display"
        ),
        "none"
    );
    assert_eq!(
        eval_string(
            &mut runtime,
            "document.getElementById('greeting').textContent"
        ),
        "bg-ack:content:7"
    );

    let reply = cs_host
        .deliver_message(
            &mut runtime,
            &ExtensionMessage {
                request_id: 99,
                extension_id: summary.id.clone(),
                sender: MessageSender::default(),
                payload: json!({ "ask": "stages" }),
            },
        )
        .unwrap();
    assert_eq!(reply["stages"], json!(["start", "end", "idle"]));
}

#[test]
fn dynamic_css_and_main_world_script_execution_work_on_dom() {
    let (mgr, _host) = ExtensionManager::in_memory();
    let summary = mgr.install_in_memory(None, lifecycle_files()).unwrap();

    let mut runtime = Runtime::new_web();
    let doc = verve_dom::install(&mut runtime, DomOptions::default()).unwrap();
    doc.load_html(
        &mut runtime,
        "https://docs.test/guide",
        "<!doctype html><p id='greeting'>hi</p>",
    );

    let mut cs_host = ContentScriptHost::new(8, "https://docs.test/guide");
    cs_host.insert_css(
        &mut runtime,
        &CssInjection {
            extension_id: summary.id.clone(),
            key: "dyn".into(),
            css: "#greeting { font-size: 24px; }".into(),
            user_origin: true,
        },
    );
    assert_eq!(
        eval_string(
            &mut runtime,
            "getComputedStyle(document.getElementById('greeting')).fontSize"
        ),
        "24px"
    );
    cs_host.remove_css(&mut runtime, &summary.id, "dyn");

    let main_eval = cs_host
        .execute_dynamic(
            &mut runtime,
            &DynamicScriptInjection {
                extension_id: summary.id.clone(),
                manifest_raw: json!({"manifest_version": 3, "name": "X", "version": "1"}),
                permissions: vec![],
                world: ExecutionWorld::Main,
                files: vec![],
                func_source: Some(
                    "(a, b) => ({ sum: a + b, hasChrome: typeof chrome !== 'undefined' })".into(),
                ),
                args: vec![json!(19), json!(23)],
                ui_locale: "en-US".into(),
                i18n_messages: BTreeMap::new(),
            },
            None,
        )
        .unwrap();
    assert_eq!(main_eval[0]["sum"], json!(42));
    assert_eq!(main_eval[0]["hasChrome"], json!(false));
}
