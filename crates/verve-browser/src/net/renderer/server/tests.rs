use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use super::*;
use crate::net::renderer::{
    BODY_PIECE, CacheMode, Client, ConnectionHint, MAX_HEADERS, Transport, TransportRoute,
};

fn get(id: u64, url: &str) -> Hop {
    Hop {
        class: verve_net::RequestClass::Other,
        resource_type: verve::browser_net::ResourceType::Other,
        id,
        method: "GET".into(),
        url: url.into(),
        headers: vec![],
        body: None,
        lenient: true,
        credentials: true,
        cache: CacheMode::NoStore,
    }
}

#[test]
fn renderer_keeps_the_same_connection_class_as_local_requests() {
    use verve::browser_net::ResourceType;
    use verve_net::RequestClass;
    for (kind, expected) in [
        (ResourceType::Stylesheet, RequestClass::Stylesheet),
        (ResourceType::Script, RequestClass::Asset),
        (ResourceType::Image, RequestClass::Asset),
        (ResourceType::Font, RequestClass::Asset),
        (ResourceType::Media, RequestClass::Asset),
        (ResourceType::Other, RequestClass::Other),
    ] {
        let mut hop = get(1, "https://example.test/no-extension");
        hop.class = crate::net::request_class(kind);
        let encoded = postcard::to_allocvec(&Request::Start(hop)).unwrap();
        let Request::Start(decoded) = postcard::from_bytes(&encoded).unwrap() else {
            panic!("expected an HTTP request");
        };
        assert_eq!(decoded.class, expected);
    }
}

#[test]
fn binary_bodies_are_not_varints_and_the_header_count_is_bounded() {
    let bytes = vec![0xff; 65536];
    let mut hop = get(9, "https://example.test/");
    hop.method = "POST".into();
    hop.body = Some(bytes.clone());
    hop.cache = CacheMode::OnlyIfCached;
    let data = postcard::to_allocvec(&Request::Start(hop)).unwrap();
    assert!(data.len() < bytes.len() + 128);
    assert!(matches!(postcard::from_bytes::<Request>(&data),
        Ok(Request::Start(Hop{ id: 9, body: Some(body), cache: CacheMode::OnlyIfCached, .. })) if body == bytes));

    let data = postcard::to_allocvec(&Response::Chunk(9, bytes.clone())).unwrap();
    assert!(data.len() < bytes.len() + 16);
    assert!(
        matches!(postcard::from_bytes::<Response>(&data), Ok(Response::Chunk(9, body)) if body == bytes)
    );

    let mut hop = get(10, "https://example.test/");
    hop.headers = vec![("x".into(), String::new()); MAX_HEADERS + 1];
    let data = postcard::to_allocvec(&Request::Start(hop)).unwrap();
    assert!(postcard::from_bytes::<Request>(&data).is_err());
}

