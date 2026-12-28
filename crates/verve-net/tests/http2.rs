//! HTTP/2 against a server from the `h2` crate, over loopback TLS: a pool's requests share one
//! connection, each on a stream of its own; the server's limit on streams; flow control with a
//! body nobody reads; `GOAWAY`, `RST_STREAM` and `REFUSED_STREAM`; idling; and a server that speaks
//! only HTTP/1.1.
#![allow(clippy::unwrap_used)]

mod support;

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use h2::Reason;
use support::h2server::{Answer, Asked, H2Server};
use support::{
    Call, Event, Gate, Identity, Proxy, ProxyOptions, QUIET, Server, WAIT, echo_paths, fetch, get,
    identity, read_together, resolving, start,
};
use verve_net::{NetConfig, NetService, Route};

const NAME: &str = "h2.test";
const PUSHED: usize = 512 * 1024;
const CHUNK: usize = 64 * 1024;

/// A service that trusts `identity` and finds `h2.test` on the loopback address.
fn config(identity: &Identity) -> NetConfig {
    NetConfig {
        resolve: Some(resolving(&[NAME])),
        extra_roots: vec![identity.certificate.clone()],
        ..NetConfig::default()
    }
}

/// A service that waits as long as a test may for a pool's first connection.
fn patient(identity: &Identity) -> NetConfig {
    NetConfig {
        session_wait: Duration::from_secs(60),
        ..config(identity)
    }
}

/// Waits until `count()` reaches `expected`, for as long as a test waits for an event.
fn until(count: impl Fn() -> usize, expected: usize) -> usize {
    let deadline = std::time::Instant::now() + WAIT;
    while count() < expected && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    count()
}

fn url(port: u16, path: &str) -> String {
    format!("https://{NAME}:{port}{path}")
}

/// Answers each request with its path, after `delay`.
fn echo(delay: Duration) -> impl Fn(&Asked) -> Answer + Send + Sync + 'static {
    move |asked| Answer::ok(asked.path.clone()).after(delay)
}

/// Sends `paths` at once and reads their answers' texts.
fn all_at_once(service: &NetService, port: u16, paths: &[String]) -> Vec<String> {
    let calls = paths
        .iter()
        .map(|path| start(service, get(&url(port, path))))
        .collect();
    read_together(service, calls)
        .into_iter()
        .map(|response| response.unwrap().text())
        .collect()
}

fn paths(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("/{n}")).collect()
}

fn cold_style_batch(max_streams: Option<u32>) -> (usize, Vec<String>) {
    use verve_net::RequestClass::{Asset, Stylesheet};

    let identity = identity(NAME);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let server = H2Server::start(&identity, max_streams, move |asked| {
        assert_eq!(asked.header("priority"), None);
        observed
            .lock()
            .unwrap()
            .push((asked.stream, asked.path.clone()));
        Answer::ok(asked.path.clone()).after(Duration::from_millis(150))
    });
    let proxy = Proxy::start(ProxyOptions {
        authorization: None,
        stall: Some(1),
    });
    let service = NetService::new(patient(&identity)).unwrap();
    let launch = |path, class| {
        let mut req = get(&url(server.port, path));
        req.route = Route::Proxy {
            host: "127.0.0.1".to_owned(),
            port: proxy.port(),
            authorization: None,
        };
        support::start_with_class(&service, req, class)
    };
    // 特意让资源先排队，并使用与类型无关的路径名。
    let first = launch("/asset.css", Asset);
    proxy.stalled.recv_timeout(WAIT).unwrap();
    let cancelled = launch("/cancelled", Stylesheet);
    let calls = vec![
        first,
        launch("/one", Stylesheet),
        launch("/two", Asset),
        launch("/three", Stylesheet),
    ];
    service.cancel(cancelled.id);
    assert!(calls[0].is_quiet());
    proxy.gate.open();
    let replies = read_together(&service, calls);
    assert!(replies.iter().all(Result::is_ok));
    assert_eq!(server.accepted(), 1);
    let mut streams = seen.lock().unwrap();
    streams.sort_unstable();
    assert_eq!(streams.len(), 4);
    let paths = streams.drain(..).map(|(_, path)| path).collect();
    (server.peak(), paths)
}

