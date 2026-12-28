//! 用真实浏览器子进程验证共享 Profile、独立页面状态和跨代回收。全程离线、无窗口。
#![cfg(any(feature = "gpui", feature = "rune"))]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabAction, TabInit, TabSession, process};
use verve_browser::protection::{Plugin, Settings};
use verve_browser::url_bar::{InternalPage, START_URL};
use verve_layout::HeadlessMeasurer;
use verve_page::{PageInput, PageView};

fn deadline() -> Instant {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        #[cfg(feature = "rune")]
        let executable = env!("CARGO_BIN_EXE_verve-browser-rune");
        #[cfg(not(feature = "rune"))]
        let executable = env!("CARGO_BIN_EXE_verve-browser");
        verve_browser::locations::initialize(None).expect("in-memory workspace");
        process::enable(executable.into(), process::Mode::Headless);
    });
    Instant::now() + Duration::from_secs(24)
}

struct Page {
    tab: TabSession,
    wake: mpsc::Receiver<()>,
    end: Instant,
}

impl Page {
    fn lazy(id: u64, url: String, profile: &BrowserCookies, end: Instant) -> Self {
        let (tx, wake) = mpsc::sync_channel(1);
        let tab = TabSession::new_discarded(TabInit {
            id,
            url,
            viewport: (320., 180., 1.),
            dark: false,
            visible: false,
            cookies: profile.clone(),
            measurer: Arc::new(HeadlessMeasurer),
            remote_fonts: false,
            wake: Arc::new(move || {
                let _ = tx.try_send(());
            }),
        });
        assert!(tab.is_discarded() && tab.renderer_pid().is_none());
        Self { tab, wake, end }
    }

    fn wait(&mut self, goal: &str, mut ready: impl FnMut(&TabSession, Option<&PageView>) -> bool) {
        let until = self.end.min(Instant::now() + Duration::from_secs(7));
        loop {
            let (view, actions) = self.tab.poll();
            assert!(
                !actions.contains(&TabAction::RendererExited),
                "renderer exited before {goal}"
            );
            if ready(&self.tab, view.as_ref()) {
                return;
            }
            let left = until.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero() && self.wake.recv_timeout(left).is_ok(),
                "waiting for {goal}, tab {} generation {} title {:?}",
                self.tab.id(),
                self.tab.generation(),
                self.tab.title()
            );
        }
    }

    fn loaded(&mut self, title: &str) -> u32 {
        self.tab.set_visible(true);
        let mut painted = false;
        self.wait(title, |tab, view| {
            painted |= view
                .and_then(|v| v.display_list.as_deref())
                .is_some_and(process::is_projected_frame);
            painted && !tab.is_loading() && tab.title() == title
        });
        let pid = self.tab.renderer_pid().expect("live renderer");
        assert_ne!(pid, std::process::id());
        pid
    }

    fn eval(&self, js: &str) -> String {
        let left = self.end.saturating_duration_since(Instant::now());
        self.tab
            .eval_blocking(js.into(), left.min(Duration::from_secs(3)))
            .expect("renderer reply")
    }

    fn probe(&mut self, expected: &str) {
        self.eval("fetch('/probe').then(r => r.text()).then(s => document.title = s, () => document.title = 'blocked'); 'started'");
        self.wait(expected, |tab, _| tab.title() == expected);
    }
}

