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
use verve::transport::{Transport, TransportRequest};
use verve_dom::{LoadRequest, LoadResult, Loader, Options};

#[path = "../../../verve/tests/support/transport.rs"]
mod canned;

#[path = "transport/forms.rs"]
mod forms;
#[path = "transport/referrer.rs"]
mod referrer;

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
        // 非回环的明文 HTTP 目标不应收到 Fetch Metadata。
        for (name, _) in requests.iter().flat_map(|request| &request.headers) {
            assert!(
                !name.to_ascii_lowercase().starts_with("sec-fetch-"),
                "{name}"
            );
        }
    });
}

fn header<'a>(request: &'a TransportRequest, name: &str) -> Option<&'a str> {
    let mut values = request
        .headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str());
    let value = values.next();
    assert!(
        values.next().is_none(),
        "duplicate {name} on {}",
        request.url
    );
    value
}

#[test]
fn navigation_script_and_fetch_keep_distinct_metadata_without_a_filter() {
    on_page(|| {
        let fake = Fake::new(|request| match request.url.path() {
            "/page" => Answer::ok("<!doctype html><script src='/app.js'></script>")
                .header("content-type", "text/html"),
            "/app.js" => Answer::ok(
                "fetch('/data', {mode:'same-origin', headers:{Accept:'application/json'}})
                 .then(r => r.text()).then(text => out.push(text));",
            )
            .header("content-type", "text/javascript"),
            "/data" => Answer::ok("done"),
            _ => Answer::status(404),
        });
        let mut page = page_on(&fake);
        page.runtime.set_browser_identity("0.42.1");
        page.eval("globalThis.out = []");
        page.document
            .navigate_initial(&mut page.runtime, "https://page.test/page");
        assert_eq!(outcome(&mut page, 1), ["done"], "{}", page.console());
        let requests = fake.requests();
        let at = |path: &str| requests.iter().find(|r| r.url.path() == path).unwrap();
        let document = at("/page");
        assert!(header(document, "accept").unwrap().starts_with("text/html"));
        assert_eq!(header(document, "sec-fetch-mode"), Some("navigate"));
        assert_eq!(header(document, "sec-fetch-dest"), Some("document"));
        assert_eq!(header(document, "sec-fetch-user"), None);
        assert_eq!(header(document, "priority"), Some("i"));
        assert_eq!(
            header(document, "accept-encoding"),
            Some("gzip, deflate, br")
        );
        let user_agent = page.eval("navigator.userAgent");
        let hints = page.eval(
            r#"navigator.userAgentData.brands.map(({brand,version}) =>
                JSON.stringify(brand) + ';v=' + JSON.stringify(version)).join(', ')"#,
        );
        let platform = page.eval("JSON.stringify(navigator.userAgentData.platform)");
        assert!(hints.contains(r#""Verve";v="0""#), "{hints}");
        for request in &requests {
            assert_eq!(header(request, "user-agent"), Some(user_agent.as_str()));
            assert_eq!(header(request, "accept-language"), Some("en-US,en;q=0.9"));
            assert_eq!(header(request, "sec-ch-ua"), Some(hints.as_str()));
            assert_eq!(header(request, "sec-ch-ua-mobile"), Some("?0"));
            assert_eq!(
                header(request, "sec-ch-ua-platform"),
                Some(platform.as_str())
            );
            assert_eq!(header(request, "sec-ch-ua-full-version-list"), None);
            assert_eq!(header(request, "sec-ch-ua-platform-version"), None);
        }
        let script = at("/app.js");
        assert_eq!(header(script, "sec-fetch-mode"), Some("no-cors"));
        assert_eq!(header(script, "sec-fetch-dest"), Some("script"));
        assert_eq!(header(script, "sec-fetch-site"), Some("same-origin"));
        assert_eq!(header(script, "priority"), None);
        let data = at("/data");
        assert_eq!(header(data, "accept"), Some("application/json"));
        assert_eq!(header(data, "sec-fetch-mode"), Some("same-origin"));
        assert_eq!(header(data, "sec-fetch-dest"), Some("empty"));
        assert_eq!(header(data, "sec-fetch-site"), Some("same-origin"));
    });
}

#[test]
fn client_hints_follow_the_document_and_each_redirect_target() {
    on_page(|| {
        let fake = Fake::new(|request| match request.url.path() {
            "/go" => Answer::redirect(302, "http://plain.test/redirect"),
            "/redirect" => Answer::redirect(302, "https://page.test/back"),
            "/back" => Answer::ok("<!doctype html><script>out.push('loaded')</script>")
                .header("content-type", "text/html"),
            _ => Answer::status(404),
        });
        let mut page = page_on(&fake);
        page.runtime.set_browser_identity("0.42.1");
        assert_eq!(page.eval("typeof navigator.userAgentData"), "undefined");
        // 可写的页面属性不能授予读取平台版本的权限。
        assert_eq!(
            page.eval("Object.defineProperty(window,'isSecureContext',{value:true});typeof navigator.userAgentData"),
            "undefined"
        );
        page.eval("globalThis.out = []");
        page.document.navigate_initial_from(
            &mut page.runtime,
            "https://page.test/go",
            verve::browser_net::RequestSource {
                origin: Some("https://page.test".into()),
                user_activated: false,
                ..Default::default()
            },
        );
        assert_eq!(outcome(&mut page, 1), ["loaded"], "{}", page.console());
        let requests = fake.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(header(&requests[0], "sec-fetch-site"), Some("same-origin"));
        assert!(header(&requests[0], "sec-ch-ua").is_some());
        assert!(
            !requests[1]
                .headers
                .iter()
                .any(|(key, _)| key.to_ascii_lowercase().starts_with("sec-"))
        );
        assert_eq!(header(&requests[2], "sec-fetch-site"), Some("cross-site"));
        assert!(header(&requests[2], "sec-ch-ua").is_some());
        assert_eq!(page.eval("typeof navigator.userAgentData"), "object");
        page.eval("globalThis.savedHints = navigator.userAgentData");
        page.document
            .load_html(&mut page.runtime, "http://plain.test/", "<!doctype html>");
        assert_eq!(page.eval("typeof navigator.userAgentData"), "undefined");
        page.eval("savedHints.getHighEntropyValues(['platformVersion']).then(v => out.push(typeof v.platformVersion))");
        assert_eq!(outcome(&mut page, 2), ["loaded", "undefined"]);
    });
}

#[test]
fn overriding_user_agent_or_language_does_not_leak_the_default_brand() {
    on_page(|| {
        let fake = Fake::new(|_| Answer::ok("done"));
        let mut page = page_on(&fake);
        page.document
            .load_html(&mut page.runtime, "https://page.test/", "<!doctype html>");
        page.runtime.set_browser_identity("0.42.1");
        page.runtime.set_navigator_language("es-MX");
        page.runtime
            .set_navigator_language("invalid\r\nHeader: injected");
        page.runtime.set_user_agent("Embedder/3".into());
        assert_eq!(page.eval("navigator.languages.join(',')"), "es-MX");
        assert_eq!(page.eval("navigator.userAgentData.brands.length"), "0");
        page.eval(
            "globalThis.out = [];
             fetch('/default').then(() => out.push('default'));
             fetch('/explicit', {headers:{'Accept-Language':'fr', 'Sec-Fetch-User':'?1', 'Sec-CH-UA':'override'}})
               .then(() => out.push('explicit'));",
        );
        assert_eq!(outcome(&mut page, 2), ["default", "explicit"]);
        for r in &fake.requests() {
            assert_eq!(header(r, "user-agent"), Some("Embedder/3"));
            let language = if r.url.path() == "/explicit" {
                "fr"
            } else {
                "es-MX"
            };
            assert_eq!(header(r, "accept-language"), Some(language));
            assert_eq!(header(r, "sec-fetch-user"), None);
            assert!(
                !r.headers
                    .iter()
                    .any(|(key, _)| key.to_ascii_lowercase().starts_with("sec-ch-"))
            );
        }
    });
}

#[test]
fn an_https_frame_checks_its_ancestors_and_uses_its_parent_as_navigation_source() {
    on_page(|| {
        for (scheme, expected, site) in [
            ("https", "true|object", "same-site"),
            ("http", "false|undefined", "cross-site"),
        ] {
            let fake = Fake::new(|_| {
                Answer::ok(
                    "<!doctype html><script>parent.postMessage(
                        [isSecureContext, typeof navigator.userAgentData].join('|'), '*'
                    )</script>",
                )
                .header("content-type", "text/html")
            });
            let mut page = page_on(&fake);
            page.runtime.set_browser_identity("0.42.1");
            page.document.load_html(
                &mut page.runtime,
                &format!("{scheme}://www.example.test/"),
                "<!doctype html><script>globalThis.out = [];
                 addEventListener('message', e => out.push(e.data))</script>
                 <iframe src='https://frame.example.test/child'></iframe>",
            );
            assert_eq!(outcome(&mut page, 1), [expected], "{}", page.console());
            let requests = fake.requests();
            assert_eq!(requests.len(), 1);
            let frame = &requests[0];
            assert_eq!(header(frame, "sec-fetch-site"), Some(site));
            assert_eq!(header(frame, "sec-fetch-dest"), Some("iframe"));
            assert_eq!(header(frame, "sec-fetch-mode"), Some("navigate"));
            assert_eq!(header(frame, "sec-fetch-user"), None);
            assert!(header(frame, "accept").unwrap().starts_with("text/html"));
        }
    });
}