#[test]
fn a_cold_session_opens_style_streams_first_and_releases_assets_before_answers() {
    let (peak, paths) = cold_style_batch(None);
    assert!(peak > 2);
    assert!(
        paths[..2]
            .iter()
            .all(|p| matches!(p.as_str(), "/one" | "/three"))
    );
    assert!(
        paths[2..]
            .iter()
            .all(|p| matches!(p.as_str(), "/asset.css" | "/two"))
    );
}

#[test]
fn a_cold_drop_retries_by_stream_order_even_if_the_asset_got_the_first_lease() {
    use verve_net::RequestClass::{Asset, Stylesheet};

    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, |asked| {
        if asked.connection == 0 {
            if asked.stream == 1 {
                assert_eq!(asked.path, "/style");
                return Answer::ok("").drop_connection();
            }
            return Answer::ok("unexpected").after(Duration::from_secs(1));
        }
        Answer::ok(asked.path.clone())
    });
    let proxy = Proxy::start(ProxyOptions {
        authorization: None,
        stall: Some(1),
    });
    let service = NetService::new(patient(&identity)).unwrap();
    let launch = |path, class| {
        let mut req = get(&url(server.port, path));
        req.route = Route::Proxy {
            host: "127.0.0.1".to_owned(),
            port: proxy.port(),
            authorization: None,
        };
        support::start_with_class(&service, req, class)
    };
    let asset = launch("/asset", Asset);
    proxy.stalled.recv_timeout(WAIT).unwrap();
    let style = launch("/style", Stylesheet);
    assert!(asset.is_quiet());
    proxy.gate.open();
    // 首流断开应直接报错，后续流可在新连接上重试一次。
    let mut replies = read_together(&service, vec![asset, style]).into_iter();
    assert_eq!(replies.next().unwrap().unwrap().text(), "/asset");
    assert!(replies.next().unwrap().is_err());
    assert_eq!(server.accepted(), 2);
}

#[test]
fn a_cold_style_batch_finishes_on_a_single_stream_session() {
    let (peak, mut paths) = cold_style_batch(Some(1));
    assert_eq!(peak, 1);
    // 对端的初始 SETTINGS 到达之前提交的流可能被拒绝后重试，只约束首个流。
    assert!(matches!(paths[0].as_str(), "/one" | "/three"));
    paths.sort_unstable();
    assert_eq!(paths, ["/asset.css", "/one", "/three", "/two"]);
}

#[test]
fn requests_at_once_share_one_connection_each_on_a_stream_of_its_own() {
    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, echo(Duration::from_millis(50)));
    let service = NetService::new(config(&identity)).unwrap();
    assert_eq!(
        fetch(&service, get(&url(server.port, "/first")))
            .unwrap()
            .text(),
        "/first"
    );
    assert_eq!(all_at_once(&service, server.port, &paths(10)), paths(10));
    assert_eq!(server.accepted(), 1);
    assert!(server.peak() > 1, "the streams were open together");
}

#[test]
fn requests_made_before_the_first_connection_is_up_all_go_on_the_session_it_becomes() {
    let identity = identity(NAME);
    let carried = Arc::new(Mutex::new(HashSet::new()));
    let seen = Arc::clone(&carried);
    let server = H2Server::start(&identity, None, move |asked| {
        seen.lock().unwrap().insert(asked.connection);
        Answer::ok(asked.path.clone())
    });
    let service = NetService::new(config(&identity)).unwrap();
    assert_eq!(all_at_once(&service, server.port, &paths(8)), paths(8));
    assert_eq!(
        carried.lock().unwrap().len(),
        1,
        "one connection carried them"
    );
}

#[test]
fn an_origin_that_spoke_http2_before_is_given_one_connection_at_a_time() {
    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, |asked| {
        let answer = Answer::ok(asked.path.clone()).after(Duration::from_millis(20));
        if asked.path == "/first" {
            answer.going_away()
        } else {
            answer
        }
    });
    let service = NetService::new(patient(&identity)).unwrap();
    assert_eq!(
        fetch(&service, get(&url(server.port, "/first")))
            .unwrap()
            .text(),
        "/first"
    );
    // The server closes the first connection once it has answered.
    thread::sleep(QUIET);
    assert_eq!(all_at_once(&service, server.port, &paths(8)), paths(8));
    assert_eq!(server.accepted(), 2);
}