fn respond(mut stream: TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut lines = BufReader::new(&stream).take(16 * 1024).lines();
    let Some(first) = lines.next().transpose()? else {
        return Ok(());
    };
    let mut cookies = String::new();
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("cookie")
        {
            cookies = value.trim().to_owned();
        }
    }
    let has = |pair: &str| cookies.split(';').any(|s| s.trim() == pair);
    let (header, body) = match first.split_whitespace().nth(1) {
        Some("/seed") => (
            "Set-Cookie: private=host; Path=/; HttpOnly\r\n",
            "<title>Seed</title>First",
        ),
        Some("/probe") => ("", "allowed"),
        _ if has("private=host") && has("theme=green") => ("", "<title>Signed</title>Second"),
        _ if cookies.is_empty() => ("", "<title>Guest</title>Other"),
        _ => ("", "<title>Wrong cookies</title>Error"),
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\n{header}Cache-Control: no-store\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn with_site(visit: impl FnOnce(String)) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
    listener.set_nonblocking(true).expect("nonblocking");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    thread::scope(|scope| {
        let (_stop, rx) = mpsc::channel::<()>();
        scope.spawn(move || {
            // 预连接可能还在等首个请求，不能让它阻塞另一个标签。断言失败也会断开停止通道。
            while matches!(
                rx.recv_timeout(Duration::from_millis(2)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        scope.spawn(move || {
                            let _ = respond(stream);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("test server: {e}"),
                }
            }
        });
        visit(base);
    });
}

#[test]
fn two_renderers_share_profile_and_live_plugin_rules_but_not_session_storage() {
    let end = deadline();
    with_site(|site| {
        let work = BrowserCookies::new();
        let mut a = Page::lazy(1, format!("{site}/seed"), &work, end);
        let mut b = Page::lazy(2, format!("{site}/read"), &work, end);
        let first_pid = a.loaded("Seed");
        a.eval("document.cookie='private=script; Path=/'; document.cookie='theme=green; Path=/'; localStorage.shared='left'; sessionStorage.tab='a'");
        let second_pid = b.loaded("Signed");
        assert_ne!(first_pid, second_pid);
        let state = "[document.cookie,localStorage.shared,sessionStorage.tab].join('|')";
        assert_eq!(b.eval(state), "theme=green|left|");
        b.eval("localStorage.shared='both'; sessionStorage.tab='b'");
        assert_eq!(a.eval(state), "theme=green|both|a");

        let plugin = Plugin::parse("probe", r#"{"version":1,"name":"probe","rules":[{"domain":"127.0.0.1","path_prefix":"/probe"}]}"#).expect("rule");
        work.protection()
            .apply(&Settings {
                plugins: vec![plugin],
                ..Settings::default()
            })
            .expect("enable");
        a.probe("blocked");
        b.probe("blocked");
        assert_eq!(work.protection().counts().plugins, 2);
        work.protection()
            .apply(&Settings::default())
            .expect("disable");
        a.probe("allowed");
        b.probe("allowed");
        assert_eq!(b.tab.renderer_pid(), Some(second_pid));

        b.tab.reload();
        assert_ne!(b.loaded("Signed"), second_pid);
        assert_eq!(b.eval(state), "theme=green|both|b");
        b.tab.close();
        assert!(b.tab.renderer_pid().is_none());
        let mut other = Page::lazy(3, format!("{site}/read"), &BrowserCookies::new(), end);
        other.loaded("Guest");
        assert_eq!(other.eval(state), "||");
        assert_eq!(a.tab.renderer_pid(), Some(first_pid));
        assert_eq!(a.eval(state), "theme=green|both|a");
    });
}

#[test]
fn live_worker_keeps_the_renderer_network_policy_after_rule_updates() {
    let end = deadline();
    with_site(|site| {
        let profile = BrowserCookies::new();
        let mut page = Page::lazy(4, format!("{site}/seed"), &profile, end);
        let pid = page.loaded("Seed");
        assert_eq!(
            page.eval(
                r#"
                const url = URL.createObjectURL(new Blob([`
                    self.onmessage = event => fetch(event.data).then(r => r.text()).then(
                        text => postMessage(text + ':' + typeof process),
                        () => postMessage('blocked'));
                `], {type: 'text/javascript'}));
                window.probeWorker = new Worker(url);
                probeWorker.onmessage = e => { document.title = e.data; };
                probeWorker.onerror = () => { document.title = 'worker-error'; };
                'ready'
                "#,
            ),
            "ready",
        );
        let mut request = |expected: &str| {
            page.eval(&format!("probeWorker.postMessage('{site}/probe'); 'sent'"));
            page.wait(expected, |tab, _| tab.title() == expected);
            assert_eq!(page.tab.renderer_pid(), Some(pid));
        };
        request("allowed:undefined");
        // 已运行的 Worker 也必须收到规则变更，且不能获得 Node 全局。
        let plugin = Plugin::parse(
            "worker",
            r#"{"version":1,"name":"worker","rules":[{"domain":"127.0.0.1","path_prefix":"/probe"}]}"#,
        )
        .expect("rule");
        profile
            .protection()
            .apply(&Settings {
                plugins: vec![plugin],
                ..Settings::default()
            })
            .expect("enable");
        request("blocked");
        assert_eq!(profile.protection().counts().plugins, 1);
        profile
            .protection()
            .apply(&Settings::default())
            .expect("disable");
        request("allowed:undefined");
        page.eval("probeWorker.terminate(); URL.revokeObjectURL(url); 'done'");
    });
}

#[test]
fn navigation_keeps_the_latest_renderer_and_history_title() {
    let end = deadline();
    with_site(|site| {
        let mut page = Page::lazy(5, format!("{site}/seed"), &BrowserCookies::new(), end);
        let initial = page.loaded("Seed");
        let generation = page.tab.generation();
        page.eval("history.pushState({}, '', '#part'); document.title = 'Part'; 'ok'");
        page.wait("same-document title", |tab, _| {
            tab.url().ends_with("#part") && tab.title() == "Part"
        });
        assert_eq!(page.tab.renderer_pid(), Some(initial));
        assert_eq!(page.tab.generation(), generation);

        // 连续导航时旧连接仍可能回报退出。最后一份文档必须能正常前进、后退。
        page.tab
            .navigate("data:text/html,<title>Middle</title>".into(), false);
        page.tab
            .navigate("data:text/html,<title>Last</title>".into(), false);
        let current = page.loaded("Last");
        assert_ne!(initial, current);
        assert_eq!(page.tab.generation(), generation + 2);
        assert!(page.tab.back());
        page.loaded("Middle");
        assert!(page.tab.forward());
        page.loaded("Last");
        assert_eq!(page.eval("document.title"), "Last");
    });
}

#[test]
fn discard_replaces_the_renderer_but_freeze_preserves_its_draft_and_process() {
    let url = "data:text/html,<title>Draft</title><input>".to_owned();
    let mut page = Page::lazy(4, url, &BrowserCookies::new(), deadline());
    let old = page.loaded("Draft");
    let generation = page.tab.generation();
    page.tab.set_visible(false);
    assert!(page.tab.discard());
    assert!(page.tab.is_discarded() && page.tab.renderer_pid().is_none());
    let pid = page.loaded("Draft");
    assert_ne!(pid, old);
    assert_eq!(page.tab.generation(), generation + 1);

    page.eval("document.querySelector('input').focus()");
    let typed = page.tab.send_input(PageInput::Text("草稿".into()));
    assert_ne!(typed, 0);
    page.wait("input", |_, frame| {
        frame.is_some_and(|v| v.applied >= typed)
    });
    page.tab.set_visible(false);
    assert!(!page.tab.discard());
    assert!(page.tab.toggle_background_freeze());
    page.wait("freeze", |tab, _| {
        tab.is_frozen() && tab.can_toggle_background_freeze()
    });
    assert_eq!(page.tab.renderer_pid(), Some(pid));
    page.tab.set_viewport(376., 204., 1.);
    page.tab.set_visible(true);
    page.wait("resized frame after resume", |_, frame| {
        frame
            .and_then(|v| v.update.as_ref())
            .is_some_and(|u| u.snapshot.viewport == (376., 204.))
    });
    assert_eq!(page.tab.renderer_pid(), Some(pid));
    assert_eq!(page.eval("document.querySelector('input').value"), "草稿");
    page.tab
        .navigate(InternalPage::Settings.url().into(), false);
    assert!(page.tab.renderer_pid().is_none());
    page.tab.navigate(START_URL.into(), false);
    assert!(page.tab.renderer_pid().is_none());
    assert_eq!(page.eval("document.URL").trim_end_matches('/'), START_URL);
}