#[test]
fn fetch_metadata_stays_cross_site_after_returning_to_the_page_origin() {
    on_page(|| {
        let fake = Fake::new(|request| {
            match request.url.path() {
                "/start" => Answer::redirect(302, "https://other.test/away"),
                "/away" => Answer::redirect(302, "https://page.test/back"),
                "/back" => Answer::ok("done"),
                _ => Answer::status(404),
            }
            .header("access-control-allow-origin", "*")
        });
        let mut page = page_on(&fake);
        page.document.load_html(
            &mut page.runtime,
            "https://page.test/page",
            "<!doctype html>",
        );
        page.eval(
            "globalThis.out = [];
             fetch('/start').then(r => r.text()).then(text => out.push(text));",
        );
        assert_eq!(outcome(&mut page, 1), ["done"], "{}", page.console());
        let requests = fake.requests();
        let sites: Vec<_> = requests
            .iter()
            .map(|r| header(r, "sec-fetch-site").unwrap())
            .collect();
        assert_eq!(sites, ["same-origin", "cross-site", "cross-site"]);
    });
}

#[test]
fn cors_preflight_does_not_send_navigation_metadata() {
    on_page(|| {
        let fake = Fake::new(|request| {
            match request.method.as_str() {
                "OPTIONS" => Answer::status(204).header("access-control-allow-methods", "PUT"),
                "PUT" => Answer::ok("done"),
                _ => Answer::status(404),
            }
            .header("access-control-allow-origin", "*")
        });
        let mut page = page_on(&fake);
        page.eval(
            "globalThis.out = [];
             fetch('https://api.test/put', {method:'PUT'})
             .then(r => r.text()).then(text => out.push(text));",
        );
        assert_eq!(outcome(&mut page, 1), ["done"], "{}", page.console());
        let requests = fake.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "OPTIONS");
        assert_eq!(header(&requests[0], "access-control-request-headers"), None);
        for request in &requests {
            assert_eq!(header(request, "sec-fetch-mode"), Some("cors"));
            assert_ne!(header(request, "sec-fetch-dest"), Some("document"));
            assert_eq!(header(request, "sec-fetch-user"), None);
            assert_eq!(header(request, "upgrade-insecure-requests"), None);
        }
    });
}

