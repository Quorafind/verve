use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::{Duration, Instant};

use super::*;
use crate::net::renderer::{
    CacheMode, Client, ConnectionHint, MAX_HEADERS, Transport, TransportRoute,
};

fn get(id: u64, url: &str) -> Hop {
    Hop {
        class: verve_net::RequestClass::Other,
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
        cookies: Some((cookies.clone(), url.clone())),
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
    let server = Server {
        service: Some(Arc::new(NetService::new(Default::default()).unwrap())),
        proxy: None,
        partition: cookies.partition(),
        cookies,
        send: Arc::new(move |r| {
            let _ = tx.try_send(r);
        }),
        pending: Jobs::default(),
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
