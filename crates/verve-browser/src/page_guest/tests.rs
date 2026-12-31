use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};

use verve_layout::HeadlessMeasurer;

use super::*;

mod downloads;
mod files;
mod forms;
mod idle_sweep;
mod navigation;

#[cfg(feature = "jit")]
use crate::sandbox::{
    TAB_JIT_MAX_COMPILED_FUNCS, TAB_JIT_MAX_LIVE_BYTES, TAB_JIT_MAX_TOTAL_BYTES, TAB_JIT_THRESHOLD,
};

fn start_test_server() -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("local addr");
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = match path {
                        "/profile" => {
                            if req
                                .lines()
                                .any(|line| line.eq_ignore_ascii_case("Cookie: sid=work"))
                            {
                                "<!doctype html><title>Work</title>"
                            } else {
                                "<!doctype html><title>Guest</title>"
                            }
                        }
                        "/page2" => {
                            "<!DOCTYPE html><html><head><title>Page Two</title></head><body><h1>Second</h1></body></html>"
                        }
                        _ => {
                            "<!DOCTYPE html><html><head><title>Page One</title></head><body><a id='go' href='/page2'>Next</a><script>window.__ok = (typeof process === 'undefined' && typeof require === 'undefined' && typeof Buffer === 'undefined'); document.title = window.__ok ? 'Sandbox OK' : 'Sandbox FAIL';</script></body></html>"
                        }
                    };
                    let cache = if path == "/profile" {
                        "Cache-Control: private, max-age=600\r\n"
                    } else {
                        ""
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n{cache}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), stop)
}