#[test]
fn a_request_the_server_did_not_take_before_its_goaway_goes_again_on_a_new_connection() {
    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, |asked| {
        let answer = Answer::ok(format!("{} on {}", asked.path, asked.connection));
        if asked.path == "/first" {
            answer.going_away()
        } else {
            answer
        }
    });
    let service = NetService::new(config(&identity)).unwrap();
    assert_eq!(
        fetch(&service, get(&url(server.port, "/first")))
            .unwrap()
            .text(),
        "/first on 0"
    );
    // `GOAWAY` came before the answer: the session takes no new stream.
    assert_eq!(
        fetch(&service, get(&url(server.port, "/second")))
            .unwrap()
            .text(),
        "/second on 1"
    );
    assert_eq!(server.accepted(), 2);
}

#[test]
fn a_reset_stream_fails_its_own_request_and_no_other() {
    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, |asked| {
        let delay = Duration::from_millis(50);
        if asked.path == "/bad" {
            Answer::reset(Reason::INTERNAL_ERROR).after(delay)
        } else {
            Answer::ok(asked.path.clone()).after(delay)
        }
    });
    let service = NetService::new(config(&identity)).unwrap();
    fetch(&service, get(&url(server.port, "/first"))).unwrap();
    let calls = vec![
        start(&service, get(&url(server.port, "/bad"))),
        start(&service, get(&url(server.port, "/good"))),
    ];
    let mut answers = read_together(&service, calls).into_iter();
    let bad = answers.next().unwrap().unwrap_err();
    assert_eq!(
        (bad.code.as_str(), bad.message.as_str()),
        (
            "ERR_HTTP2_STREAM_ERROR",
            "Stream closed with error code NGHTTP2_INTERNAL_ERROR"
        )
    );
    assert_eq!(answers.next().unwrap().unwrap().text(), "/good");
    assert_eq!(
        fetch(&service, get(&url(server.port, "/after")))
            .unwrap()
            .text(),
        "/after"
    );
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_refused_stream_is_sent_once_more() {
    let identity = identity(NAME);
    let tries = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&tries);
    let server = H2Server::start(&identity, None, move |asked| {
        if asked.path == "/refused" && counted.fetch_add(1, Ordering::SeqCst) == 0 {
            Answer::reset(Reason::REFUSED_STREAM)
        } else {
            Answer::ok("taken")
        }
    });
    let service = NetService::new(config(&identity)).unwrap();
    assert_eq!(
        fetch(&service, get(&url(server.port, "/refused")))
            .unwrap()
            .text(),
        "taken"
    );
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    assert_eq!(server.accepted(), 1);
}

