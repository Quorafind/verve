#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use url::Url;
use verve::Runtime;
use verve::browser_net::ResourceType;
use verve_dom::Options as DomOptions;
use verve_extensions::{
    ContentIpcClient, ContentScriptHost, ExtensionHost, ExtensionId, ExtensionManager,
    MessageSender, PortDescriptor, PortPacket, RunAt, SerializedI18nMessage, StorageAreaKind,
    StorageOp, StorageReply, TabQuery, TabSnapshot, worker_entry_from_args,
};

const WORKER_MANIFEST: &str = r#"{
    "manifest_version": 3,
    "name": "Isolated Worker Ext",
    "version": "1.0.0",
    "permissions": ["storage", "tabs", "declarativeNetRequest"],
    "background": { "service_worker": "sw.js" },
    "content_scripts": [{
        "matches": ["https://isolated.test/*"],
        "js": ["content.js"],
        "run_at": "document_end"
    }]
}"#;

const WORKER_SW: &str = r#"
chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
    if (msg && msg.ping) {
        sendResponse({ pong: msg.ping, senderTab: sender.tab && sender.tab.id });
    }
});
chrome.runtime.onConnect.addListener((port) => {
    port.onMessage.addListener((msg) => {
        port.postMessage({ echo: msg.val, name: port.name });
    });
});
"#;

const WORKER_CONTENT_JS: &str = r#"
globalThis.portReplies = [];
chrome.storage.local.set({ fromContent: "saved-over-ipc" }, () => {
    chrome.storage.local.get(["fromBg", "fromContent"], (items) => {
        document.getElementById("storage").textContent = JSON.stringify(items);
    });
});
chrome.runtime.sendMessage({ ping: "hello-worker" }, (resp) => {
    document.getElementById("msg").textContent = JSON.stringify(resp);
});
document.getElementById("i18n").textContent = chrome.i18n.getMessage("hello", ["Verve"]);
const port = chrome.runtime.connect({ name: "stream" });
port.onMessage.addListener((m) => {
    globalThis.portReplies.push(m);
    document.getElementById("port").textContent = JSON.stringify(globalThis.portReplies);
});
port.postMessage({ val: 123 });
"#;

struct TestIpcClient {
    mgr: ExtensionManager,
    tab_id: u64,
    url: String,
}

impl ContentIpcClient for TestIpcClient {
    fn send_runtime_message(
        &self,
        _ext: &ExtensionId,
        target: &ExtensionId,
        mut sender: MessageSender,
        payload: Value,
    ) -> Result<Value, String> {
        sender.tab = Some(TabSnapshot {
            id: self.tab_id,
            url: Some(self.url.clone()),
            ..Default::default()
        });
        self.mgr.route_runtime_message(target, sender, payload)
    }

    fn open_port(
        &self,
        ext: &ExtensionId,
        _target_tab: Option<u64>,
        descriptor: PortDescriptor,
    ) -> Result<(), String> {
        self.mgr.open_port_from_tab(self.tab_id, ext, descriptor)
    }

    fn post_port_message(&self, ext: &ExtensionId, packet: PortPacket) -> Result<(), String> {
        self.mgr
            .route_port_packet_from_tab(self.tab_id, ext, packet)
    }

    fn storage_op(
        &self,
        ext: &ExtensionId,
        area: StorageAreaKind,
        op: StorageOp,
    ) -> Result<StorageReply, String> {
        self.mgr.storage().execute_op(ext, area, op, false, true)
    }
}

fn main() {
    if let Some(code) = worker_entry_from_args() {
        std::process::exit(if code == std::process::ExitCode::SUCCESS {
            0
        } else {
            1
        });
    }
    out_of_process_extension_worker_and_ipc_content_scripts_work_end_to_end();
    if let Ok(dir) = std::env::var("VERVE_DARKREADER_DIR") {
        let zip = std::path::PathBuf::from(dir).join("darkreader-chrome-mv3.zip");
        if zip.is_file() {
            real_darkreader_out_of_process_worker(&zip);
        }
    }
    println!("worker_process: ok");
}

fn out_of_process_extension_worker_and_ipc_content_scripts_work_end_to_end() {
    let (mgr, host) = ExtensionManager::in_memory();
    mgr.set_worker_executable(std::env::current_exe().unwrap());
    let files = BTreeMap::from([
        ("manifest.json".into(), WORKER_MANIFEST.as_bytes().to_vec()),
        ("sw.js".into(), WORKER_SW.as_bytes().to_vec()),
        ("content.js".into(), WORKER_CONTENT_JS.as_bytes().to_vec()),
    ]);
    let summary = mgr.install_in_memory(None, files).unwrap();
    let id = summary.id.clone();

    let worker_pid = mgr.background_pid(&id).expect("out-of-process worker PID");
    assert_ne!(worker_pid, std::process::id());

    let bg_res = mgr
        .eval_background(
            &id,
            "worker-ops",
            r#"
            let created = null;
            chrome.storage.local.set({ fromBg: "worker-wrote-this" }, () => {});
            chrome.tabs.create({ url: "https://isolated.test/home", active: true }, (t) => { created = t; });
            chrome.declarativeNetRequest.updateDynamicRules({
                addRules: [{
                    id: 77,
                    priority: 1,
                    action: { type: "block" },
                    condition: { urlFilter: "||blocked-by-worker.test^" }
                }]
            }, () => {});
            ({ tabUrl: created && created.url });
            "#,
        )
        .unwrap();
    assert_eq!(bg_res["tabUrl"], json!("https://isolated.test/home"));
    assert_eq!(host.query_tabs(&TabQuery::default()).len(), 1);
    assert!(mgr.dnr().as_request_filter().blocks(
        &Url::parse("https://blocked-by-worker.test/ad.js").unwrap(),
        ResourceType::Script,
    ));

    verify_detached_ipc_content_script(&mgr, &id);
    verify_out_of_process_memory_accounting_and_hard_cap(&mgr, &id);
}

