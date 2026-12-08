//! A body's first 512 KB flow to its reader unasked and the rest a chunk for each pull, more is
//! read ahead so that a body nobody reads yet holds no connection, and a request nobody wants any
//! more stops.
#![allow(clippy::unwrap_used)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use support::{Event, Gate, QUIET, Server, WAIT, fetch, get, ok, read_all, read_request, start};
use verve_net::{NetConfig, NetService, Sink};

/// The most a chunk holds.
const CHUNK: usize = 64 * 1024;

/// The most of a body that comes before its reader asks.
const PUSHED: usize = 512 * 1024;

/// A server that answers `/big` with `size` bytes and any other path with the path.
fn serving_big(size: usize) -> Server {
    Server::plain(move |_, stream| {
        while let Some(received) = read_request(stream) {
            let body = if received.path() == "/big" {
                vec![b'x'; size]
            } else {
                received.path().as_bytes().to_vec()
            };
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&body).is_err() {
                return;
            }
        }
    })
}

#[test]
fn the_first_512_kb_come_unasked_and_the_rest_one_chunk_for_each_pull() {
    let server = serving_big(1_000_000);
    let service = NetService::new(NetConfig::default()).unwrap();
    let call = start(&service, get(&server.url("/big")));
    assert!(matches!(call.next(), Event::Head { status: 200, .. }));
    let pushed = call.unasked();
    let mut length: usize = pushed.iter().map(Vec::len).sum();
    assert!(pushed.iter().all(|chunk| chunk.len() <= CHUNK));
    assert!(
        (PUSHED..PUSHED + CHUNK).contains(&length),
        "{length} bytes came unasked"
    );
    service.pull(call.id);
    let Event::Chunk(next) = call.next() else {
        panic!("a pull is answered with a chunk");
    };
    assert!(!next.is_empty() && next.len() <= CHUNK);
    assert!(
        call.is_quiet(),
        "no second chunk comes without a second pull"
    );
    length += next.len();
    loop {
        service.pull(call.id);
        match call.next() {
            Event::Chunk(bytes) => {
                assert!(bytes.len() <= CHUNK);
                length += bytes.len();
            }
            Event::End => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(length, 1_000_000);
}

#[test]
fn a_small_body_comes_whole_with_no_pull() {
    let server = serving_big(0);
    let service = NetService::new(NetConfig::default()).unwrap();
    let call = start(&service, get(&server.url("/small")));
    assert!(matches!(call.next(), Event::Head { status: 200, .. }));
    assert!(matches!(call.next(), Event::Chunk(bytes) if bytes == b"/small"));
    assert!(matches!(call.next(), Event::End));
}

#[test]
fn a_body_its_reader_has_not_asked_for_leaves_its_connection_to_the_next_request() {
    // Past what comes unasked, the rest of `/big` is read ahead while its reader does not pull.
    let server = serving_big(700_000);
    let config = NetConfig {
        max_per_pool: 1,
        ..NetConfig::default()
    };
    let service = NetService::new(config).unwrap();
    let unread = start(&service, get(&server.url("/big")));
    assert!(matches!(unread.next(), Event::Head { status: 200, .. }));
    let mut length: usize = unread.unasked().iter().map(Vec::len).sum();
    // The pool's one connection is free for `/next` all the same.
    assert_eq!(
        fetch(&service, get(&server.url("/next"))).unwrap().text(),
        "/next"
    );
    loop {
        service.pull(unread.id);
        match unread.next() {
            Event::Chunk(bytes) => length += bytes.len(),
            Event::End => break,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(length, 700_000);
    assert_eq!(server.accepted(), 1);
}

#[test]
fn cancelling_a_request_closes_the_connection_of_an_unfinished_body() {
    let (closed, hung_up) = mpsc::channel();
    let server = Server::plain(move |_, stream| {
        if read_request(stream).is_none() {
            return;
        }
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000000\r\n\r\n");
        let block = vec![b'x'; CHUNK];
        while stream.write_all(&block).is_ok() {}
        let _ = closed.send(());
    });
    let service = NetService::new(NetConfig::default()).unwrap();
    let call = start(&service, get(&server.url("/")));
    assert!(matches!(call.next(), Event::Head { .. }));
    service.pull(call.id);
    assert!(matches!(call.next(), Event::Chunk(_)));
    service.cancel(call.id);
    hung_up
        .recv_timeout(WAIT)
        .expect("the server saw the connection close");
    assert!(
        call.is_dropped(),
        "a cancelled request's sink is dropped, not told"
    );
}

#[test]
fn cancelling_a_waiting_request_leaves_the_connection_to_the_next() {
    let (arrived, requests) = mpsc::channel();
    let hold = Gate::closed();
    let held = Arc::clone(&hold);
    let server = Server::plain(move |_, stream| {
        while read_request(stream).is_some() {
            let _ = arrived.send(());
            held.wait();
            if ok(stream, "done").is_err() {
                return;
            }
        }
    });
    let config = NetConfig {
        max_per_pool: 1,
        ..NetConfig::default()
    };
    let service = NetService::new(config).unwrap();
    let first = start(&service, get(&server.url("/")));
    requests
        .recv_timeout(WAIT)
        .expect("the first request is on the pool's only connection");
    let second = start(&service, get(&server.url("/")));
    service.cancel(second.id);
    hold.open();
    assert_eq!(read_all(&service, &first).unwrap().text(), "done");
    assert!(second.is_dropped());
    assert_eq!(
        fetch(&service, get(&server.url("/"))).unwrap().text(),
        "done"
    );
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_cancelled_request_is_told_nothing_afterwards() {
    let server = Server::plain(|_, stream| {
        while read_request(stream).is_some() {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n");
            if stream.write_all(&vec![b'x'; 1_000_000]).is_err() {
                return;
            }
        }
    });
    let service = NetService::new(NetConfig::default()).unwrap();
    // The task waits for a pull when it is cancelled, and its pulls go with the cancel: it must
    // not tell the sink that they did, whichever thread it is running on.
    for _ in 0..100 {
        let call = start(&service, get(&server.url("/")));
        assert!(matches!(call.next(), Event::Head { .. }));
        service.cancel(call.id);
        assert!(call.is_dropped(), "a cancelled request is told nothing");
    }
}

/// A sink whose `head` waits for the test, and that counts the calls it gets.
struct Slow {
    entered: mpsc::Sender<()>,
    hold: Arc<Gate>,
    calls: Arc<AtomicUsize>,
    dropped: mpsc::Sender<()>,
}

impl Sink for Slow {
    fn head(&mut self, _: u16, _: String, _: Vec<(String, String)>) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _ = self.entered.send(());
        self.hold.wait();
    }

    fn chunk(&mut self, _: Vec<u8>) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }

    fn end(self: Box<Self>) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }

    fn fail(self: Box<Self>, _: &str, _: String) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for Slow {
    fn drop(&mut self) {
        let _ = self.dropped.send(());
    }
}

#[test]
fn cancelling_while_the_sink_is_in_a_call_does_not_wait_for_it_and_ends_the_calls() {
    let server = Server::plain(|_, stream| {
        if read_request(stream).is_some() {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        }
    });
    let (entered, in_head) = mpsc::channel();
    let (dropped, gone) = mpsc::channel();
    let hold = Gate::closed();
    let calls = Arc::new(AtomicUsize::new(0));
    let sink = Slow {
        entered,
        hold: Arc::clone(&hold),
        calls: Arc::clone(&calls),
        dropped,
    };
    let service = NetService::new(NetConfig::default()).unwrap();
    let request = get(&server.url("/"));
    let id = request.id;
    service.start(request, Box::new(sink));
    in_head
        .recv_timeout(WAIT)
        .expect("the head reached the sink");
    service.cancel(id);
    assert!(
        gone.recv_timeout(QUIET).is_err(),
        "the sink in its call is not dropped under it"
    );
    hold.open();
    gone.recv_timeout(WAIT)
        .expect("the sink is dropped when its call returns");
    service.pull(id);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "nothing followed the head");
}