#[test]
fn streams_past_the_servers_limit_wait_for_one_to_end() {
    let identity = identity(NAME);
    let server = H2Server::start(&identity, Some(2), echo(Duration::from_millis(100)));
    let service = NetService::new(config(&identity)).unwrap();
    fetch(&service, get(&url(server.port, "/first"))).unwrap();
    assert_eq!(all_at_once(&service, server.port, &paths(6)), paths(6));
    assert_eq!(server.peak(), 2);
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_body_nobody_reads_is_held_to_its_window_and_the_session_serves_the_others() {
    const BIG: usize = 10 * 1024 * 1024;
    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, |asked| {
        if asked.path == "/big" {
            Answer::ok(vec![7; BIG])
        } else {
            Answer::ok(asked.path.clone())
        }
    });
    let service = NetService::new(config(&identity)).unwrap();
    let big = start(&service, get(&url(server.port, "/big")));
    assert!(matches!(big.next(), Event::Head { status: 200, .. }));
    let mut length = 0;
    while length < PUSHED {
        let Event::Chunk(bytes) = big.next() else {
            panic!("the first 512 KB come unasked");
        };
        assert!(bytes.len() <= CHUNK);
        length += bytes.len();
    }
    assert!(big.is_quiet(), "no more comes unasked");
    // The server may send what the reader was given, what the service reads ahead, and a
    // stream's window: no more.
    let sent = server.sent();
    assert!(
        sent < length + PUSHED + 6 * 1024 * 1024 + CHUNK,
        "the server sent {sent} bytes"
    );
    assert_eq!(
        fetch(&service, get(&url(server.port, "/small")))
            .unwrap()
            .text(),
        "/small"
    );
    loop {
        service.pull(big.id);
        match big.next() {
            Event::Chunk(bytes) => length += bytes.len(),
            Event::End => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(length, BIG);
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_cancelled_request_resets_its_stream_and_leaves_the_connection_to_the_others() {
    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, |asked| {
        if asked.path == "/big" {
            Answer::ok(vec![7; 4 * 1024 * 1024])
        } else {
            Answer::ok(asked.path.clone())
        }
    });
    let service = NetService::new(config(&identity)).unwrap();
    let big = start(&service, get(&url(server.port, "/big")));
    assert!(matches!(big.next(), Event::Head { status: 200, .. }));
    service.cancel(big.id);
    assert!(big.is_dropped());
    assert_eq!(
        fetch(&service, get(&url(server.port, "/next")))
            .unwrap()
            .text(),
        "/next"
    );
    assert_eq!(server.accepted(), 1);
}

#[test]
fn the_head_goes_out_lower_cased_with_its_authority_and_without_connection_headers() {
    let identity = identity(NAME);
    let asked = Arc::new(Mutex::new(None));
    let kept = Arc::clone(&asked);
    let server = H2Server::start(&identity, None, move |request| {
        let length = request.body.len();
        *kept.lock().unwrap() = Some((
            request.method.clone(),
            request.authority.clone(),
            request.path.clone(),
            request.headers.clone(),
        ));
        Answer::ok(format!("{length} bytes"))
            .header("x-answer", "yes")
            .header("set-cookie", "a=1")
            .header("set-cookie", "b=2")
    });
    let service = NetService::new(config(&identity)).unwrap();
    let mut request = get(&url(server.port, "/submit?x=1#fragment"));
    request.method = "POST".to_owned();
    request.headers = vec![
        ("X-First".to_owned(), "1".to_owned()),
        ("Connection".to_owned(), "keep-alive".to_owned()),
        ("Accept".to_owned(), "*/*".to_owned()),
    ];
    // Past the 64 KB a stream may send before the server's window grows.
    request.body = Some(vec![1; 200_000]);
    let response = fetch(&service, request).unwrap();
    assert_eq!(
        (response.status, response.reason.as_str(), response.text()),
        (200, "", "200000 bytes".to_owned())
    );
    assert_eq!(response.header("x-answer"), Some("yes"));
    let cookies: Vec<_> = response
        .headers
        .iter()
        .filter(|(name, _)| name == "set-cookie")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(cookies, ["a=1", "b=2"]);
    let (method, authority, path, headers) = asked.lock().unwrap().take().unwrap();
    assert_eq!(
        (method.as_str(), authority, path.as_str()),
        ("POST", format!("{NAME}:{}", server.port), "/submit?x=1")
    );
    let names: Vec<_> = headers.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["x-first", "accept", "content-length"]);
}

#[test]
fn a_session_left_idle_is_closed_and_the_next_request_opens_another() {
    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, echo(Duration::ZERO));
    let service = NetService::new(NetConfig {
        idle_used: Duration::from_millis(100),
        ..config(&identity)
    })
    .unwrap();
    fetch(&service, get(&url(server.port, "/one"))).unwrap();
    fetch(&service, get(&url(server.port, "/two"))).unwrap();
    assert_eq!(server.accepted(), 1);
    thread::sleep(QUIET);
    fetch(&service, get(&url(server.port, "/three"))).unwrap();
    assert_eq!(server.accepted(), 2);
}

#[test]
fn an_origin_known_to_speak_only_http1_opens_a_connection_for_each_request_at_once() {
    let identity = identity(NAME);
    let gate = Gate::closed();
    let held = Arc::clone(&gate);
    // The server chooses nothing in ALPN: the connections speak HTTP/1.1. Those after the first
    // wait at the gate.
    let server = Server::tls(&identity, move |index, stream| {
        if index > 0 {
            held.wait();
        }
        echo_paths(stream);
    });
    let service = NetService::new(patient(&identity)).unwrap();
    assert_eq!(
        fetch(&service, get(&url(server.port, "/first")))
            .unwrap()
            .text(),
        "/first"
    );
    let calls: Vec<_> = paths(4)
        .iter()
        .map(|path| start(&service, get(&url(server.port, path))))
        .collect();
    // The idle connection takes one; the others open theirs without waiting for one another.
    assert_eq!(until(|| server.accepted(), 4), 4);
    gate.open();
    let texts: Vec<_> = read_together(&service, calls)
        .into_iter()
        .map(|response| response.unwrap().text())
        .collect();
    assert_eq!(texts, paths(4));
}

