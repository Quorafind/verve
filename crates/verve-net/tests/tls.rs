//! TLS to a server with a certificate signed as the tests run, and HTTP proxies: a `CONNECT`
//! tunnel with authorization, an absolute-form request, and a connect that stalls in the proxy
//! while a released connection serves the request that waited.
#![allow(clippy::unwrap_used)]

mod support;

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use support::{
    Gate, Identity, Proxy, ProxyOptions, Server, WAIT, echo_paths, fetch, get, identity, ok,
    read_request, read_together, resolving, start,
};
use verve_net::{NetConfig, NetService, Route};

const NAME: &str = "tls.test";
const CREDENTIALS: &str = "Basic dGVzdDpwdw==";

/// A service that trusts `identity` and finds `tls.test` on the loopback address.
fn config(identity: &Identity) -> NetConfig {
    NetConfig {
        resolve: Some(resolving(&[NAME])),
        extra_roots: vec![identity.certificate.clone()],
        ..NetConfig::default()
    }
}

fn secure(server: &Server, path: &str) -> String {
    format!("https://{NAME}:{}{path}", server.port)
}

fn through(proxy: &Proxy, authorization: Option<&str>) -> Route {
    Route::Proxy {
        host: "127.0.0.1".to_owned(),
        port: proxy.port(),
        authorization: authorization.map(str::to_owned),
    }
}