fn verify_out_of_process_memory_accounting_and_hard_cap(mgr: &ExtensionManager, id: &ExtensionId) {
    // 1. Live OS physical memory query on the running `--verve-extension` subprocess.
    let snap = mgr.memory_snapshot(id).unwrap();
    assert!(snap.out_of_process);
    assert!(!snap.worker_suspended);
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    assert!(
        snap.worker_rss_bytes > 0,
        "expected live OS RSS > 0 for worker process, got {snap:?}"
    );

    // 2. Synchronous remote GC compaction over IPC returns live JS heap bytes.
    let compacted = mgr.compact_extension(id, true).unwrap();
    assert_eq!(compacted.js_compactions, 1);
    assert!(compacted.js_heap_bytes > 0);

    // 3. MV3 idle suspension kills the worker subprocess -> 0 worker RSS, then wakes cleanly!
    let suspended = mgr.suspend_idle_workers(std::time::Duration::ZERO);
    assert!(!suspended.is_empty());
    let idle = mgr.memory_snapshot(id).unwrap();
    assert!(idle.worker_suspended);
    assert_eq!(idle.worker_rss_bytes, 0);
    assert!(mgr.background_pid(id).is_none());

    let reply = mgr
        .route_runtime_message(
            id,
            MessageSender {
                id: Some(id.as_str().to_owned()),
                ..Default::default()
            },
            json!({ "ping": "wake-subprocess" }),
        )
        .unwrap();
    assert_eq!(reply["pong"], json!("wake-subprocess"));
    assert!(mgr.background_pid(id).is_some());

    // 4. Setting a hard cap below the worker's live OS footprint terminates the worker cleanly.
    mgr.set_extension_memory_limit(id, 1024).unwrap();
    let actions = mgr.enforce_memory_limits();
    assert!(actions.iter().any(|a| matches!(
        a,
        verve_extensions::MemoryEnforcementAction::TerminatedOom { extension_id, .. }
            if extension_id == id
    )));
    let after_oom = mgr.memory_snapshot(id).unwrap();
    assert!(after_oom.worker_suspended);
    assert_eq!(after_oom.worker_rss_bytes, 0);
    assert_eq!(after_oom.oom_terminations, 1);
}

fn verify_detached_ipc_content_script(mgr: &ExtensionManager, id: &ExtensionId) {
    let pending_ports: Arc<Mutex<Vec<PortPacket>>> = Arc::default();
    let sink_ports = Arc::clone(&pending_ports);
    mgr.set_tab_port_sink(Arc::new(move |_tab_id, _ext_id, packet| {
        sink_ports.lock().unwrap().push(packet);
    }));

    let url = Url::parse("https://isolated.test/home").unwrap();
    let mut bundle = mgr.content_scripts_for_url(&url).remove(0).0;
    bundle.i18n_messages.insert(
        "hello".into(),
        SerializedI18nMessage {
            template: "Hello $1!".into(),
            placeholders: BTreeMap::new(),
        },
    );

    let mut runtime = Runtime::new_web();
    let doc = verve_dom::install(&mut runtime, DomOptions::default()).unwrap();
    doc.load_html(
        &mut runtime,
        url.as_str(),
        "<!doctype html><div id='storage'></div><div id='msg'></div><div id='i18n'></div><div id='port'></div>",
    );

    let mut cs_host = ContentScriptHost::new(9, url.as_str());
    cs_host.set_ipc_client(Arc::new(TestIpcClient {
        mgr: mgr.clone(),
        tab_id: 9,
        url: url.as_str().to_owned(),
    }));
    cs_host.schedule_bundle(bundle, None);
    for res in cs_host.run_stage(&mut runtime, RunAt::DocumentEnd) {
        assert!(res.is_ok(), "{res:?}");
    }

    drain_port_replies(&pending_ports, &cs_host, &mut runtime);
    assert_content_dom_results(&mut runtime, mgr, id);
}