fn wait_until_loaded(tab: &mut TabSession, timeout: Duration) -> Vec<TabAction> {
    let start = Instant::now();
    let mut all_actions = Vec::new();
    while start.elapsed() < timeout {
        let (_view, actions) = tab.poll();
        all_actions.extend(actions);
        if !tab.is_loading() && tab.title() != "127.0.0.1" && !tab.title().is_empty() {
            return all_actions;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    all_actions
}

#[test]
fn profiles_isolate_http_and_dom_state_across_live_tabs() {
    let (base, stop) = start_test_server();
    let open = |id, cookies, path| {
        let mut tab = TabSession::new(TabInit {
            id,
            url: format!("{base}/{path}"),
            viewport: (800., 600., 1.),
            dark: false,
            visible: true,
            measurer: Arc::new(HeadlessMeasurer),
            cookies,
            remote_fonts: false,
            wake: Arc::new(|| {}),
        });
        wait_until_loaded(&mut tab, Duration::from_secs(5));
        tab
    };
    let eval = |tab: &TabSession, script: &str| {
        tab.eval_blocking(script.to_owned(), Duration::from_secs(2))
            .expect("storage script")
    };

    let work = BrowserCookies::new();
    let mut first = open(1, work.clone(), "");
    assert_eq!(first.title(), "Sandbox OK");
    eval(
        &first,
        "document.cookie = 'sid=work; Path=/'; localStorage.account = 'team'; sessionStorage.setItem('tab', 'one')",
    );
    let second = open(2, work, "profile");
    let personal = open(3, BrowserCookies::new(), "profile");
    assert_eq!(second.title(), "Work");
    assert_eq!(personal.title(), "Guest");
    let state = "[document.cookie, localStorage.getItem('account'), sessionStorage.tab].join('|')";
    assert_eq!(eval(&second, state), "sid=work|team|");
    assert_eq!(eval(&personal, state), "||");
    eval(&personal, "localStorage.account = 'me'");
    eval(&second, "localStorage.setItem('account', 'updated')");
    assert_eq!(eval(&first, state), "sid=work|updated|one");
    first.reload();
    wait_until_loaded(&mut first, Duration::from_secs(5));
    assert_eq!(eval(&first, state), "sid=work|updated|one");
    eval(&first, "localStorage.clear()");
    assert_eq!(eval(&second, state), "sid=work||");
    assert_eq!(eval(&personal, state), "|me|");
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn loads_http_enforces_zero_trust_sandbox_and_navigates_history() {
    let (base, stop) = start_test_server();
    let mut tab = TabSession::new(TabInit {
        id: 1,
        url: format!("{base}/"),
        viewport: (1024., 720., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });

    wait_until_loaded(&mut tab, Duration::from_secs(5));
    assert_eq!(tab.title(), "Sandbox OK");
    assert!(!tab.can_back());
    assert!(!tab.can_forward());

    // Navigate to page 2 and verify back/forward history.
    tab.navigate(format!("{base}/page2"), false);
    wait_until_loaded(&mut tab, Duration::from_secs(5));
    assert_eq!(tab.title(), "Page Two");
    assert!(tab.can_back());
    assert!(!tab.can_forward());

    assert!(tab.back());
    wait_until_loaded(&mut tab, Duration::from_secs(5));
    assert_eq!(tab.title(), "Sandbox OK");
    assert!(tab.can_forward());

    assert!(tab.forward());
    wait_until_loaded(&mut tab, Duration::from_secs(5));
    assert_eq!(tab.title(), "Page Two");

    // Trigger window.open from page script and confirm TabAction::OpenTab arrives.
    let _ = tab.eval_blocking(
        "window.open('https://example.com', '_blank'); 'ok'".into(),
        Duration::from_secs(2),
    );
    let mut opened = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && opened.is_none() {
        let (_, actions) = tab.poll();
        for action in actions {
            if let TabAction::OpenTab { url, opening } = action {
                assert!(
                    !opening.source.user_activated,
                    "script window.open without gesture must not carry activation"
                );
                opened = Some(url);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(opened.as_deref(), Some("https://example.com/"));

    stop.store(true, Ordering::Relaxed);
}

#[test]
fn background_hibernation_releases_layout_and_preserves_js_state() {
    let mut guest = WebPageGuest::new(PageConfig {
        viewport: (800., 600.),
        scale: 1.,
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        frame_waker: None,
        live_videos: None,
    });
    guest.load_url(START_URL);
    guest.tick();
    assert!(
        guest.publish(1, true).is_some(),
        "foreground tab publishes a painted view"
    );
    assert_eq!(
        guest
            .eval_string("window.__kept = 'alive'; window.__kept")
            .expect("js runs"),
        "alive"
    );

    // Background the tab: no frames are published while hidden.
    guest.apply_input(PageInput::Visibility(false));
    assert!(guest.publish(2, true).is_none());

    // Fast-forward past the hibernation threshold and tick.
    guest.lifecycle.hidden_since = Some(Instant::now() - HIBERNATE_DELAY - Duration::from_secs(1));
    guest.tick();
    assert!(
        guest.lifecycle.hibernated,
        "background tab should hibernate when due"
    );

    // JS heap state stays intact across hibernation.
    assert_eq!(
        guest.eval_string("window.__kept").expect("js state intact"),
        "alive"
    );

    // Returning to foreground clears hibernation and republishes a fresh view.
    guest.apply_input(PageInput::Visibility(true));
    assert!(!guest.lifecycle.hibernated);
    let restored = guest.publish(3, false);
    assert!(
        restored
            .as_ref()
            .and_then(|v| v.display_list.as_ref())
            .is_some_and(|list| !list.items.is_empty()),
        "foreground tab rebuilds its display list after hibernation"
    );
}

pub(super) fn test_config(viewport: (f32, f32)) -> PageConfig {
    PageConfig {
        viewport,
        scale: 1.,
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        frame_waker: None,
        live_videos: None,
    }
}

#[test]
fn unsupported_media_backend_settles_video_errors_instead_of_hanging() {
    let mut guest = WebPageGuest::new_with_media(
        test_config((800., 600.)),
        Box::new(verve_page::UnsupportedMedia::new()),
    );
    guest.load_url(START_URL);
    guest
        .eval_string(
            r#"
                window.__res = 'pending';
                window.__v = document.createElement('video');
                __v.muted = true;
                __v.src = 'https://example.com/movie.mp4';
                document.body.append(__v);
                __v.play().then(() => window.__res = 'ok', e => window.__res = e.name);
                'started'
                "#,
        )
        .expect("evals");
    guest.tick();
    let status = guest
        .eval_string("[window.__res, __v.networkState, __v.error ? __v.error.code : 0].join('|')")
        .expect("reads status");
    assert_eq!(status, "NotSupportedError|3|4");
}

#[test]
fn mock_media_backend_drives_autoplay_and_source_fallback_in_browser_guest() {
    let mock = verve_page::MockMediaBackend::new().with_source(
        "https://media.test/clip.mp4",
        verve_page::MockSource::Ready {
            duration: 5.0,
            width: 64,
            height: 36,
            seekable: true,
            bgra: [0, 0, 255, 255],
        },
    );
    let mut guest = WebPageGuest::new_with_media(test_config((800., 600.)), Box::new(mock));
    guest.load_url(START_URL);
    guest
        .eval_string(
            r#"
                window.__v = document.createElement('video');
                __v.muted = true;
                __v.autoplay = true;
                const s = document.createElement('source');
                s.src = 'https://media.test/clip.mp4';
                s.type = 'video/mp4';
                __v.append(s);
                document.body.append(__v);
                'ok'
                "#,
        )
        .expect("evals");
    guest.tick();
    let status = guest
        .eval_string("[__v.paused, __v.readyState, __v.videoWidth, __v.videoHeight].join('|')")
        .expect("reads status");
    assert_eq!(status, "false|3|64|36");
}

#[test]
fn mock_video_frames_update_independently_of_display_list_revision() {
    let mock = verve_page::MockMediaBackend::new().with_source(
        "https://media.test/clip.mp4",
        verve_page::MockSource::Ready {
            duration: 5.0,
            width: 40,
            height: 20,
            seekable: true,
            bgra: [255, 0, 0, 255],
        },
    );
    let mut guest = WebPageGuest::new_with_media(test_config((200., 100.)), Box::new(mock));
    guest.document.load_html(
            &mut guest.runtime,
            "https://media.test/",
            r#"<!doctype html><style>html,body{margin:0}video{display:block}</style><video id="v" width="80" height="40" src="https://media.test/clip.mp4"></video>"#,
        );
    guest.tick();
    let view1 = guest.publish(1, true).expect("initial view");
    let list1 = view1.display_list.as_ref().expect("display list");
    let (&node, frame1) = view1.videos.iter().next().expect("initial video frame");
    assert_eq!(frame1.seq, 1);
    let shot1 = verve_webview::screenshot::render_with_videos(
        list1,
        &view1.images,
        &view1.videos,
        (100, 60),
        Some([1.; 4]),
        &|_| None,
    )
    .expect("shot1");
    let p1 = shot1.pixel(10, 10).expect("pixel");
    assert_eq!(
        [p1.red(), p1.green(), p1.blue(), p1.alpha()],
        [0, 0, 255, 255]
    );

    // Seeking produces a newer video frame without bumping DisplayList::revision.
    guest
        .eval_string("document.getElementById('v').currentTime = 2.0; 'ok'")
        .expect("seek");
    guest.tick();
    let view2 = guest.publish(2, false).expect("updated video view");
    let list2 = view2.display_list.as_ref().expect("display list");
    let frame2 = view2.videos.get(node).expect("updated frame");
    assert!(frame2.seq > frame1.seq);
    assert_eq!(
        list2.revision, list1.revision,
        "video frame change must not rebuild DisplayList"
    );
    assert_ne!(frame2.pixels.as_ref(), frame1.pixels.as_ref());
}

#[cfg(windows)]
#[test]
fn native_media_backend_decodes_data_wav_in_browser_guest() {
    let mut guest = WebPageGuest::new(PageConfig {
        viewport: (400., 200.),
        scale: 1.,
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        frame_waker: None,
        live_videos: None,
    });
    let can_mp4 = guest
        .eval_string("document.createElement('video').canPlayType('video/mp4')")
        .expect("canPlayType");
    if can_mp4.is_empty() {
        return;
    }
    // Build a valid 200ms 16kHz 16-bit mono PCM WAV in JS and load it via data: URL.
    guest.document.load_html(
        &mut guest.runtime,
        "https://media.test/",
        r#"<!doctype html><audio id="a" muted></audio>"#,
    );
    guest
            .eval_string(
                r#"
                const sr = 16000, n = 3200, dataBytes = n * 2;
                const buf = new ArrayBuffer(44 + dataBytes);
                const v = new DataView(buf);
                const w = (o, s) => { for (let i = 0; i < s.length; i++) v.setUint8(o + i, s.charCodeAt(i)); };
                w(0, 'RIFF'); v.setUint32(4, 36 + dataBytes, true); w(8, 'WAVE');
                w(12, 'fmt '); v.setUint32(16, 16, true); v.setUint16(20, 1, true);
                v.setUint16(22, 1, true); v.setUint32(24, sr, true);
                v.setUint32(28, sr * 2, true); v.setUint16(32, 2, true); v.setUint16(34, 16, true);
                w(36, 'data'); v.setUint32(40, dataBytes, true);
                let bin = '';
                const bytes = new Uint8Array(buf);
                for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
                const a = document.getElementById('a');
                a.src = 'data:audio/wav;base64,' + btoa(bin);
                'ok'
                "#,
            )
            .expect("creates wav");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while Instant::now() < deadline {
        guest.tick();
        if guest
            .eval_string("document.getElementById('a').readyState >= 2")
            .as_deref()
            == Ok("true")
        {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        ready,
        "native Windows MF backend should decode data:audio/wav"
    );
    let dur: f64 = guest
        .eval_string("document.getElementById('a').duration")
        .expect("duration")
        .parse()
        .expect("f64");
    assert!(dur > 0.1 && dur < 0.5, "duration={dur}");
}

fn click_node(g: &mut WebPageGuest, node: verve_dom::NodeId, x: f32, y: f32) {
    let p = verve_dom::Pointer {
        x,
        y,
        button: 0,
        buttons: 1,
        ..Default::default()
    };
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Down,
        pointer: p,
        target: Some(node),
    });
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Up,
        pointer: verve_dom::Pointer { buttons: 0, ..p },
        target: Some(node),
    });
    g.tick();
}

fn press_key_once(g: &mut WebPageGuest, key: &str) {
    g.apply_input(PageInput::Key {
        down: true,
        key: verve_dom::Key {
            key: key.into(),
            code: key.into(),
            ..Default::default()
        },
    });
    g.tick();
}

fn drag_node(g: &mut WebPageGuest, node: verve_dom::NodeId, from: (f32, f32), to_x: f32) {
    let p = verve_dom::Pointer {
        x: from.0,
        y: from.1,
        button: 0,
        buttons: 1,
        ..Default::default()
    };
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Down,
        pointer: p,
        target: Some(node),
    });
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Move,
        pointer: verve_dom::Pointer { x: to_x, ..p },
        target: Some(node),
    });
    g.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Up,
        pointer: verve_dom::Pointer {
            x: to_x,
            buttons: 0,
            ..p
        },
        target: Some(node),
    });
    g.tick();
}

