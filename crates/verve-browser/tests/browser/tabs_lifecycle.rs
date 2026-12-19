use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabInit, TabSession};
use verve_browser::url_bar::START_URL;
use verve_layout::HeadlessMeasurer;
use verve_page::PageInput;

fn spawn_pages_server() -> (String, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let body = match path {
                "/b" => "<!doctype html><title>Tab B</title><body>B</body>",
                "/c" => "<!doctype html><title>Tab C</title><body>C</body>",
                _ => "<!doctype html><title>Tab A</title><body>A</body>",
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), stop, handle)
}

fn wait_title(tab: &mut TabSession, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let _ = tab.poll();
        if !tab.is_loading() && tab.title() == expected {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for title '{expected}', got '{}'",
        tab.title()
    );
}

#[test]
fn tab_session_discard_guards_foreground_and_typed_tabs_and_reloads_on_restore() {
    let (base, stop, srv) = spawn_pages_server();
    let mut tab = TabSession::new(TabInit {
        id: 801,
        url: format!("{base}/a"),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });
    wait_title(&mut tab, "Tab A");

    // Navigate forward so the tab accumulates history before backgrounding.
    tab.navigate(format!("{base}/b"), false);
    wait_title(&mut tab, "Tab B");
    assert!(tab.can_back());
    assert!(!tab.can_forward());

    // Foreground tab cannot be discarded.
    assert!(!tab.can_discard());
    assert!(!tab.discard());

    // Typing into the tab protects it from discard even once hidden.
    tab.send_input(PageInput::Text("unsaved draft".into()));
    tab.set_visible(false);
    assert!(
        !tab.can_discard(),
        "tab with user text input must not be discarded"
    );
    assert!(!tab.discard());

    // Navigating to a new page resets the typed guard, allowing background discard.
    tab.navigate(format!("{base}/c"), false);
    wait_title(&mut tab, "Tab C");
    assert!(tab.can_discard());
    let gen_before = tab.generation();
    assert!(tab.discard());
    assert!(tab.is_discarded());
    assert!(!tab.discard(), "discarding twice returns false");
    // History and title survive discard while isolate is retired.
    assert_eq!(tab.title(), "Tab C");
    assert!(tab.can_back());
    assert!(
        tab.eval_blocking("1+1".into(), Duration::from_millis(200))
            .is_err(),
        "discarded tab has no live isolate"
    );

    // Bringing the tab back to foreground respawns isolate in a new generation and reloads.
    tab.set_visible(true);
    assert!(!tab.is_discarded());
    assert_eq!(tab.generation(), gen_before + 1);
    wait_title(&mut tab, "Tab C");

    // Back/forward history still works seamlessly after restore.
    assert!(tab.back());
    wait_title(&mut tab, "Tab B");
    assert!(tab.forward());
    wait_title(&mut tab, "Tab C");

    tab.close();
    assert!(
        tab.eval_blocking("1+1".into(), Duration::from_millis(200))
            .is_err()
    );
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}

#[test]
fn multi_tab_sessions_switch_visibility_and_close_independently() {
    let cookies = BrowserCookies::new();
    let make = |id, url: String, visible| {
        TabSession::new(TabInit {
            id,
            url,
            viewport: (800., 600., 1.),
            dark: false,
            visible,
            measurer: Arc::new(HeadlessMeasurer),
            cookies: cookies.clone(),
            remote_fonts: false,
            wake: Arc::new(|| {}),
        })
    };

    let mut t1 = make(901, START_URL.to_owned(), true);
    let mut t2 = make(902, "about:blank".to_owned(), false);
    let mut t3 = make(903, "about:blank".to_owned(), false);

    // Switch active from t1 -> t2; t1 becomes eligible for discard while t2 becomes visible.
    t1.set_visible(false);
    t2.set_visible(true);
    assert!(t1.can_discard());
    assert!(!t2.can_discard());
    assert!(t3.can_discard());

    // Closing t2 does not affect t1 or t3.
    t2.close();
    assert!(t1.discard());
    t1.set_visible(true);
    assert_eq!(
        t1.eval_blocking("document.title".into(), Duration::from_secs(5))
            .expect("t1 restored"),
        "Verve Browser"
    );
    assert_eq!(
        t3.eval_blocking("String(2 + 2)".into(), Duration::from_secs(5))
            .expect("t3 alive"),
        "4"
    );

    t1.close();
    t3.close();
}
