//! The HTTP cache: what it stores, when it answers from what it stored, how it validates, and
//! how a request's cache mode changes that.
#![allow(clippy::unwrap_used)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::h2server::{Answer, H2Server};
use support::{Received, Server, fetch, get, identity, read_request, reply, resolving};
use verve_net::{CacheConfig, CacheMode, NetConfig, NetService, Request};

/// What a server answers a request with: its status, its headers and its body.
type Answering = dyn Fn(&Received, usize) -> (&'static str, Vec<String>, Vec<u8>) + Send + Sync;

/// A server that answers by `answer`, given each request and how many came before it, and keeps
/// the heads it was sent.
struct Origin {
    server: Server,
    heads: Arc<Mutex<Vec<String>>>,
}

impl Origin {
    fn start(
        answer: impl Fn(&Received, usize) -> (&'static str, Vec<String>, Vec<u8>)
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let heads = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        let answer: Arc<Answering> = Arc::new(answer);
        let server = Server::plain(move |_, stream| {
            while let Some(received) = read_request(stream) {
                let index = {
                    let mut heads = seen.lock().unwrap();
                    heads.push(received.head.clone());
                    heads.len() - 1
                };
                let (status, headers, body) = answer(&received, index);
                let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
                if reply(stream, status, &headers, &body).is_err() {
                    return;
                }
            }
        });
        Self { server, heads }
    }

    fn url(&self, path: &str) -> String {
        self.server.url(path)
    }

    /// How many requests it was sent.
    fn asked(&self) -> usize {
        self.heads.lock().unwrap().len()
    }

    /// The value of header `name` in the request numbered `index`.
    fn header(&self, index: usize, name: &str) -> Option<String> {
        let heads = self.heads.lock().unwrap();
        heads[index].lines().skip(1).find_map(|line| {
            let (spelled, value) = line.split_once(':')?;
            spelled
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    }
}

fn service() -> NetService {
    NetService::new(NetConfig::default()).unwrap()
}

fn lines(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|line| (*line).to_owned()).collect()
}

/// A `GET` with `mode`.
fn get_with(url: &str, mode: CacheMode) -> Request {
    Request {
        cache: mode,
        ..get(url)
    }
}

/// A server whose answers are fresh for a minute, each with its number.
fn fresh_origin() -> Origin {
    Origin::start(|_, index| {
        (
            "200 OK",
            lines(&["Cache-Control: max-age=60", "Set-Cookie: seen=1"]),
            format!("answer {index}").into_bytes(),
        )
    })
}

/// A server whose answers are stale at once and carry an `ETag`; a request that has it is answered
/// `304` with a minute's freshness.
fn validating_origin() -> Origin {
    Origin::start(|received, index| match received.header("if-none-match") {
        Some("\"v1\"") => (
            "304 Not Modified",
            lines(&[
                "Cache-Control: max-age=60",
                "X-Validated: yes",
                "Set-Cookie: again=1",
            ]),
            Vec::new(),
        ),
        _ => (
            "200 OK",
            lines(&[
                "Cache-Control: max-age=0",
                "ETag: \"v1\"",
                "Content-Type: text/plain",
            ]),
            format!("answer {index}").into_bytes(),
        ),
    })
}

#[test]
fn a_fresh_response_is_answered_from_the_cache_without_its_cookies() {
    let origin = fresh_origin();
    let service = service();
    let first = fetch(&service, get(&origin.url("/a"))).unwrap();
    let second = fetch(&service, get(&origin.url("/a"))).unwrap();
    assert_eq!(
        (first.text(), second.text()),
        ("answer 0".into(), "answer 0".into())
    );
    assert_eq!(origin.asked(), 1);
    assert_eq!(first.header("set-cookie"), Some("seen=1"));
    assert_eq!(
        second.header("set-cookie"),
        None,
        "a stored response sets no cookie"
    );
    assert_eq!(second.header("cache-control"), Some("max-age=60"));
}

#[test]
fn a_fragment_does_not_change_what_is_stored_but_a_query_does() {
    let origin = fresh_origin();
    let service = service();
    fetch(&service, get(&origin.url("/a#one"))).unwrap();
    assert_eq!(
        fetch(&service, get(&origin.url("/a#two"))).unwrap().text(),
        "answer 0"
    );
    assert_eq!(
        fetch(&service, get(&origin.url("/a?q"))).unwrap().text(),
        "answer 1"
    );
    assert_eq!(origin.asked(), 2);
}

#[test]
fn a_stale_response_is_validated_and_a_304_answers_with_the_stored_body_freshened() {
    let origin = validating_origin();
    let service = service();
    assert_eq!(
        fetch(&service, get(&origin.url("/v"))).unwrap().text(),
        "answer 0"
    );
    let validated = fetch(&service, get(&origin.url("/v"))).unwrap();
    assert_eq!(origin.header(1, "if-none-match").as_deref(), Some("\"v1\""));
    assert_eq!(
        (validated.status, validated.text()),
        (200, "answer 0".to_owned())
    );
    assert_eq!(validated.header("x-validated"), Some("yes"));
    assert_eq!(validated.header("content-type"), Some("text/plain"));
    assert_eq!(
        validated.header("set-cookie"),
        Some("again=1"),
        "the 304's cookie is set"
    );
    // The 304 made it fresh for a minute.
    assert_eq!(
        fetch(&service, get(&origin.url("/v"))).unwrap().text(),
        "answer 0"
    );
    assert_eq!(origin.asked(), 2);
}

#[test]
fn a_validation_answered_with_a_new_response_replaces_the_stored_one() {
    let origin = Origin::start(|_, index| {
        let freshness = if index == 0 {
            "max-age=0"
        } else {
            "max-age=60"
        };
        (
            "200 OK",
            vec![
                format!("Cache-Control: {freshness}"),
                format!("ETag: \"v{index}\""),
            ],
            format!("answer {index}").into_bytes(),
        )
    });
    let service = service();
    fetch(&service, get(&origin.url("/n"))).unwrap();
    assert_eq!(
        fetch(&service, get(&origin.url("/n"))).unwrap().text(),
        "answer 1"
    );
    assert_eq!(
        fetch(&service, get(&origin.url("/n"))).unwrap().text(),
        "answer 1"
    );
    assert_eq!(origin.asked(), 2);
}

#[test]
fn a_response_with_nothing_to_reuse_it_by_is_not_stored() {
    let origin = Origin::start(|_, index| ("200 OK", Vec::new(), format!("{index}").into_bytes()));
    let service = service();
    fetch(&service, get(&origin.url("/x"))).unwrap();
    assert_eq!(fetch(&service, get(&origin.url("/x"))).unwrap().text(), "1");
}

#[test]
fn no_store_neither_reads_nor_writes_and_says_so_to_the_server() {
    let origin = fresh_origin();
    let service = service();
    fetch(&service, get_with(&origin.url("/s"), CacheMode::NoStore)).unwrap();
    assert_eq!(origin.header(0, "pragma").as_deref(), Some("no-cache"));
    assert_eq!(
        origin.header(0, "cache-control").as_deref(),
        Some("no-cache")
    );
    assert_eq!(
        fetch(&service, get(&origin.url("/s"))).unwrap().text(),
        "answer 1"
    );
    let skipped = fetch(&service, get_with(&origin.url("/s"), CacheMode::NoStore)).unwrap();
    assert_eq!(skipped.text(), "answer 2");
    assert_eq!(
        fetch(&service, get(&origin.url("/s"))).unwrap().text(),
        "answer 1"
    );
}

#[test]
fn reload_goes_to_the_server_and_stores_its_answer() {
    let origin = fresh_origin();
    let service = service();
    fetch(&service, get(&origin.url("/r"))).unwrap();
    let reloaded = fetch(&service, get_with(&origin.url("/r"), CacheMode::Reload)).unwrap();
    assert_eq!(reloaded.text(), "answer 1");
    assert_eq!(origin.header(1, "pragma").as_deref(), Some("no-cache"));
    assert_eq!(
        fetch(&service, get(&origin.url("/r"))).unwrap().text(),
        "answer 1"
    );
    assert_eq!(origin.asked(), 2);
}

#[test]
fn no_cache_validates_even_a_fresh_response() {
    let origin = Origin::start(|received, index| match received.header("if-none-match") {
        Some(_) => ("304 Not Modified", Vec::new(), Vec::new()),
        None => (
            "200 OK",
            lines(&["Cache-Control: max-age=60", "ETag: \"v1\""]),
            format!("answer {index}").into_bytes(),
        ),
    });
    let service = service();
    fetch(&service, get(&origin.url("/c"))).unwrap();
    let validated = fetch(&service, get_with(&origin.url("/c"), CacheMode::NoCache)).unwrap();
    assert_eq!(
        (validated.status, validated.text()),
        (200, "answer 0".to_owned())
    );
    assert_eq!(origin.header(1, "if-none-match").as_deref(), Some("\"v1\""));
    assert_eq!(
        origin.header(1, "cache-control").as_deref(),
        Some("max-age=0")
    );
}

#[test]
fn force_cache_uses_a_stale_response_and_only_if_cached_fails_without_one() {
    let origin = validating_origin();
    let service = service();
    let missed = fetch(
        &service,
        get_with(&origin.url("/f"), CacheMode::OnlyIfCached),
    );
    assert_eq!(missed.unwrap_err().code, "ERR_CACHE_MISS");
    fetch(&service, get(&origin.url("/f"))).unwrap();
    let forced = fetch(&service, get_with(&origin.url("/f"), CacheMode::ForceCache)).unwrap();
    assert_eq!(forced.text(), "answer 0");
    let only = fetch(
        &service,
        get_with(&origin.url("/f"), CacheMode::OnlyIfCached),
    )
    .unwrap();
    assert_eq!(only.text(), "answer 0");
    assert_eq!(origin.asked(), 1);
}

#[test]
fn a_pages_own_conditional_request_gets_the_servers_answer() {
    let origin = validating_origin();
    let service = service();
    fetch(&service, get(&origin.url("/p"))).unwrap();
    let mut conditional = get(&origin.url("/p"));
    conditional
        .headers
        .push(("If-None-Match".to_owned(), "\"v1\"".to_owned()));
    let answer = fetch(&service, conditional).unwrap();
    assert_eq!((answer.status, answer.body.len()), (304, 0));
}

#[test]
fn a_request_that_differs_in_a_header_the_response_varies_on_goes_to_the_server() {
    let origin = Origin::start(|received, index| {
        (
            "200 OK",
            lines(&["Cache-Control: max-age=60", "Vary: Accept-Language"]),
            format!(
                "{index} {}",
                received.header("accept-language").unwrap_or("-")
            )
            .into_bytes(),
        )
    });
    let service = service();
    let english = |language: &str| {
        let mut request = get(&origin.url("/l"));
        request
            .headers
            .push(("Accept-Language".to_owned(), language.to_owned()));
        request
    };
    assert_eq!(fetch(&service, english("en")).unwrap().text(), "0 en");
    assert_eq!(fetch(&service, english("en")).unwrap().text(), "0 en");
    assert_eq!(fetch(&service, english("fr")).unwrap().text(), "1 fr");
    assert_eq!(
        fetch(&service, get(&origin.url("/l"))).unwrap().text(),
        "2 -"
    );
}

#[test]
fn responses_are_kept_apart_by_site_and_by_credentials() {
    let origin = fresh_origin();
    let service = service();
    let from = |site: &str, credentials: bool| Request {
        partition: site.to_owned(),
        credentials,
        ..get(&origin.url("/k"))
    };
    assert_eq!(
        fetch(&service, from("https://a.test", false))
            .unwrap()
            .text(),
        "answer 0"
    );
    assert_eq!(
        fetch(&service, from("https://a.test", false))
            .unwrap()
            .text(),
        "answer 0"
    );
    assert_eq!(
        fetch(&service, from("https://b.test", false))
            .unwrap()
            .text(),
        "answer 1"
    );
    assert_eq!(
        fetch(&service, from("https://a.test", true))
            .unwrap()
            .text(),
        "answer 2"
    );
}

#[test]
fn a_successful_post_drops_what_is_stored_for_its_url() {
    let origin = fresh_origin();
    let service = service();
    fetch(&service, get(&origin.url("/u"))).unwrap();
    let post = Request {
        method: "POST".to_owned(),
        body: Some(b"change".to_vec()),
        ..get(&origin.url("/u"))
    };
    fetch(&service, post).unwrap();
    assert_eq!(
        fetch(&service, get(&origin.url("/u"))).unwrap().text(),
        "answer 2"
    );
}

#[test]
fn a_body_past_the_entry_limit_is_passed_on_but_not_stored() {
    let origin = Origin::start(|_, index| {
        (
            "200 OK",
            lines(&["Cache-Control: max-age=60"]),
            vec![b'0' + index as u8; 4096],
        )
    });
    let service = NetService::new(NetConfig {
        cache: CacheConfig {
            memory: 16 * 1024,
            ..CacheConfig::default()
        },
        ..NetConfig::default()
    })
    .unwrap();
    assert_eq!(
        fetch(&service, get(&origin.url("/big")))
            .unwrap()
            .body
            .len(),
        4096
    );
    assert_eq!(
        fetch(&service, get(&origin.url("/big"))).unwrap().body[0],
        b'1'
    );
}

#[test]
fn a_cache_turned_off_stores_nothing() {
    let origin = fresh_origin();
    let service = NetService::new(NetConfig {
        cache: CacheConfig {
            memory: 0,
            ..CacheConfig::default()
        },
        ..NetConfig::default()
    })
    .unwrap();
    fetch(&service, get(&origin.url("/o"))).unwrap();
    assert_eq!(
        fetch(&service, get(&origin.url("/o"))).unwrap().text(),
        "answer 1"
    );
}

#[test]
fn the_disk_cache_answers_a_service_started_later() {
    let folder = std::env::temp_dir().join(format!("verve-net-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    let config = || NetConfig {
        cache: CacheConfig {
            folder: Some(folder.clone()),
            ..CacheConfig::default()
        },
        ..NetConfig::default()
    };
    let origin = fresh_origin();
    let first = NetService::new(config()).unwrap();
    fetch(&first, get(&origin.url("/d"))).unwrap();
    // The entry is written in the background.
    let deadline = std::time::Instant::now() + support::WAIT;
    let written = || {
        std::fs::read_dir(&folder).is_ok_and(|listing| {
            listing
                .flatten()
                .any(|item| !item.file_name().to_string_lossy().ends_with(".partial"))
        })
    };
    while !written() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(first);
    let second = NetService::new(config()).unwrap();
    assert_eq!(
        fetch(&second, get(&origin.url("/d"))).unwrap().text(),
        "answer 0"
    );
    assert_eq!(origin.asked(), 1);
    drop(second);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_response_over_http2_is_stored_and_validated_like_any_other() {
    const NAME: &str = "cache.test";
    let identity = identity(NAME);
    let asked_for = Arc::new(Mutex::new(0));
    let count = Arc::clone(&asked_for);
    let server = H2Server::start(&identity, None, move |asked| {
        *count.lock().unwrap() += 1;
        if asked.header("if-none-match") == Some("\"h2\"") {
            Answer {
                status: 304,
                ..Answer::ok(Vec::new())
            }
            .header("cache-control", "max-age=60")
        } else {
            Answer::ok(format!("{} on {}", asked.path, asked.connection))
                .header("cache-control", "max-age=0")
                .header("etag", "\"h2\"")
        }
    });
    let service = NetService::new(NetConfig {
        resolve: Some(resolving(&[NAME])),
        extra_roots: vec![identity.certificate.clone()],
        ..NetConfig::default()
    })
    .unwrap();
    let url = format!("https://{NAME}:{}/h", server.port);
    assert_eq!(fetch(&service, get(&url)).unwrap().text(), "/h on 0");
    let validated = fetch(&service, get(&url)).unwrap();
    assert_eq!(
        (validated.status, validated.text()),
        (200, "/h on 0".to_owned())
    );
    assert_eq!(fetch(&service, get(&url)).unwrap().text(), "/h on 0");
    assert_eq!(*asked_for.lock().unwrap(), 2);
    assert_eq!(server.accepted(), 1);
}

#[test]
fn a_successful_post_drops_what_is_stored_for_the_url_its_location_names() {
    let origin = Origin::start(|received, index| {
        let headers = if received.request_line().starts_with("POST") {
            lines(&["Location: /named?x", "Content-Location: other"])
        } else {
            lines(&["Cache-Control: max-age=60"])
        };
        ("200 OK", headers, format!("answer {index}").into_bytes())
    });
    let service = service();
    fetch(&service, get(&origin.url("/named?x"))).unwrap();
    fetch(&service, get(&origin.url("/other"))).unwrap();
    let post = Request {
        method: "POST".to_owned(),
        body: Some(Vec::new()),
        ..get(&origin.url("/form"))
    };
    fetch(&service, post).unwrap();
    assert_eq!(
        fetch(&service, get(&origin.url("/named?x")))
            .unwrap()
            .text(),
        "answer 3"
    );
    assert_eq!(
        fetch(&service, get(&origin.url("/other"))).unwrap().text(),
        "answer 4"
    );
}

#[test]
fn a_request_for_only_what_is_cached_is_answered_504_without_it() {
    let origin = fresh_origin();
    let service = service();
    let only = || {
        let mut request = get(&origin.url("/g"));
        request
            .headers
            .push(("Cache-Control".to_owned(), "only-if-cached".to_owned()));
        request
    };
    assert_eq!(fetch(&service, only()).unwrap().status, 504);
    fetch(&service, get(&origin.url("/g"))).unwrap();
    assert_eq!(fetch(&service, only()).unwrap().text(), "answer 0");
    assert_eq!(origin.asked(), 1);
}
