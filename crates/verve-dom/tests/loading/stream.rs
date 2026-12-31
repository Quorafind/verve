//! The window's document read as it arrives: what its head asks for goes out before the rest of
//! it has come, its encoding is known from its first bytes, and a body that breaks off leaves
//! the page it had.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::time::Duration;

use crate::common::{Page, on_page};
use verve_dom::{LoadEvent, LoadRequest, LoadResult, Loader, Options};

/// How long a test waits for what it waits for.
const WAIT: Duration = Duration::from_secs(10);

/// A loader that answers no scheme itself: every load of the page goes through `fetch`.
struct ThroughFetch;

impl Loader for ThroughFetch {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        done(LoadResult::failed(request.url, -2, "ERR_FAILED"));
    }

    fn handles(&self, _scheme: &str) -> bool {
        false
    }
}

/// The path of the request on `stream`, its head read.
fn path_of(stream: &TcpStream) -> String {
    let mut reader = BufReader::new(stream.try_clone().expect("a second handle"));
    let mut first = String::new();
    reader.read_line(&mut first).unwrap_or_default();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or_default() == 0 || line == "\r\n" {
            break;
        }
    }
    first.split(' ').nth(1).unwrap_or("/").to_owned()
}

fn chunk(stream: &mut TcpStream, bytes: &[u8]) {
    let _ = write!(stream, "{:x}\r\n", bytes.len());
    let _ = stream.write_all(bytes);
    let _ = stream.write_all(b"\r\n");
    let _ = stream.flush();
}

/// A server on the loopback whose `/page` is `pieces`, each a chunk of its own, sent with
/// `content_type`, ended unless `broken`. When the first piece names `/a.css` (which it
/// answers), each piece after it waits until the page has asked for that, or for [`WAIT`]:
/// `asked` hears whether the page had. Otherwise each waits a moment, so the page reads them
/// apart.
fn serve(
    content_type: &'static str,
    pieces: Vec<Vec<u8>>,
    broken: bool,
) -> (u16, mpsc::Receiver<bool>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port");
    let port = listener.local_addr().expect("its address").port();
    let (sheet_sender, sheet_asked) = mpsc::channel::<()>();
    let (told, asked) = mpsc::channel();
    std::thread::spawn(move || {
        let mut pieces = Some(pieces);
        let mut sheet_asked = Some(sheet_asked);
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let path = path_of(&stream);
            if path == "/a.css" {
                let _ = sheet_sender.send(());
                let body = "p { color: rgb(1, 2, 3) }";
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                continue;
            }
            let (Some(pieces), Some(sheet_asked)) = (pieces.take(), sheet_asked.take()) else {
                continue;
            };
            let told = told.clone();
            let names_sheet = pieces
                .first()
                .is_some_and(|piece| piece.windows(6).any(|w| w == b"/a.css"));
            std::thread::spawn(move || {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                );
                let mut first = true;
                for piece in pieces {
                    if !first && names_sheet {
                        let _ = told.send(sheet_asked.recv_timeout(WAIT).is_ok());
                    } else if !first {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    first = false;
                    chunk(&mut stream, &piece);
                }
                if !broken {
                    let _ = stream.write_all(b"0\r\n\r\n");
                }
            });
        }
    });
    (port, asked)
}

