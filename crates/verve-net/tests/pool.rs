//! Which requests share connections, how many connections a pool opens, and when an idle one is
//! closed.
#![allow(clippy::unwrap_used)]

mod support;

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use support::{
    Gate, QUIET, Server, WAIT, echo_paths, fetch, get, ok, read_request, read_together, start,
};
use verve_net::{NetConfig, NetService};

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
