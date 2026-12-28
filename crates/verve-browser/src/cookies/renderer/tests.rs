use super::*;
use crate::protection::{Plugin, Settings};
use std::sync::{OnceLock, Weak};
use verve::browser_net::CookieJar;
use verve_dom::{StorageChange, StorageRead};

fn wire<T: Serialize + serde::de::DeserializeOwned>(message: T) -> T {
    let packet = postcard::to_allocvec(&message).expect("encode");
    postcard::from_bytes(&packet).expect("decode")
}

/// 让请求和推送都经过真实的消息编解码。仅绑定这个标签，不允许请求方选择 Profile。
fn connect(tab: BrowserCookies) -> Arc<Client> {
    let endpoint = Arc::new(OnceLock::<Weak<Client>>::new());
    let receiver = endpoint.clone();
    let mut server = Server::new(
        tab,
        Arc::new(move |update| {
            if let Some(client) = receiver.get().and_then(Weak::upgrade) {
                client.receive(wire(update)).expect("policy update");
            }
        }),
    );
    let initial = server.subscribe();
    let host = Arc::new(Mutex::new(server));
    let notify = host.clone();
    let client = Client::new(
        Arc::new(move |request| {
            host.lock()
                .expect("host")
                .receive(wire(request))
                .ok()
                .map(wire)
        }),
        Arc::new(move |request| {
            notify
                .lock()
                .expect("host")
                .receive(wire(request))
                .expect("notification");
        }),
    );
    let _ = endpoint.set(Arc::downgrade(&client));
    client.receive(wire(initial)).expect("initial rules");
    client
}

#[test]
fn script_cookies_use_the_bound_profile_and_never_expose_http_only() {
    assert_eq!(
        cookie_target("https://user@site.test:8080/path?q=1#part").as_deref(),
        Some("https://site.test:8080/path")
    );
    let profile = BrowserCookies::new();
    let url = Url::parse("https://site.test/path").expect("URL");
    profile.store(&url, "private=one; HttpOnly; Secure; Path=/");
    let first = connect(profile.clone().for_tab());
    let second = connect(profile.clone().for_tab());
    first.set(url.as_str(), "private=two; Path=/");
    first.set(url.as_str(), "ui=blue; Path=/");
    assert_eq!(second.get(url.as_str()), "ui=blue");
    assert_eq!(profile.header(&url), "private=one; ui=blue");
    let other = connect(BrowserCookies::new().for_tab());
    assert!(other.get(url.as_str()).is_empty());
}

#[test]
fn oversized_storage_values_are_rejected_before_the_ipc_queue() {
    let client = Client::new(Arc::new(|_| panic!("unexpected IPC")), Arc::new(|_| {}));
    let site = OriginValue::parse("https://example.test").expect("site");
    let too_large = "x".repeat(5 * 1024 * 1024 + 1);
    assert!(matches!(
        access(&client, &site, false, set("a", &too_large)),
        StorageReply::Flag(false)
    ));
    assert_eq!(get(&client, &site, true, &too_large), None);
}

fn access(
    client: &Client,
    origin: &OriginValue,
    session: bool,
    op: StorageOperation,
) -> StorageReply {
    client
        .access(origin.clone(), session, op)
        .ok()
        .expect("active storage")
}

fn set(key: &str, value: &str) -> StorageOperation {
    StorageOperation::Change(StorageChange::Set(key.into(), value.into()))
}

fn get(client: &Client, site: &OriginValue, session: bool, key: &str) -> Option<String> {
    let read = StorageOperation::Read(StorageRead::Get(key.into()));
    let StorageReply::Value(value) = access(client, site, session, read) else {
        panic!("value reply expected");
    };
    value
}

