//! Which requests share connections, how many connections a pool opens, and when an idle one is
//! closed.
#![allow(clippy::unwrap_used)]

mod support;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use support::{
    Gate, QUIET, Server, WAIT, echo_paths, fetch, get, ok, read_all, read_request, read_together,
    start,
};
use verve_net::{NetConfig, NetService, Resolve};

#[test]
fn a_pool_opens_six_connections_and_the_rest_wait_for_them() {
    let (arrived, requests) = mpsc::channel();
    let gate = Gate::closed();
    let held = Arc::clone(&gate);
    let server = Server::plain(move |_, stream| {
        while read_request(stream).is_some() {
            let _ = arrived.send(());
            held.wait();
            if ok(stream, "ok").is_err() {
                return;
            }
        }
    });
    let service = NetService::new(NetConfig::default()).unwrap();
    let calls: Vec<_> = (0..10)
        .map(|_| start(&service, get(&server.url("/"))))
        .collect();
    for _ in 0..6 {
        requests
            .recv_timeout(WAIT)
            .expect("six requests reach the server");
    }
    assert!(
        requests.recv_timeout(QUIET).is_err(),
        "a seventh request would need a seventh connection"
    );
    assert_eq!(server.accepted(), 6);
    gate.open();
    for answer in read_together(&service, calls) {
        assert_eq!(answer.unwrap().text(), "ok");
    }
    assert_eq!(
        server.accepted(),
        6,
        "the four that waited took released connections"
    );
}

#[test]
fn requests_with_and_without_credentials_keep_to_pools_of_their_own() {
    let server = Server::plain(|_, stream| echo_paths(stream));
    let service = NetService::new(NetConfig::default()).unwrap();
    for credentials in [false, true, false, true] {
        let mut request = get(&server.url("/"));
        request.credentials = credentials;
        fetch(&service, request).unwrap();
    }
    assert_eq!(server.accepted(), 2);
}

#[test]
fn an_idle_connection_is_closed_when_its_time_is_up() {
    let (closed, hung_up) = mpsc::channel();
    let server = Server::plain(move |_, stream| {
        echo_paths(stream);
        let _ = closed.send(());
    });
    let config = NetConfig {
        idle_used: Duration::from_millis(50),
        ..NetConfig::default()
    };
    let service = NetService::new(config).unwrap();
    fetch(&service, get(&server.url("/"))).unwrap();
    hung_up
        .recv_timeout(WAIT)
        .expect("the idle connection was closed");
    fetch(&service, get(&server.url("/"))).unwrap();
    assert_eq!(server.accepted(), 2);
}

#[test]
fn the_oldest_idle_connection_makes_room_when_the_process_is_at_its_limit() {
    let (closed, hung_up) = mpsc::channel();
    let first = Server::plain(move |_, stream| {
        echo_paths(stream);
        let _ = closed.send(());
    });
    let second = Server::plain(|_, stream| echo_paths(stream));
    let third = Server::plain(|_, stream| echo_paths(stream));
    let config = NetConfig {
        max_total: 2,
        ..NetConfig::default()
    };
    let service = NetService::new(config).unwrap();
    for server in [&first, &second] {
        fetch(&service, get(&server.url("/"))).unwrap();
    }
    assert!(hung_up.recv_timeout(QUIET).is_err(), "two connections fit");
    fetch(&service, get(&third.url("/"))).unwrap();
    hung_up
        .recv_timeout(WAIT)
        .expect("the oldest idle connection was closed for the third");
}

#[test]
fn a_pool_that_waits_for_the_process_limit_gets_a_connection_another_pool_leaves_idle() {
    let (arrived, requests) = mpsc::channel();
    let gate = Gate::closed();
    let held = Arc::clone(&gate);
    let busy = Server::plain(move |_, stream| {
        while read_request(stream).is_some() {
            let _ = arrived.send(());
            held.wait();
            if ok(stream, "busy").is_err() {
                return;
            }
        }
    });
    let waiting = Server::plain(|_, stream| echo_paths(stream));
    let config = NetConfig {
        max_total: 2,
        ..NetConfig::default()
    };
    let service = NetService::new(config).unwrap();
    // Two requests hold both of the process's connections; the third waits in a pool of its own.
    let busy_calls: Vec<_> = (0..2)
        .map(|_| start(&service, get(&busy.url("/"))))
        .collect();
    for _ in 0..2 {
        requests
            .recv_timeout(WAIT)
            .expect("both requests reach the server");
    }
    let waiter = start(&service, get(&waiting.url("/waiting")));
    assert!(waiter.is_quiet(), "no connection is free for it");
    assert_eq!(waiting.accepted(), 0);

    // The first pool lets go: its idle connections stay for 300 s, and the waiting pool has to
    // be given the room they take, not wait for them to expire.
    gate.open();
    for answer in read_together(&service, busy_calls) {
        assert_eq!(answer.unwrap().text(), "busy");
    }
    assert_eq!(read_all(&service, &waiter).unwrap().text(), "/waiting");
}