#[test]
fn built_in_media_controls_play_seek_drag_mute_and_keyboard_work_end_to_end() {
    let mock = verve_page::MockMediaBackend::new().with_source(
        "https://media.test/movie.mp4",
        verve_page::MockSource::Ready {
            duration: 10.0,
            width: 300,
            height: 150,
            seekable: true,
            bgra: [255, 0, 0, 255],
        },
    );
    let mut guest = WebPageGuest::new_with_media(test_config((400., 300.)), Box::new(mock));
    guest.document.load_html(
            &mut guest.runtime,
            "https://media.test/",
            r#"<!doctype html><style>html,body{margin:0}video{display:block}</style><video id="v" controls width="300" height="150" src="https://media.test/movie.mp4"></video><script>window.v = document.getElementById('v');</script>"#,
        );
    guest.tick();
    let view = guest.publish(1, true).expect("initial view");
    let list = view.display_list.as_ref().expect("list");
    let (&node, _) = view.videos.iter().next().expect("video frame");
    let bar = verve_dom::MediaBarLayout::compute(verve_dom::Rect::new(0., 0., 300., 150.), true);

    click_node(&mut guest, node, bar.play_btn.x + 6., bar.play_btn.y + 6.);
    assert_eq!(guest.eval_string("v.paused").as_deref(), Ok("false"));

    let mid_x = bar.seek_track.x + bar.seek_track.width * 0.5;
    let mid_y = bar.seek_track.y + bar.seek_track.height * 0.5;
    drag_node(&mut guest, node, (bar.seek_track.x + 12., mid_y), mid_x);
    let t: f64 = guest
        .eval_string("v.currentTime")
        .expect("t")
        .parse()
        .expect("f64");
    assert!((4.0..=6.0).contains(&t), "seeked time={t}");

    click_node(&mut guest, node, bar.mute_btn.x + 6., bar.mute_btn.y + 6.);
    assert_eq!(guest.eval_string("v.muted").as_deref(), Ok("true"));
    press_key_once(&mut guest, " ");
    assert_eq!(guest.eval_string("v.paused").as_deref(), Ok("true"));
    press_key_once(&mut guest, "m");
    assert_eq!(guest.eval_string("v.muted").as_deref(), Ok("false"));

    let shot = verve_webview::screenshot::render_with_videos(
        list,
        &view.images,
        &view.videos,
        (300, 150),
        Some([1.; 4]),
        &|_| None,
    )
    .expect("screenshot");
    let top = shot.pixel(150, 20).expect("top");
    assert_eq!([top.red(), top.green(), top.blue()], [0, 0, 255]);
    let bottom = shot.pixel(150, 145).expect("bottom bar");
    assert!(
        bottom.blue() < 80,
        "control bar should darken bottom: {bottom:?}"
    );
}

pub(super) fn headless_guest(visible: bool) -> WebPageGuest {
    WebPageGuest::new(PageConfig {
        visible,
        ..test_config((800., 600.))
    })
}

fn eval(guest: &mut WebPageGuest, script: &str) -> String {
    guest.eval_string(script).expect("script runs")
}

#[test]
fn form_draft_tracks_changes_to_defaults_and_skips_detached_controls() {
    let mut guest = headless_guest(true);
    guest.document.load_html(
        &mut guest.runtime,
        "https://page.test/",
        "<input id=c type=checkbox checked><input id=t value=base><select><option>A</option><option>B</option></select>",
    );
    guest.tick();
    eval(
        &mut guest,
        "window.c = document.getElementById('c'); window.t = document.getElementById('t'); window.s = document.querySelector('select'); 'ok'",
    );
    assert!(!guest.document.dom().has_form_draft());
    for (script, dirty) in [
        ("c.checked = false", true),
        ("c.checked = true", false),
        ("s.selectedIndex = 1", true),
        ("s.selectedIndex = 0", false),
        ("t.value = 'draft'", true),
        ("t.remove(); 'ok'", false),
    ] {
        eval(&mut guest, script);
        assert_eq!(guest.document.dom().has_form_draft(), dirty, "{script}");
    }
}

#[test]
fn freeze_events_hold_local_tasks_and_resume_the_document_tree() {
    let mut guest = headless_guest(true);
    guest.document.load_html(
        &mut guest.runtime,
        "https://page.test/",
        "<!doctype html><input id=field value=initial>",
    );
    guest.tick();
    eval(
        &mut guest,
        r#"
        window.freezeLog = [];
        const record = (where, event) => freezeLog.push(
            [where, event.type, event.isTrusted, event.bubbles,
             event.cancelable, event.composed].join(':'));
        const frame = document.createElement('iframe');
        document.body.appendChild(frame);
        const child = frame.contentWindow.document;
        child.addEventListener('freeze', event => record('child', event));
        child.addEventListener('resume', event => record('child', event));
        const removed = document.createElement('iframe');
        document.body.appendChild(removed);
        removed.contentWindow.document.addEventListener('freeze', () => freezeLog.push('removed'));
        window.channel = new MessageChannel();
        channel.port1.onmessage = () => freezeLog.push('message');
        document.addEventListener('freeze', event => {
            record('top', event);
            removed.remove();
            document.title = 'frozen title';
            requestAnimationFrame(() => freezeLog.push('frame'));
            Promise.resolve().then(() => freezeLog.push('microtask'));
            setTimeout(() => freezeLog.push('timer'), 0);
            channel.port2.postMessage('queued');
        });
        document.addEventListener('resume', event => record('top', event));
        document.getElementById('field').value = 'retained';
        'ok'
        "#,
    );
    guest.set_tab_visibility(false, 7);
    guest.set_manual_freeze(true);
    guest.tick();
    assert!(guest.lifecycle.frozen);
    assert!(guest.pending_events.windows(2).any(|pair| matches!(
        pair,
        [
            TabEvent::FormDraft { epoch: 7 },
            TabEvent::FreezeChanged {
                epoch: 7,
                frozen: true
            }
        ]
    )));
    assert!(!guest.needs_idle_poll());
    assert_eq!(guest.next_due(), None);
    assert!(guest.eval_string("freezeLog.join(',')").is_err());
    guest.tick();
    assert!(guest.publish(1, true).is_none());

    guest.set_tab_visibility(true, 8);
    guest.apply_input(PageInput::Frame { now: 0. });
    guest.tick();
    assert!(guest.publish(2, true).is_some());
    assert_eq!(
        eval(&mut guest, "freezeLog.join(',')"),
        "top:freeze:true:false:false:false,child:freeze:true:false:false:false,\
         microtask,top:resume:true:false:false:false,child:resume:true:false:false:false"
            .replace(" ", "")
    );
    assert_eq!(
        eval(&mut guest, "document.getElementById('field').value"),
        "retained"
    );
    assert_eq!(eval(&mut guest, "document.title"), "frozen title");
    guest.tick();
    guest.apply_input(PageInput::Frame { now: 0. });
    let log = eval(&mut guest, "freezeLog.join(',')");
    assert_eq!(log.matches("top:freeze:").count(), 1);
    assert_eq!(log.matches("child:freeze:").count(), 1);
    assert!(log.contains("timer"));
    assert!(log.contains("message"));
    assert!(log.contains("frame"));
}