#[test]
fn hints_send_only_the_origin_and_the_credential_mode() {
    let (tx, rx) = sync_channel(2);
    let client = Client::new(Arc::new(move |r| {
        let _ = tx.try_send(r);
    }));
    let url = Url::parse("https://example.test:8080/a#b").unwrap();
    client.connection_hint(&url, ConnectionHint::Dns, TransportRoute::Direct);
    client.connection_hint(
        &url,
        ConnectionHint::Connect { credentials: false },
        TransportRoute::Direct,
    );
    assert!(
        matches!(rx.try_recv(), Ok(Request::Connect {origin,credentials:false}) if origin == "https://example.test:8080")
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn request_cannot_override_route_authority_or_framing() {
    for bad in [
        "data:text/html,x",
        "file:///a",
        "https://name@a.test",
        "https://a.test/#fragment",
    ] {
        assert!(http_url(bad).is_none());
    }
    let mut hop = get(1, "https://a.test/");
    hop.body = Some(vec![3; 12]);
    hop.headers.push(("Content-Length".into(), "12".into()));
    assert!(valid_head(&hop));
    for (name, value) in [
        ("HOST", "other"),
        ("content-length", "12"),
        ("transfer-encoding", "chunked"),
        ("proxy-authorization", "x"),
        ("bad field", "x"),
        ("x-test", "a\rb"),
    ] {
        hop.headers.push((name.into(), value.into()));
        assert!(!valid_head(&hop));
        hop.headers.pop();
    }
    hop.headers[0].1 = "10".into();
    assert!(!valid_head(&hop));
    hop.headers.clear();
    hop.method = "CONNECT".into();
    assert!(!valid_head(&hop));
}

#[test]
fn request_numbers_are_local_and_credits_cannot_grow_without_bound() {
    let mut a = Pending::default();
    let mut b = Pending::default();
    let first = a.register(1, MAX_PENDING_BYTES).unwrap().unwrap();
    let second = b.register(1, 10).unwrap().unwrap();
    assert_ne!(first, second);
    assert!(a.register(1, 1).is_err());
    assert_eq!(a.register(2, 1).unwrap(), None);
    for _ in 0..MAX_PULLS {
        assert_eq!(a.pull(1), Some(first));
    }
    assert_eq!(a.pull(1), None);
    assert_eq!(a.remove(1), Some(first));
    assert_eq!(a.bytes, 0);
    assert_eq!(a.pull(1), None);
    assert_eq!(b.pull(1), Some(second));
}

#[test]
fn late_response_from_a_cancelled_request_cannot_write_cookies_or_complete_a_new_request() {
    let pending = Jobs::default();
    let cookies = BrowserCookies::new();
    let url = Url::parse("https://example.test/").unwrap();
    let remote = pending.lock().unwrap().register(3, 20).unwrap().unwrap();
    let mut old = Box::new(Relay {
        id: 3,
        remote,
        service: Weak::new(),
        is_main_frame: false,
        request_url: url.clone(),
        observed_navigations: Arc::default(),
        cookies: Some((cookies.clone(), url.clone())),
        intercept: None,
        pending: pending.clone(),
        send: Arc::new(|_| panic!("late response")),
    });
    assert_eq!(pending.lock().unwrap().remove(3), Some(remote));
    let current = pending.lock().unwrap().register(3, 40).unwrap().unwrap();
    old.head(
        200,
        "OK".into(),
        vec![("Set-Cookie".into(), "stale=1".into())],
    );
    old.chunk(vec![1]);
    old.end();
    assert!(cookies.header(&url).is_empty());
    assert_eq!(pending.lock().unwrap().remove(3), Some(current));
}

const WAIT: Duration = Duration::from_secs(5);

fn server() -> (Server, Receiver<Response>) {
    let (tx, rx) = sync_channel(128);
    let cookies = BrowserCookies::new();
    let mut observed = HashSet::new();
    observed.insert("https://page.example.test/".to_owned());
    let server = Server {
        tab_id: 1,
        committed_url: "https://page.example.test/".into(),
        observed_navigations: Arc::new(Mutex::new(observed)),
        service: Some(Arc::new(NetService::new(Default::default()).unwrap())),
        proxy: None,
        partition: cookies.partition(),
        cookies,
        send: Arc::new(move |r| {
            let _ = tx.try_send(r);
        }),
        pending: Jobs::default(),
        uploads: Uploads::default(),
        hints: 64,
    };
    (server, rx)
}

fn begin(server: &mut Server, listener: &TcpListener, id: u64, credentials: bool) -> TcpStream {
    let mut hop = get(id, &format!("http://{}/", listener.local_addr().unwrap()));
    hop.credentials = credentials;
    hop.headers.push(("cookie".into(), "forged=yes".into()));
    server.receive(Request::Start(hop)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let start = Instant::now();
    let socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < WAIT => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("loopback request not delivered: {e}"),
        }
    };
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    socket.set_write_timeout(Some(WAIT)).unwrap();
    let lines = BufReader::new(&socket)
        .lines()
        .map(Result::unwrap)
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>();
    let cookie = lines
        .iter()
        .find(|line| line.to_ascii_lowercase().starts_with("cookie:"));
    assert_eq!(
        cookie.map(String::as_str),
        credentials.then_some("Cookie: session=parent")
    );
    socket
}

#[test]
fn streamed_http_keeps_network_cookies_in_the_host_and_cancels_on_exit() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let (mut server, rx) = server();
    server.cookies.store(&url, "session=parent; HttpOnly");
    let data = vec![0xfe; 640 * 1024];
    for (id, credentials) in [(1, false), (2, true)] {
        let mut socket = begin(&mut server, &listener, id, credentials);
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nSet-Cookie: session=updated; HttpOnly\r\nConnection: close\r\n\r\n", data.len()).unwrap();
        socket.write_all(&data).unwrap();
        let Response::Head(head_id, 200, _, headers) = rx.recv_timeout(WAIT).unwrap() else {
            panic!("missing response head");
        };
        assert_eq!(head_id, id);
        assert!(
            !headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
        );
        let mut got = Vec::new();
        loop {
            match rx.recv_timeout(WAIT).unwrap() {
                Response::Chunk(n, bytes) if n == id => {
                    got.extend_from_slice(&bytes);
                    server.receive(Request::Pull(id)).unwrap();
                }
                Response::End(n) if n == id => break,
                _ => panic!("unexpected response"),
            }
        }
        assert_eq!(got, data);
        assert_eq!(
            server.cookies.header(&url),
            if credentials {
                "session=updated"
            } else {
                "session=parent"
            }
        );
        assert!(server.pending.lock().unwrap().jobs.is_empty());
    }
    let _first = begin(&mut server, &listener, 3, false);
    let _second = begin(&mut server, &listener, 4, false);
    let jobs = server.pending.clone();
    server.receive(Request::Cancel(3)).unwrap();
    assert_eq!(jobs.lock().unwrap().jobs.len(), 1);
    drop(server);
    assert!(jobs.lock().unwrap().jobs.is_empty());
    assert!(rx.try_recv().is_err());
}

