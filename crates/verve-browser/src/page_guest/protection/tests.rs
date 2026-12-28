//! 从真实页面到传输边界，验证被拦截的请求连预检也不会发出。

#![allow(clippy::unwrap_used, reason = "共享模拟传输中的断言仅在测试中使用")]

use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use verve::isolate::Guest;
use verve::transport::{Transport, TransportReply, TransportRequest, preconnect};
use verve_layout::HeadlessMeasurer;

use crate::cookies::BrowserCookies;
use crate::page_guest::{PageConfig, WebPageGuest};
use crate::protection::{Plugin, Settings};

#[path = "../../../../verve/tests/support/transport.rs"]
mod canned;
use canned::{Answer, Fake};

fn page(cookies: &BrowserCookies) -> WebPageGuest {
    WebPageGuest::new(PageConfig {
        viewport: (800., 600.),
        scale: 1.,
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: cookies.clone(),
        remote_fonts: false,
        frame_waker: None,
        live_videos: None,
    })
}

fn until(guest: &mut WebPageGuest, condition: &str) {
    let started = Instant::now();
    loop {
        guest.tick();
        if guest.eval_string(condition).expect("condition") == "true" {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(5), "{condition}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[derive(Default)]
struct Hints(AtomicUsize);

impl Transport for Hints {
    fn start(&self, _: TransportRequest, _: TransportReply) {
        panic!("unexpected request")
    }
    fn pull(&self, _: u64) {}
    fn cancel(&self, _: u64) {}
    fn preconnect(&self, _: &url::Url, _: bool) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn speculative_connections_obey_live_profile_rules_without_counting_loads() {
    let cookies = BrowserCookies::new();
    let mut guest = page(&cookies);
    let hints = Arc::new(Hints::default());
    guest.runtime.set_proxy_env(None);
    guest.runtime.set_transport(Some(hints.clone()));
    let url = url::Url::parse("https://resource.test/").expect("URL");
    let mut settings = Settings::default();
    settings
        .plugins
        .push(Plugin::parse("test", "resource.test").expect("rules"));
    cookies.protection().apply(&settings).expect("enable");
    for with_tls in [false, true] {
        preconnect(guest.runtime.context(), &url, with_tls);
    }
    assert_eq!(hints.0.load(Ordering::Relaxed), 0);
    assert_eq!(cookies.protection().counts().total(), 0);
    let mut other = page(&BrowserCookies::new());
    other.runtime.set_proxy_env(None);
    other.runtime.set_transport(Some(hints.clone()));
    preconnect(other.runtime.context(), &url, true);
    assert_eq!(hints.0.load(Ordering::Relaxed), 1);
    cookies
        .protection()
        .apply(&Settings::default())
        .expect("disable");
    preconnect(guest.runtime.context(), &url, false);
    assert_eq!(hints.0.load(Ordering::Relaxed), 2);
}

#[test]
fn blocks_before_transport_and_tracks_the_final_top_level_site() {
    let cookies = BrowserCookies::new();
    let mut settings = Settings::default();
    settings.plugins.push(
        Plugin::parse(
            "test",
            r#"{"version":1,"name":"test","rules":[
        {"domain":"page.test","path_prefix":"/blocked.js","types":["script"]},
        {"domain":"page.test","path_prefix":"/frame","types":["subFrame"]},
        {"domain":"page.test","path_prefix":"/denied","types":["xhr"]},
        {"domain":"tracker.test"}
    ]}"#,
        )
        .expect("local rules"),
    );
    cookies.protection().apply(&settings).expect("enable");
    let wire = Fake::new(|request| match request.url.path() {
        "/start" => Answer::redirect(302, "http://page.test/home"),
        "/home" => Answer::ok(
            r#"<!doctype html>
            <script src="/blocked.js"></script>
            <script src="/allowed.js"></script>
            <iframe src="/frame"></iframe>"#,
        )
        .header("content-type", "text/html"),
        "/allowed.js" => {
            Answer::ok("window.loaded = true").header("content-type", "text/javascript")
        }
        "/redirect" => Answer::redirect(302, "/denied"),
        "/denied" => Answer::ok("ok"),
        _ => Answer::status(404),
    });
    let mut guest = page(&cookies);
    guest.runtime.set_transport(Some(wire.clone()));
    guest.load_url("http://tracker.test/start");
    until(
        &mut guest,
        "window.loaded === true && document.readyState === 'complete'",
    );
    guest
        .eval_string(
            r#"
        window.errors = 0;
        fetch('/redirect').catch(() => errors++);
        fetch('http://tracker.test/pixel', {method:'PUT',headers:{'X-Example':'1'}})
            .catch(() => errors++);
        const x = new XMLHttpRequest();
        x.open('GET', '/denied');
        x.onerror = () => errors++;
        x.send();
        const worker = new Worker(URL.createObjectURL(new Blob([
            "fetch('http://page.test/denied').catch(() => postMessage('blocked'))"
        ], {type:'text/javascript'})));
        worker.onmessage = e => { if(e.data === 'blocked') errors++; };
    "#,
        )
        .expect("start requests");
    until(&mut guest, "errors === 4");
    assert_eq!(cookies.protection().counts().plugins, 6);
    let requests = wire.requests();
    let paths: Vec<_> = requests.iter().map(|r| r.url.path()).collect();
    assert_eq!(paths, ["/start", "/home", "/allowed.js", "/redirect"]);

    settings.paused.insert("page.test".into());
    cookies.protection().apply(&settings).expect("pause");
    guest
        .eval_string("fetch('/denied').then(r => window.allowed = r.ok)")
        .expect("retry");
    until(&mut guest, "window.allowed === true");
    assert_eq!(wire.count("start GET /denied"), 1);
    assert_eq!(cookies.protection().counts().plugins, 6);
}

#[test]
fn direct_fetch_and_websocket_are_filtered_before_connect() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("local listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let cookies = BrowserCookies::new();
    let mut settings = Settings::default();
    settings
        .plugins
        .push(Plugin::parse("test", "||127.0.0.1^").expect("rules"));
    cookies.protection().apply(&settings).expect("enable");
    let mut guest = page(&cookies);
    guest.runtime.set_transport(None);
    guest.document.load_html(
        &mut guest.runtime,
        &format!("http://{addr}/"),
        "<!doctype html>",
    );
    guest.tick();
    guest
        .eval_string(&format!(
            r#"
        window.failed = false;
        fetch('http://{addr}/denied').catch(() => window.failed = true);
        const ws = new WebSocket('ws://{addr}/denied');
    "#
        ))
        .expect("start direct requests");
    until(
        &mut guest,
        "window.failed && ws.readyState === WebSocket.CLOSED",
    );
    assert_eq!(cookies.protection().counts().plugins, 2);
    assert_eq!(
        listener.accept().expect_err("no socket").kind(),
        std::io::ErrorKind::WouldBlock
    );
}