fn drain_port_replies(
    pending_ports: &Arc<Mutex<Vec<PortPacket>>>,
    cs_host: &ContentScriptHost,
    runtime: &mut Runtime,
) {
    for _ in 0..40 {
        runtime.run_due();
        let drained: Vec<PortPacket> = pending_ports.lock().unwrap().drain(..).collect();
        for pkt in drained {
            cs_host.deliver_port_routed(runtime, &pkt);
        }
        runtime.run_due();
        if !eval_text(runtime, "port").is_empty() && !eval_text(runtime, "msg").is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}

fn assert_content_dom_results(runtime: &mut Runtime, mgr: &ExtensionManager, id: &ExtensionId) {
    let storage_val: Value = serde_json::from_str(&eval_text(runtime, "storage")).unwrap();
    assert_eq!(storage_val["fromBg"], json!("worker-wrote-this"));
    assert_eq!(storage_val["fromContent"], json!("saved-over-ipc"));

    let msg_val: Value = serde_json::from_str(&eval_text(runtime, "msg")).unwrap();
    assert_eq!(msg_val["pong"], json!("hello-worker"));
    assert_eq!(msg_val["senderTab"], json!(9));
    assert_eq!(eval_text(runtime, "i18n"), "Hello Verve!");

    let port_val: Value = serde_json::from_str(&eval_text(runtime, "port")).unwrap();
    assert_eq!(port_val[0]["echo"], json!(123));
    assert_eq!(port_val[0]["name"], json!("stream"));

    let host_items = mgr.storage().read_items(id, StorageAreaKind::Local, None);
    assert_eq!(
        host_items.get("fromContent"),
        Some(&json!("saved-over-ipc"))
    );
}

fn eval_text(runtime: &mut Runtime, el: &str) -> String {
    runtime
        .eval(&format!("document.getElementById('{el}').textContent"))
        .unwrap()
        .as_string()
        .unwrap()
        .to_std_string_lossy()
}

fn real_darkreader_out_of_process_worker(zip_path: &std::path::Path) {
    let tmp = tempfile::tempdir().unwrap();
    let host = Arc::new(verve_extensions::InMemoryExtensionHost::new());
    let tab = host
        .create_tab(verve_extensions::TabCreateProps {
            url: Some("https://example.com/article".to_owned()),
            active: Some(true),
            window_id: Some(1),
            ..Default::default()
        })
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    host.set_tab_message_handler(Arc::new(move |tab_id, msg| {
        let _ = tx.send((tab_id, msg));
        Ok(Value::Null)
    }));

    let mgr = ExtensionManager::new(
        host,
        Some(tmp.path().join("profile")),
        verve_extensions::ResourceQuota::default(),
        None,
    );
    mgr.set_worker_executable(std::env::current_exe().unwrap());
    let summary = mgr.install_from_path(zip_path).unwrap();
    let worker_pid = mgr
        .background_pid(&summary.id)
        .expect("Dark Reader worker PID");
    assert_ne!(worker_pid, std::process::id());

    let ui_reply = mgr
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
    assert_eq!(ui_reply["data"]["isEnabled"], json!(true));

    verify_oop_darkreader_page(&mgr, tab.id, &rx);
}

fn verify_oop_darkreader_page(
    mgr: &ExtensionManager,
    tab_id: u64,
    rx: &std::sync::mpsc::Receiver<(u64, verve_extensions::ExtensionMessage)>,
) {
    let page = Url::parse("https://example.com/article").unwrap();
    let mut rt = Runtime::new_web();
    let doc = verve_dom::install(&mut rt, DomOptions::default()).unwrap();
    doc.load_html(
        &mut rt,
        page.as_str(),
        "<!doctype html><html><head><style>html,body{background:#fff;color:#111;}</style></head><body><h1>Bright</h1></body></html>",
    );
    let mut cs_host = ContentScriptHost::new(tab_id, page.as_str());
    cs_host.set_ipc_client(Arc::new(TestIpcClient {
        mgr: mgr.clone(),
        tab_id,
        url: page.as_str().to_owned(),
    }));
    for (bundle, _) in mgr.content_scripts_for_url(&page) {
        cs_host.schedule_bundle(bundle, None);
    }
    for stage in [
        RunAt::DocumentStart,
        RunAt::DocumentEnd,
        RunAt::DocumentIdle,
    ] {
        for res in cs_host.run_stage(&mut rt, stage) {
            res.unwrap();
        }
        rt.run_due();
    }
    let mut delivered = 0usize;
    for _ in 0..30 {
        while let Ok((_tid, msg)) = rx.try_recv() {
            delivered += 1;
            let _ = cs_host.deliver_message(&mut rt, &msg);
        }
        rt.run_due();
        let count = rt
            .eval("document.querySelectorAll('style.darkreader').length")
            .unwrap()
            .as_number()
            .unwrap_or(0.0);
        if delivered > 0 && count >= 5.0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    let mode = rt
        .eval("document.documentElement.getAttribute('data-darkreader-mode') || ''")
        .unwrap()
        .as_string()
        .unwrap()
        .to_std_string_lossy();
    assert!(delivered >= 1);
    assert_eq!(mode, "dynamic");
}