#[test]
fn a_large_upload_arrives_whole_in_pieces_that_fit_the_pipe() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let got = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(socket.try_clone().unwrap());
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim_end().to_ascii_lowercase();
            if let Some(value) = line.strip_prefix("content-length: ") {
                length = value.parse().unwrap();
            }
            if line.is_empty() {
                break;
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        write!(socket, "HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        body
    });
    let (mut server, rx) = server();
    let body: Vec<u8> = (0..41 * 1024 * 1024 + 7).map(|i| (i % 251) as u8).collect();
    for piece in body.chunks(BODY_PIECE) {
        let sent = postcard::to_allocvec(&Request::Body(5, piece.to_vec())).unwrap();
        assert!(sent.len() < BODY_PIECE + 16);
        server
            .receive(postcard::from_bytes(&sent).unwrap())
            .unwrap();
    }
    let mut hop = get(5, &format!("http://{address}/"));
    hop.method = "PUT".into();
    server.receive(Request::Start(hop)).unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT),
        Ok(Response::Head(5, 204, ..))
    ));
    assert!(got.join().unwrap() == body);
    assert_eq!(server.uploads.bytes, 0);
}

#[test]
fn an_upload_beyond_the_budget_fails_alone() {
    let (mut server, rx) = server();
    server.uploads.bytes = MAX_PENDING_BYTES - 6;
    for (id, piece) in [(1, 4), (2, 4), (2, 4), (1, 2)] {
        server.receive(Request::Body(id, vec![1; piece])).unwrap();
    }
    server
        .receive(Request::Start(get(2, "http://127.0.0.1:9/")))
        .unwrap();
    assert!(matches!(rx.try_recv(), Ok(Response::Fail(2, code, _)) if code == "ENOBUFS"));
    assert_eq!(server.uploads.take(1), Some(vec![1; 6]));
    assert_eq!(server.uploads.bytes, MAX_PENDING_BYTES - 6);
    assert!(server.receive(Request::Body(0, vec![1])).is_err());
    assert!(server.receive(Request::Body(3, Vec::new())).is_err());
}

