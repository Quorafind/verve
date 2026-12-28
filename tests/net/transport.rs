//! `fetch` through a transport (`verve::transport`): a realm whose embedder opens the
//! connections itself. The transport here answers from canned responses on a thread of its own
//! (`tests/support/transport.rs`), so what is tested is the realm's side of the seam: what it
//! sends, how it reads the answer, and what it asks of the transport while it reads. Nothing
//! here opens a socket but the one test of a realm without a transport, which stays on the
//! loopback.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use boa_engine::Context;
use verve::browser_net::{
    BrowserNet, Decider, Decision, FailureStyle, NetEvent, RequestHead, Responder,
    ResponseDecision, ResponseHead, Route,
};
use verve::transport::{CacheMode, Transport, TransportRequest, TransportRoute};
use verve::{Permissions, ProxyEnv, Runtime};

#[path = "../support/transport.rs"]
mod canned;

use canned::{Answer, Fake, Then};

// ─── Running a script in a realm ────────────────────────────────────────────────────────────

/// A realm whose `fetch` goes through `fake`, and which may reach any host.
fn realm(fake: &Arc<Fake>) -> Runtime {
    let mut rt = Runtime::new();
    rt.set_permissions(Permissions::all());
    rt.set_transport(Some(Arc::clone(fake) as Arc<dyn Transport>));
    rt
}

/// The script that runs `body`, an async function's body that sets `result`.
fn script(body: &str) -> String {
    format!(
        "globalThis.result = undefined; (async () => {{ try {{ {body}\n}} catch (e) {{ globalThis.result = ['threw', String(e), e && e.cause ? String(e.cause.code || e.cause) : null]; }} }})();"
    )
}

/// Runs the realm until the script has set `result`; answers it as JSON.
fn finish(rt: &mut Runtime, fake: &Fake) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !rt
        .eval("globalThis.result !== undefined")
        .unwrap()
        .to_boolean()
    {
        rt.run_due();
        assert!(
            Instant::now() < deadline,
            "timed out: {:?} {:?}",
            fake.log(),
            rt.take_console()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    verve::print(&rt.eval("JSON.stringify(globalThis.result)").unwrap())
}

/// Runs `body` in the realm, and answers its `result`.
fn run(rt: &mut Runtime, fake: &Fake, body: &str) -> String {
    rt.eval(&script(body)).unwrap();
    finish(rt, fake)
}

/// [`run`], the first `fetch` of `body` made for the web page whose origin is `origin`: the
/// same-origin policy holds for it.
fn run_as_page(rt: &mut Runtime, fake: &Fake, origin: &str, body: &str) -> String {
    let source = script(body);
    verve::browser_net::as_page(rt.context(), origin, "fetch", |cx| {
        cx.eval(boa_engine::Source::from_bytes(&source)).unwrap();
    });
    finish(rt, fake)
}

/// The value of the request's header `name`, however it is spelled.
fn header<'a>(request: &'a TransportRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Runs the realm a moment longer, then waits for the transport's thread to catch up with what
/// the realm sent it: a line that is not in the log yet is not one still on its way.
fn quiet(rt: &mut Runtime, fake: &Fake) {
    let until = Instant::now() + Duration::from_millis(100);
    while Instant::now() < until {
        rt.run_due();
        std::thread::sleep(Duration::from_millis(2));
    }
    fake.flush();
}

// ─── What the realm sends ───────────────────────────────────────────────────────────────────

#[test]
fn a_fetch_goes_through_the_transport_and_reads_its_answer() {
    let fake = Fake::new(|request| match request.url.path() {
        "/hello" => Answer::status(201)
            .header("Content-Type", "text/x")
            .header("X-Seen", "1")
            .chunk("hel")
            .chunk("lo"),
        _ => Answer::status(404),
    });
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://api.test:8080/hello?q=1#frag', { headers: { 'X-Own': 'yes' } });
         result = [r.status, r.statusText, r.headers.get('content-type'), r.headers.get('x-seen'), r.url, await r.text()];",
    );
    assert_eq!(
        result,
        r#"[201,"Created","text/x","1","http://api.test:8080/hello?q=1","hello"]"#
    );
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "GET");
    // The address as it goes on the wire: no fragment.
    assert_eq!(request.url.as_str(), "http://api.test:8080/hello?q=1");
    assert_eq!(header(request, "x-own"), Some("yes"));
    // What `fetch` adds, which the transport does not.
    assert_eq!(header(request, "accept"), Some("*/*"));
    assert_eq!(
        header(request, "accept-encoding"),
        Some("gzip, deflate, br")
    );
    for left_to_the_transport in ["host", "connection", "transfer-encoding"] {
        assert_eq!(header(request, left_to_the_transport), None);
    }
    assert_eq!(request.body, None);
    assert_eq!(request.route, TransportRoute::Direct);
    assert!(!request.lenient);
    assert!(request.credentials);
    assert_eq!(request.cache, CacheMode::Default);
}

#[test]
fn a_request_body_goes_whole_with_its_length() {
    let fake = Fake::new(|_| Answer::ok("posted"));
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://api.test/post', { method: 'POST', body: 'payload', headers: { 'content-type': 'text/plain' } });
         result = [r.status, await r.text()];",
    );
    assert_eq!(result, r#"[200,"posted"]"#);
    let request = &fake.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.body.as_deref(), Some(b"payload".as_slice()));
    assert_eq!(header(request, "content-length"), Some("7"));
    assert_eq!(header(request, "content-type"), Some("text/plain"));
}

