#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use url::Url;
use verve::browser_net::ResourceType;
use verve_extensions::{
    DnrDecision, ExtensionManager, InMemoryExtensionHost, MemoryEnforcementAction,
    MemoryPressureLevel, MessageSender, ResourceQuota, StorageAreaKind,
};

fn mv3_manifest(extra_perms: &str, with_dnr: bool) -> Vec<u8> {
    let dnr_block = if with_dnr {
        r#","declarative_net_request":{"rule_resources":[{"id":"static_ads","enabled":true,"path":"rules.json"}]}"#
    } else {
        ""
    };
    format!(
        r#"{{
            "manifest_version": 3,
            "name": "Memory Test Ext",
            "version": "1.0.0",
            "permissions": ["storage", "declarativeNetRequest"{extra_perms}],
            "background": {{ "service_worker": "sw.js" }}
            {dnr_block}
        }}"#
    )
    .into_bytes()
}

#[test]
fn compressed_dnr_index_interns_domains_and_stays_under_tight_budget() {
    let (mgr, _) = ExtensionManager::in_memory();
    // 10,000 rules sharing 250 repeated ad/tracker domains (typical filter list duplication).
    let mut rules_json = String::from("[");
    for i in 1..=10_000u32 {
        if i > 1 {
            rules_json.push(',');
        }
        let dom = format!("tracker-{}.ads.example.test", i % 250);
        let init = format!("publisher-{}.news.example.test", i % 100);
        rules_json.push_str(&format!(
            r#"{{"id":{i},"priority":1,"action":{{"type":"block"}},"condition":{{"urlFilter":"/pixel/{i}","requestDomains":["{dom}"],"initiatorDomains":["{init}"]}}}}"#
        ));
    }
    rules_json.push(']');

    let files = BTreeMap::from([
        ("manifest.json".into(), mv3_manifest("", true)),
        ("sw.js".into(), b"globalThis.ok = true;".to_vec()),
        ("rules.json".into(), rules_json.into_bytes()),
    ]);
    let summary = mgr.install_in_memory(None, files).unwrap();
    assert_eq!(mgr.dnr().compiled_rule_count(), 10_000);
    assert_eq!(mgr.dnr().unique_domain_count(), 350);

    let dnr_bytes = mgr.dnr().estimated_bytes_for_extension(&summary.id);
    // 10,000 rules compressed with domain interning + CSR + VFS AST release should stay < 2.5 MiB.
    assert!(
        dnr_bytes < 2_500_000,
        "expected 10k compiled DNR rules < 2.5 MiB, got {dnr_bytes} bytes"
    );
    // Verify evaluation accuracy on the compressed CSR index.
    let hit = mgr.dnr().evaluate(
        &Url::parse("https://sub.tracker-42.ads.example.test/pixel/42").unwrap(),
        Some(&Url::parse("https://publisher-42.news.example.test/post").unwrap()),
        ResourceType::Script,
        1,
    );
    assert!(matches!(hit, Some(DnrDecision::Block { rule_id: 42, .. })));
    let miss = mgr.dnr().evaluate(
        &Url::parse("https://clean.example.test/app.js").unwrap(),
        Some(&Url::parse("https://publisher-42.news.example.test/post").unwrap()),
        ResourceType::Script,
        1,
    );
    assert!(miss.is_none());
}

#[test]
fn compact_extension_reclaims_temporary_js_garbage_while_preserving_state() {
    let quota = ResourceQuota {
        idle_suspend_after: Duration::ZERO,
        ..ResourceQuota::default()
    };
    let mgr = ExtensionManager::new(Arc::new(InMemoryExtensionHost::new()), None, quota, None);
    let files = BTreeMap::from([
        ("manifest.json".into(), mv3_manifest("", false)),
        (
            "sw.js".into(),
            br#"
            globalThis.retained = "keep-me";
            globalThis.trash = [];
            for (let i = 0; i < 6000; i++) {
                globalThis.trash.push({ idx: i, blob: "x".repeat(512) });
            }
            "#
            .to_vec(),
        ),
    ]);
    let summary = mgr.install_in_memory(None, files).unwrap();
    let id = summary.id;

    let before = mgr.memory_snapshot(&id).unwrap();
    assert!(before.js_heap_bytes > 500_000, "before={before:?}");

    // Drop the temporary array reference and force aggressive compaction.
    mgr.eval_background(&id, "drop-trash", "globalThis.trash = null; true")
        .unwrap();
    let after = mgr.compact_extension(&id, true).unwrap();
    assert_eq!(after.js_compactions, 1);
    assert!(
        after.js_heap_bytes < before.js_heap_bytes,
        "expected compaction to reduce JS heap: before={} after={}",
        before.js_heap_bytes,
        after.js_heap_bytes
    );

    // Live JS state must remain intact after aggressive compaction.
    let kept = mgr
        .eval_background(&id, "check-retained", "globalThis.retained")
        .unwrap();
    assert_eq!(kept, json!("keep-me"));
}

