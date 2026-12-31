use super::*;
use crate::protection::{Plugin, Settings};
use std::sync::{OnceLock, Weak};
use verve::browser_net::CookieJar;
use verve_dom::{StorageChange, StorageRead};

fn wire<T: Serialize + serde::de::DeserializeOwned>(message: T) -> T {
    let packet = postcard::to_allocvec(&message).expect("encode");
    postcard::from_bytes(&packet).expect("decode")
}

/// 让请求和推送都经过真实的消息编解码。仅绑定这个标签与已提交站点，不允许请求方越权选择 Profile 或其他源。
fn connect(tab: BrowserCookies, committed_url: &str) -> Arc<Client> {
    let window_id = tab.windows().allocate_window();
    connect_window(tab, window_id, committed_url)
}

fn connect_window(tab: BrowserCookies, window_id: u64, committed_url: &str) -> Arc<Client> {
    let endpoint = Arc::new(OnceLock::<Weak<Client>>::new());
    let receiver = endpoint.clone();
    let mut server = Server::new(
        tab,
        window_id,
        committed_url,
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
    let first = connect(profile.clone().for_tab(), url.as_str());
    let second = connect(profile.clone().for_tab(), url.as_str());
    first.set(url.as_str(), "private=two; Path=/");
    first.set(url.as_str(), "ui=blue; Path=/");
    assert_eq!(second.get(url.as_str()), "ui=blue");
    assert_eq!(profile.header(&url), "private=one; ui=blue");
    let other = connect(BrowserCookies::new().for_tab(), url.as_str());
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
    assert_eq!(storage_value(&client, &site, true, &too_large), None);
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

fn storage_value(client: &Client, site: &OriginValue, session: bool, key: &str) -> Option<String> {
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
    let a = connect(tab.clone(), "https://example.org/path");
    let b = connect(profile.clone().for_tab(), "https://example.org/path");
    let b_other = connect(profile.for_tab(), "https://example.org:8000/");
    let site = OriginValue::parse("https://example.org:443/path").expect("site");
    let other = OriginValue::parse("https://example.org:8000").expect("other site");
    access(&a, &site, false, set("a", "red"));
    access(&b, &site, false, set("b", "green"));
    access(&a, &site, true, set("session", "one"));
    assert_eq!(storage_value(&b, &site, false, "a").as_deref(), Some("red"));
    assert_eq!(
        storage_value(&a, &site, false, "b").as_deref(),
        Some("green")
    );
    assert_eq!(storage_value(&b_other, &other, false, "a"), None);
    assert_eq!(storage_value(&b, &site, true, "session"), None);
    let next = connect(tab, "https://example.org/next");
    assert_eq!(
        storage_value(&next, &site, true, "session").as_deref(),
        Some("one")
    );
    let clear = StorageOperation::Change(StorageChange::Clear);
    access(&a, &site, false, clear);
    assert_eq!(storage_value(&b, &site, false, "b"), None);
}

#[test]
fn opaque_areas_stay_local_and_disconnect_never_uses_an_unpartitioned_copy() {
    let client = Client::new(Arc::new(|_| None), Arc::new(|_| {}));
    let opaque = OriginValue::new_opaque();
    access(&client, &opaque, false, set("a", "local"));
    assert_eq!(
        storage_value(&client, &opaque, false, "a").as_deref(),
        Some("local")
    );
    assert_eq!(storage_value(&client, &opaque, true, "a"), None);
    assert_eq!(
        storage_value(&client, &OriginValue::new_opaque(), false, "a"),
        None
    );
    let site = OriginValue::parse("https://site.test").expect("site");
    assert!(matches!(
        access(&client, &site, false, set("a", "new")),
        StorageReply::Flag(false)
    ));
    let mut server = Server::new(
        BrowserCookies::new().for_tab(),
        1,
        "https://site.test/",
        Arc::new(|_| {}),
    );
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
    let client = connect(profile.clone().for_tab(), site.as_str());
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
        1,
        "https://app.test/",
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

#[test]
fn site_lock_denies_cross_origin_cookies_and_storage_from_compromised_renderer() {
    let profile = BrowserCookies::new();
    let victim_url = Url::parse("https://victim.example/account").expect("victim URL");
    let victim_origin = OriginValue::from_url(&victim_url);
    profile.store(&victim_url, "token=secret; Path=/");

    // Seed victim storage from an authorized victim renderer.
    let victim_client = connect(profile.clone().for_tab(), victim_url.as_str());
    access(&victim_client, &victim_origin, false, set("secret", "42"));
    assert_eq!(
        storage_value(&victim_client, &victim_origin, false, "secret").as_deref(),
        Some("42")
    );

    // A compromised renderer locked to https://evil.example/ tries to steal/overwrite victim data.
    let evil_client = connect(profile.clone().for_tab(), "https://evil.example/landing");
    assert!(evil_client.get(victim_url.as_str()).is_empty());
    evil_client.set(victim_url.as_str(), "token=pwned; Path=/");
    assert_eq!(victim_client.get(victim_url.as_str()), "token=secret");

    assert_eq!(
        storage_value(&evil_client, &victim_origin, false, "secret"),
        None
    );
    assert!(matches!(
        access(
            &evil_client,
            &victim_origin,
            false,
            StorageOperation::Read(StorageRead::Length)
        ),
        StorageReply::Length(0)
    ));
    assert!(matches!(
        access(&evil_client, &victim_origin, false, StorageOperation::Read(StorageRead::Keys)),
        StorageReply::Keys(keys) if keys.is_empty()
    ));
    assert!(matches!(
        access(&evil_client, &victim_origin, false, set("secret", "pwned")),
        StorageReply::Flag(false)
    ));
    assert_eq!(
        storage_value(&victim_client, &victim_origin, false, "secret").as_deref(),
        Some("42")
    );

    // Non-HTTP renderers (e.g. about:blank / chrome-extension://) cannot touch any HTTP origin.
    let ext_client = connect(
        profile.clone().for_tab(),
        "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/popup.html",
    );
    assert!(ext_client.get(victim_url.as_str()).is_empty());
    assert_eq!(
        storage_value(&ext_client, &victim_origin, false, "secret"),
        None
    );

    // Legitimate subdomain cookie setting (same origin) still works.
    let app_url = Url::parse("https://app.victim.example/home").expect("sub URL");
    let app_client = connect(profile.for_tab(), app_url.as_str());
    app_client.set(
        app_url.as_str(),
        "theme=dark; Domain=victim.example; Path=/",
    );
    assert!(app_client.get(app_url.as_str()).contains("theme=dark"));
}

#[test]
fn local_storage_changes_broadcast_to_same_origin_siblings_only_without_self_echo() {
    let profile = BrowserCookies::new();
    let origin = OriginValue::parse("https://app.example").expect("origin");
    let a = connect(profile.clone().for_tab(), "https://app.example/tab-a");
    let b = connect(profile.clone().for_tab(), "https://app.example/tab-b");
    let other = connect(profile.for_tab(), "https://other.example/page");

    let seen_a = Arc::new(Mutex::new(Vec::new()));
    let seen_b = Arc::new(Mutex::new(Vec::new()));
    let seen_other = Arc::new(Mutex::new(Vec::new()));
    let sa = Arc::clone(&seen_a);
    a.set_storage_sink(Some(Arc::new(move |o, d, u| {
        sa.lock().expect("lock").push((o, d, u));
    })));
    let sb = Arc::clone(&seen_b);
    b.set_storage_sink(Some(Arc::new(move |o, d, u| {
        sb.lock().expect("lock").push((o, d, u));
    })));
    let so = Arc::clone(&seen_other);
    other.set_storage_sink(Some(Arc::new(move |o, d, u| {
        so.lock().expect("lock").push((o, d, u));
    })));

    // First write triggers delta on sibling B, never echoes back to writer A, never leaks to other.
    access(&a, &origin, false, set("theme", "dark"));
    // Writing the identical value is a no-op and must not emit a duplicate StorageEvent.
    access(&a, &origin, false, set("theme", "dark"));
    // sessionStorage changes must not broadcast cross-tab StorageEvents.
    access(&a, &origin, true, set("ephemeral", "1"));

    assert!(seen_a.lock().expect("lock").is_empty());
    assert!(seen_other.lock().expect("lock").is_empty());
    let events_b = seen_b.lock().expect("lock");
    assert_eq!(events_b.len(), 1);
    assert_eq!(events_b[0].0, origin);
    assert_eq!(events_b[0].1.key.as_deref(), Some("theme"));
    assert_eq!(events_b[0].1.old_value, None);
    assert_eq!(events_b[0].1.new_value.as_deref(), Some("dark"));
    assert_eq!(events_b[0].2, "https://app.example/tab-a");
}

#[test]
fn broadcast_channel_fans_out_to_same_origin_siblings_with_host_stamped_origin() {
    let profile = BrowserCookies::new();
    let app_origin = OriginValue::parse("https://chat.example").expect("origin");
    let other_origin = OriginValue::parse("https://evil.example").expect("other");
    let a = connect(profile.clone().for_tab(), "https://chat.example/room");
    let b = connect(profile.clone().for_tab(), "https://chat.example/inbox");
    let evil = connect(profile.for_tab(), "https://evil.example/spy");

    let got_a = Arc::new(Mutex::new(Vec::new()));
    let got_b = Arc::new(Mutex::new(Vec::new()));
    let got_evil = Arc::new(Mutex::new(Vec::new()));
    let ga = Arc::clone(&got_a);
    a.set_broadcast_sink(Some(Arc::new(move |o, n, p| {
        ga.lock().expect("lock").push((o, n, p));
    })));
    let gb = Arc::clone(&got_b);
    b.set_broadcast_sink(Some(Arc::new(move |o, n, p| {
        gb.lock().expect("lock").push((o, n, p));
    })));
    let ge = Arc::clone(&got_evil);
    evil.set_broadcast_sink(Some(Arc::new(move |o, n, p| {
        ge.lock().expect("lock").push((o, n, p));
    })));

    a.post(&app_origin, "updates", b"hello".to_vec());
    // Compromised evil renderer tries to spoof app_origin, but host stamps evil's committed origin.
    evil.post(&app_origin, "updates", b"spoof".to_vec());

    assert!(got_a.lock().expect("lock").is_empty());
    assert!(got_evil.lock().expect("lock").is_empty());
    let msgs_b = got_b.lock().expect("lock");
    assert_eq!(msgs_b.len(), 1);
    assert_eq!(msgs_b[0].0, app_origin);
    assert_eq!(msgs_b[0].1, "updates");
    assert_eq!(msgs_b[0].2, b"hello");
    assert_ne!(msgs_b[0].0, other_origin);
}

#[test]
fn indexeddb_host_broker_shares_same_origin_enforces_site_lock_and_clears_site_data() {
    let profile = BrowserCookies::new();
    let app = OriginValue::parse("https://docs.example").expect("app");
    let a = connect(profile.clone().for_tab(), "https://docs.example/a");
    let b = connect(profile.clone().for_tab(), "https://docs.example/b");
    let evil = connect(profile.clone().for_tab(), "https://evil.example/");

    let payload = br#"{"version":3,"stores":{}}"#.to_vec();
    assert!(IdbBackend::save(&*a, &app, "notes", payload.clone()));
    assert_eq!(
        IdbBackend::load(&*b, &app, "notes").as_deref(),
        Some(payload.as_slice())
    );
    assert_eq!(b.list(&app), vec![("notes".to_owned(), 3)]);

    // Site Lock denies cross-origin reads, writes, lists, and deletes.
    assert_eq!(IdbBackend::load(&*evil, &app, "notes"), None);
    assert!(evil.list(&app).is_empty());
    assert!(!IdbBackend::save(
        &*evil,
        &app,
        "notes",
        br#"{"version":9,"stores":{}}"#.to_vec()
    ));
    evil.delete(&app, "notes");
    assert_eq!(
        IdbBackend::load(&*b, &app, "notes").as_deref(),
        Some(payload.as_slice())
    );

    // Clearing profile site data wipes IndexedDB too.
    profile.clear_site_data().expect("clear");
    assert_eq!(IdbBackend::load(&*b, &app, "notes"), None);
    assert!(b.list(&app).is_empty());
}

fn record_window_events(client: &Client) -> Arc<Mutex<Vec<WindowEvent>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    client.set_window_sink(Some(Arc::new(move |event| {
        sink.lock().expect("lock").push(event);
    })));
    events
}

fn track_window_close(profile: &BrowserCookies, id: u64) -> Arc<std::sync::atomic::AtomicBool> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let closed = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&closed);
    profile
        .windows()
        .register_close_hook(id, Arc::new(move || flag.store(true, Ordering::Release)));
    closed
}