#[test]
fn a_requests_cache_mode_and_credentials_go_with_it_and_a_web_page_is_lenient() {
    let fake = Fake::new(|_| Answer::ok("."));
    let mut rt = realm(&fake);
    rt.set_web_page(true);
    let result = run(
        &mut rt,
        &fake,
        "const modes = ['default', 'no-store', 'reload', 'no-cache', 'force-cache'];
         for (const cache of modes) await (await fetch('http://a.test/', { cache })).text();
         await (await fetch('http://a.test/', { cache: 'only-if-cached', mode: 'same-origin', credentials: 'omit' })).text();
         result = 'done';",
    );
    assert_eq!(result, r#""done""#);
    let requests = fake.requests();
    let modes: Vec<CacheMode> = requests.iter().map(|request| request.cache).collect();
    assert_eq!(
        modes,
        [
            CacheMode::Default,
            CacheMode::NoStore,
            CacheMode::Reload,
            CacheMode::NoCache,
            CacheMode::ForceCache,
            CacheMode::OnlyIfCached,
        ]
    );
    let credentials: Vec<bool> = requests.iter().map(|request| request.credentials).collect();
    assert_eq!(credentials, [true, true, true, true, true, false]);
    assert!(requests.iter().all(|request| request.lenient));
    // A page's headers go out spelled as a browser spells them.
    assert!(requests[0].headers.iter().any(|(name, _)| name == "Accept"));
}

#[test]
fn the_route_is_the_proxy_the_realm_would_have_chosen() {
    let fake = Fake::new(|_| Answer::ok("."));
    let mut rt = realm(&fake);
    rt.set_proxy_env(Some(ProxyEnv {
        http_proxy: Some("http://user:pw@127.0.0.1:3128".to_owned()),
        https_proxy: None,
        no_proxy: Some("direct.test".to_owned()),
    }));
    let result = run(
        &mut rt,
        &fake,
        "for (const url of ['http://a.test/', 'http://direct.test/', 'https://secure.test/']) await (await fetch(url)).text();
         result = 'done';",
    );
    assert_eq!(result, r#""done""#);
    let routes: Vec<TransportRoute> = fake.requests().into_iter().map(|r| r.route).collect();
    let proxy = TransportRoute::Proxy {
        host: "127.0.0.1".to_owned(),
        port: 3128,
        authorization: Some("Basic dXNlcjpwdw==".to_owned()),
    };
    // `NO_PROXY` is heeded, and `https:` takes `HTTP_PROXY` when there is no `HTTPS_PROXY`, as
    // `fetch` does on its own client.
    assert_eq!(routes, [proxy.clone(), TransportRoute::Direct, proxy]);
}

#[test]
fn host_routed_hops_and_hints_leave_the_socket_proxy_cold() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use verve::transport::{ConnectionHint, TransportReply, connection_hint};

    struct Hosted(Arc<Fake>, AtomicUsize);

    impl Transport for Hosted {
        fn resolves_proxy(&self) -> bool {
            true
        }

        fn start(&self, request: TransportRequest, reply: TransportReply) {
            self.0.start(request, reply);
        }

        fn pull(&self, id: u64) {
            self.0.pull(id);
        }

        fn cancel(&self, id: u64) {
            self.0.cancel(id);
        }

        fn connection_hint(&self, _: &url::Url, hint: ConnectionHint, _: TransportRoute) {
            assert!(matches!(hint, ConnectionHint::Connect { .. }));
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let fake = Fake::new(|_| Answer::ok("ok"));
    let hosted = Arc::new(Hosted(fake.clone(), AtomicUsize::new(0)));
    let mut rt = Runtime::new();
    rt.set_proxy_detector(|| {
        CALLS.fetch_add(1, Ordering::Relaxed);
        Some(ProxyEnv {
            http_proxy: Some("http://proxy.test:3280".into()),
            ..ProxyEnv::default()
        })
    });
    rt.set_transport(Some(hosted.clone()));
    let url = url::Url::parse("https://a.test/").unwrap();
    let connect = ConnectionHint::Connect { credentials: true };
    connection_hint(rt.context(), &url, connect);
    assert_eq!(hosted.1.load(Ordering::Relaxed), 0);
    rt.set_permissions(Permissions::all());
    connection_hint(rt.context(), &url, connect);
    connection_hint(rt.context(), &url, ConnectionHint::Dns);
    assert_eq!(hosted.1.load(Ordering::Relaxed), 1);
    let body = "result = await (await fetch('https://a.test/')).text();";
    assert_eq!(run(&mut rt, &fake, body), r#""ok""#);
    rt.set_worker_permissions(Permissions::all());
    rt.set_worker_setup(Some(|rt, _| {
        let url = url::Url::parse("https://worker.test/").unwrap();
        connection_hint(
            rt.context(),
            &url,
            ConnectionHint::Connect { credentials: true },
        );
        connection_hint(rt.context(), &url, ConnectionHint::Dns);
        Ok(())
    }));
    fetch_in_workers(&mut rt, &fake, 1, "ok");
    assert_eq!(hosted.1.load(Ordering::Relaxed), 2);
    assert_eq!(CALLS.load(Ordering::Relaxed), 0);

    rt.set_transport(Some(fake.clone()));
    assert_eq!(run(&mut rt, &fake, body), r#""ok""#);
    assert!(matches!(&fake.requests()[2].route,
        TransportRoute::Proxy { host, port: 3280, .. } if host == "proxy.test"));
    assert!(rt.proxy_env().is_some());
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    rt.set_proxy_env(None);
    assert_eq!(run(&mut rt, &fake, body), r#""ok""#);
    assert_eq!(fake.requests()[3].route, TransportRoute::Direct);
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
}

#[test]
fn a_proxy_the_realm_cannot_use_fails_the_fetch_before_the_transport() {
    let fake = Fake::new(|_| Answer::ok("."));
    let mut rt = realm(&fake);
    rt.set_proxy_env(Some(ProxyEnv {
        http_proxy: Some("socks5://127.0.0.1:1080".to_owned()),
        ..ProxyEnv::default()
    }));
    let result = run(&mut rt, &fake, "await fetch('http://a.test/');");
    assert_eq!(
        result,
        r#"["threw","TypeError: fetch failed","ERR_PROXY_INVALID_CONFIG"]"#
    );
    assert!(fake.requests().is_empty());
}

#[test]
fn outbound_permissions_are_checked_before_the_transport_is_asked() {
    let fake = Fake::new(|_| Answer::ok("."));
    let mut rt = Runtime::new();
    rt.set_permissions(Permissions {
        outbound: vec![verve::NetworkRule {
            host: Some("allowed.test".to_owned()),
            port: None,
        }],
        ..Permissions::default()
    });
    rt.set_transport(Some(Arc::clone(&fake) as Arc<dyn Transport>));
    let result = run(
        &mut rt,
        &fake,
        "const ok = await fetch('http://allowed.test/'); await ok.text();
         await fetch('http://denied.test/');",
    );
    assert_eq!(
        result,
        r#"["threw","TypeError: fetch failed","ERR_ACCESS_DENIED"]"#
    );
    let hosts: Vec<String> = fake
        .requests()
        .iter()
        .map(|r| r.url.host_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(hosts, ["allowed.test"]);
}

// ─── The host's gates ───────────────────────────────────────────────────────────────────────

/// A host that watches a realm's requests, answers none itself, and routes through a proxy.
struct Watching {
    via: Option<(String, u16)>,
    style: FailureStyle,
    events: Rc<RefCell<Vec<String>>>,
    /// The headers it adds to each request, in order.
    added: Vec<(&'static str, &'static str)>,
}

impl BrowserNet for Watching {
    fn custom(&self, _: &url::Url) -> bool {
        false
    }

    fn handle(&self, _: RequestHead, _: Option<Vec<u8>>, _: Responder, _: &mut Context) {}

    fn before_send(
        &self,
        mut head: RequestHead,
        _: Option<&[u8]>,
        decide: Decider<Decision>,
        _: &mut Context,
    ) {
        for (name, value) in &self.added {
            head.headers.push(((*name).to_owned(), (*value).to_owned()));
        }
        decide.decide(Decision::Continue(head));
    }

    fn headers_received(
        &self,
        _: &RequestHead,
        mut response: ResponseHead,
        decide: Decider<ResponseDecision>,
        _: &mut Context,
    ) {
        response
            .headers
            .push(("x-edited".to_owned(), "yes".to_owned()));
        decide.decide(ResponseDecision::Continue(response));
    }

    fn notify(&self, event: NetEvent, _: &mut Context) {
        let line = match event {
            NetEvent::Sent(_) => "sent".to_owned(),
            NetEvent::Started { response, .. } => format!("started {}", response.status),
            NetEvent::Redirected { to, .. } => format!("redirected {to}"),
            NetEvent::Completed { .. } => "completed".to_owned(),
            NetEvent::Failed { error, .. } => format!("failed {}", error.name),
        };
        self.events.borrow_mut().push(line);
    }

    fn failure_style(&self) -> FailureStyle {
        self.style
    }

    fn proxy(&self, _: &url::Url) -> Route {
        match &self.via {
            Some((host, port)) => Route::Via {
                host: host.clone(),
                port: *port,
            },
            None => Route::Realm,
        }
    }
}

#[test]
fn the_hosts_gates_and_route_apply_to_a_hop_on_the_transport() {
    let fake = Fake::new(|_| Answer::ok("watched"));
    let events = Rc::new(RefCell::new(Vec::new()));
    let net = Rc::new(Watching {
        via: Some(("127.0.0.1".to_owned(), 8888)),
        style: FailureStyle::Undici,
        events: Rc::clone(&events),
        added: vec![("x-added", "by-host")],
    });
    let mut rt = realm(&fake);
    rt.set_browser_net(Some(net as Rc<dyn BrowserNet>));
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/watched');
         result = [r.headers.get('x-edited'), await r.text()];",
    );
    assert_eq!(result, r#"["yes","watched"]"#);
    let request = &fake.requests()[0];
    assert_eq!(header(request, "x-added"), Some("by-host"));
    assert_eq!(
        request.route,
        TransportRoute::Proxy {
            host: "127.0.0.1".to_owned(),
            port: 8888,
            authorization: None,
        }
    );
    assert_eq!(*events.borrow(), ["sent", "started 200", "completed"]);
}

#[test]
fn a_failure_on_the_transport_is_told_to_the_host_and_rejects_in_its_style() {
    let fake = Fake::new(|_| Answer::Fail("ECONNREFUSED"));
    let events = Rc::new(RefCell::new(Vec::new()));
    let net = Rc::new(Watching {
        via: None,
        style: FailureStyle::Chromium,
        events: Rc::clone(&events),
        added: vec![("x-added", "by-host")],
    });
    let mut rt = realm(&fake);
    rt.set_browser_net(Some(net as Rc<dyn BrowserNet>));
    let result = run(&mut rt, &fake, "await fetch('http://a.test/refused');");
    assert_eq!(result, r#"["threw","TypeError: Failed to fetch",null]"#);
    assert_eq!(
        *events.borrow(),
        ["sent", "failed net::ERR_CONNECTION_REFUSED"]
    );
}

/// A loopback server that answers one request with `own`, and sends what the request's head
/// was, as the realm's own client wrote it, on the channel.
fn capturing_server() -> (u16, std::sync::mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sent, head) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut seen = Vec::new();
        let mut buffer = [0u8; 1024];
        while !seen.ends_with(b"\r\n\r\n") {
            let read = stream.read(&mut buffer).unwrap();
            seen.extend_from_slice(&buffer[..read]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\nconnection: close\r\n\r\nown")
            .unwrap();
        let _ = sent.send(String::from_utf8_lossy(&seen).into_owned());
    });
    (port, head)
}

#[test]
fn a_header_the_host_adds_twice_goes_once_as_on_the_realms_own_client() {
    let added = vec![("x-twice", "first"), ("x-once", "1"), ("x-twice", "second")];
    let watching = |added: &[(&'static str, &'static str)]| {
        Rc::new(Watching {
            via: None,
            style: FailureStyle::Undici,
            events: Rc::default(),
            added: added.to_vec(),
        }) as Rc<dyn BrowserNet>
    };
    let fake = Fake::new(|_| Answer::ok("."));
    let mut rt = realm(&fake);
    rt.set_browser_net(Some(watching(&added)));
    run(
        &mut rt,
        &fake,
        "await (await fetch('http://a.test/dup')).text(); result = 1;",
    );
    let on_transport: Vec<String> = fake.requests()[0]
        .headers
        .iter()
        .filter(|(name, _)| name.starts_with("x-"))
        .map(|(name, value)| format!("{name}: {value}"))
        .collect();
    assert_eq!(on_transport, ["x-twice: second", "x-once: 1"]);
    // What the realm's own client writes for the same host.
    let (port, head) = capturing_server();
    let mut own = Runtime::new();
    own.set_permissions(Permissions::all());
    own.set_browser_net(Some(watching(&added)));
    own.eval(&script(&format!(
        "await (await fetch('http://127.0.0.1:{port}/dup')).text(); result = 1;"
    )))
    .unwrap();
    finish(&mut own, &fake);
    let on_wire: Vec<String> = head
        .recv_timeout(Duration::from_secs(10))
        .unwrap()
        .lines()
        .filter(|line| line.to_ascii_lowercase().starts_with("x-"))
        .map(str::to_ascii_lowercase)
        .collect();
    assert_eq!(on_wire, on_transport);
}

/// A host that takes its time over a response head: it decides from a thread of its own.
struct Slow {
    events: Rc<RefCell<Vec<String>>>,
}

impl BrowserNet for Slow {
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
            std::thread::sleep(Duration::from_millis(150));
            decide.decide(ResponseDecision::Continue(response));
        });
    }

    fn notify(&self, event: NetEvent, _: &mut Context) {
        let line = match event {
            NetEvent::Sent(_) => "sent".to_owned(),
            NetEvent::Started { response, .. } => format!("started {}", response.status),
            NetEvent::Redirected { to, .. } => format!("redirected {to}"),
            NetEvent::Completed { .. } => "completed".to_owned(),
            NetEvent::Failed { error, .. } => format!("failed {}", error.name),
        };
        self.events.borrow_mut().push(line);
    }
}

/// A realm whose host decides about each response head after a delay.
fn slow_realm(fake: &Arc<Fake>) -> (Runtime, Rc<RefCell<Vec<String>>>) {
    let events = Rc::new(RefCell::new(Vec::new()));
    let mut rt = realm(fake);
    rt.set_browser_net(Some(Rc::new(Slow {
        events: Rc::clone(&events),
    }) as Rc<dyn BrowserNet>));
    (rt, events)
}

#[test]
fn an_end_that_needs_no_pull_is_heard_once_the_host_has_decided() {
    let fake = Fake::new(|_| {
        Answer::status(200)
            .header("content-length", "0")
            .ends_at_once()
    });
    let (mut rt, events) = slow_realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/empty'); result = [r.status, await r.text()];",
    );
    assert_eq!(result, r#"[200,""]"#);
    assert_eq!(*events.borrow(), ["sent", "started 200", "completed"]);
    quiet(&mut rt, &fake);
    assert_eq!(fake.count("pull /empty"), 0, "{:?}", fake.log());
}

#[test]
fn an_end_that_needs_no_pull_is_heard_with_no_host_too() {
    let fake = Fake::new(|_| {
        Answer::status(200)
            .header("content-length", "0")
            .ends_at_once()
    });
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/empty'); result = [r.status, await r.text()];",
    );
    assert_eq!(result, r#"[200,""]"#);
}

#[test]
fn a_failure_that_needs_no_pull_is_the_bodys_once_the_host_has_decided() {
    let fake = Fake::new(|_| Answer::status(200).fails_at_once("ECONNRESET"));
    let (mut rt, _) = slow_realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/cut');
         try { await r.text(); } catch (e) { result = [r.status, String(e), e.cause.code]; }",
    );
    assert_eq!(result, r#"[200,"TypeError: terminated","ECONNRESET"]"#);
}

/// Reads `/pushed` chunk by chunk into `seen`, which the script declares before it.
const READ_BODY: &str = "const r = await fetch('http://a.test/pushed'); \
    const reader = r.body.getReader(); \
    for (;;) { const { done, value } = await reader.read(); if (done) break; \
    seen.push(new TextDecoder().decode(value)); }";

#[test]
fn chunks_that_come_before_any_pull_are_queued_and_read_in_order() {
    let fake = Fake::new(|_| Answer::ok("one ").chunk("two ").chunk("three").pushed());
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        &format!("const seen = []; {READ_BODY} result = seen;"),
    );
    assert_eq!(result, r#"["one ","two ","three"]"#);
}

#[test]
fn chunks_that_come_before_the_host_has_decided_are_heard_once_it_has() {
    let fake = Fake::new(|_| Answer::ok("one ").chunk("two ").chunk("three").pushed());
    let (mut rt, events) = slow_realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/pushed'); result = [r.status, await r.text()];",
    );
    assert_eq!(result, r#"[200,"one two three"]"#);
    assert_eq!(*events.borrow(), ["sent", "started 200", "completed"]);
}

#[test]
fn a_failure_after_chunks_that_came_before_any_pull_errors_the_body_after_them() {
    let fake = Fake::new(|_| {
        Answer::ok("one ")
            .chunk("two")
            .then(Then::Fail("ECONNRESET"))
            .pushed()
    });
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        &format!(
            "const seen = []; try {{ {READ_BODY} }} catch (e) {{ seen.push('threw'); }} \
             result = seen;"
        ),
    );
    assert_eq!(result, r#"["one ","two","threw"]"#);
}

#[test]
fn an_end_with_no_head_is_a_server_that_hung_up() {
    let fake = Fake::new(|_| Answer::EndOnly);
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "try { await fetch('http://a.test/hung'); }
         catch (e) { result = [String(e), e.cause.code, e.cause.message]; }",
    );
    assert_eq!(
        result,
        r#"["TypeError: fetch failed","ECONNRESET","socket hang up"]"#
    );
}

#[test]
fn a_proxy_the_host_names_needs_an_outbound_rule_unless_the_embedder_configured_it() {
    let rule = |host: &str, port: Option<u16>| verve::NetworkRule {
        host: Some(host.to_owned()),
        port,
    };
    let through = |rules: Vec<verve::NetworkRule>, env: Option<ProxyEnv>| {
        let fake = Fake::new(|_| Answer::ok("."));
        let net = Rc::new(Watching {
            via: Some(("127.0.0.1".to_owned(), 8888)),
            style: FailureStyle::Undici,
            events: Rc::default(),
            added: Vec::new(),
        });
        let mut rt = Runtime::new();
        rt.set_permissions(Permissions {
            outbound: rules,
            ..Permissions::default()
        });
        rt.set_transport(Some(Arc::clone(&fake) as Arc<dyn Transport>));
        rt.set_browser_net(Some(net as Rc<dyn BrowserNet>));
        rt.set_proxy_env(env);
        let result = run(
            &mut rt,
            &fake,
            "await (await fetch('http://a.test/')).text(); result = 'went';",
        );
        (result, fake.requests().len())
    };
    // Neither configured nor allowed: refused as the realm's own sockets refuse, before the
    // transport is asked.
    let refused = through(vec![rule("a.test", None)], None);
    assert_eq!(
        refused,
        (
            r#"["threw","TypeError: fetch failed","EACCES"]"#.to_owned(),
            0
        )
    );
    // An outbound rule for the proxy allows it.
    let ruled = through(
        vec![rule("a.test", None), rule("127.0.0.1", Some(8888))],
        None,
    );
    assert_eq!(ruled, (r#""went""#.to_owned(), 1));
    // So does the embedder's own configuration of that proxy.
    let configured = through(
        vec![rule("a.test", None)],
        Some(ProxyEnv {
            http_proxy: Some("http://127.0.0.1:8888".to_owned()),
            ..ProxyEnv::default()
        }),
    );
    assert_eq!(configured, (r#""went""#.to_owned(), 1));
}

// ─── CORS ───────────────────────────────────────────────────────────────────────────────────

/// A cross-origin API for the page at `http://page.test`: `/open` allows any origin and exposes
/// `x-shown`, `/closed` allows none, `/put` takes a preflighted `PUT` with `x-custom`, `/denied`
/// refuses its preflight.
fn api(request: &TransportRequest) -> Answer {
    let allow = |answer: Answer| answer.header("access-control-allow-origin", "http://page.test");
    match (request.method.as_str(), request.url.path()) {
        ("OPTIONS", "/put") => allow(Answer::status(204))
            .header("access-control-allow-methods", "PUT")
            .header("access-control-allow-headers", "x-custom")
            .header("access-control-max-age", "60"),
        ("PUT", "/put") => allow(Answer::ok("put done")),
        ("OPTIONS", "/denied") => Answer::status(403),
        (_, "/open") => Answer::ok("open")
            .header("access-control-allow-origin", "*")
            .header("access-control-expose-headers", "x-shown")
            .header("x-shown", "2")
            .header("x-hidden", "1"),
        (_, "/closed") => Answer::ok("closed"),
        _ => Answer::status(404),
    }
}

fn page_realm(fake: &Arc<Fake>) -> Runtime {
    let mut rt = realm(fake);
    rt.set_web_page(true);
    rt
}

#[test]
fn a_cross_origin_response_is_read_only_as_cors_allows() {
    let fake = Fake::new(api);
    let mut rt = page_realm(&fake);
    let result = run_as_page(
        &mut rt,
        &fake,
        "http://page.test",
        "const r = await fetch('http://api.test/open');
         result = [r.type, r.status, r.headers.get('x-shown'), r.headers.get('x-hidden'), await r.text()];",
    );
    assert_eq!(result, r#"["cors",200,"2",null,"open"]"#);
    assert_eq!(
        header(&fake.requests()[0], "origin"),
        Some("http://page.test")
    );
    let result = run_as_page(
        &mut rt,
        &fake,
        "http://page.test",
        "await fetch('http://api.test/closed');",
    );
    assert_eq!(result, r#"["threw","TypeError: Failed to fetch",null]"#);
    let console: Vec<String> = rt
        .take_console()
        .into_iter()
        .map(|line| line.text)
        .collect();
    assert!(
        console
            .iter()
            .any(|line| line.contains("has been blocked by CORS policy")),
        "{console:?}"
    );
}

#[test]
fn a_preflight_goes_first_and_what_it_allowed_is_remembered() {
    let fake = Fake::new(api);
    let mut rt = page_realm(&fake);
    let put = "const r = await fetch('http://api.test/put', { method: 'PUT', headers: { 'X-Custom': '1' } });
               result = [r.status, await r.text()];";
    let result = run_as_page(&mut rt, &fake, "http://page.test", put);
    assert_eq!(result, r#"[200,"put done"]"#);
    let requests = fake.requests();
    let methods: Vec<&str> = requests.iter().map(|r| r.method.as_str()).collect();
    assert_eq!(methods, ["OPTIONS", "PUT"]);
    let preflight = &requests[0];
    assert_eq!(
        header(preflight, "access-control-request-method"),
        Some("PUT")
    );
    assert_eq!(
        header(preflight, "access-control-request-headers"),
        Some("x-custom")
    );
    assert_eq!(header(preflight, "origin"), Some("http://page.test"));
    assert!(!preflight.credentials, "a preflight carries no credentials");
    assert_eq!(preflight.body, None);
    assert_ne!(
        preflight.id, requests[1].id,
        "each hop has an id of its own"
    );
    // A second request inside the preflight's `max-age` goes without one.
    run_as_page(&mut rt, &fake, "http://page.test", put);
    assert_eq!(fake.count("start OPTIONS /put"), 1, "{:?}", fake.log());
    assert_eq!(fake.count("start PUT /put"), 2);
}

#[test]
fn a_refused_preflight_stops_the_request() {
    let fake = Fake::new(api);
    let mut rt = page_realm(&fake);
    let result = run_as_page(
        &mut rt,
        &fake,
        "http://page.test",
        "await fetch('http://api.test/denied', { method: 'PUT', headers: { 'X-Custom': '1' } });",
    );
    assert_eq!(result, r#"["threw","TypeError: Failed to fetch",null]"#);
    quiet(&mut rt, &fake);
    assert_eq!(fake.count("start OPTIONS /denied"), 1);
    assert_eq!(fake.count("start PUT /denied"), 0);
}

// ─── Cookies ────────────────────────────────────────────────────────────────────────────────

/// A jar that keeps every `name=value` it is given and sends them all.
#[derive(Default)]
struct Jar(Mutex<Vec<String>>);

impl verve::browser_net::CookieJar for Jar {
    fn header(&self, _: &url::Url) -> String {
        self.0.lock().unwrap().join("; ")
    }

    fn store(&self, _: &url::Url, line: &str) {
        let pair = line.split(';').next().unwrap_or_default().trim();
        self.0.lock().unwrap().push(pair.to_owned());
    }
}

#[test]
fn cookies_are_stored_from_a_response_and_sent_with_the_next_request() {
    let fake = Fake::new(|request| match request.url.path() {
        "/login" => Answer::ok("in").header("Set-Cookie", "sid=abc; Path=/; HttpOnly"),
        _ => Answer::ok("."),
    });
    let jar = Arc::new(Jar::default());
    let mut rt = realm(&fake);
    rt.set_cookie_jar(Some(
        Arc::clone(&jar) as Arc<dyn verve::browser_net::CookieJar>
    ));
    let result = run(
        &mut rt,
        &fake,
        "await (await fetch('http://api.test/login')).text();
         await (await fetch('http://api.test/whoami')).text();
         await (await fetch('http://api.test/whoami', { credentials: 'omit' })).text();
         await (await fetch('http://api.test/login', { credentials: 'omit' })).text();
         result = 'done';",
    );
    assert_eq!(result, r#""done""#);
    let sent: Vec<Option<String>> = fake
        .requests()
        .iter()
        .map(|request| header(request, "cookie").map(str::to_owned))
        .collect();
    // The second request carries what the first was given; the two that omit credentials
    // carry nothing, and the response of the one that is a login sets nothing.
    assert_eq!(sent, [None, Some("sid=abc".to_owned()), None, None]);
    assert_eq!(*jar.0.lock().unwrap(), ["sid=abc"]);
}

// ─── Redirects ──────────────────────────────────────────────────────────────────────────────

fn redirecting(request: &TransportRequest) -> Answer {
    match request.url.path() {
        // Spelled as a server may spell it: the realm reads the names in lower case.
        "/a" => Answer::status(302).header("Location", "/b"),
        "/b" => Answer::redirect(301, "http://other.test/c"),
        "/post" => Answer::redirect(303, "/after"),
        "/c" | "/after" => Answer::ok("done"),
        _ => Answer::status(404),
    }
}

#[test]
fn redirect_provenance_survives_return_to_origin_and_clone() {
    let fake = Fake::new(|request| match request.url.path() {
        "/same" => Answer::redirect(302, "/end"),
        "/cross" => Answer::redirect(302, "http://other.test/back"),
        "/back" => Answer::redirect(302, "http://api.test/end"),
        "/port" => Answer::redirect(302, "http://api.test:8080/end"),
        _ => Answer::ok("done"),
    });
    let mut rt = realm(&fake);
    assert_eq!(
        run(
            &mut rt,
            &fake,
            "globalThis.direct = await fetch('http://api.test/end');
             globalThis.same = await fetch('http://api.test/same');
             globalThis.cross = await fetch('http://api.test/cross', { cache: 'force-cache' });
             globalThis.copy = cross.clone();
             globalThis.port = await fetch('http://api.test/port');
             globalThis.manual = await fetch('http://api.test/cross', { redirect: 'manual' });
             globalThis.constructed = new Response();
             globalThis.failed = Response.error();
             globalThis.redirect = Response.redirect('http://other.test/');
             Object.defineProperty(cross, 'redirected', { value: false });
             result = cross.url;",
        ),
        r#""http://api.test/end""#
    );
    for (name, expected) in [
        ("direct", Some(false)),
        ("same", Some(false)),
        ("cross", Some(true)),
        ("copy", Some(true)),
        ("port", Some(true)),
        ("manual", Some(false)),
        ("constructed", None),
        ("failed", None),
        ("redirect", None),
    ] {
        let value = rt.eval(&format!("globalThis.{name}")).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(
            verve::fetch_cross_origin_redirect(&object),
            expected,
            "{name}"
        );
    }
    let requests = fake.requests();
    let cached: Vec<_> = requests
        .iter()
        .filter(|request| request.cache == CacheMode::ForceCache)
        .collect();
    assert_eq!(cached.len(), 3);
}

struct RedirectingHost;

impl BrowserNet for RedirectingHost {
    fn custom(&self, _: &url::Url) -> bool {
        false
    }

    fn handle(&self, _: RequestHead, _: Option<Vec<u8>>, _: Responder, _: &mut Context) {}

    fn before_send(
        &self,
        head: RequestHead,
        _: Option<&[u8]>,
        decide: Decider<Decision>,
        _: &mut Context,
    ) {
        let decision = match head.url.as_str() {
            "http://api.test/start" => Decision::Redirect("http://other.test/middle".to_owned()),
            "http://other.test/middle" => Decision::Redirect("http://api.test/end".to_owned()),
            _ => Decision::Continue(head),
        };
        decide.decide(decision);
    }
}

#[test]
fn host_redirect_provenance_survives_return_to_origin() {
    let fake = Fake::new(|_| Answer::ok("done"));
    let mut rt = realm(&fake);
    rt.set_browser_net(Some(Rc::new(RedirectingHost)));
    assert_eq!(
        run(
            &mut rt,
            &fake,
            "globalThis.saved = await fetch('http://api.test/start'); result = saved.url;",
        ),
        r#""http://api.test/end""#
    );
    let value = rt.eval("saved").unwrap();
    assert_eq!(
        verve::fetch_cross_origin_redirect(&value.as_object().unwrap()),
        Some(true)
    );
    assert_eq!(fake.requests().len(), 1);
}

#[test]
fn a_redirect_chain_is_followed_hop_by_hop_across_origins() {
    let fake = Fake::new(redirecting);
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://api.test/a');
         result = [r.redirected, r.url, r.status, await r.text()];",
    );
    assert_eq!(result, r#"[true,"http://other.test/c",200,"done"]"#);
    let requests = fake.requests();
    let urls: Vec<&str> = requests.iter().map(|r| r.url.as_str()).collect();
    assert_eq!(
        urls,
        [
            "http://api.test/a",
            "http://api.test/b",
            "http://other.test/c"
        ]
    );
    let ids: HashSet<u64> = requests.iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), 3, "each hop has an id of its own");
    // A redirect's body is not read: its hop is cancelled, and the last, which was read to its
    // end, is not.
    fake.wait_for("cancel /a");
    fake.wait_for("cancel /b");
    quiet(&mut rt, &fake);
    assert_eq!(fake.count("cancel after the end /c"), 0);
    assert_eq!(fake.count("cancel /c"), 0);
}

#[test]
fn a_303_makes_the_next_hop_a_get_without_the_body() {
    let fake = Fake::new(redirecting);
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://api.test/post', { method: 'POST', body: 'x' });
         result = [r.status, r.url, await r.text()];",
    );
    assert_eq!(result, r#"[200,"http://api.test/after","done"]"#);
    let requests = fake.requests();
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].body.as_deref(), Some(b"x".as_slice()));
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].body, None);
    assert_eq!(header(&requests[1], "content-length"), None);
}

#[test]
fn a_redirect_is_returned_when_manual_and_refused_when_error() {
    let fake = Fake::new(redirecting);
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://api.test/a', { redirect: 'manual' });
         result = [r.status, r.headers.get('location')];",
    );
    assert_eq!(result, r#"[302,"/b"]"#);
    let result = run(
        &mut rt,
        &fake,
        "await fetch('http://api.test/a', { redirect: 'error' });",
    );
    assert_eq!(
        result,
        r#"["threw","TypeError: fetch failed","Error: unexpected redirect"]"#
    );
}

// ─── Content decoding ───────────────────────────────────────────────────────────────────────

/// The body the codings below all decode to.
fn plain_text() -> Vec<u8> {
    b"data: one\n\ndata: two\n\n".repeat(50)
}

/// `body` in pieces of seven bytes, which a coding's decoder gets one by one.
fn in_pieces(answer: Answer, body: &[u8]) -> Answer {
    body.chunks(7)
        .fold(answer, |answer, piece| answer.chunk(piece))
}

#[test]
fn gzip_deflate_and_br_bodies_are_decoded_as_they_arrive() {
    let text = plain_text();
    let gzip = {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&text).unwrap();
        encoder.finish().unwrap()
    };
    let zlib = {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&text).unwrap();
        encoder.finish().unwrap()
    };
    // Encoded once with Node's brotli (`zlib.brotliCompressSync`): the same bytes
    // `src/network/fetch/tests.rs` decodes.
    let br: Vec<u8> = vec![
        27, 75, 4, 248, 29, 7, 110, 44, 199, 59, 55, 175, 179, 4, 33, 115, 107, 5, 157, 55, 58, 29,
        86, 246, 118, 39, 49, 32, 168, 176, 10, 160, 132, 138, 81, 11, 124, 195, 15,
    ];
    let fake = Fake::new(move |request| {
        let (coding, body) = match request.url.path() {
            "/gzip" => ("gzip", &gzip),
            "/deflate" => ("deflate", &zlib),
            "/br" => ("br", &br),
            _ => return Answer::status(404),
        };
        in_pieces(Answer::status(200).header("Content-Encoding", coding), body)
    });
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const texts = [];
         for (const coding of ['gzip', 'deflate', 'br']) {
           const r = await fetch('http://a.test/' + coding);
           texts.push(await r.text());
         }
         result = texts;",
    );
    let expected = String::from_utf8(text).unwrap();
    assert_eq!(
        result,
        serde_json::to_string(&[&expected, &expected, &expected]).unwrap()
    );
}

#[test]
fn a_body_that_does_not_decode_ends_the_stream_with_a_data_error() {
    let fake = Fake::new(|_| Answer::ok("this is not gzip").header("content-encoding", "gzip"));
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/bad'); await r.text();",
    );
    assert_eq!(
        result,
        r#"["threw","TypeError: terminated","Z_DATA_ERROR"]"#
    );
}

// ─── Aborting and cancelling ────────────────────────────────────────────────────────────────

#[test]
fn an_abort_before_the_head_rejects_with_the_reason_and_cancels_the_hop() {
    let fake = Fake::new(|_| Answer::Silent);
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const controller = new AbortController();
         const answer = fetch('http://a.test/stall', { signal: controller.signal });
         await new Promise(done => setTimeout(done, 20));
         controller.abort();
         try { await answer; } catch (e) { result = [e.name]; }",
    );
    assert_eq!(result, r#"["AbortError"]"#);
    fake.wait_for("cancel /stall");
    quiet(&mut rt, &fake);
    assert_eq!(fake.count("pull /stall"), 0);
}

#[test]
fn an_abort_after_the_head_errors_the_body_and_cancels_the_hop() {
    let fake = Fake::new(|_| Answer::ok("more").then(Then::Repeat));
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const controller = new AbortController();
         const r = await fetch('http://a.test/endless', { signal: controller.signal });
         const reader = r.body.getReader();
         const first = new TextDecoder().decode((await reader.read()).value);
         controller.abort();
         try { await reader.read(); } catch (e) { result = [first, e.name]; }",
    );
    assert_eq!(result, r#"["more","AbortError"]"#);
    fake.wait_for("cancel /endless");
    quiet(&mut rt, &fake);
    assert_eq!(fake.count("cancel /endless"), 1);
    // Cancelled, it is pulled no more, however long the realm runs on: a pull comes from the
    // realm, and only while it runs.
    let pulls = fake.count("pull /endless");
    quiet(&mut rt, &fake);
    assert_eq!(fake.count("pull /endless"), pulls);
}

#[test]
fn a_body_that_is_dropped_cancels_the_hop_and_one_that_is_read_does_not() {
    let fake = Fake::new(|request| match request.url.path() {
        "/dropped" => Answer::ok("more").then(Then::Repeat),
        _ => Answer::ok("whole"),
    });
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const dropped = await fetch('http://a.test/dropped');
         await dropped.body.cancel();
         const whole = await fetch('http://a.test/whole');
         result = [await whole.text()];",
    );
    assert_eq!(result, r#"["whole"]"#);
    fake.wait_for("cancel /dropped");
    quiet(&mut rt, &fake);
    assert_eq!(fake.count("cancel /whole"), 0);
    assert_eq!(fake.count("cancel after the end /whole"), 0);
}

#[test]
fn a_realm_that_is_dropped_cancels_every_request_it_still_has_out() {
    let fake = Fake::new(|request| match request.url.path() {
        "/endless" | "/unread" => Answer::ok("more").then(Then::Repeat),
        _ => Answer::ok("whole"),
    });
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "globalThis.kept = [];
         const reading = await fetch('http://a.test/endless');
         const reader = reading.body.getReader();
         await reader.read();
         kept.push(reader, await fetch('http://a.test/unread'));
         await (await fetch('http://a.test/done')).text();
         result = ['out'];",
    );
    assert_eq!(result, r#"["out"]"#);
    quiet(&mut rt, &fake);
    assert_eq!(fake.count("cancel /endless"), 0, "{:?}", fake.log());
    drop(rt);
    fake.wait_for("cancel /endless");
    fake.wait_for("cancel /unread");
    fake.flush();
    assert_eq!(fake.count("cancel /endless"), 1);
    assert_eq!(fake.count("cancel /unread"), 1);
    // What was read to its end is not cancelled.
    assert_eq!(fake.count("cancel /done"), 0);
    assert_eq!(fake.count("cancel after the end /done"), 0);
}

// ─── Pulling ────────────────────────────────────────────────────────────────────────────────

#[test]
fn the_body_is_pulled_a_chunk_at_a_time() {
    let fake = Fake::new(|_| Answer::ok("[0]").chunk("[1]").chunk("[2]"));
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/chunks'); result = [await r.text()];",
    );
    assert_eq!(result, r#"["[0][1][2]"]"#);
    quiet(&mut rt, &fake);
    // One pull for each chunk, and one that finds the end; never two at once.
    assert_eq!(fake.count("pull /chunks"), 4, "{:?}", fake.log());
    assert_eq!(fake.count("double pull /chunks"), 0);
}

#[test]
fn a_reader_that_stops_reading_stops_the_pulls() {
    let fake = Fake::new(|_| Answer::ok("[0]").then(Then::Repeat));
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/slow');
         const reader = r.body.getReader();
         await reader.read();
         await new Promise(done => setTimeout(done, 150));
         result = [r.status];",
    );
    assert_eq!(result, "[200]");
    quiet(&mut rt, &fake);
    // The stream pulls once when it is made (its high-water mark is one chunk) and once more
    // when the one read has emptied its queue; then it is full, and nothing pulls.
    assert_eq!(fake.count("pull /slow"), 2, "{:?}", fake.log());
    assert_eq!(fake.count("double pull /slow"), 0);
}

// ─── Failing ────────────────────────────────────────────────────────────────────────────────

const CODES: [&str; 5] = [
    "ECONNREFUSED",
    "ENOTFOUND",
    "ETIMEDOUT",
    "ECONNRESET",
    "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
];

#[test]
fn a_failure_before_the_head_is_fetch_failed_with_the_transports_code_as_cause() {
    let fake = Fake::new(|request| {
        let wanted = request.url.path().trim_start_matches('/');
        match CODES.iter().find(|code| **code == wanted) {
            Some(code) => Answer::Fail(code),
            None => Answer::status(404),
        }
    });
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const seen = [];
         for (const code of ['ECONNREFUSED', 'ENOTFOUND', 'ETIMEDOUT', 'ECONNRESET', 'UNABLE_TO_VERIFY_LEAF_SIGNATURE']) {
           try { await fetch('http://a.test/' + code); seen.push('resolved'); }
           catch (e) { seen.push([String(e), e.cause.code, e.cause.message].join('|')); }
         }
         result = seen;",
    );
    let expected: Vec<String> = CODES
        .iter()
        .map(|code| format!("TypeError: fetch failed|{code}|{code} for /{code}"))
        .collect();
    assert_eq!(result, serde_json::to_string(&expected).unwrap());
}