fn through_proxy(service: &NetService, proxy: &Proxy, port: u16, paths: &[String]) -> Vec<Call> {
    let route = Route::Proxy {
        host: "127.0.0.1".to_owned(),
        port: proxy.port(),
        authorization: None,
    };
    let first = get(&url(port, "/"));
    service.preconnect(&first.url, route.clone(), first.credentials);
    paths
        .iter()
        .map(|path| {
            let mut request = get(&url(port, path));
            request.route = route.clone();
            start(service, request)
        })
        .collect()
}

#[test]
fn a_spare_tunnel_serves_the_queue_while_the_first_connect_is_stalled() {
    let identity = identity(NAME);
    let carried = Arc::new(Mutex::new(HashSet::new()));
    let seen = Arc::clone(&carried);
    let server = H2Server::start(&identity, None, move |asked| {
        seen.lock().unwrap().insert(asked.connection);
        Answer::ok(asked.path.clone())
    });
    let proxy = Proxy::start(ProxyOptions {
        authorization: None,
        stall: Some(1),
    });
    let service = NetService::new(NetConfig {
        session_wait: Duration::from_millis(100),
        ..config(&identity)
    })
    .unwrap();
    let calls = through_proxy(&service, &proxy, server.port, &paths(8));
    proxy.stalled.recv_timeout(WAIT).unwrap();
    let texts: Vec<_> = read_together(&service, calls)
        .into_iter()
        .map(|response| response.unwrap().text())
        .collect();
    assert_eq!(texts, paths(8));
    assert_eq!(carried.lock().unwrap().len(), 1, "one session carried them");
    let connects = proxy
        .heads()
        .iter()
        .filter(|head| head.starts_with("CONNECT "))
        .count();
    assert!(connects >= 2, "{connects} tunnels were asked for");
}

#[test]
fn a_third_tunnel_serves_the_queue_after_cancellation_with_two_stalled_connects() {
    let identity = identity(NAME);
    let server = H2Server::start(&identity, None, echo(Duration::ZERO));
    let proxy = Proxy::with_stalls(None, |n| n <= 2);
    let service = NetService::new(NetConfig {
        max_per_pool: 3,
        session_wait: Duration::from_millis(100),
        ..config(&identity)
    })
    .unwrap();
    // 起初只有两个请求，收到两个 CONNECT 后必定尚未启动第三条隧道。
    let mut requested = paths(8);
    let mut calls = through_proxy(&service, &proxy, server.port, &requested[..2]);
    for _ in 0..2 {
        proxy.stalled.recv_timeout(WAIT).unwrap();
    }
    let cancelled = calls.pop().unwrap();
    service.cancel(cancelled.id);
    assert!(cancelled.is_dropped());
    assert_eq!(proxy.heads().len(), 2);

    // 保持前两条挂起。取消等待者不能释放正在建连的槽位，余下请求共用第三条。
    calls.extend(through_proxy(
        &service,
        &proxy,
        server.port,
        &requested[2..],
    ));
    let texts: Vec<_> = read_together(&service, calls)
        .into_iter()
        .map(|response| response.unwrap().text())
        .collect();
    requested.remove(1);
    assert_eq!(texts, requested);
    assert_eq!(proxy.heads().len(), 3);
    assert_eq!(server.accepted(), 1);
}

#[test]
fn slow_proxy_tls_opens_one_spare_then_http1_releases_the_queue() {
    let identity = identity(NAME);
    let handshake = Gate::closed();
    let respond = Gate::closed();
    let tls_gate = Arc::clone(&handshake);
    let response_gate = Arc::clone(&respond);
    let server = Server::tls(&identity, move |_, stream| {
        // CONNECT 已经返回，等测试放行才协商 TLS。首批请求暂不应答，防止连接被复用。
        tls_gate.wait();
        if let Some(request) = support::read_request(stream) {
            response_gate.wait();
            let _ = support::ok(stream, request.path());
        }
    });
    let proxy = Proxy::start(ProxyOptions {
        authorization: None,
        stall: None,
    });
    let service = NetService::new(NetConfig {
        session_wait: QUIET * 4,
        ..config(&identity)
    })
    .unwrap();
    let calls = through_proxy(&service, &proxy, server.port, &paths(6));
    let _ = until(|| server.accepted(), 2);
    // 留出同时发起的 CONNECT 到达本地代理的时间，仍在下一轮放行之前。
    thread::sleep(QUIET);
    let probing = proxy.heads().len();
    handshake.open();
    let parallel = until(|| server.accepted(), 6);
    respond.open();
    assert_eq!(probing, 2);
    assert_eq!(parallel, 6);
    let texts: Vec<_> = read_together(&service, calls)
        .into_iter()
        .map(|response| response.unwrap().text())
        .collect();
    assert_eq!(texts, paths(6));
}

