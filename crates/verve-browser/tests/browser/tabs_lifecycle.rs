use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabInit, TabSession};
use verve_browser::url_bar::START_URL;
use verve_layout::HeadlessMeasurer;
use verve_page::{PageInput, PageView};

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

fn blank_tab() -> (TabSession, Receiver<()>) {
    let (wake, receiver) = mpsc::sync_channel(1);
    let tab = TabSession::new(TabInit {
        id: 802,
        url: "about:blank".to_owned(),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(move || {
            let _ = wake.try_send(());
        }),
    });
    (tab, receiver)
}

fn wait_tab<T>(
    tab: &mut TabSession,
    wake: &Receiver<()>,
    mut ready: impl FnMut(&TabSession, Option<PageView>) -> Option<T>,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let (view, _) = tab.poll();
        if let Some(value) = ready(tab, view) {
            return value;
        }
        wake.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("tab did not report the expected state");
    }
}

fn box_cache_bytes(tab: &TabSession) -> u64 {
    tab.with_guest_blocking(
        |guest| {
            guest
                .memory_fields()
                .into_iter()
                .find_map(|(name, value)| (name == "box_bytes").then_some(value))
                .unwrap_or(0)
        },
        Duration::from_secs(3),
    )
    .expect("page memory ledger")
}

#[test]
fn frozen_tab_releases_box_cache_and_restores_the_same_document() {
    let (mut tab, wake) = blank_tab();
    let generation = tab.generation();
    let timeout = Duration::from_secs(3);
    let script = r#"
        window.marker = { value: 42 };
        window.events = [];
        document.addEventListener('freeze', () => events.push('freeze'));
        document.addEventListener('resume', () => events.push('resume'));
        document.body.innerHTML = '<input id="draft"><canvas id="drawing"></canvas>' +
            '<div style="height: 24px; background: green">row</div>'.repeat(600);
        document.getElementById('draft').value = 'unsubmitted';
        window.drawingContext = document.getElementById('drawing').getContext('2d');
        drawingContext.fillStyle = '#ff0000';
        drawingContext.fillRect(0, 0, 1, 1);
        scrollTo(0, 300);
        'ready';
    "#;
    assert_eq!(
        tab.eval_blocking(script.to_owned(), timeout).as_deref(),
        Ok("ready")
    );
    let warm_job = tab.send_input(PageInput::Focus(true));
    wait_tab(&mut tab, &wake, |_, view| {
        view.and_then(|view| {
            (view.applied >= warm_job)
                .then_some(view.display_list)
                .flatten()
                .filter(|list| list.items.len() > 600)
        })
    });
    assert_eq!(
        tab.eval_blocking("scrollY".to_owned(), timeout).as_deref(),
        Ok("300")
    );
    let warm_bytes = box_cache_bytes(&tab);
    assert!(warm_bytes > 0);

    tab.set_visible(false);
    assert!(tab.toggle_background_freeze());
    wait_tab(&mut tab, &wake, |tab, _| {
        (tab.is_frozen() && tab.can_toggle_background_freeze()).then_some(())
    });
    assert!(!tab.can_discard_automatically());
    let frozen_bytes = box_cache_bytes(&tab);
    assert_eq!(frozen_bytes, 0);

    let resumed_at = Instant::now();
    tab.set_visible(true);
    let resumed_job = tab.send_input(PageInput::Focus(true));
    wait_tab(&mut tab, &wake, |_, view| {
        view.and_then(|view| {
            (view.applied >= resumed_job)
                .then_some(view.display_list)
                .flatten()
                .filter(|list| list.items.len() > 600)
        })
    });
    println!(
        "freeze fixture: box cache={warm_bytes}->{frozen_bytes} B, first rebuilt display list={:.2} ms",
        resumed_at.elapsed().as_secs_f64() * 1000.
    );
    assert_eq!(tab.generation(), generation);
    assert!(!tab.is_frozen());
    assert_eq!(
        tab.eval_blocking(
            "[marker.value, document.getElementById('draft').value, scrollY, drawingContext.getImageData(0, 0, 1, 1).data.join(','), events.join(',')].join('|')"
                .to_owned(),
            timeout,
        )
        .as_deref(),
        Ok("42|unsubmitted|300|255,0,0,255|freeze,resume")
    );
}

#[test]
fn a_fast_show_and_hide_does_not_use_the_previous_freeze_receipt() {
    let (mut tab, wake) = blank_tab();
    let generation = tab.generation();
    let timeout = Duration::from_secs(3);
    tab.set_visible(false);
    assert!(tab.toggle_background_freeze());
    let started = Instant::now();
    loop {
        let frozen = tab
            .with_guest_blocking(
                |guest| guest.memory_fields().contains(&("frozen", 1)),
                timeout,
            )
            .expect("read renderer freeze state without polling the tab");
        if frozen {
            break;
        }
        assert!(started.elapsed() < timeout, "renderer has not frozen");
    }
    tab.set_visible(true);
    tab.set_visible(false);
    tab.with_guest_blocking(|_| (), timeout)
        .expect("visibility commands applied");
    let _ = tab.poll();
    assert!(!tab.is_frozen());
    assert!(!tab.can_discard_automatically());
    assert!(tab.can_schedule_auto_discard());
    assert_eq!(tab.generation(), generation);

    assert!(tab.request_early_freeze());
    wait_tab(&mut tab, &wake, |tab, _| tab.is_frozen().then_some(()));
    assert!(tab.can_discard_automatically());
    assert!(tab.discard());
    tab.set_visible(true);
    assert_eq!(tab.generation(), generation + 1);
}

#[test]
fn an_open_background_channel_defers_tab_freezing() {
    let (mut tab, wake) = blank_tab();
    let timeout = Duration::from_secs(3);
    tab.eval_blocking(
        "window.bus = new BroadcastChannel('freeze-protection'); 'ready';".to_owned(),
        timeout,
    )
    .expect("create a broadcast channel");
    tab.set_visible(false);
    assert!(tab.toggle_background_freeze());
    wait_tab(&mut tab, &wake, |tab, _| {
        tab.can_toggle_background_freeze().then_some(())
    });
    assert!(!tab.is_frozen());
    assert!(!tab.can_discard_automatically());

    tab.set_visible(true);
    tab.eval_blocking("bus.close(); 'closed';".to_owned(), timeout)
        .expect("close the broadcast channel");
    tab.set_visible(false);
    assert!(tab.toggle_background_freeze());
    wait_tab(&mut tab, &wake, |tab, _| {
        (tab.is_frozen() && tab.can_toggle_background_freeze()).then_some(())
    });
    assert!(tab.toggle_background_freeze());
    wait_tab(&mut tab, &wake, |tab, _| {
        (!tab.is_frozen() && tab.can_toggle_background_freeze()).then_some(())
    });
    assert!(!tab.can_schedule_auto_discard());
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