#[test]
fn mv3_idle_suspension_reclaims_worker_ram_while_dnr_stays_active_and_wakes_on_message() {
    let quota = ResourceQuota {
        idle_suspend_after: Duration::ZERO,
        ..ResourceQuota::default()
    };
    let mgr = ExtensionManager::new(Arc::new(InMemoryExtensionHost::new()), None, quota, None);
    let rules = r#"[{
        "id": 1,
        "priority": 1,
        "action": { "type": "block" },
        "condition": { "urlFilter": "||ads.suspended.test^" }
    }]"#;
    let sw = r#"
        chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
            sendResponse({ awake: true, echo: msg.ping });
        });
    "#;
    let files = BTreeMap::from([
        ("manifest.json".into(), mv3_manifest("", true)),
        ("sw.js".into(), sw.as_bytes().to_vec()),
        ("rules.json".into(), rules.as_bytes().to_vec()),
    ]);
    let id = mgr.install_in_memory(None, files).unwrap().id;
    let active_snap = mgr.memory_snapshot(&id).unwrap();
    assert!(!active_snap.worker_suspended);
    assert!(active_snap.worker_rss_bytes > 0);

    // Suspend idle MV3 worker -> worker RAM drops to 0 bytes!
    let actions = mgr.suspend_idle_workers(Duration::ZERO);
    assert!(actions.iter().any(|a| matches!(
        a,
        MemoryEnforcementAction::SuspendedIdle { extension_id, .. } if extension_id == &id
    )));
    let suspended_snap = mgr.memory_snapshot(&id).unwrap();
    assert!(suspended_snap.worker_suspended);
    assert_eq!(suspended_snap.worker_rss_bytes, 0);
    assert_eq!(suspended_snap.js_heap_bytes, 0);
    assert_eq!(suspended_snap.idle_suspensions, 1);

    // DNR blocking MUST keep working while the MV3 service worker is suspended (0 worker RAM)!
    let blocked = mgr.dnr().evaluate(
        &Url::parse("https://ads.suspended.test/banner.js").unwrap(),
        None,
        ResourceType::Script,
        1,
    );
    assert!(matches!(
        blocked,
        Some(DnrDecision::Block { rule_id: 1, .. })
    ));
    assert!(mgr.memory_snapshot(&id).unwrap().worker_suspended);

    // Sending a runtime message transparently wakes the service worker!
    let reply = mgr
        .route_runtime_message(
            &id,
            MessageSender {
                id: Some(id.as_str().to_owned()),
                ..Default::default()
            },
            json!({ "ping": "wake-up" }),
        )
        .unwrap();
    assert_eq!(reply, json!({ "awake": true, "echo": "wake-up" }));
    let woke_snap = mgr.memory_snapshot(&id).unwrap();
    assert!(!woke_snap.worker_suspended);
    assert!(woke_snap.worker_rss_bytes > 0);
}

#[test]
fn hard_memory_cap_terminates_runaway_worker_and_bounds_unlimited_storage() {
    let quota = ResourceQuota {
        max_extension_memory_bytes: 2 * 1024 * 1024, // 2 MiB hard ceiling
        idle_suspend_after: Duration::ZERO,
        ..ResourceQuota::default()
    };
    let mgr = ExtensionManager::new(Arc::new(InMemoryExtensionHost::new()), None, quota, None);
    let files = BTreeMap::from([
        (
            "manifest.json".into(),
            mv3_manifest(r#", "unlimitedStorage""#, false),
        ),
        (
            "sw.js".into(),
            br#"
            globalThis.hoard = [];
            for (let i = 0; i < 1000; i++) {
                globalThis.hoard.push(new Uint8Array(4096));
            }
            "#
            .to_vec(),
        ),
    ]);
    let id = mgr.install_in_memory(None, files).unwrap().id;
    let over = mgr.memory_snapshot(&id).unwrap();
    assert_eq!(over.pressure, MemoryPressureLevel::Exceeded);

    // Host hard-cap watchdog compacts once and then terminates the runaway worker cleanly.
    let actions = mgr.enforce_memory_limits();
    assert!(actions.iter().any(|a| matches!(
        a,
        MemoryEnforcementAction::TerminatedOom { extension_id, .. } if extension_id == &id
    )));
    let after = mgr.memory_snapshot(&id).unwrap();
    assert!(after.worker_suspended);
    assert_eq!(after.worker_rss_bytes, 0);
    assert_eq!(after.oom_terminations, 1);

    // Host storage also enforces the hard memory cap even when `unlimitedStorage` is declared.
    let mut big = BTreeMap::new();
    big.insert("huge".to_owned(), json!("B".repeat(3 * 1024 * 1024)));
    let err = mgr
        .storage()
        .write_items(&id, StorageAreaKind::Local, big, true)
        .unwrap_err();
    assert!(
        err.contains("memory cap exceeded"),
        "unexpected error: {err}"
    );
}