// 这里验证正常内存压力下的延迟回收。测试进程还持有其它用例的分配，
// 用它的 RSS 判断单个文档会误触发紧急休眠，跳过本应验证的等待期。
fn tick_without_memory_pressure(guest: &mut WebPageGuest) {
    guest.tick_with_memory_check(|_| verve_page::memory::Pressure::Normal);
}

#[test]
fn ordinary_show_publishes_before_timers_and_due_cleanup_without_losing_frames() {
    let mut guest = headless_guest(true);
    guest.set_tab_visibility(false, 1);
    eval(
        &mut guest,
        r#"
        window.log = [];
        document.addEventListener('visibilitychange', () => {
            log.push(document.visibilityState);
            Promise.resolve().then(() => log.push('micro'));
        });
        setTimeout(() => log.push('timer'), 0);
        requestAnimationFrame(() => log.push('frame'));
        'ok'
        "#,
    );
    guest.set_tab_visibility(true, 2);
    guest.apply_input(PageInput::Frame { now: 0. });
    assert_eq!(eval(&mut guest, "log.join()"), "visible,micro,frame");
    // 让页面持续请求帧，切回时加载后第二次清理已经到期。
    eval(&mut guest, "requestAnimationFrame(() => {}); 'ok'");
    let now = Instant::now();
    guest.lifecycle.load_finished_at = Some(now - Duration::from_secs(7));
    guest.lifecycle.last_sweep = now;
    guest.lifecycle.post_load_stage = 1;
    tick_without_memory_pressure(&mut guest);
    assert!(guest.publish(1, true).is_some());
    assert_eq!(eval(&mut guest, "log.join()"), "visible,micro,frame");
    assert_eq!(guest.lifecycle.post_load_stage, 1);
    assert_eq!(guest.next_due(), Some(Duration::ZERO));

    // 重复可见命令不能续期，旧隐藏命令也不能覆盖本次切回。
    guest.set_tab_visibility(true, 2);
    guest.set_tab_visibility(false, 1);
    tick_without_memory_pressure(&mut guest);
    assert_eq!(eval(&mut guest, "log.join()"), "visible,micro,frame,timer");
    assert_eq!(guest.lifecycle.post_load_stage, 1);
    assert_eq!(guest.periodic_sweep_due(now), Some(Duration::from_secs(1)));
    guest.maybe_idle_sweep(now + Duration::from_secs(1));
    assert_eq!(guest.lifecycle.post_load_stage, 2);
}

#[test]
fn hidden_wake_does_not_replay_expired_post_load_gc_after_hibernation() {
    let mut guest = headless_guest(true);
    guest.set_tab_visibility(false, 1);
    let now = Instant::now();
    guest.lifecycle.hidden_since = Some(now - HIBERNATE_DELAY);
    guest.lifecycle.load_finished_at = Some(now - Duration::from_secs(7));
    guest.lifecycle.post_load_stage = 1;
    guest.maybe_idle_sweep(now);
    assert!(guest.lifecycle.hibernated);
    let previous = guest.runtime.heap_stats().full_collections;
    let after = guest.lifecycle.last_sweep;
    assert_eq!(
        guest.periodic_sweep_due(after),
        Some(Duration::from_secs(6))
    );
    guest.maybe_idle_sweep(after);
    assert_eq!(guest.runtime.heap_stats().full_collections, previous);
    assert_eq!(guest.lifecycle.post_load_stage, 1);
    guest.lifecycle.last_sweep = Instant::now() - Duration::from_secs(6);
    guest.maybe_idle_sweep(Instant::now());
    assert!(guest.runtime.heap_stats().full_collections > previous);
    let last = guest.lifecycle.last_sweep;
    guest.set_tab_visibility(true, 2);
    assert_eq!(guest.lifecycle.post_load_stage, 2);
    assert_eq!(guest.lifecycle.last_sweep, last);
    eval(&mut guest, "requestAnimationFrame(() => {}); 'ok'");
    // 11 秒的第三次清理仍按原加载时刻到期。
    guest.maybe_idle_sweep(now + Duration::from_secs(3));
    assert_eq!(guest.lifecycle.post_load_stage, 2);
    guest.maybe_idle_sweep(now + Duration::from_secs(4));
    assert_eq!(guest.lifecycle.post_load_stage, 3);
}

#[test]
fn resume_consumes_overdue_startup_sweeps_only_after_real_hibernation() {
    for deep_sleep in [false, true] {
        let mut guest = headless_guest(true);
        guest.set_tab_visibility(false, 1);
        let now = Instant::now();
        guest.lifecycle.load_finished_at = Some(now - Duration::from_secs(12));
        if deep_sleep {
            guest.lifecycle.hidden_since = Some(now - HIBERNATE_DELAY);
            guest.maybe_idle_sweep(now);
            assert!(guest.lifecycle.hibernated);
        }
        let previous = guest.runtime.heap_stats().full_collections;
        let last = Instant::now() - Duration::from_secs(1);
        guest.lifecycle.last_sweep = last;
        guest.set_tab_visibility(true, 2);
        assert_eq!(
            guest.lifecycle.post_load_stage,
            if deep_sleep { 3 } else { 0 }
        );
        eval(&mut guest, "requestAnimationFrame(() => {}); 'ok'");
        guest.maybe_idle_sweep(Instant::now());
        if deep_sleep {
            assert_eq!(guest.runtime.heap_stats().full_collections, previous);
            assert_eq!(guest.lifecycle.last_sweep, last);
            guest.maybe_idle_sweep(last + Duration::from_secs(6));
        }
        assert!(guest.runtime.heap_stats().full_collections > previous);
    }
}

