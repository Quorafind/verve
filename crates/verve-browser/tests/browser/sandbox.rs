use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{PageConfig, TabInit, TabSession, WebPageGuest};
use verve_browser::url_bar::START_URL;
use verve_layout::HeadlessMeasurer;

const SANDBOX_PROBE_JS: &str = r#"(() => {
    const forbidden = [
        'process', 'require', 'Buffer', 'global', 'module', 'exports',
        '__dirname', '__filename', 'Deno', 'Bun'
    ];
    const leaked = forbidden.filter(name => typeof globalThis[name] !== 'undefined');
    return leaked.length === 0 ? 'CLEAN' : 'LEAKED:' + leaked.join(',');
})()"#;

fn new_guest() -> WebPageGuest {
    WebPageGuest::new(PageConfig {
        viewport: (800., 600.),
        scale: 1.,
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        frame_waker: None,
        live_videos: None,
    })
}

#[test]
fn start_and_data_pages_expose_no_node_globals() {
    let mut guest = new_guest();
    guest.load_url(START_URL);
    assert_eq!(
        guest.eval_string(SANDBOX_PROBE_JS).expect("start probe"),
        "CLEAN"
    );
    let status = guest
        .eval_string("document.getElementById('sandbox-status')?.textContent ?? ''")
        .expect("start page self-check");
    assert!(
        status.contains("Sandbox Verified"),
        "start page self-check should verify clean sandbox, got: {status}"
    );

    guest.load_url("data:text/html,<!doctype html><div id='ok'>hi</div>");
    assert_eq!(
        guest.eval_string(SANDBOX_PROBE_JS).expect("data probe"),
        "CLEAN"
    );
}

#[test]
fn http_page_sandbox_blocks_node_globals_and_file_fetch() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("addr").port();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let srv = std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            let body = "<!doctype html><title>HTTP Sandbox</title><body><p>ok</p></body>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let mut tab = TabSession::new(TabInit {
        id: 601,
        url: format!("http://127.0.0.1:{port}/"),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let _ = tab.poll();
        if !tab.is_loading() && tab.title() == "HTTP Sandbox" {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(tab.title(), "HTTP Sandbox");
    assert_eq!(
        tab.eval_blocking(SANDBOX_PROBE_JS.to_owned(), Duration::from_secs(5))
            .expect("http probe"),
        "CLEAN"
    );

    // Attempting fetch('file:///...') inside the page must reject rather than read disk.
    tab.eval_blocking(
        "window.__fetchRes = 'pending'; fetch('file:///C:/Windows/win.ini').then(() => window.__fetchRes = 'ALLOWED', () => window.__fetchRes = 'REJECTED'); 'started'".into(),
        Duration::from_secs(5),
    )
    .expect("start file fetch");
    let fetch_deadline = Instant::now() + Duration::from_secs(3);
    let mut fetch_state = String::new();
    while Instant::now() < fetch_deadline {
        fetch_state = tab
            .eval_blocking("window.__fetchRes".into(), Duration::from_secs(2))
            .expect("poll fetch");
        if fetch_state != "pending" {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fetch_state, "REJECTED");

    tab.close();
    stop.store(true, Ordering::Relaxed);
    let _ = srv.join();
}

#[test]
fn separate_tabs_isolate_js_global_state() {
    let cookies = BrowserCookies::new();
    let tab_a = TabSession::new(TabInit {
        id: 701,
        url: "about:blank".into(),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: cookies.clone(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });
    let tab_b = TabSession::new(TabInit {
        id: 702,
        url: "about:blank".into(),
        viewport: (800., 600., 1.),
        dark: false,
        visible: false,
        measurer: Arc::new(HeadlessMeasurer),
        cookies,
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });

    assert_eq!(
        tab_a
            .eval_blocking(
                "window.__secret = 'tab-a-only'; window.__secret".into(),
                Duration::from_secs(5)
            )
            .expect("tab a"),
        "tab-a-only"
    );
    assert_eq!(
        tab_b
            .eval_blocking("typeof window.__secret".into(), Duration::from_secs(5))
            .expect("tab b"),
        "undefined"
    );
}