#[test]
fn a_blob_worker_inherits_the_creators_identity_and_security() {
    on_page(|| {
        for (url, hints) in [
            ("https://page.test/page", "object"),
            ("http://page.test/page", "undefined"),
        ] {
            let fake = Fake::new(|_| Answer::ok("done").header("access-control-allow-origin", "*"));
            let mut page = page_on(&fake);
            page.runtime.set_browser_identity("0.42.1");
            page.runtime.set_navigator_language("es-MX");
            page.document
                .load_html(&mut page.runtime, url, "<!doctype html>");
            let agent = page.eval("navigator.userAgent");
            let worker = r#"
                fetch("https://page.test/data").then(r => r.text()).then(text =>
                    postMessage([text, navigator.userAgent, navigator.languages.join(','),
                                 typeof navigator.userAgentData].join('|'))
                ).catch(e => postMessage(String(e)));
            "#;
            page.eval(&format!(
                "globalThis.out = [];
                 const w = new Worker(URL.createObjectURL(new Blob([{worker:?}], {{ type: 'text/javascript' }})));
                 w.onmessage = (e) => out.push(e.data);
                 w.onerror = (e) => out.push(e.message);"
            ));
            assert_eq!(
                outcome(&mut page, 1),
                [format!("done|{agent}|es-MX|{hints}")],
                "{}",
                page.console()
            );
            let requests = fake.requests();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert_eq!(header(request, "user-agent"), Some(agent.as_str()));
            assert_eq!(header(request, "accept-language"), Some("es-MX"));
            assert_eq!(header(request, "sec-fetch-dest"), Some("empty"));
            assert_eq!(header(request, "sec-fetch-mode"), Some("cors"));
            assert_eq!(header(request, "sec-fetch-user"), None);
        }
    });
}

#[test]
fn crossorigin_scripts_keep_their_request_mode_without_web_security() {
    on_page(|| {
        let fake =
            Fake::new(|_| Answer::ok("out.push('ran')").header("content-type", "text/javascript"));
        let mut page = Page::new(Options {
            url: "https://page.test/".to_owned(),
            web_security: false,
            loader: Some(Box::new(ThroughFetch)),
            ..Options::default()
        });
        page.runtime.set_permissions(verve::Permissions::all());
        page.runtime
            .set_transport(Some(Arc::clone(&fake) as Arc<dyn Transport>));
        page.eval("globalThis.out = []");
        page.document.load_html(
            &mut page.runtime,
            "https://page.test/",
            "<!doctype html><script crossorigin src='https://assets.test/script.js'></script>",
        );
        assert_eq!(outcome(&mut page, 1), ["ran"], "{}", page.console());
        let requests = fake.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(header(&requests[0], "sec-fetch-mode"), Some("cors"));
        assert_eq!(header(&requests[0], "sec-fetch-dest"), Some("script"));
        assert_eq!(header(&requests[0], "sec-fetch-site"), Some("cross-site"));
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
        assert_eq!(page.eval("navigator.languages.join(',')"), "zh-CN,zh,en");
        page.document.navigate_initial_from(
            &mut page.runtime,
            "https://app.example/index.html",
            verve::browser_net::RequestSource {
                origin: None,
                user_activated: true,
                ..Default::default()
            },
        );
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