#[test]
fn window_broker_enforces_opener_link_host_origin_and_close_permissions() {
    use std::sync::atomic::Ordering;

    let profile = BrowserCookies::new();
    let opener_id = profile.windows().allocate_window();
    let opener = connect_window(
        profile.clone().for_tab(),
        opener_id,
        "https://app.example/login",
    );
    let stranger_id = profile.windows().allocate_window();
    let stranger = connect_window(
        profile.clone().for_tab(),
        stranger_id,
        "https://evil.example/spy",
    );

    // Opener allocates a linked child handle and posts an early message BEFORE child attaches.
    let child_id = opener.allocate_child().expect("child handle");
    assert!(profile.windows().claim_child(opener_id, child_id));
    // Replaying claim_child must be rejected.
    assert!(!profile.windows().claim_child(opener_id, child_id));
    opener.post_message(
        child_id,
        Some("https://auth.example".into()),
        b"early".to_vec(),
    );

    // Stranger cannot post to child or close child.
    let child_closed_hook = track_window_close(&profile, child_id);
    stranger.post_message(child_id, None, b"spoof".to_vec());
    stranger.close_window(child_id);
    assert!(!child_closed_hook.load(Ordering::Acquire));

    // The buffered message is delivered during attachment, before the sink is installed.
    let child = connect_window(
        profile.clone().for_tab(),
        child_id,
        "https://auth.example/oauth",
    );
    let child_events = record_window_events(&child);
    let opener_events = record_window_events(&opener);
    opener.post_message(
        child_id,
        Some("https://auth.example".into()),
        b"hello".to_vec(),
    );
    child.post_message(
        opener_id,
        Some("https://app.example".into()),
        b"token".to_vec(),
    );

    let got_child = child_events.lock().expect("lock");
    assert!(matches!(
        got_child.as_slice(),
        [WindowEvent::Message(msg)]
            if msg.source == opener_id
                && msg.source_origin.serialize() == "https://app.example"
                && msg.payload == b"hello"
    ));
    drop(got_child);

    // Child cannot close its opener, but CAN close itself (target == 0).
    let opener_close_hook = track_window_close(&profile, opener_id);
    child.close_window(opener_id);
    assert!(!opener_close_hook.load(Ordering::Acquire));
    child.close_window(0);
    assert!(child_closed_hook.load(Ordering::Acquire));

    // Closing the child window notifies the opener with WindowEvent::Closed(child_id).
    profile.windows().close_window(child_id);
    let got_opener = opener_events.lock().expect("lock");
    assert!(matches!(
        got_opener.as_slice(),
        [WindowEvent::Message(msg), WindowEvent::Closed(id)]
            if msg.source == child_id
                && msg.source_origin.serialize() == "https://auth.example"
                && msg.payload == b"token"
                && *id == child_id
    ));
}