#[test]
fn large_headers_spanning_continuation_frames_round_trip_cleanly() {
    // Default HTTP/2 MAX_FRAME_SIZE is 16 KB, so ~36 KB of distinct header values forces both
    // client request headers and server response headers across CONTINUATION frames.
    let identity = identity(NAME);
    let make_value = |prefix: &str, idx: usize| -> String {
        let mut val = format!("{prefix}-{idx:04}-");
        while val.len() < 1500 {
            val.push_str(&format!(
                "{:08x}",
                (idx as u32).wrapping_mul(2_654_435_761) ^ val.len() as u32
            ));
        }
        val
    };
    let req_headers: Vec<(String, String)> = (0..24)
        .map(|i| (format!("x-req-{i:02}"), make_value("req", i)))
        .collect();
    let resp_headers: Vec<(String, String)> = (0..24)
        .map(|i| (format!("x-resp-{i:02}"), make_value("resp", i)))
        .collect();

    let expected_req = req_headers.clone();
    let sent_resp = resp_headers.clone();
    let server = H2Server::start(&identity, None, move |asked| {
        if asked.path == "/huge-resp" {
            let mut answer = Answer::ok("ok");
            for (k, v) in &sent_resp {
                answer = answer.header(k, v);
            }
            for (k, expected) in &expected_req {
                assert_eq!(asked.header(k), Some(expected.as_str()));
            }
            return answer;
        }
        Answer::ok("small")
    });

    let service = NetService::new(config(&identity)).unwrap();
    let mut req = get(&url(server.port, "/huge-resp"));
    req.headers = req_headers;
    let resp = fetch(&service, req).unwrap();
    assert_eq!((resp.status, resp.text()), (200, "ok".to_owned()));
    for (k, expected) in &resp_headers {
        assert_eq!(resp.header(k), Some(expected.as_str()));
    }
    // Subsequent normal request reuses the same HTTP/2 session cleanly.
    assert_eq!(
        fetch(&service, get(&url(server.port, "/after")))
            .unwrap()
            .text(),
        "small"
    );
    assert_eq!(server.accepted(), 1);
}

#[test]
fn abrupt_connection_drop_retries_reused_session_and_recovers_on_new_connection() {
    let identity = identity(NAME);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&attempts);
    let server = H2Server::start(&identity, None, move |asked| {
        if asked.path == "/warm" {
            return Answer::ok(format!("warm on {}", asked.connection));
        }
        if asked.path == "/drop-once" && counted.fetch_add(1, Ordering::SeqCst) == 0 {
            // Drop the TCP/TLS connection abruptly without GOAWAY on the reused session.
            return Answer::ok("").drop_connection();
        }
        Answer::ok(format!("{} on {}", asked.path, asked.connection))
    });

    let service = NetService::new(config(&identity)).unwrap();
    // Establish and reuse connection 0.
    assert_eq!(
        fetch(&service, get(&url(server.port, "/warm")))
            .unwrap()
            .text(),
        "warm on 0"
    );
    // Connection 0 drops mid-request without GOAWAY: because the session was previously used,
    // the client retries transparently on a newly opened connection 1.
    assert_eq!(
        fetch(&service, get(&url(server.port, "/drop-once")))
            .unwrap()
            .text(),
        "/drop-once on 1"
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(server.accepted(), 2);

    // Also verify recovery when a fresh (unused) connection drops before responding:
    // the failing request reports an error cleanly, and the next request opens a new session.
    let drop_first = H2Server::start(&identity, None, |asked| {
        if asked.connection == 0 {
            Answer::ok("").drop_connection()
        } else {
            Answer::ok(format!("recovered on {}", asked.connection))
        }
    });
    let service2 = NetService::new(config(&identity)).unwrap();
    let err = fetch(&service2, get(&url(drop_first.port, "/fail"))).unwrap_err();
    assert!(
        !err.code.is_empty(),
        "abrupt drop must surface a failure code"
    );
    assert_eq!(
        fetch(&service2, get(&url(drop_first.port, "/ok")))
            .unwrap()
            .text(),
        "recovered on 1"
    );
    assert_eq!(drop_first.accepted(), 2);
}