#[test]
fn a_reply_dropped_unanswered_fails_the_request_with_econnreset() {
    let fake = Fake::new(|_| Answer::Dropped);
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "try { await fetch('http://a.test/gone'); } catch (e) { result = [String(e), e.cause.code, e.cause.message]; }",
    );
    assert_eq!(
        result,
        r#"["TypeError: fetch failed","ECONNRESET","socket hang up"]"#
    );
}

#[test]
fn a_failure_after_the_head_terminates_the_body_with_the_transports_code_as_cause() {
    let fake = Fake::new(|_| Answer::ok("partial").then(Then::Fail("ECONNRESET")));
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://a.test/cut'); await r.text();",
    );
    assert_eq!(result, r#"["threw","TypeError: terminated","ECONNRESET"]"#);
}

// ─── Without a transport, and in a worker ───────────────────────────────────────────────────

#[test]
fn a_realm_without_a_transport_fetches_on_its_own_client() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut seen = Vec::new();
        let mut buffer = [0u8; 1024];
        while !seen.ends_with(b"\r\n\r\n") {
            let read = stream.read(&mut buffer).unwrap();
            seen.extend_from_slice(&buffer[..read]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\nconnection: close\r\n\r\nown")
            .unwrap();
    });
    let fake = Fake::new(|_| Answer::ok("transport"));
    let mut rt = realm(&fake);
    rt.set_transport(None);
    let result = run(
        &mut rt,
        &fake,
        &format!("const r = await fetch('http://127.0.0.1:{port}/'); result = [await r.text()];"),
    );
    assert_eq!(result, r#"["own"]"#);
    assert!(fake.requests().is_empty());
}