#[test]
fn a_secure_connection_carries_the_next_request() {
    let identity = identity(NAME);
    let server = Server::tls(&identity, |_, stream| echo_paths(stream));
    let service = NetService::new(config(&identity)).unwrap();
    assert_eq!(
        fetch(&service, get(&secure(&server, "/one")))
            .unwrap()
            .text(),
        "/one"
    );
    assert_eq!(
        fetch(&service, get(&secure(&server, "/two")))
            .unwrap()
            .text(),
        "/two"
    );
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_certificate_nobody_trusts_fails_with_the_code_node_gives() {
    let identity = identity(NAME);
    let server = Server::tls(&identity, |_, stream| echo_paths(stream));
    let config = NetConfig {
        resolve: Some(resolving(&[NAME])),
        ..NetConfig::default()
    };
    let service = NetService::new(config).unwrap();
    let failed = fetch(&service, get(&secure(&server, "/"))).unwrap_err();
    assert_eq!(failed.code, "UNABLE_TO_VERIFY_LEAF_SIGNATURE");
}

#[test]
fn a_certificate_for_another_name_fails_with_the_code_node_gives() {
    let identity = identity(NAME);
    let server = Server::tls(&identity, |_, stream| echo_paths(stream));
    let config = NetConfig {
        resolve: Some(resolving(&[NAME, "other.test"])),
        ..config(&identity)
    };
    let service = NetService::new(config).unwrap();
    let url = format!("https://other.test:{}/", server.port);
    let failed = fetch(&service, get(&url)).unwrap_err();
    assert_eq!(failed.code, "ERR_TLS_CERT_ALTNAME_INVALID");
}

#[test]
fn https_goes_through_a_connect_tunnel_that_asks_for_authorization() {
    let identity = identity(NAME);
    let origin = Server::tls(&identity, |_, stream| echo_paths(stream));
    let proxy = Proxy::start(ProxyOptions {
        authorization: Some(CREDENTIALS),
        stall: None,
    });
    let service = NetService::new(config(&identity)).unwrap();
    let mut request = get(&secure(&origin, "/tunnelled"));
    request.route = through(&proxy, Some(CREDENTIALS));
    assert_eq!(fetch(&service, request).unwrap().text(), "/tunnelled");
    let heads = proxy.heads();
    assert_eq!(heads.len(), 1);
    let target = format!("{NAME}:{}", origin.port);
    assert!(heads[0].starts_with(&format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n")));
    assert!(heads[0].contains(&format!("Proxy-Authorization: {CREDENTIALS}\r\n")));
}

#[test]
fn a_proxy_that_refuses_the_tunnel_fails_the_request() {
    let identity = identity(NAME);
    let origin = Server::tls(&identity, |_, stream| echo_paths(stream));
    let proxy = Proxy::start(ProxyOptions {
        authorization: Some(CREDENTIALS),
        stall: None,
    });
    let service = NetService::new(config(&identity)).unwrap();
    let mut request = get(&secure(&origin, "/"));
    request.route = through(&proxy, None);
    let failed = fetch(&service, request).unwrap_err();
    assert_eq!(failed.code, "ERR_PROXY_TUNNEL");
    assert!(failed.message.contains("407"), "{}", failed.message);
    assert_eq!(origin.accepted(), 0);
}

#[test]
fn http_through_a_proxy_goes_in_the_absolute_form_with_its_authorization() {
    let proxy = Proxy::start(ProxyOptions {
        authorization: Some(CREDENTIALS),
        stall: None,
    });
    let service = NetService::new(NetConfig::default()).unwrap();
    let mut request = get("http://origin.test:81/p?q=1");
    request.route = through(&proxy, Some(CREDENTIALS));
    assert_eq!(fetch(&service, request).unwrap().text(), "via proxy");
    let heads = proxy.heads();
    assert!(heads[0].starts_with("GET http://origin.test:81/p?q=1 HTTP/1.1\r\n"));
    assert!(heads[0].contains("\r\nHost: origin.test:81\r\n"));
}

#[test]
fn a_connect_that_never_comes_up_fails_with_etimedout() {
    let identity = identity(NAME);
    let origin = Server::tls(&identity, |_, stream| echo_paths(stream));
    let proxy = Proxy::start(ProxyOptions {
        authorization: None,
        stall: Some(1),
    });
    let config = NetConfig {
        connect_timeout: Duration::from_millis(200),
        ..config(&identity)
    };
    let service = NetService::new(config).unwrap();
    let mut request = get(&secure(&origin, "/"));
    request.route = through(&proxy, None);
    let failed = fetch(&service, request).unwrap_err();
    assert_eq!(failed.code, "ETIMEDOUT");
}

/// An origin that holds each answer until `hold` opens, and reports each request it reads on
/// `requests` and each connection it loses, with the requests it answered, on `closed`.
struct Origin {
    server: Server,
    hold: Arc<Gate>,
    requests: mpsc::Receiver<()>,
    closed: mpsc::Receiver<usize>,
}

fn origin(identity: &Identity) -> Origin {
    let (arrived, requests) = mpsc::channel();
    let (gone, closed) = mpsc::channel();
    let hold = Gate::closed();
    let held = Arc::clone(&hold);
    let server = Server::tls(identity, move |_, stream| {
        let mut answered = 0;
        while read_request(stream).is_some() {
            let _ = arrived.send(());
            held.wait();
            answered += 1;
            if ok(stream, "served").is_err() {
                break;
            }
        }
        let _ = gone.send(answered);
    });
    Origin {
        server,
        hold,
        requests,
        closed,
    }
}

#[test]
fn while_a_connect_stalls_a_released_connection_serves_the_request_that_waited() {
    let identity = identity(NAME);
    let origin = origin(&identity);
    let proxy = Proxy::start(ProxyOptions {
        authorization: None,
        stall: Some(2),
    });
    let config = NetConfig {
        idle_unused: Duration::from_millis(100),
        ..config(&identity)
    };
    let service = NetService::new(config).unwrap();
    let request = || {
        let mut request = get(&secure(&origin.server, "/"));
        request.route = through(&proxy, None);
        request
    };
    let first = start(&service, request());
    origin
        .requests
        .recv_timeout(WAIT)
        .expect("the first request reached the origin");
    let second = start(&service, request());
    proxy
        .stalled
        .recv_timeout(WAIT)
        .expect("the second connect is stuck in the proxy");
    origin.hold.open();
    for answer in read_together(&service, vec![first, second]) {
        assert_eq!(answer.unwrap().text(), "served");
    }
    assert_eq!(
        origin.server.accepted(),
        1,
        "the stalled connect has not reached the origin"
    );

    // The stalled connect comes up late, for no one: unused, it is closed after 100 ms, long
    // before the used connection.
    proxy.gate.open();
    let answered = origin
        .closed
        .recv_timeout(WAIT)
        .expect("the late connection is closed");
    assert_eq!(answered, 0);
}

/// Answers the first request of each connection with `bytes`, then drops the TLS stream: the
/// socket closes with no `close_notify`, as most servers' do.
fn leaving_abruptly(identity: &Identity, bytes: &'static [u8]) -> Server {
    Server::tls(identity, move |_, stream| {
        if read_request(stream).is_some() {
            let _ = stream.write_all(bytes);
            let _ = stream.flush();
        }
    })
}

#[test]
fn a_secure_body_that_ends_with_the_connection_ends_there_though_no_close_notify_came() {
    let identity = identity(NAME);
    let server = leaving_abruptly(&identity, b"HTTP/1.0 200 OK\r\n\r\nuntil the end");
    let service = NetService::new(config(&identity)).unwrap();
    let response = fetch(&service, get(&secure(&server, "/"))).unwrap();
    assert_eq!(response.text(), "until the end");
}

#[test]
fn a_secure_connection_that_hangs_up_before_the_head_is_a_socket_hang_up() {
    let identity = identity(NAME);
    let server = leaving_abruptly(&identity, b"");
    let service = NetService::new(config(&identity)).unwrap();
    let failed = fetch(&service, get(&secure(&server, "/"))).unwrap_err();
    assert_eq!(
        (failed.code.as_str(), failed.message.as_str()),
        ("ECONNRESET", "socket hang up")
    );
}

#[test]
fn a_secure_body_cut_short_is_aborted_not_an_io_error() {
    let identity = identity(NAME);
    let server = leaving_abruptly(
        &identity,
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort",
    );
    let service = NetService::new(config(&identity)).unwrap();
    let failed = fetch(&service, get(&secure(&server, "/"))).unwrap_err();
    assert_eq!(
        (failed.code.as_str(), failed.message.as_str()),
        ("ECONNRESET", "aborted")
    );
}

#[test]
fn a_secure_head_cut_short_is_read_as_a_browser_reads_it() {
    let identity = identity(NAME);
    let server = leaving_abruptly(&identity, b"HTTP/1.1 200 OK\r\nX-A: b\r\n");
    let service = NetService::new(config(&identity)).unwrap();
    let mut request = get(&secure(&server, "/"));
    request.lenient = true;
    let response = fetch(&service, request).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.header("x-a"), Some("b"));
}