#[test]
fn writes_are_per_key_and_sessions_follow_the_tab_across_navigation() {
    let profile = BrowserCookies::new();
    let tab = profile.clone().for_tab();
    let a = connect(tab.clone());
    let b = connect(profile.for_tab());
    let site = OriginValue::parse("https://example.org:443/path").expect("site");
    let other = OriginValue::parse("https://example.org:8000").expect("other site");
    access(&a, &site, false, set("a", "red"));
    access(&b, &site, false, set("b", "green"));
    access(&a, &site, true, set("session", "one"));
    assert_eq!(get(&b, &site, false, "a").as_deref(), Some("red"));
    assert_eq!(get(&a, &site, false, "b").as_deref(), Some("green"));
    assert_eq!(get(&b, &other, false, "a"), None);
    assert_eq!(get(&b, &site, true, "session"), None);
    let next = connect(tab);
    assert_eq!(get(&next, &site, true, "session").as_deref(), Some("one"));
    let clear = StorageOperation::Change(StorageChange::Clear);
    access(&a, &site, false, clear);
    assert_eq!(get(&b, &site, false, "b"), None);
}

#[test]
fn opaque_areas_stay_local_and_disconnect_never_uses_an_unpartitioned_copy() {
    let client = Client::new(Arc::new(|_| None), Arc::new(|_| {}));
    let opaque = OriginValue::new_opaque();
    access(&client, &opaque, false, set("a", "local"));
    assert_eq!(get(&client, &opaque, false, "a").as_deref(), Some("local"));
    assert_eq!(get(&client, &opaque, true, "a"), None);
    assert_eq!(get(&client, &OriginValue::new_opaque(), false, "a"), None);
    let site = OriginValue::parse("https://site.test").expect("site");
    assert!(matches!(
        access(&client, &site, false, set("a", "new")),
        StorageReply::Flag(false)
    ));
    let mut server = Server::new(BrowserCookies::new().for_tab(), Arc::new(|_| {}));
    for raw in ["null", "file:///app", "https://site.test/path", "data:,x"] {
        assert!(
            server
                .receive(Request::Storage {
                    origin: raw.into(),
                    session: false,
                    op: set("x", "y"),
                })
                .is_err()
        );
    }
}

#[test]
fn rules_update_in_place_and_only_actual_requests_increment_the_parent_counter() {
    let profile = BrowserCookies::new();
    let target = Url::parse("https://ads.example.org/track").expect("URL");
    let site = Url::parse("https://app.test/").expect("site");
    let policy = profile.protection();
    let settings = Settings {
        plugins: vec![Plugin::parse("personal rules", "ads.example.org").expect("plugin")],
        ..Settings::default()
    };
    policy.apply(&settings).expect("install");
    let client = connect(profile.clone().for_tab());
    let filter = client.for_document(&site);
    assert!(filter.blocks_hint(&target));
    assert!(!filter.blocks(&target, ResourceType::MainFrame));
    assert_eq!(policy.counts().total(), 0);
    assert!(filter.blocks(&target, ResourceType::Script));
    assert_eq!(policy.counts().plugins, 1);
    policy.apply(&Settings::default()).expect("reset");
    assert!(!filter.blocks(&target, ResourceType::Script));
    policy.apply(&settings).expect("install again");
    assert!(filter.blocks(&target, ResourceType::Image));
    assert_eq!(policy.counts().plugins, 2);
}

#[test]
fn only_active_rules_leave_the_profile_and_retired_pages_are_not_notified() {
    let profile = BrowserCookies::new();
    let mut off = Plugin::parse("hidden", "disabled.example.org").expect("plugin");
    off.enabled = false;
    let policy = profile.protection();
    policy
        .apply(&Settings {
            plugins: vec![
                off,
                Plugin::parse("private file name", "ads.example.org").expect("plugin"),
            ],
            ..Settings::default()
        })
        .expect("install");
    let mut host = Server::new(
        profile.clone().for_tab(),
        Arc::new(|_| panic!("retired page")),
    );
    let Response::Rules(Some(bytes)) = host.subscribe() else {
        panic!("custom rules expected");
    };
    let snapshot = std::str::from_utf8(&bytes).expect("rule data");
    assert!(snapshot.contains("ads.example.org"));
    assert!(!snapshot.contains("private file name"));
    assert!(!snapshot.contains("disabled.example.org"));
    drop(host);
    policy.apply(&Settings::default()).expect("reset");
}