#[test]
fn a_workers_fetch_goes_through_its_pages_transport() {
    let fake = Fake::new(|request| Answer::ok(&format!("answered {}", request.url.path())));
    let mut rt = realm(&fake);
    rt.set_worker_permissions(Permissions::all());
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    rt.set_proxy_detector(|| {
        CALLS.fetch_add(1, Ordering::Relaxed);
        Some(ProxyEnv {
            http_proxy: Some("http://proxy.test:3280".into()),
            ..ProxyEnv::default()
        })
    });
    fetch_in_workers(&mut rt, &fake, 1, "answered /data");
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.as_str(), "http://worker.test/data");
    assert!(matches!(&requests[0].route,
        TransportRoute::Proxy { host, port: 3280, .. } if host == "proxy.test"));
    assert!(rt.proxy_env().is_some());
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
}

#[test]
fn workers_and_page_share_a_negative_proxy_detection() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let fake = Fake::new(|_| Answer::ok("direct"));
    let mut rt = realm(&fake);
    rt.set_worker_permissions(Permissions::all());
    rt.set_proxy_detector(|| {
        CALLS.fetch_add(1, Ordering::Relaxed);
        None
    });
    fetch_in_workers(&mut rt, &fake, 2, "direct");
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    assert!(rt.proxy_env().is_none());
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|r| r.route == TransportRoute::Direct));
}