#[test]
fn idle_page_collects_once_and_rearms_after_input() {
    let mut guest = headless_guest(true);
    let now = Instant::now();
    guest.lifecycle.idle = verve_page::IdleSweep::new(now - Duration::from_secs(3));
    let before = guest.runtime.heap_stats().full_collections;
    guest.maybe_idle_sweep(now);
    assert_eq!(guest.runtime.heap_stats().full_collections, before + 1);
    assert!(!guest.lifecycle.idle.pending());
    guest.maybe_idle_sweep(now);
    assert_eq!(guest.runtime.heap_stats().full_collections, before + 1);
    guest.note_activity();
    assert!(guest.lifecycle.idle.pending());
    guest.maybe_idle_sweep(now);
    assert_eq!(guest.runtime.heap_stats().full_collections, before + 1);
}

#[test]
fn automatic_freeze_rechecks_external_work_started_by_the_freeze_event() {
    let mut guest = headless_guest(true);
    eval(
        &mut guest,
        "window.lifecycleEvents = [];
         document.onfreeze = () => {
           lifecycleEvents.push('freeze');
           window.bus = new BroadcastChannel('freeze-protection');
         };
         document.onresume = () => lifecycleEvents.push('resume');",
    );
    let hidden_at = Instant::now();
    guest.set_tab_visibility(false, 9);
    assert!(guest.lifecycle.freeze_due.expect("freeze deadline") >= hidden_at + AUTO_FREEZE_DELAY);

    guest.lifecycle.freeze_due = Some(Instant::now());
    guest.tick();
    assert!(!guest.lifecycle.frozen);
    assert!(
        !guest
            .pending_events
            .iter()
            .any(|event| matches!(event, TabEvent::FreezeChanged { frozen: true, .. }))
    );
    assert_eq!(
        eval(&mut guest, "lifecycleEvents.join(',')"),
        "freeze,resume"
    );
    guest.tick();
    assert_eq!(
        eval(&mut guest, "lifecycleEvents.join(',')"),
        "freeze,resume"
    );

    eval(&mut guest, "bus.close(); document.onfreeze = null;");
    guest.request_early_freeze();
    assert_eq!(
        guest.lifecycle.freeze_due,
        guest.lifecycle.freeze_retry_after
    );
    guest.lifecycle.freeze_due = Some(Instant::now());
    guest.tick();
    assert!(guest.lifecycle.frozen);
}

#[test]
fn active_muted_media_blocks_manual_freeze() {
    let mock = verve_page::MockMediaBackend::new().with_source(
        "https://media.test/clip.mp4",
        verve_page::MockSource::Ready {
            duration: 5.0,
            width: 40,
            height: 20,
            seekable: true,
            bgra: [255, 0, 0, 255],
        },
    );
    let mut guest = WebPageGuest::new_with_media(test_config((200., 100.)), Box::new(mock));
    guest.document.load_html(
        &mut guest.runtime,
        "https://media.test/",
        r#"<!doctype html><video id="v" src="https://media.test/clip.mp4"></video>"#,
    );
    for _ in 0..3 {
        guest.tick();
    }
    eval(
        &mut guest,
        "window.video = document.getElementById('v'); video.muted = true; video.play(); 'ok'",
    );
    for _ in 0..3 {
        guest.tick();
    }
    assert!(!guest.document.media_audible());
    assert!(guest.document.media_blocks_freeze());
    guest.set_tab_visibility(false, 4);
    guest.set_manual_freeze(true);
    guest.tick();
    assert!(!guest.lifecycle.frozen);
    assert!(guest.pending_events.iter().any(|event| matches!(
        event,
        TabEvent::ManualFreezeResult {
            epoch: 4,
            accepted: false
        }
    )));
    assert!(guest.lifecycle.freeze_retry_after.is_some());
}

#[test]
fn hidden_pages_hold_resize_observations_until_shown() {
    let mut guest = headless_guest(true);
    guest.document.load_html(
            &mut guest.runtime,
            "https://page.test/",
            "<!doctype html><div id=box style='width:100px;height:20px'></div><script>             window.__calls = 0;             new ResizeObserver(() => { window.__calls++; })               .observe(document.getElementById('box'));</script>",
        );
    guest.tick();
    assert!(guest.publish(1, true).is_some());
    guest.tick();
    assert_eq!(
        eval(&mut guest, "String(__calls)"),
        "1",
        "first observation"
    );

    guest.apply_input(PageInput::Visibility(false));
    eval(
        &mut guest,
        "document.getElementById('box').style.width = '200px'; 'ok'",
    );
    let uses = guest.layout.uses();
    for _ in 0..3 {
        guest.tick();
    }
    assert_eq!(
        eval(&mut guest, "String(__calls)"),
        "1",
        "held while hidden"
    );
    assert_eq!(
        guest.layout.uses(),
        uses,
        "a hidden tab is not laid out every beat"
    );

    guest.apply_input(PageInput::Visibility(true));
    assert!(guest.publish(2, true).is_some());
    guest.tick();
    assert_eq!(
        eval(&mut guest, "String(__calls)"),
        "2",
        "delivered once shown"
    );
}

#[cfg(feature = "renderer-process")]
#[test]
fn renderer_coalesces_hidden_idle_sweep_with_first_early_hibernation() {
    let mut guest = headless_guest(true);
    guest.lifecycle.release_hidden_early = true;
    guest.set_tab_visibility(false, 1);
    let now = Instant::now();
    // 将隐藏时间固定在计时起点，避免测试线程被抢占时错过短暂的等待窗口。
    guest.lifecycle.hidden_since = Some(now + Duration::from_secs(5));
    guest.note_activity();
    let before = guest.runtime.heap_stats().full_collections;
    assert_eq!(guest.next_due(), Some(Duration::from_millis(80)));
    guest.maybe_idle_sweep(now);
    assert_eq!(guest.runtime.heap_stats().full_collections, before);
    assert!(guest.lifecycle.idle.pending());
    assert_eq!(guest.next_due(), Some(Duration::from_millis(80)));

    guest.lifecycle.hidden_since = Some(now - Duration::from_millis(80));
    assert_eq!(guest.next_due(), Some(Duration::ZERO));
    guest.maybe_idle_sweep(now);
    assert!(guest.lifecycle.hibernated && !guest.lifecycle.idle.pending());
    assert!(guest.runtime.heap_stats().full_collections > before);

    // 后台脚本重新活动后仍可立即执行普通清理。
    guest.note_activity();
    assert_eq!(guest.next_due(), Some(Duration::ZERO));
    guest.maybe_idle_sweep(now);
    assert!(!guest.lifecycle.idle.pending());
}

