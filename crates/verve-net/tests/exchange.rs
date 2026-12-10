//! One request and its answer on a connection: how the request is written, how the response is
//! framed, when a connection is reused, and how a request fails.
#![allow(clippy::unwrap_used)]

mod support;

use std::net::TcpListener;
use std::sync::Mutex;
use std::sync::mpsc;

use support::{Event, Server, echo_paths, fetch, get, ok, read_request, start};
use verve_net::{NetConfig, NetService};

fn service() -> NetService {
    NetService::new(NetConfig::default()).unwrap()
}

/// Answers the first request of each connection with `bytes`, then closes the connection.
fn canned(bytes: &'static [u8]) -> Server {
    Server::plain(move |_, stream| {
        if read_request(stream).is_some() {
            let _ = stream.write_all(bytes);
        }
    })
}

#[test]
fn a_connection_carries_the_next_request() {
    let server = Server::plain(|_, stream| echo_paths(stream));
    let service = service();
    let first = fetch(&service, get(&server.url("/one"))).unwrap();
    let second = fetch(&service, get(&server.url("/two"))).unwrap();
    assert_eq!(
        (first.text().as_str(), second.text().as_str()),
        ("/one", "/two")
    );
    assert_eq!(server.accepted(), 1);
}

#[test]
fn the_request_goes_out_as_given_with_host_connection_and_length_added() {
    let (seen, received) = mpsc::channel();
    let seen = Mutex::new(seen);
    let server = Server::plain(move |_, stream| {
        if let Some(request) = read_request(stream) {
            seen.lock().unwrap().send(request).unwrap();
            let _ = ok(stream, "");
        }
    });
    let mut request = get(&server.url("/submit?x=1#fragment"));
    request.method = "POST".to_owned();
    request.headers = vec![
        ("X-First".to_owned(), "1".to_owned()),
        ("accept".to_owned(), "*/*".to_owned()),
    ];
    request.body = Some(b"abcd".to_vec());
    fetch(&service(), request).unwrap();
    let request = received.recv().unwrap();
    let lines: Vec<&str> = request.head.trim_end().split("\r\n").collect();
    assert_eq!(
        lines,
        [
            "POST /submit?x=1 HTTP/1.1".to_owned(),
            format!("Host: 127.0.0.1:{}", server.port),
            "Connection: keep-alive".to_owned(),
            "X-First: 1".to_owned(),
            "accept: */*".to_owned(),
            "Content-Length: 4".to_owned(),
        ]
    );
    assert_eq!(request.body, b"abcd");
}

#[test]
fn a_chunked_body_arrives_whole_and_its_trailers_are_not_part_of_it() {
    let server = canned(
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
          5\r\nhello\r\n6\r\n world\r\n0\r\nX-Trailer: 1\r\n\r\n",
    );
    let response = fetch(&service(), get(&server.url("/"))).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.text(), "hello world");
}

#[test]
fn a_body_that_ends_with_the_connection_ends_there() {
    let server = canned(b"HTTP/1.0 200 OK\r\nX-A: b\r\n\r\nuntil the end");
    let response = fetch(&service(), get(&server.url("/"))).unwrap();
    assert_eq!(response.text(), "until the end");
    assert_eq!(response.header("x-a"), Some("b"));
}