fn fetch_in_workers(rt: &mut Runtime, fake: &Fake, count: usize, expected: &str) {
    rt.eval(
        r#"
        globalThis.heard = [];
        const code = `
            fetch('http://worker.test/data')
                .then(r => r.text())
                .then(text => postMessage(text), e => postMessage('failed ' + e + ' ' + (e.cause && e.cause.code)));
        `;
        globalThis.workerUrl = URL.createObjectURL(new Blob([code], { type: 'application/javascript' }));
        globalThis.workers = [];
    "#,
    )
    .unwrap();
    for _ in 0..count {
        rt.eval(
            "workers.push(new Worker(workerUrl));
             workers[workers.length - 1].onmessage = e => heard.push(e.data);",
        )
        .unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    let done = format!("heard.length >= {count}");
    while !rt.eval(&done).unwrap().to_boolean() {
        rt.wait_for_workers(Duration::from_millis(50));
        rt.run_workers();
        rt.run_due();
        assert!(
            Instant::now() < deadline,
            "the worker never answered: {:?}",
            fake.log()
        );
    }
    for i in 0..count {
        assert_eq!(
            verve::print(&rt.eval(&format!("heard[{i}]")).unwrap()),
            expected
        );
    }
    rt.eval("workers.forEach(w => w.terminate()); URL.revokeObjectURL(workerUrl);")
        .unwrap();
}

#[test]
fn a_worker_that_is_terminated_cancels_the_requests_it_still_has_out() {
    let fake = Fake::new(|_| Answer::ok("more").then(Then::Repeat));
    let mut rt = realm(&fake);
    rt.set_worker_permissions(Permissions::all());
    rt.eval(
        r#"
        globalThis.heard = [];
        const code = `
            fetch('http://worker.test/endless')
                .then(r => r.body.getReader().read())
                .then(() => postMessage('reading'));
        `;
        const url = URL.createObjectURL(new Blob([code], { type: 'application/javascript' }));
        globalThis.worker = new Worker(url);
        worker.onmessage = (e) => heard.push(e.data);
    "#,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut terminated = false;
    while fake.count("cancel /endless") == 0 {
        rt.wait_for_workers(Duration::from_millis(50));
        rt.run_workers();
        rt.run_due();
        if !terminated && rt.eval("heard.length > 0").unwrap().to_boolean() {
            rt.eval("worker.terminate()").unwrap();
            terminated = true;
        }
        assert!(
            Instant::now() < deadline,
            "the worker's request was never cancelled: {:?}",
            fake.log()
        );
    }
    assert!(terminated, "the worker was cancelled before it was read");
    fake.flush();
    assert_eq!(fake.count("cancel /endless"), 1);
}
