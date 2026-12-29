//! A page whose embedder opens the connections itself (`verve::transport`): its synchronous
//! `XMLHttpRequest` completes in a nested beat that hears the transport, what the document
//! loads goes through `fetch` and so through the transport, and a worker's requests go through
//! its page's. The transport answers canned responses from a thread of its own
//! (`tests/support/transport.rs` of the kernel); no socket is opened.

#![allow(
    clippy::unwrap_used,
    reason = "the helpers outside a `#[test]` build fixtures; a failure there is the test failing"
)]

use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::common::{Page, on_page};
use boa_engine::Context;
use verve::browser_net::{
    BrowserNet, Decider, RequestHead, Responder, ResponseDecision, ResponseHead,
};
use verve::transport::Transport;
use verve_dom::{LoadRequest, LoadResult, Loader, Options};

#[path = "../../../verve/tests/support/transport.rs"]
mod canned;

use canned::{Answer, Fake};

/// A page at `http://page.test/page` whose requests go through `fake`.
fn page_on(fake: &Arc<Fake>) -> Page {
    let mut page = Page::new(Options {
        url: "http://page.test/page".to_owned(),
        loader: Some(Box::new(ThroughFetch)),
        ..Options::default()
    });
    page.runtime.set_permissions(verve::Permissions::all());
    page.runtime
        .set_worker_permissions(verve::Permissions::all());
    page.runtime
        .set_transport(Some(Arc::clone(fake) as Arc<dyn Transport>));
    page
}

/// A loader that answers no scheme itself: every load of the page goes through `fetch`.
struct ThroughFetch;

impl Loader for ThroughFetch {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        done(LoadResult::failed(request.url, -2, "ERR_FAILED"));
    }

    fn handles(&self, _scheme: &str) -> bool {
        false
    }
}

/// Runs the page until `out` has `count` items, then answers `out`, sorted.
fn outcome(page: &mut Page, count: usize) -> Vec<String> {
    for _ in 0..1000 {
        page.settle();
        page.runtime.run_network_until(None);
        page.document.pump_loads(&mut page.runtime);
        page.runtime
            .wait_for_workers(std::time::Duration::from_millis(5));
        page.runtime.run_workers();
        if page.eval(&format!("out.length >= {count}")) == "true" {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut out: Vec<String> = serde_json::from_str(&page.eval("JSON.stringify(out)")).unwrap();
    out.sort();
    out
}

#[test]
fn a_synchronous_request_completes_through_a_transport_without_waiting_on_naps() {
    on_page(|| {
        // Forty chunks, a pull each: a nested beat that slept its fifty milliseconds for each
        // would take two seconds.
        let fake = Fake::new(|request| match request.url.path() {
            "/many" => (0..40).fold(
                Answer::status(200).header("X-Answer", "many"),
                |answer, n| answer.chunk(format!("[{n}]")),
            ),
            _ => Answer::status(404),
        });
        let mut page = page_on(&fake);
        let started = Instant::now();
        let seen = page.eval(
            "const x = new XMLHttpRequest();
             x.open('GET', '/many', false);
             x.send();
             [x.status, x.getResponseHeader('x-answer'), x.responseText.length].join(' ')",
        );
        let took = started.elapsed();
        assert_eq!(seen, "200 many 150", "{}", page.console());
        assert!(
            took < Duration::from_millis(1200),
            "the wait slept between steps: {took:?}"
        );
        let requests = fake.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.as_str(), "http://page.test/many");
        assert!(requests[0].lenient, "a page's realm reads as browsers read");
        assert_eq!(fake.count("double pull /many"), 0);
    });
}

#[test]
fn a_synchronous_request_hears_a_body_that_came_before_any_pull() {
    on_page(|| {
        let fake = Fake::new(|request| match request.url.path() {
            "/pushed" => Answer::ok("one ").chunk("two").pushed(),
            _ => Answer::status(404),
        });
        let mut page = page_on(&fake);
        let seen = page.eval(
            "const x = new XMLHttpRequest();
             x.open('GET', '/pushed', false);
             x.send();
             [x.status, x.responseText].join(' ')",
        );
        assert_eq!(seen, "200 one two", "{}", page.console());
    });
}

/// A host that decides about each response head from a thread of its own, after a while.
struct SlowHost;

impl BrowserNet for SlowHost {
    fn custom(&self, _: &url::Url) -> bool {
        false
    }

    fn handle(&self, _: RequestHead, _: Option<Vec<u8>>, _: Responder, _: &mut Context) {}

    fn headers_received(
        &self,
        _: &RequestHead,
        response: ResponseHead,
        decide: Decider<ResponseDecision>,
        _: &mut Context,
    ) {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            decide.decide(ResponseDecision::Continue(response));
        });
    }
}

#[test]
fn a_synchronous_request_hears_a_body_that_came_while_its_host_decided_about_the_head() {
    on_page(|| {
        let fake = Fake::new(|request| match request.url.path() {
            "/pushed" => Answer::ok("one ").chunk("two").pushed(),
            _ => Answer::status(404),
        });
        let mut page = page_on(&fake);
        page.runtime
            .set_browser_net(Some(Rc::new(SlowHost) as Rc<dyn BrowserNet>));
        let seen = page.eval(
            "const x = new XMLHttpRequest();
             x.open('GET', '/pushed', false);
             x.send();
             [x.status, x.responseText].join(' ')",
        );
        assert_eq!(seen, "200 one two", "{}", page.console());
    });
}