#[test]
fn a_head_response_has_no_body_whatever_its_length_says() {
    let server = canned(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n");
    let mut request = get(&server.url("/"));
    request.method = "HEAD".to_owned();
    let response = fetch(&service(), request).unwrap();
    assert_eq!(response.header("content-length"), Some("5"));
    assert!(response.body.is_empty());
}

#[test]
fn no_content_and_not_modified_end_at_their_head_and_keep_the_connection() {
    let server = Server::plain(|_, stream| {
        while let Some(received) = read_request(stream) {
            let head: &[u8] = match received.path() {
                "/204" => b"HTTP/1.1 204 No Content\r\n\r\n",
                "/304" => b"HTTP/1.1 304 Not Modified\r\nETag: \"x\"\r\n\r\n",
                path => {
                    let _ = ok(stream, path);
                    continue;
                }
            };
            if stream
                .write_all(head)
                .and_then(|()| stream.flush())
                .is_err()
            {
                return;
            }
        }
    });
    let service = service();
    let no_content = fetch(&service, get(&server.url("/204"))).unwrap();
    assert_eq!((no_content.status, no_content.body.len()), (204, 0));
    let not_modified = fetch(&service, get(&server.url("/304"))).unwrap();
    assert_eq!((not_modified.status, not_modified.body.len()), (304, 0));
    assert_eq!(not_modified.header("etag"), Some("\"x\""));
    assert_eq!(
        fetch(&service, get(&server.url("/after"))).unwrap().text(),
        "/after"
    );
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_body_written_late_after_a_304_does_not_spoil_the_next_response_on_the_connection() {
    // wptserve writes the body of a `304` anyway. It may come after the client has taken the
    // response as complete and sent its next request: it is then the front of the next answer,
    // which a page's parser passes over, as Chromium's does.
    let server = Server::plain(|_, stream| {
        let mut late: &[u8] = b"";
        while let Some(received) = read_request(stream) {
            let answer = match received.path() {
                "/304" => b"HTTP/1.1 304 Not Modified\r\nContent-Length: 4\r\n\r\n".to_vec(),
                path => {
                    let body = path.as_bytes();
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                    [late, head.as_bytes(), body].concat()
                }
            };
            late = if received.path() == "/304" {
                b"TEST"
            } else {
                b""
            };
            if stream
                .write_all(&answer)
                .and_then(|()| stream.flush())
                .is_err()
            {
                return;
            }
        }
    });
    let service = service();
    let page = |path: &str| {
        let mut request = get(&server.url(path));
        request.lenient = true;
        request
    };
    let not_modified = fetch(&service, page("/304")).unwrap();
    assert_eq!(not_modified.status, 304);
    let next = fetch(&service, page("/next")).unwrap();
    assert_eq!((next.status, next.text()), (200, "/next".to_owned()));
    assert_eq!(server.accepted(), 1);
}

#[test]
fn informational_heads_are_passed_over() {
    let server =
        canned(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    let service = service();
    let call = start(&service, get(&server.url("/")));
    assert!(matches!(call.next(), Event::Head { status: 200, .. }));
    service.pull(call.id);
    assert!(matches!(call.next(), Event::Chunk(bytes) if bytes == b"ok"));
    assert!(matches!(call.next(), Event::End));
}

#[test]
fn a_lenient_request_reads_a_head_as_a_browser_does_and_a_strict_one_does_not() {
    let server = canned(b"HTTP/1.1 200 YAY\nContent-Length: 2\n\nhi");
    let service = service();
    let mut page = get(&server.url("/"));
    page.lenient = true;
    let response = fetch(&service, page).unwrap();
    assert_eq!(
        (
            response.status,
            response.reason.as_str(),
            response.text().as_str()
        ),
        (200, "YAY", "hi")
    );
    let failed = fetch(&service, get(&server.url("/"))).unwrap_err();
    assert_eq!(failed.code, "ECONNRESET");
}

#[test]
fn a_reused_connection_the_server_dropped_is_tried_again_on_another() {
    let server = Server::plain(|index, stream| {
        if index == 0 {
            let _ = read_request(stream);
            let _ = ok(stream, "first");
            // The second request goes to this connection, and the server closes it unanswered.
            let _ = read_request(stream);
        } else {
            echo_paths(stream);
        }
    });
    let service = service();
    assert_eq!(
        fetch(&service, get(&server.url("/a"))).unwrap().text(),
        "first"
    );
    assert_eq!(
        fetch(&service, get(&server.url("/b"))).unwrap().text(),
        "/b"
    );
    assert_eq!(server.accepted(), 2);
}

#[test]
fn a_fresh_connection_that_closes_without_answering_fails_the_request() {
    let server = Server::plain(|_, stream| {
        let _ = read_request(stream);
    });
    let failed = fetch(&service(), get(&server.url("/"))).unwrap_err();
    assert_eq!(
        (failed.code.as_str(), failed.message.as_str()),
        ("ECONNRESET", "socket hang up")
    );
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_refused_connection_fails_with_econnrefused() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let failed = fetch(&service(), get(&format!("http://127.0.0.1:{port}/"))).unwrap_err();
    assert_eq!(failed.code, "ECONNREFUSED");
    assert_eq!(
        failed.message,
        format!("connect ECONNREFUSED 127.0.0.1:{port}")
    );
}

#[test]
fn a_url_that_is_not_http_fails_before_any_connection() {
    let failed = fetch(&service(), get("ftp://127.0.0.1/")).unwrap_err();
    assert_eq!(failed.code, "ERR_INVALID_PROTOCOL");
}

#[test]
fn a_retry_that_is_dropped_too_fails_the_request_with_the_hang_up() {
    let server = Server::plain(|index, stream| {
        if index == 0 {
            let _ = read_request(stream);
            let _ = ok(stream, "first");
        }
        // The second request on the first connection, and the first on every other, are closed
        // unanswered.
        let _ = read_request(stream);
    });
    let service = service();
    assert_eq!(
        fetch(&service, get(&server.url("/a"))).unwrap().text(),
        "first"
    );
    let failed = fetch(&service, get(&server.url("/b"))).unwrap_err();
    assert_eq!(
        (failed.code.as_str(), failed.message.as_str()),
        ("ECONNRESET", "socket hang up")
    );
    assert_eq!(server.accepted(), 2, "the request was tried once more");
}
