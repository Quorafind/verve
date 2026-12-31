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

fn temp_cache_folder(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let folder =
        std::env::temp_dir().join(format!("verve-net-{tag}-{}-{nanos}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

fn wait_for_disk_entries(folder: &std::path::Path, min_files: usize) -> Vec<std::path::PathBuf> {
    let deadline = std::time::Instant::now() + support::WAIT;
    loop {
        let mut ready = Vec::new();
        let mut partials = 0usize;
        if let Ok(listing) = std::fs::read_dir(folder) {
            for item in listing.flatten() {
                let name = item.file_name().to_string_lossy().into_owned();
                if name.ends_with(".partial") {
                    partials += 1;
                } else {
                    ready.push(item.path());
                }
            }
        }
        if ready.len() >= min_files && partials == 0 {
            return ready;
        }
        if std::time::Instant::now() >= deadline {
            return ready;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_corrupted_disk_cache_file_is_ignored_and_healed_on_refetch() {
    let folder = temp_cache_folder("corrupt");
    let config = || NetConfig {
        cache: CacheConfig {
            folder: Some(folder.clone()),
            ..CacheConfig::default()
        },
        ..NetConfig::default()
    };
    let origin = fresh_origin();

    // Populate two entries on disk so we can test both invalid-magic and truncated-body corruption.
    let first = NetService::new(config()).unwrap();
    assert_eq!(
        fetch(&first, get(&origin.url("/bad-magic")))
            .unwrap()
            .text(),
        "answer 0"
    );
    assert_eq!(
        fetch(&first, get(&origin.url("/truncated")))
            .unwrap()
            .text(),
        "answer 1"
    );
    let files = wait_for_disk_entries(&folder, 2);
    assert_eq!(files.len(), 2, "both entries must be flushed to disk");
    drop(first);

    // Corrupt one with bad magic, truncate the other, and leave a stray `.partial` file behind.
    std::fs::write(&files[0], b"NOTACACHE_GARBAGE").unwrap();
    let original = std::fs::read(&files[1]).unwrap();
    let truncated = original[..original.len() / 2].to_vec();
    std::fs::write(&files[1], &truncated).unwrap();
    let stray = folder.join("stray.0.partial");
    std::fs::write(&stray, b"half-written").unwrap();

    // A fresh service falls back to origin on both corrupt files and overwrites them cleanly.
    let second = NetService::new(config()).unwrap();
    let a = fetch(&second, get(&origin.url("/bad-magic")))
        .unwrap()
        .text();
    let b = fetch(&second, get(&origin.url("/truncated")))
        .unwrap()
        .text();
    assert_eq!((a.as_str(), b.as_str()), ("answer 2", "answer 3"));
    assert_eq!(origin.asked(), 4);
    let deadline = std::time::Instant::now() + support::WAIT;
    let both_healed = || {
        let f0 = std::fs::read(&files[0]).unwrap_or_default();
        let f1 = std::fs::read(&files[1]).unwrap_or_default();
        !stray.exists()
            && f0.starts_with(b"VRVCACH1")
            && f1.starts_with(b"VRVCACH1")
            && f1 != truncated
    };
    while !both_healed() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        both_healed(),
        "both corrupted files must be healed and stray .partial removed"
    );
    drop(second);

    // A third service reads the healed entries straight from disk without hitting origin.
    let third = NetService::new(config()).unwrap();
    assert_eq!(
        fetch(&third, get(&origin.url("/bad-magic")))
            .unwrap()
            .text(),
        "answer 2"
    );
    assert_eq!(
        fetch(&third, get(&origin.url("/truncated")))
            .unwrap()
            .text(),
        "answer 3"
    );
    assert_eq!(origin.asked(), 4);
    drop(third);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn memory_cache_evicts_least_recently_used_entries_past_quota() {
    // Limit = 16 KB, max single entry = 2 KB.
    let origin = Origin::start(|received, index| {
        let mut body = format!("{index}:{}|", received.request_line()).into_bytes();
        body.resize(1700, b'm');
        ("200 OK", lines(&["Cache-Control: max-age=60"]), body)
    });
    let service = NetService::new(NetConfig {
        cache: CacheConfig {
            memory: 16 * 1024,
            folder: None,
            disk: 0,
        },
        ..NetConfig::default()
    })
    .unwrap();
    for i in 0..8 {
        fetch(&service, get(&origin.url(&format!("/m/{i}")))).unwrap();
    }
    assert_eq!(origin.asked(), 8);
    // Touch /m/0 so /m/1 becomes the least recently used entry.
    let touched = fetch(&service, get(&origin.url("/m/0"))).unwrap();
    assert!(touched.text().starts_with("0:"));
    assert_eq!(origin.asked(), 8);
    // Insert two more entries to push total size over the 16 KB quota.
    fetch(&service, get(&origin.url("/m/8"))).unwrap();
    fetch(&service, get(&origin.url("/m/9"))).unwrap();
    assert_eq!(origin.asked(), 10);
    // /m/1 was evicted, while /m/0 (recently touched) and /m/9 remain cached.
    let evicted = fetch(
        &service,
        get_with(&origin.url("/m/1"), CacheMode::OnlyIfCached),
    );
    assert_eq!(evicted.unwrap_err().code, "ERR_CACHE_MISS");
    assert!(
        fetch(
            &service,
            get_with(&origin.url("/m/0"), CacheMode::OnlyIfCached),
        )
        .is_ok()
    );
    assert!(
        fetch(
            &service,
            get_with(&origin.url("/m/9"), CacheMode::OnlyIfCached),
        )
        .is_ok()
    );
}

#[test]
fn disk_cache_evicts_least_recently_used_entries_past_quota() {
    let folder = temp_cache_folder("quota");
    let disk_limit: u64 = 12 * 1024;
    let disk_config = || NetConfig {
        cache: CacheConfig {
            memory: 16 * 1024,
            folder: Some(folder.clone()),
            disk: disk_limit,
        },
        ..NetConfig::default()
    };
    let origin = Origin::start(|_, index| {
        let mut body = format!("{index}|").into_bytes();
        body.resize(1100, b'd');
        ("200 OK", lines(&["Cache-Control: max-age=60"]), body)
    });
    let writer = NetService::new(disk_config()).unwrap();
    for i in 0..10 {
        fetch(&writer, get(&origin.url(&format!("/d/{i}")))).unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    let deadline = std::time::Instant::now() + support::WAIT;
    let total_bytes = || -> (usize, u64, usize) {
        let mut count = 0usize;
        let mut bytes = 0u64;
        let mut partials = 0usize;
        if let Ok(listing) = std::fs::read_dir(&folder) {
            for item in listing.flatten() {
                if item.file_name().to_string_lossy().ends_with(".partial") {
                    partials += 1;
                } else if let Ok(meta) = item.metadata() {
                    count += 1;
                    bytes += meta.len();
                }
            }
        }
        (count, bytes, partials)
    };
    while std::time::Instant::now() < deadline {
        let (count, bytes, partials) = total_bytes();
        if count > 0 && count < 10 && bytes <= disk_limit && partials == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(writer);

    let (count, bytes, partials) = total_bytes();
    assert_eq!(partials, 0);
    assert!(
        bytes <= disk_limit && count < 10,
        "disk cache must evict down to quota ({bytes} bytes across {count} files, limit {disk_limit})"
    );
    let reader = NetService::new(disk_config()).unwrap();
    let oldest = fetch(
        &reader,
        get_with(&origin.url("/d/0"), CacheMode::OnlyIfCached),
    );
    assert_eq!(oldest.unwrap_err().code, "ERR_CACHE_MISS");
    assert!(
        fetch(
            &reader,
            get_with(&origin.url("/d/9"), CacheMode::OnlyIfCached),
        )
        .is_ok(),
        "most recent entry survives disk eviction"
    );
    drop(reader);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn range_206_partial_content_does_not_pollute_full_cache_entry() {
    let origin = Origin::start(|received, index| {
        if received.header("range").is_some()
            || received.request_line().contains("/forced-206") && index == 0
        {
            (
                "206 Partial Content",
                lines(&["Cache-Control: max-age=60", "Content-Range: bytes 0-3/10"]),
                b"0123".to_vec(),
            )
        } else {
            (
                "200 OK",
                lines(&["Cache-Control: max-age=60"]),
                format!("full-{index}-0123456789").into_bytes(),
            )
        }
    });
    let service = service();

    // Case A: Full 200 cached first -> Range 206 bypasses and must not overwrite the full body.
    let full = fetch(&service, get(&origin.url("/asset"))).unwrap();
    assert_eq!(
        (full.status, full.text()),
        (200, "full-0-0123456789".to_owned())
    );

    let mut ranged = get(&origin.url("/asset"));
    ranged
        .headers
        .push(("Range".to_owned(), "bytes=0-3".to_owned()));
    let partial = fetch(&service, ranged).unwrap();
    assert_eq!((partial.status, partial.text()), (206, "0123".to_owned()));

    let cached_full = fetch(&service, get(&origin.url("/asset"))).unwrap();
    assert_eq!(
        (cached_full.status, cached_full.text()),
        (200, "full-0-0123456789".to_owned()),
        "206 response must never overwrite the full cached 200 entry"
    );
    assert_eq!(origin.asked(), 2);

    // Case B: Range 206 first -> subsequent full GET must go to origin for the full 200.
    let mut ranged_first = get(&origin.url("/partial-first"));
    ranged_first
        .headers
        .push(("Range".to_owned(), "bytes=0-3".to_owned()));
    assert_eq!(fetch(&service, ranged_first).unwrap().status, 206);
    let after_partial = fetch(&service, get(&origin.url("/partial-first"))).unwrap();
    assert_eq!(
        (after_partial.status, after_partial.text()),
        (200, "full-3-0123456789".to_owned())
    );
    assert_eq!(origin.asked(), 4);

    // Case C: Even an unsolicited 206 to a plain GET is not stored.
    let forced = Origin::start(|_, index| {
        if index == 0 {
            (
                "206 Partial Content",
                lines(&["Cache-Control: max-age=60", "Content-Range: bytes 0-3/10"]),
                b"0123".to_vec(),
            )
        } else {
            (
                "200 OK",
                lines(&["Cache-Control: max-age=60"]),
                b"complete".to_vec(),
            )
        }
    });
    assert_eq!(
        fetch(&service, get(&forced.url("/forced-206")))
            .unwrap()
            .status,
        206
    );
    let complete = fetch(&service, get(&forced.url("/forced-206"))).unwrap();
    assert_eq!(
        (complete.status, complete.text()),
        (200, "complete".to_owned())
    );
    assert_eq!(forced.asked(), 2);
}

#[test]
fn clearing_forgets_memory_and_disk_but_leaves_other_files() {
    let folder = temp_cache_folder("clear");
    let service = NetService::new(NetConfig {
        cache: CacheConfig {
            folder: Some(folder.clone()),
            ..CacheConfig::default()
        },
        ..NetConfig::default()
    })
    .unwrap();
    // Nothing stored yet, not even the folder.
    service.clear_cache().unwrap();
    let origin = fresh_origin();
    fetch(&service, get(&origin.url("/a"))).unwrap();
    fetch(&service, get(&origin.url("/b"))).unwrap();
    assert_eq!(wait_for_disk_entries(&folder, 2).len(), 2);
    // An entry another process stored since the index was read, and a file that is no entry.
    std::fs::write(folder.join("0123456789abcdef".repeat(4)), b"theirs").unwrap();
    let kept = folder.join("notes.txt");
    std::fs::write(&kept, b"not an entry").unwrap();
    service.clear_cache().unwrap();
    let left: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|item| item.unwrap().path())
        .collect();
    assert_eq!(left, [kept]);
    // Asked again, and stored again.
    let again = || fetch(&service, get(&origin.url("/a"))).unwrap().text();
    assert_eq!(
        (again().as_str(), again().as_str()),
        ("answer 2", "answer 2")
    );
    drop(service);
    let _ = std::fs::remove_dir_all(&folder);
}