#[test]
fn a_synchronous_request_that_the_transport_fails_throws_a_network_error() {
    on_page(|| {
        let fake = Fake::new(|_| Answer::Fail("ECONNREFUSED"));
        let mut page = page_on(&fake);
        let seen = page.eval(
            "const x = new XMLHttpRequest();
             x.open('GET', '/refused', false);
             try { x.send(); 'sent' } catch (e) { e.name + ' ' + x.readyState + ' ' + x.status }",
        );
        assert_eq!(seen, "NetworkError 4 0");
    });
}

#[test]
fn the_documents_loads_and_a_pages_fetch_go_through_the_transport() {
    on_page(|| {
        let fake = Fake::new(|request| match request.url.path() {
            "/app.js" => {
                Answer::ok("out.push('script ran')").header("content-type", "text/javascript")
            }
            "/data" => Answer::ok("data"),
            _ => Answer::status(404),
        });
        let mut page = page_on(&fake);
        page.document.load_html(
            &mut page.runtime,
            "http://page.test/page",
            "<!doctype html><title>transport</title>",
        );
        page.eval(
            "globalThis.out = [];
             const script = document.createElement('script');
             script.src = 'http://page.test/app.js';
             document.head.appendChild(script);
             fetch('http://page.test/data').then(r => r.text()).then(text => out.push('fetch ' + text));",
        );
        assert_eq!(outcome(&mut page, 2), ["fetch data", "script ran"]);
        let requests = fake.requests();
        let mut paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["/app.js", "/data"]);
        assert!(requests.iter().all(|request| request.lenient));
    });
}

#[test]
fn a_workers_requests_go_through_its_pages_transport_synchronous_ones_too() {
    on_page(|| {
        let fake = Fake::new(|request| Answer::ok(&format!("answered {}", request.url.path())));
        let mut page = page_on(&fake);
        let worker_source = r#"
            (async () => {
              const text = await (await fetch('http://page.test/async')).text();
              const x = new XMLHttpRequest();
              x.open('GET', 'http://page.test/sync', false);
              x.send();
              postMessage([text, x.responseText].join('|'));
            })();
        "#;
        page.eval(&format!(
            "globalThis.out = [];
             const w = new Worker(URL.createObjectURL(new Blob([{worker_source:?}], {{ type: 'text/javascript' }})));
             w.onmessage = (e) => out.push(e.data);"
        ));
        assert_eq!(
            outcome(&mut page, 1),
            ["answered /async|answered /sync"],
            "{:?}",
            fake.log()
        );
        let mut paths: Vec<String> = fake
            .requests()
            .iter()
            .map(|r| r.url.path().to_owned())
            .collect();
        paths.sort();
        assert_eq!(paths, ["/async", "/sync"]);
    });
}

#[test]
fn page_requests_carry_fetch_metadata_and_bcp47_accept_language() {
    on_page(|| {
        let fake = Fake::new(|request| {
            match request.url.path() {
            "/index.html" => Answer::status(200)
                .header("Content-Type", "text/html")
                .chunk("<!doctype html><head><script>window.out = [];</script><link rel=stylesheet href='/s.css'><script src='/a.js'></script></head><body></body>"),
            "/s.css" => Answer::status(200)
                .header("Content-Type", "text/css")
                .chunk("body { color: red; }"),
            "/a.js" => Answer::status(200)
                .header("Content-Type", "text/javascript")
                .chunk("fetch('https://other.test/api').then(r => r.text()).then(t => { window.out = [t]; });"),
            "/api" => Answer::status(200)
                .header("Access-Control-Allow-Origin", "*")
                .chunk("ok"),
            _ => Answer::status(404),
        }
        });
        let mut page = Page::new(Options {
            url: "about:blank".to_owned(),
            language: Some("zh-CN".to_owned()),
            loader: Some(Box::new(ThroughFetch)),
            ..Options::default()
        });
        page.runtime.set_permissions(verve::Permissions::all());
        page.runtime
            .set_transport(Some(Arc::clone(&fake) as Arc<dyn Transport>));
        page.document
            .navigate_initial(&mut page.runtime, "https://app.example/index.html");
        page.eval("window.out = [];");
        assert_eq!(outcome(&mut page, 1), ["ok"]);

        let hdr = |path: &str, name: &str| -> String {
            let reqs = fake.requests();
            let req = reqs
                .iter()
                .find(|r| r.url.path() == path)
                .unwrap_or_else(|| panic!("missing request for {path}"));
            req.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };

        assert_eq!(hdr("/index.html", "sec-fetch-dest"), "document");
        assert_eq!(hdr("/index.html", "sec-fetch-mode"), "navigate");
        assert_eq!(hdr("/index.html", "sec-fetch-site"), "none");
        assert_eq!(hdr("/index.html", "sec-fetch-user"), "?1");
        assert!(hdr("/index.html", "accept").contains("text/html"));
        assert_eq!(
            hdr("/index.html", "accept-language"),
            "zh-CN,zh;q=0.9,en;q=0.8"
        );

        assert_eq!(hdr("/s.css", "sec-fetch-dest"), "style");
        assert_eq!(hdr("/s.css", "sec-fetch-mode"), "no-cors");
        assert_eq!(hdr("/s.css", "sec-fetch-site"), "same-origin");
        assert!(hdr("/s.css", "accept").contains("text/css"));

        assert_eq!(hdr("/a.js", "sec-fetch-dest"), "script");
        assert_eq!(hdr("/a.js", "sec-fetch-mode"), "no-cors");
        assert_eq!(hdr("/a.js", "sec-fetch-site"), "same-origin");

        assert_eq!(hdr("/api", "sec-fetch-dest"), "empty");
        assert_eq!(hdr("/api", "sec-fetch-mode"), "cors");
        assert_eq!(hdr("/api", "sec-fetch-site"), "cross-site");
        assert_eq!(hdr("/api", "accept-language"), "zh-CN,zh;q=0.9,en;q=0.8");
    });
}