#[test]
fn host_gateway_enforces_dnr_redirect_modify_headers_and_web_accessible_resources() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (mut srv, rx) = server();
    srv.set_committed_url("https://allowed-origin.test/app");

    let files = std::collections::BTreeMap::from([
        (
            "manifest.json".into(),
            br#"{
                "manifest_version": 3,
                "name": "Net Gateway Ext",
                "version": "1.0.0",
                "permissions": ["declarativeNetRequest"],
                "web_accessible_resources": [{
                    "resources": ["public.txt"],
                    "matches": ["https://allowed-origin.test/*"]
                }],
                "declarative_net_request": {
                    "rule_resources": [{
                        "id": "r1",
                        "enabled": true,
                        "path": "rules.json"
                    }]
                }
            }"#
            .to_vec(),
        ),
        (
            "rules.json".into(),
            format!(
                r#"[
                {{
                    "id": 1,
                    "priority": 1,
                    "action": {{ "type": "block" }},
                    "condition": {{ "urlFilter": "||blocked.example.test^" }}
                }},
                {{
                    "id": 2,
                    "priority": 1,
                    "action": {{
                        "type": "redirect",
                        "redirect": {{ "url": "https://redirected.example.test/ok" }}
                    }},
                    "condition": {{ "urlFilter": "||old.example.test/go" }}
                }},
                {{
                    "id": 3,
                    "priority": 1,
                    "action": {{
                        "type": "modifyHeaders",
                        "requestHeaders": [{{ "header": "X-Verve-Ext", "operation": "set", "value": "injected" }}],
                        "responseHeaders": [{{ "header": "X-Resp-Mod", "operation": "set", "value": "yes" }}]
                    }},
                    "condition": {{ "urlFilter": "http://{addr}/mod" }}
                }}
            ]"#
            )
            .into_bytes(),
        ),
        ("public.txt".into(), b"hello-war".to_vec()),
        ("secret.txt".into(), b"private".to_vec()),
    ]);
    let summary = srv
        .cookies
        .extensions()
        .manager()
        .install_in_memory(None, files)
        .unwrap();

    // 1. DNR Block
    srv.receive(Request::Start(get(1, "https://blocked.example.test/ad.js")))
        .unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT),
        Ok(Response::Fail(1, ref code, _)) if code == "ERR_BLOCKED_BY_CLIENT"
    ));

    // 2. DNR Redirect -> synthetic 307 + Location
    srv.receive(Request::Start(get(2, "https://old.example.test/go")))
        .unwrap();
    let Response::Head(2, 307, _, redir_hdrs) = rx.recv_timeout(WAIT).unwrap() else {
        panic!("expected 307 redirect");
    };
    assert!(
        redir_hdrs
            .iter()
            .any(|(k, v)| k == "Location" && v == "https://redirected.example.test/ok")
    );
    assert!(matches!(rx.recv_timeout(WAIT), Ok(Response::End(2))));

    // 3. web_accessible_resources: public allowed, private blocked!
    srv.receive(Request::Start(get(3, &summary.id.url_for("public.txt"))))
        .unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT),
        Ok(Response::Head(3, 200, ..))
    ));
    let Response::Chunk(3, body) = rx.recv_timeout(WAIT).unwrap() else {
        panic!("expected WAR chunk");
    };
    assert_eq!(body, b"hello-war");
    assert!(matches!(rx.recv_timeout(WAIT), Ok(Response::End(3))));

    srv.receive(Request::Start(get(4, &summary.id.url_for("secret.txt"))))
        .unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT),
        Ok(Response::Fail(4, ref code, _)) if code == "ERR_BLOCKED_BY_CLIENT"
    ));

    // 4. DNR ModifyHeaders: request header reaches upstream, response header reaches renderer!
    let server_thread = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let lines: Vec<String> = BufReader::new(socket.try_clone().unwrap())
            .lines()
            .map(Result::unwrap)
            .take_while(|l| !l.is_empty())
            .collect();
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
        )
        .unwrap();
        lines
    });
    srv.receive(Request::Start(get(5, &format!("http://{addr}/mod"))))
        .unwrap();
    let req_lines = server_thread.join().unwrap();
    assert!(
        req_lines
            .iter()
            .any(|l| l.eq_ignore_ascii_case("x-verve-ext: injected")),
        "missing modified request header: {req_lines:?}"
    );
    let Response::Head(5, 200, _, resp_hdrs) = rx.recv_timeout(WAIT).unwrap() else {
        panic!("expected 200 response head");
    };
    assert!(
        resp_hdrs
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-resp-mod") && v == "yes"),
        "missing modified response header: {resp_hdrs:?}"
    );
}