#[cfg(feature = "renderer-process")]
#[test]
fn rapid_tab_returns_keep_layout_temporarily_and_honor_background_edits() {
    let mut guest = headless_guest(true);
    guest.lifecycle.release_hidden_early = true;
    guest.document.load_html(
        &mut guest.runtime,
        "https://page.test/",
        "<!doctype html><div id=box style='width:100px'>edit</div>",
    );
    tick_without_memory_pressure(&mut guest);
    assert!(guest.publish(1, true).is_some());
    guest.set_tab_visibility(false, 1);
    guest.set_tab_visibility(true, 2);
    guest.set_tab_visibility(false, 3);
    guest.lifecycle.hidden_since = Some(Instant::now() - Duration::from_millis(250));
    let before = guest.runtime.heap_stats().full_collections;
    tick_without_memory_pressure(&mut guest);
    assert!(!guest.lifecycle.hibernated);
    assert!(guest.layout.holds_layout());
    assert_eq!(guest.runtime.heap_stats().full_collections, before);
    assert_eq!(guest.periodic_sweep_due(Instant::now()), None);
    assert!(guest.hibernate_due().is_some_and(|d| !d.is_zero()));
    eval(
        &mut guest,
        "document.getElementById('box').style.width = '180px'; 'ok'",
    );
    guest.set_tab_visibility(true, 4);
    assert!(guest.publish(2, false).is_some());
    assert_eq!(
        eval(
            &mut guest,
            "String(document.getElementById('box').offsetWidth)"
        ),
        "180"
    );
    guest.set_tab_visibility(false, 5);
    guest.lifecycle.hidden_since = Some(Instant::now() - Duration::from_secs(3));
    tick_without_memory_pressure(&mut guest);
    assert!(guest.lifecycle.hibernated && !guest.layout.holds_layout());
    assert!(guest.runtime.heap_stats().full_collections > before);
    assert!(!guest.lifecycle.idle.switching());
}

#[cfg(feature = "renderer-process")]
#[test]
fn renderer_releases_hidden_layout_early_without_freezing_the_document() {
    let mut guest = headless_guest(true);
    guest.lifecycle.release_hidden_early = true;
    guest.document.load_html(
        &mut guest.runtime,
        "https://page.test/",
        "<!doctype html><input id=draft style='width:160px'>",
    );
    guest.tick();
    assert!(guest.publish(1, true).is_some());
    eval(
        &mut guest,
        "document.getElementById('draft').value = 'kept'",
    );
    guest.apply_input(PageInput::Visibility(false));
    guest.lifecycle.hidden_since = Some(Instant::now() - Duration::from_millis(250));
    guest.tick();
    assert!(guest.lifecycle.hibernated && !guest.lifecycle.frozen);
    assert!(!guest.layout.holds_layout());
    assert_eq!(
        eval(
            &mut guest,
            "String(document.getElementById('draft').offsetWidth > 0)"
        ),
        "true"
    );
    guest.tick();
    assert!(
        guest
            .hibernate_due()
            .is_some_and(|delay| delay > Duration::from_secs(1))
    );
    guest.apply_input(PageInput::Visibility(true));
    assert!(!guest.lifecycle.hibernated);
    assert!(guest.publish(2, false).is_some());
    assert_eq!(
        eval(&mut guest, "document.getElementById('draft').value"),
        "kept"
    );
}

#[test]
fn a_layout_a_hidden_script_brings_back_is_released_again_once_quiet() {
    let mut guest = headless_guest(true);
    guest.document.load_html(
        &mut guest.runtime,
        "https://page.test/",
        "<!doctype html><div id=box style='width:100px;height:20px'></div>",
    );
    guest.tick();
    assert!(guest.publish(1, true).is_some());
    guest.apply_input(PageInput::Visibility(false));
    guest.lifecycle.hidden_since = Some(Instant::now() - HIBERNATE_DELAY - Duration::from_secs(1));
    guest.tick();
    assert!(guest.lifecycle.hibernated);
    assert!(!guest.layout.holds_layout());
    assert_eq!(guest.hibernate_due(), None, "nothing left to release");

    // A background script reads geometry: the page is laid out again to answer it.
    let width = "String(document.getElementById('box').offsetWidth)";
    assert_eq!(eval(&mut guest, width), "100");
    assert!(guest.layout.holds_layout());
    guest.tick();
    assert!(guest.layout.holds_layout(), "kept while it is being used");
    assert!(guest.hibernate_due().is_some_and(|due| !due.is_zero()));

    // Unused for the hibernation delay: let go again; geometry still answers after.
    guest.lifecycle.layout_used_at = Instant::now() - HIBERNATE_DELAY - Duration::from_secs(1);
    guest.tick();
    assert!(!guest.layout.holds_layout());
    assert_eq!(eval(&mut guest, width), "100");
}

#[test]
fn a_discarded_tab_loads_again_when_shown_and_typed_tabs_are_kept() {
    let mut tab = TabSession::new(TabInit {
        id: 7,
        url: START_URL.to_owned(),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });
    let wait = Duration::from_secs(10);
    let mark = "window.__mark = 'kept'; window.__mark";
    assert_eq!(tab.eval_blocking(mark.into(), wait).as_deref(), Ok("kept"));
    assert!(!tab.can_discard(), "a shown tab stays");

    tab.set_visible(false);
    assert!(tab.can_discard());
    let generation = tab.generation();
    assert!(tab.discard());
    assert!(tab.is_discarded());
    assert!(!tab.discard(), "already discarded");
    assert!(tab.eval_blocking("1".into(), wait).is_err(), "no page left");
    assert_eq!(tab.url(), START_URL);

    tab.set_visible(true);
    assert!(!tab.is_discarded());
    assert_eq!(tab.generation(), generation + 1, "a new document");
    assert_eq!(tab.url(), START_URL);
    let fresh = tab.eval_blocking("String(window.__mark)".into(), wait);
    assert_eq!(fresh.as_deref(), Ok("undefined"), "loaded afresh");

    // What the person typed would be lost with the page: such a tab is kept.
    tab.send_input(PageInput::Text("x".into()));
    tab.set_visible(false);
    assert!(!tab.can_discard());
    assert!(!tab.discard());
}

#[test]
fn audible_playback_keeps_the_tab_alive_and_muting_lets_it_go() {
    let mock = verve_page::MockMediaBackend::new().with_source(
        "https://media.test/clip.mp4",
        verve_page::MockSource::Ready {
            duration: 5.0,
            width: 40,
            height: 20,
            seekable: true,
            bgra: [255, 0, 0, 255],
        },
    );
    let mut guest = WebPageGuest::new_with_media(test_config((200., 100.)), Box::new(mock));
    guest.document.load_html(
        &mut guest.runtime,
        "https://media.test/",
        r#"<!doctype html><video id="v" src="https://media.test/clip.mp4"></video>"#,
    );
    let keep_alive = |guest: &mut WebPageGuest| {
        for _ in 0..3 {
            guest.tick();
        }
        guest
            .pending_events
            .drain(..)
            .filter_map(|event| match event {
                TabEvent::KeepAlive(on) => Some(on),
                _ => None,
            })
            .next_back()
    };
    assert_eq!(
        keep_alive(&mut guest),
        None,
        "a paused video keeps nothing alive"
    );
    let body = guest.document.dom().body;
    guest.document.press(&mut guest.runtime, body);
    eval(
        &mut guest,
        "v = document.getElementById('v'); v.play(); 'ok'",
    );
    assert_eq!(keep_alive(&mut guest), Some(true), "playing with sound");
    eval(&mut guest, "v.muted = true; 'ok'");
    assert_eq!(
        keep_alive(&mut guest),
        Some(false),
        "muted playback can be let go"
    );
}