/// Loads `/page` from the server on `port`, through the realm's own `fetch`, until it is
/// complete or [`WAIT`] has gone; answers what it reported.
fn load(page: &mut Page, port: u16) -> Vec<LoadEvent> {
    let url = format!("http://127.0.0.1:{port}/page");
    page.document.navigate_initial(&mut page.runtime, &url);
    let deadline = std::time::Instant::now() + WAIT;
    let mut events = Vec::new();
    while std::time::Instant::now() < deadline {
        page.settle();
        page.runtime.run_network_until(None);
        page.document.pump_loads(&mut page.runtime);
        events.extend(page.document.take_load_events());
        if events.contains(&LoadEvent::Loaded) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    events
}

fn new_page() -> Page {
    let mut page = Page::new(Options {
        url: "about:blank".to_owned(),
        loader: Some(Box::new(ThroughFetch)),
        ..Options::default()
    });
    page.runtime.set_permissions(verve::Permissions::all());
    page
}

#[test]
fn the_sheet_in_the_head_is_asked_for_before_the_rest_of_the_page_has_come() {
    on_page(|| {
        let head = "<!doctype html><html><head><link rel=stylesheet href=/a.css><title>t</title>\
                    </head><body><p id=first>first</p>";
        let rest = "<p id=last>last</p></body></html>";
        let (port, asked) = serve(
            "text/html; charset=utf-8",
            vec![head.as_bytes().to_vec(), rest.as_bytes().to_vec()],
            false,
        );
        let mut page = new_page();
        let events = load(&mut page, port);
        assert_eq!(
            asked.recv_timeout(WAIT),
            Ok(true),
            "the sheet went out first"
        );
        assert!(events.contains(&LoadEvent::Loaded), "{events:?}");
        let committed = events
            .iter()
            .position(|event| matches!(event, LoadEvent::Committed(_)));
        assert!(committed.is_some(), "{events:?}");
        assert_eq!(
            page.eval("[...document.querySelectorAll('p')].map(p => p.id).join()"),
            "first,last"
        );
        assert_eq!(
            page.eval("getComputedStyle(document.getElementById('last')).color"),
            "rgb(1, 2, 3)"
        );
    });
}

#[test]
fn the_encoding_a_meta_names_in_the_first_bytes_reads_the_rest_and_a_character_split_between_pieces_is_whole()
 {
    on_page(|| {
        // windows-1251: 0xC0 is А. The meta comes in a first piece shorter than 1024 bytes, so
        // the page waits for more before it reads any of it.
        let mut first = b"<!doctype html><meta charset=windows-1251><title>".to_vec();
        first.push(0xC0);
        let mut second = b"</title><p>".to_vec();
        second.extend(std::iter::repeat_n(b'x', 1100));
        second.extend(b"</p>");
        let (port, _) = serve("text/html", vec![first, second], false);
        let mut page = new_page();
        load(&mut page, port);
        assert_eq!(page.eval("document.characterSet"), "windows-1251");
        assert_eq!(page.eval("document.title"), "\u{410}");
    });
    on_page(|| {
        // UTF-8 named in the head, and é (C3 A9) split between two pieces.
        let mut first = b"<!doctype html><title>caf".to_vec();
        first.push(0xC3);
        let mut second = vec![0xA9];
        second.extend(b"</title>");
        let (port, _) = serve("text/html; charset=utf-8", vec![first, second], false);
        let mut page = new_page();
        load(&mut page, port);
        assert_eq!(page.eval("document.characterSet"), "UTF-8");
        assert_eq!(page.eval("document.title"), "caf\u{e9}");
    });
}

#[test]
fn a_body_that_breaks_off_leaves_the_page_that_had_come() {
    on_page(|| {
        let head = "<!doctype html><title>t</title><p id=first>first</p>";
        let rest = "<p id=second>second";
        let (port, _) = serve(
            "text/html; charset=utf-8",
            vec![head.as_bytes().to_vec(), rest.as_bytes().to_vec()],
            true,
        );
        let mut page = new_page();
        let events = load(&mut page, port);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, LoadEvent::Failed { .. })),
            "{events:?}"
        );
        assert!(events.contains(&LoadEvent::Loaded), "{events:?}");
        assert_eq!(
            page.eval("[...document.querySelectorAll('p')].map(p => p.id).join()"),
            "first,second"
        );
    });
}

#[test]
fn the_page_is_not_shown_while_the_rest_of_it_is_still_arriving() {
    on_page(|| {
        let first = "<!doctype html><title>t</title><p id=first>first</p>";
        let rest = "<p id=last>last</p>";
        let (port, _) = serve(
            "text/html; charset=utf-8",
            vec![first.as_bytes().to_vec(), rest.as_bytes().to_vec()],
            false,
        );
        let mut page = new_page();
        let url = format!("http://127.0.0.1:{port}/page");
        page.document.navigate_initial(&mut page.runtime, &url);
        let deadline = std::time::Instant::now() + WAIT;
        let (mut committed, mut held_while_arriving, mut loaded) = (false, false, false);
        while !loaded && std::time::Instant::now() < deadline {
            page.settle();
            page.runtime.run_network_until(None);
            page.document.pump_loads(&mut page.runtime);
            for event in page.document.take_load_events() {
                committed |= matches!(event, LoadEvent::Committed(_));
                loaded |= event == LoadEvent::Loaded;
            }
            if committed && !loaded && page.eval("!!document.getElementById('first')") == "true" {
                held_while_arriving |= page.document.holds_paint();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(loaded);
        assert!(held_while_arriving, "held while the rest was coming");
        assert!(!page.document.holds_paint(), "shown once it has all come");
    });
}

#[test]
fn a_page_that_is_not_markup_is_read_whole() {
    on_page(|| {
        let (port, _) = serve(
            "text/plain; charset=utf-8",
            vec![b"<b>not".to_vec(), b" bold</b>".to_vec()],
            false,
        );
        let mut page = new_page();
        load(&mut page, port);
        assert_eq!(page.eval("document.querySelector('b')"), "null");
        assert_eq!(page.eval("document.body.textContent"), "<b>not bold</b>");
    });
}

#[test]
fn a_document_that_cannot_be_reached_says_chromiums_error() {
    // Bound and let go: nothing listens there.
    let port = TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .expect("a free port")
        .port();
    let events = load(&mut new_page(), port);
    assert!(
        events.iter().any(|event| matches!(
            event,
            LoadEvent::Failed { code: -102, description, .. }
                if description == "ERR_CONNECTION_REFUSED"
        )),
        "{events:?}"
    );
}