#[test]
fn an_idle_connection_that_never_carried_a_request_is_retried_like_any_other() {
    let (accepted, connections) = mpsc::channel();
    let server = Server::plain(move |index, stream| {
        let _ = accepted.send(index);
        if index == 0 {
            // The server closes this connection when it gets its first request, unanswered.
            let _ = read_request(stream);
        } else {
            echo_paths(stream);
        }
    });
    // The first name lookup waits for the test: the request that wanted its connection is
    // cancelled by then, and the connection comes up for no one.
    let (entered, in_lookup) = mpsc::channel();
    let gate = Gate::closed();
    let held = Arc::clone(&gate);
    let lookups = AtomicUsize::new(0);
    let resolve: Resolve = Arc::new(move |_| {
        if lookups.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = entered.send(());
            held.wait();
        }
        Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
    });
    let config = NetConfig {
        resolve: Some(resolve),
        ..NetConfig::default()
    };
    let service = NetService::new(config).unwrap();
    let url = server.url("/").replace("127.0.0.1", "slow.test");
    let abandoned = start(&service, get(&url));
    in_lookup
        .recv_timeout(WAIT)
        .expect("the connect job is looking the host up");
    service.cancel(abandoned.id);
    gate.open();
    assert_eq!(
        connections
            .recv_timeout(WAIT)
            .expect("the connection comes up"),
        0
    );
    // Long enough for the connection to reach the idle list.
    thread::sleep(QUIET);

    // The request takes the idle connection, which the server closes; it goes to a connection
    // that has just come up.
    assert_eq!(fetch(&service, get(&url)).unwrap().text(), "/");
    assert_eq!(server.accepted(), 2);
}

#[test]
fn a_retry_waits_its_turn_and_is_not_passed_by_the_requests_that_come_after_it() {
    let (read_a, stale_read) = mpsc::channel();
    let (arrived, order) = mpsc::channel();
    let close_stale = Gate::closed();
    let finish_w = Gate::closed();
    let (closing, finishing) = (Arc::clone(&close_stale), Arc::clone(&finish_w));
    let server = Server::plain(move |index, stream| {
        if index == 0 {
            // The first connection serves one request and then closes the next, unanswered,
            // when the test says so.
            let _ = read_request(stream);
            let _ = ok(stream, "zero");
            if read_request(stream).is_some() {
                let _ = read_a.send(());
                closing.wait();
            }
            return;
        }
        while let Some(received) = read_request(stream) {
            let _ = arrived.send(received.path().to_owned());
            if received.path() == "/w" {
                finishing.wait();
            }
            if ok(stream, received.path()).is_err() {
                return;
            }
        }
    });
    let config = NetConfig {
        max_per_pool: 1,
        ..NetConfig::default()
    };
    let service = NetService::new(config).unwrap();
    assert_eq!(
        fetch(&service, get(&server.url("/r0"))).unwrap().text(),
        "zero"
    );

    // `/a` takes the idle connection, which the server will close on it.
    let a = start(&service, get(&server.url("/a")));
    stale_read
        .recv_timeout(WAIT)
        .expect("the server has the request on the old connection");
    // `/w` waits for the pool's only connection, and gets the one the pool opens when `/a`
    // lets go of the old one; `/a` goes after it, as a retry that needs a connection of its
    // own.
    let w = start(&service, get(&server.url("/w")));
    assert!(w.is_quiet());
    close_stale.open();
    assert_eq!(order.recv_timeout(WAIT).unwrap(), "/w");
    // `/w2` comes after the retry, and must not take the connection `/w` gives back.
    let w2 = start(&service, get(&server.url("/w2")));
    assert!(w2.is_quiet());
    finish_w.open();
    assert_eq!(read_all(&service, &w).unwrap().text(), "/w");
    for answer in read_together(&service, vec![a, w2]) {
        answer.unwrap();
    }
    assert_eq!(
        order.try_iter().collect::<Vec<_>>(),
        ["/a", "/w2"],
        "a request that came after the retry was served before it"
    );
}