#[test]
fn media_controls_answer_where_they_are_drawn_on_a_padded_bordered_video() {
    let mock = verve_page::MockMediaBackend::new().with_source(
        "https://media.test/movie.mp4",
        verve_page::MockSource::Ready {
            duration: 10.0,
            width: 300,
            height: 150,
            seekable: true,
            bgra: [255, 0, 0, 255],
        },
    );
    let mut guest = WebPageGuest::new_with_media(test_config((500., 400.)), Box::new(mock));
    guest.document.load_html(
        &mut guest.runtime,
        "https://media.test/",
        r#"<!doctype html><style>html,body{margin:0}video{display:block;border:6px solid black;padding:10px 20px 40px}</style><video id="v" controls width="300" height="150" src="https://media.test/movie.mp4"></video><script>window.v = document.getElementById('v');</script>"#,
    );
    guest.tick();
    let view = guest.publish(1, true).expect("initial view");
    let list = view.display_list.as_ref().expect("list");
    let (node, drawn) = list
        .items
        .iter()
        .find_map(|item| match item {
            verve_layout::PaintItem::Control(ctrl)
                if matches!(ctrl.kind, verve_layout::ControlKind::MediaBar(_)) =>
            {
                Some((ctrl.node, ctrl.bounds))
            }
            _ => None,
        })
        .expect("the controls are drawn");
    assert_eq!((drawn.x, drawn.y), (26., 16.), "drawn in the content box");

    // 70% along the seek track as drawn: a seek, not a click on the picture.
    let bar = verve_dom::MediaBarLayout::compute(drawn, true);
    let x = bar.seek_track.x + bar.seek_track.width * 0.7;
    let y = bar.seek_track.y + bar.seek_track.height * 0.5;
    click_node(&mut guest, node, x, y);
    let t: f64 = guest
        .eval_string("v.currentTime")
        .expect("t")
        .parse()
        .expect("f64");
    assert!((6.0..=8.0).contains(&t), "seeked to {t}");
    assert_eq!(guest.eval_string("v.paused").as_deref(), Ok("true"));
}

fn start_delayed_css_server() -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stylesheet test server");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("local addr");
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (ct, body) = if path == "/news.css" {
                        std::thread::sleep(Duration::from_millis(160));
                        (
                            "text/css; charset=utf-8",
                            "body{font-family:Verdana,sans-serif;font-size:10pt} a:link{color:#000000;text-decoration:none}",
                        )
                    } else {
                        (
                            "text/html; charset=utf-8",
                            "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/news.css\"><title>HN Ready</title></head><body><a id=\"lnk\" href=\"/news\">Hacker News</a><a href=\"/h\"><font id=\"f\" size=\"-2\" color=\"#AFAFAF\">help</font></a></body></html>",
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), stop)
}

#[test]
fn blocking_head_stylesheet_holds_fouc_and_applies_link_and_font_styles() {
    let (base, stop) = start_delayed_css_server();
    let mut tab = TabSession::new(TabInit {
        id: 77,
        url: format!("{base}/"),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });
    let start = Instant::now();
    let mut saw_fouc_blue_link = false;
    while start.elapsed() < Duration::from_secs(5) {
        let (view, _) = tab.poll();
        if let Some(v) = view
            && let Some(list) = v.display_list
        {
            for item in list.items.iter() {
                if let verve_layout::PaintItem::Glyphs { color, .. } = item
                    && color[2] > 0.8
                    && color[0] < 0.1
                {
                    saw_fouc_blue_link = true;
                }
            }
        }
        if !tab.is_loading() && tab.title() == "HN Ready" {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !saw_fouc_blue_link,
        "must not publish unstyled blue link FOUC"
    );
    assert_eq!(tab.title(), "HN Ready");
    let styles = tab
        .eval_blocking(
            "const linkStyle=getComputedStyle(document.getElementById('lnk')); const fontStyle=getComputedStyle(document.getElementById('f')); [linkStyle.color, linkStyle.textDecorationLine, fontStyle.color, fontStyle.fontSize].join('|')".into(),
            Duration::from_secs(2),
        )
        .expect("eval styles");
    assert_eq!(styles, "rgb(0, 0, 0)|none|rgb(175, 175, 175)|10px");
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn sandbox_web_globals_keep_browser_timers_and_encoding() {
    let mut guest = WebPageGuest::new(test_config((800., 600.)));
    guest.load_url("about:blank");
    let result = guest
        .eval_string(
            "(() => {
                const names = ['global', 'require', 'process', 'Buffer', 'setImmediate', 'clearImmediate'];
                const web = [setTimeout, clearTimeout, setInterval, clearInterval, queueMicrotask, Worker];
                return [names.every(key => !(key in globalThis)),
                        web.every(fn => typeof fn === 'function'),
                        new TextDecoder().decode(new TextEncoder().encode('ok')),
                        atob(btoa('bytes'))].join(',');
            })()",
        )
        .expect("sandbox globals");
    assert_eq!(result, "true,true,ok,bytes");
}

#[cfg(feature = "jit")]
#[test]
fn sandbox_runtime_clamps_per_tab_jit_budgets() {
    let mut runtime = build_sandbox_runtime(&crate::net::Partition::default());
    let opts = runtime.jit_options_mut();
    assert!(opts.max_live_code_bytes <= TAB_JIT_MAX_LIVE_BYTES);
    assert!(opts.max_total_code_bytes <= TAB_JIT_MAX_TOTAL_BYTES);
    assert!(opts.max_compiled_functions <= TAB_JIT_MAX_COMPILED_FUNCS);
    assert!(opts.threshold == 0 || opts.threshold >= TAB_JIT_THRESHOLD);
}

#[test]
fn consecutive_viewport_inputs_coalesce_to_single_resize() {
    let mut guest = WebPageGuest::new(test_config((800., 600.)));
    guest.load_url("about:blank");
    guest
        .eval_string("window.__resizes = []; window.addEventListener('resize', () => __resizes.push(innerWidth + 'x' + innerHeight)); 'ok'")
        .expect("install resize listener");
    guest.apply_input(PageInput::Viewport {
        width: 1280.,
        height: 820.,
        scale: 1.,
    });
    guest.apply_input(PageInput::Viewport {
        width: 1600.,
        height: 900.,
        scale: 1.,
    });
    guest.apply_input(PageInput::Viewport {
        width: 1920.,
        height: 1080.,
        scale: 1.,
    });
    guest.tick();
    let seen = guest
        .eval_string("__resizes.join(',')")
        .expect("read resizes");
    assert_eq!(seen, "1920x1080");
}