#[test]
fn response_head_redirect_and_cancel_stop_upstream_without_leaking_body() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (mut srv, rx) = server();

    let files = std::collections::BTreeMap::from([
        (
            "manifest.json".into(),
            r#"{
                "manifest_version": 3,
                "name": "WebReq Response Intercept",
                "version": "1.0.0",
                "permissions": ["webRequest", "webRequestBlocking"],
                "host_permissions": ["<all_urls>"],
                "background": { "service_worker": "sw.js" }
            }"#
            .as_bytes()
            .to_vec(),
        ),
        (
            "sw.js".into(),
            format!(
                r#"
                chrome.webRequest.onHeadersReceived.addListener((details) => {{
                    if (details.url.endsWith("/redir")) {{
                        return {{ redirectUrl: "https://redirect-target.example.test/final" }};
                    }}
                    if (details.url.endsWith("/cancel")) {{
                        return {{ cancel: true }};
                    }}
                    return {{}};
                }}, {{ urls: ["<all_urls>"] }}, ["blocking"]);
                "#
            )
            .into_bytes(),
        ),
    ]);
    srv.cookies
        .extensions()
        .manager()
        .install_in_memory(None, files)
        .unwrap();

    // Serve two responses that both include large bodies after their HTTP headers.
    let server_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            let _ = socket.set_read_timeout(Some(WAIT));
            let _ = socket.set_write_timeout(Some(WAIT));
            let _lines: Vec<String> = BufReader::new(socket.try_clone().unwrap())
                .lines()
                .map(Result::unwrap)
                .take_while(|l| !l.is_empty())
                .collect();
            let body = vec![b'X'; 128 * 1024];
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(&body);
        }
    });

    // 1. MainFrame response-head redirect from the host-authorized navigation URL:
    // must emit Head(307) + End(10), zero body chunks, remove pending entry, and record the
    // redirect target as an observed navigation!
    let redir_url = format!("http://{addr}/redir");
    srv.set_committed_url(&redir_url);
    let mut hop = get(10, &redir_url);
    hop.resource_type = verve::browser_net::ResourceType::MainFrame;
    srv.receive(Request::Start(hop)).unwrap();
    let Response::Head(10, 307, _, hdrs) = rx.recv_timeout(WAIT).unwrap() else {
        panic!("expected synthetic 307 redirect");
    };
    assert!(
        hdrs.iter()
            .any(|(k, v)| k == "Location" && v == "https://redirect-target.example.test/final")
    );
    assert!(matches!(rx.recv_timeout(WAIT), Ok(Response::End(10))));
    assert!(srv.pending.lock().unwrap().jobs.is_empty());
    assert!(srv.is_observed_navigation("https://redirect-target.example.test/final"));
    assert!(!srv.is_observed_navigation("https://forged.example.test/"));
    // No body chunk must leak after the 307 End.
    assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());

    // 2. Response-head cancel: must emit Fail(11, ERR_BLOCKED_BY_CLIENT) and clear pending.
    let hop_cancel = get(11, &format!("http://{addr}/cancel"));
    srv.receive(Request::Start(hop_cancel)).unwrap();
    assert!(matches!(
        rx.recv_timeout(WAIT),
        Ok(Response::Fail(11, ref code, _)) if code == "ERR_BLOCKED_BY_CLIENT"
    ));
    assert!(srv.pending.lock().unwrap().jobs.is_empty());
    assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());

    let _ = server_thread.join();
}

#[test]
fn unsolicited_main_frame_request_cannot_poison_observed_navigations() {
    let (mut srv, _rx) = server();
    assert!(srv.is_observed_navigation("https://page.example.test/"));

    // A compromised renderer claims `ResourceType::MainFrame` for an arbitrary victim origin.
    // Even if it fires and cancels the request (or gets redirected), the host must NOT admit
    // the unsolicited URL into `observed_navigations`.
    let mut forged = get(20, "https://bank.example.test/account");
    forged.resource_type = verve::browser_net::ResourceType::MainFrame;
    srv.receive(Request::Start(forged)).unwrap();
    srv.receive(Request::Cancel(20)).unwrap();
    assert!(!srv.is_observed_navigation("https://bank.example.test/account"));
}