#[test]
fn browser_code_cache_dir_honors_env_and_platform_defaults() {
    let abs = if cfg!(windows) {
        PathBuf::from(r"C:\Users\alice\AppData\Local")
    } else {
        PathBuf::from("/home/alice/.cache")
    };
    let custom = if cfg!(windows) {
        PathBuf::from(r"C:\custom\cache")
    } else {
        PathBuf::from("/tmp/custom-cache")
    };

    // Disable switches turn off disk code cache.
    for off in ["0", "off", "FALSE", "no", "  "] {
        assert_eq!(
            browser_code_cache_dir_from(
                Some(PathBuf::from(off)),
                Some(abs.clone()),
                Some(abs.clone()),
                Some(abs.clone()),
                cfg!(windows),
                false,
            ),
            None
        );
    }

    // Explicit absolute override wins (even in tests); relative paths are rejected.
    assert_eq!(
        browser_code_cache_dir_from(Some(custom.clone()), None, None, None, cfg!(windows), true,),
        Some(custom)
    );
    assert_eq!(
        browser_code_cache_dir_from(
            Some(PathBuf::from("relative/cache")),
            Some(abs.clone()),
            None,
            None,
            cfg!(windows),
            false,
        ),
        None
    );

    // Default stays off in unit tests unless overridden, and resolves under platform cache outside tests.
    assert_eq!(
        browser_code_cache_dir_from(
            None,
            Some(abs.clone()),
            Some(abs.clone()),
            Some(abs.clone()),
            cfg!(windows),
            true,
        ),
        None
    );
    let resolved = browser_code_cache_dir_from(
        None,
        Some(abs.clone()),
        Some(abs.clone()),
        Some(abs),
        cfg!(windows),
        false,
    )
    .expect("default browser code cache path");
    assert!(resolved.ends_with("browser-code-cache"));
}

#[test]
fn hibernation_flushes_js_caches_and_rebuilds_styles_on_foreground() {
    let mut guest = headless_guest(true);
    guest.document.load_html(
        &mut guest.runtime,
        "https://page.test/",
        "<!doctype html><style>#box { width: 120px; height: 40px; }</style><div id=box></div>",
    );
    guest.tick();
    assert!(guest.publish(1, true).is_some());

    // Warm up a hot JS function and confirm initial computed layout/style work.
    assert_eq!(
        eval(
            &mut guest,
            "function sum(n){let s=0;for(let i=0;i<n;i++)s+=i;return s;} let r=0; for(let k=0;k<40;k++) r=sum(10); r + '|' + getComputedStyle(document.getElementById('box')).width"
        ),
        "45|120px"
    );

    // Hide past hibernation delay and tick so layout, CSS styler, and JIT/feedback caches flush.
    guest.apply_input(PageInput::Visibility(false));
    guest.lifecycle.hidden_since = Some(Instant::now() - HIBERNATE_DELAY - Duration::from_secs(1));
    guest.tick();
    assert!(guest.lifecycle.hibernated);
    assert!(!guest.layout.holds_layout());

    // Return to foreground: styles, layout, and JS functions must continue seamlessly.
    guest.apply_input(PageInput::Visibility(true));
    assert!(!guest.lifecycle.hibernated);
    assert!(guest.publish(2, false).is_some());
    assert_eq!(
        eval(
            &mut guest,
            "sum(10) + '|' + document.getElementById('box').offsetWidth + '|' + getComputedStyle(document.getElementById('box')).width"
        ),
        "45|120|120px"
    );
}

#[test]
fn clicked_link_propagates_user_activation_to_open_tab_while_script_popup_does_not() {
    // 1. 用户真实点击带 target=_blank 的链接 -> TabEvent::OpenTab 应携带 user_activated: true。
    let mut clicked = headless_guest(true);
    clicked.document.load_html(
        &mut clicked.runtime,
        "https://site.test/",
        "<!doctype html><body style='margin:0'><a id='card' href='https://site.test/watch' target='_blank' style='display:block;width:200px;height:80px'>Watch</a></body>",
    );
    clicked.tick();
    let _ = clicked.publish(1, true);
    let ptr = verve_dom::Pointer {
        x: 40.,
        y: 40.,
        button: 0,
        buttons: 1,
        modifiers: verve_dom::Modifiers::default(),
        count: 1,
    };
    clicked.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Down,
        pointer: ptr,
        target: None,
    });
    clicked.apply_input(PageInput::Pointer {
        kind: verve_page::PointerKind::Up,
        pointer: verve_dom::Pointer { buttons: 0, ..ptr },
        target: None,
    });
    clicked.collect_requests();
    let opened_by_click = clicked.pending_events.iter().find_map(|ev| match ev {
        TabEvent::OpenTab { url, opening } => Some((url.clone(), opening.source.user_activated)),
        _ => None,
    });
    assert_eq!(
        opened_by_click,
        Some(("https://site.test/watch".to_owned(), true))
    );

    // 2. 未交互脚本私自弹窗 -> TabEvent::OpenTab 必须为 user_activated: false。
    let mut unactivated = headless_guest(true);
    unactivated.document.load_html(
        &mut unactivated.runtime,
        "https://ad.test/",
        "<!doctype html><script>window.open('https://ad.test/popup', '_blank');</script>",
    );
    unactivated.collect_requests();
    let opened_by_script = unactivated.pending_events.iter().find_map(|ev| match ev {
        TabEvent::OpenTab { url, opening } => Some((url.clone(), opening.source.user_activated)),
        _ => None,
    });
    assert_eq!(
        opened_by_script,
        Some(("https://ad.test/popup".to_owned(), false))
    );
}

#[test]
fn user_activated_guest_allows_unmuted_play_without_granting_transient_activation() {
    let make_guest = |activated: bool| {
        let mock = verve_page::MockMediaBackend::new().with_source(
            "https://media.test/clip.mp4",
            verve_page::MockSource::Ready {
                duration: 10.0,
                width: 640,
                height: 360,
                seekable: true,
                bgra: [0, 128, 255, 255],
            },
        );
        let mut guest = WebPageGuest::new_with_media(test_config((800., 600.)), Box::new(mock));
        if activated {
            guest.grant_media_activation();
        }
        guest.document.load_html(
            &mut guest.runtime,
            "https://media.test/watch",
            "<!doctype html><video id='v' src='https://media.test/clip.mp4'></video>",
        );
        for _ in 0..4 {
            guest.serve_media();
        }
        guest
    };

    // 未激活页面在 AllowMuted 下拒绝有声 play()
    let mut blocked = make_guest(false);
    let _ = eval(
        &mut blocked,
        "globalThis.res = 'pending'; document.getElementById('v').play().then(() => res = 'ok', e => res = e.name);",
    );
    blocked.runtime.run_microtasks();
    assert_eq!(eval(&mut blocked, "res"), "NotAllowedError");

    // 继承用户导航激活的页面允许有声 play()，且仍不授予瞬时激活
    let mut allowed = make_guest(true);
    assert!(!allowed.document.has_user_activation());
    let _ = eval(
        &mut allowed,
        "globalThis.res = 'pending'; document.getElementById('v').play().then(() => res = 'ok', e => res = e.name);",
    );
    for _ in 0..4 {
        allowed.serve_media();
        allowed.runtime.run_microtasks();
    }
    assert_eq!(eval(&mut allowed, "res"), "ok");
    assert_eq!(
        eval(&mut allowed, "String(document.getElementById('v').muted)"),
        "false"
    );
}
