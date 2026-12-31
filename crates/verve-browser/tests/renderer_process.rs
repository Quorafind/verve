//! 用真实浏览器子进程验证共享 Profile、独立页面状态和跨代回收。默认离线、无窗口。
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
        let binary = std::env::var_os("VERVE_TEST_BROWSER_EXE")
            .map_or_else(|| executable.into(), Into::into);
        process::enable(binary, process::Mode::Headless);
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

#[test]
fn page_budget_survives_navigation_without_affecting_another_tab() {
    // 独立的测试宿主传递低预算，不修改并行测试共享的进程环境。
    const KEY: &str = "VERVE_RENDERER_MEMORY_MIB";
    if std::env::var(KEY).as_deref() != Ok("128") {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "page_budget_survives_navigation_without_affecting_another_tab",
                "--nocapture",
            ])
            .env(KEY, "128")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("page budget checked"));
        return;
    }
    let end = deadline();
    with_site(|site| {
        let profile = BrowserCookies::new();
        let mut keep = Page::lazy(41, format!("{site}/read"), &profile, end);
        let mut test = Page::lazy(42, format!("{site}/read"), &profile, end);
        let first = keep.loaded("Guest");
        let second = test.loaded("Guest");
        assert_ne!(first, second);
        keep.eval("window.marker = 42");
        // 100 MiB 小于系统上限，大于引擎预算。分配前应由 JS 拒绝，页面保持可用。
        let check = |page: &Page| {
            assert_eq!(
                page.eval(
                    r#"(() => {
                try { new ArrayBuffer(100 * 1024 * 1024); return "allocated" }
                catch (e) { return e.name + ": " + e.message }
            })()"#
                ),
                "RangeError: Heap memory limit exceeded"
            );
            assert_eq!(page.eval("new Uint8Array(16).length"), "16");
        };
        check(&test);
        assert_eq!(test.tab.renderer_pid(), Some(second));
        test.tab.reload();
        assert_ne!(test.loaded("Guest"), second);
        check(&test);
        assert_eq!(keep.tab.renderer_pid(), Some(first));
        assert_eq!(keep.eval("window.marker"), "42");
    });
    println!("page budget checked");
}

fn respond(mut stream: TcpStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut lines = BufReader::new(&stream).take(16 * 1024).lines();
    let Some(first) = lines.next().transpose()? else {
        return Ok(());
    };
    let (mut cookies, mut language) = (String::new(), String::new());
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        match line.split_once(':') {
            Some((name, value)) if name.eq_ignore_ascii_case("cookie") => {
                cookies = value.trim().to_owned();
            }
            Some((name, value)) if name.eq_ignore_ascii_case("accept-language") => {
                language = value.trim().to_owned();
            }
            _ => {}
        }
    }
    let has = |pair: &str| cookies.split(';').any(|s| s.trim() == pair);
    let (header, body) = match first.split_whitespace().nth(1) {
        Some("/seed") => (
            "Set-Cookie: private=host; Path=/; HttpOnly\r\n",
            "<title>Seed</title>First",
        ),
        Some("/probe") => ("", "allowed"),
        Some("/language") => ("", language.as_str()),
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

/// 宿主选定的语言要交给页面进程。导航请求、脚本请求、页面和 Worker 说法一致。
#[test]
fn a_page_process_asks_in_the_languages_of_its_host() {
    let end = deadline();
    with_site(|site| {
        assert!(verve::set_default_languages("ja,zh-CN,zh,en"));
        let mut page = Page::lazy(1, format!("{site}/language"), &BrowserCookies::new(), end);
        page.tab.set_visible(true);
        page.wait("the page", |tab, _| {
            !tab.is_loading() && tab.renderer_pid().is_some()
        });
        assert_eq!(
            page.eval("document.body.textContent"),
            "ja,zh-CN;q=0.9,zh;q=0.8,en;q=0.7"
        );
        page.eval(
            "const source = 'postMessage(navigator.languages.join())';
             const worker = new Worker(URL.createObjectURL(new Blob([source])));
             const heard = new Promise(done => worker.onmessage = e => done(e.data));
             Promise.all([heard, fetch('/language').then(r => r.text())])
               .then(all => document.title = [navigator.language, navigator.languages.length, ...all].join(' ')); 0",
        );
        let expected = "ja 4 ja,zh-CN,zh,en ja,zh-CN;q=0.9,zh;q=0.8,en;q=0.7";
        page.wait(expected, |tab, _| tab.title() == expected);
    });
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
fn freezing_keeps_live_state_while_discard_only_keeps_host_backed_storage() {
    let end = deadline();
    with_site(|site| {
        let url = format!("{site}/read");
        let mut page = Page::lazy(43, url.clone(), &BrowserCookies::new(), end);
        let pid = page.loaded("Guest");
        page.eval(
            r#"
            localStorage.setItem('saved', 'local');
            sessionStorage.setItem('saved', 'session');
            window.editor = { undo: [42] };
            document.body.setAttribute('data-preview', 'modified');
            'ready'
        "#,
        );
        let state = r#"[localStorage.getItem('saved'), sessionStorage.getItem('saved'),
            window.editor && window.editor.undo[0], document.body.getAttribute('data-preview')].join('|')"#;
        assert_eq!(page.eval(state), "local|session|42|modified");
        page.tab.set_visible(false);
        assert!(page.tab.toggle_background_freeze());
        page.wait("freeze the live document", |tab, _| tab.is_frozen());
        page.tab.set_visible(true);
        assert_eq!(page.tab.renderer_pid(), Some(pid));
        assert_eq!(page.eval(state), "local|session|42|modified");

        // 这个页面没有输入事件。主动卸载后只保留宿主管理的数据，不应沿用旧 JS 堆。
        page.tab.set_visible(false);
        assert!(page.tab.discard());
        assert_eq!(page.tab.url(), url);
        assert_eq!(page.tab.title(), "Guest");
        assert_ne!(page.loaded("Guest"), pid);
        assert_eq!(page.eval(state), "local|session||");
    });
}

#[test]
#[ignore = "由 renderer_frozen_tabs.py 采集四个实际渲染进程的私有工作集"]
fn frozen_editor_working_set() {
    let end = deadline();
    let profile = BrowserCookies::new();
    let mut pages: Vec<_> = (1..=4)
        .map(|id| {
            Page::lazy(
                id,
                "data:text/html,<title>Editor</title><textarea>".into(),
                &profile,
                end,
            )
        })
        .collect();
    let pids: Vec<_> = pages.iter_mut().map(|p| p.loaded("Editor")).collect();
    let stage = |phase: &str| {
        // 冻结回执早于线程进入等待。留出安静区间，再通知外部取样。
        thread::sleep(Duration::from_millis(500));
        let children = pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        println!("\nVERVE_WINDOWS {phase} {} {children}", std::process::id());
        io::stdout().flush().unwrap();
        thread::sleep(Duration::from_millis(400));
    };
    stage("empty");
    for page in &pages {
        assert_eq!(
            page.eval(
                r#"
            const field = document.querySelector('textarea');
            field.value = '草稿未保存';
            field.setSelectionRange(1, 4);
            const data = new Uint8Array(16 * 1024 * 1024);
            data.fill(87);
            window.readDraft = () => field.value === '草稿未保存' &&
                field.selectionStart === 1 && field.selectionEnd === 4 &&
                data[0] === 87 && data[8388608] === 87 && data[data.length - 1] === 87;
            'ready'
        "#
            ),
            "ready"
        );
    }
    stage("written");
    for page in &mut pages {
        page.tab.set_visible(false);
        assert!(page.tab.request_early_freeze());
        page.wait("automatic freeze", |tab, _| tab.is_frozen());
        assert!(!page.tab.can_discard_automatically());
    }
    stage("frozen");
    for (page, &pid) in pages.iter_mut().zip(&pids) {
        page.tab.set_visible(true);
        assert_eq!(page.eval("readDraft() ? 'ok' : 'lost'"), "ok");
        assert_eq!(page.tab.renderer_pid(), Some(pid));
    }
    stage("awake");
}

#[test]
#[ignore = "仅由 renderer_frozen_tabs.py --real 显式启动公开首页联网采样"]
fn public_tabs_working_set() {
    measure_public_tabs(false);
}

#[test]
#[ignore = "仅由 renderer_frozen_tabs.py --switch 显式启动真实标签轮换"]
fn public_tabs_switching() {
    measure_public_tabs(true);
}

const PUBLIC_SITES: [(&str, &str); 3] = [
    ("GitHub", "https://github.com/"),
    ("Python", "https://www.python.org/"),
    ("Wikipedia", "https://en.wikipedia.org/wiki/Main_Page"),
];

fn load_public_tabs(profile: &BrowserCookies, end: Instant) -> Vec<Page> {
    let mut pages: Vec<_> = PUBLIC_SITES
        .iter()
        .enumerate()
        .map(|(i, (_, url))| {
            let mut page = Page::lazy(i as u64 + 1, url.to_string(), profile, end);
            page.tab.set_viewport(900., 600., 1.);
            page.tab.set_visible(true);
            page
        })
        .collect();
    let mut painted = [false; 3];
    let loading_end = Instant::now() + Duration::from_secs(24);
    let mut ready = None;
    loop {
        let mut complete = true;
        for (i, page) in pages.iter_mut().enumerate() {
            let (frame, actions) = page.tab.poll();
            assert!(
                !actions.contains(&TabAction::RendererExited),
                "load {}",
                PUBLIC_SITES[i].0
            );
            painted[i] |= frame
                .and_then(|v| v.display_list.as_deref().map(process::is_projected_frame))
                .unwrap_or(false);
            complete &= painted[i]
                && !page.tab.is_loading()
                && page.tab.title().contains(PUBLIC_SITES[i].0);
        }
        if complete {
            if ready.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(2) {
                break;
            }
        } else {
            ready = None;
        }
        assert!(
            Instant::now() < loading_end,
            "public pages did not finish: {:?}",
            pages
                .iter()
                .map(|p| (p.tab.title(), p.tab.is_loading()))
                .collect::<Vec<_>>()
        );
        thread::sleep(Duration::from_millis(25));
    }
    pages
}

fn inspect_public_tabs(phase: &str, pages: &[Page], active: Option<usize>, cycles: usize) {
    for (i, page) in pages.iter().enumerate() {
        // 切换时只读取前台。后台的隐藏事件在该页面下次显示时回验。
        if active.is_some_and(|front| front != i) {
            continue;
        }
        if phase == "visible" {
            assert_eq!(page.eval(r#"(() => {
                    const doc = document, draft = doc.createElement('textarea');
                    draft.hidden = true;
                    doc.body.appendChild(draft);
                    draft.value = '本地草稿未保存';
                    draft.setSelectionRange(1, 4);
                    const changes = [];
                    doc.addEventListener('visibilitychange', () => changes.push(doc.hidden));
                    window.__verveCheckPage = () => {
                        const images = Array.from(doc.querySelectorAll('img'));
                        const loaded = images.filter(im => im.complete && im.naturalWidth && im.naturalHeight);
                        return JSON.stringify({
                            url: location.origin + location.pathname, title: doc.title, state: doc.readyState,
                            hidden: doc.hidden,
                            elements: doc.querySelectorAll('*').length, scripts: doc.querySelectorAll('script').length,
                            text: doc.body.textContent.length, images: images.length, loaded: loaded.length,
                            pixels: loaded.reduce((n, im) => n + im.naturalWidth * im.naturalHeight, 0),
                            draft: doc === document && draft.isConnected && draft.value === '本地草稿未保存' &&
                               draft.selectionStart === 1 && draft.selectionEnd === 4, changes
                        });
                    };
                    return 'ready';
                })()"#), "ready");
        }
        let info: serde_json::Value = serde_json::from_str(&page.eval("window.__verveCheckPage()"))
            .expect("parse the public tab inspection result");
        println!("\nVERVE_TAB {phase} {i} {info}");
        assert_eq!(info["url"], PUBLIC_SITES[i].1);
        assert!(
            info["title"]
                .as_str()
                .expect("public tab title is a string")
                .contains(PUBLIC_SITES[i].0)
        );
        assert_eq!(info["state"], "complete");
        assert_eq!(info["draft"], true);
        assert_eq!(info["hidden"], false);
        assert!(
            info["text"]
                .as_u64()
                .expect("public tab text count is an unsigned integer")
                >= 500
                && info["elements"]
                    .as_u64()
                    .expect("public tab elements count is an unsigned integer")
                    >= 200
        );
        assert!(
            info["loaded"]
                .as_u64()
                .expect("public tab loaded count is an unsigned integer")
                > 0
                && info["pixels"]
                    .as_u64()
                    .expect("public tab pixels count is an unsigned integer")
                    > 1024
        );
        let expected = [true, false].repeat(cycles);
        assert_eq!(info["changes"], serde_json::json!(expected));
    }
}

fn switch_public_tabs(pages: &mut [Page], stage: impl Fn(&str, &[Page])) {
    for page in &mut pages[1..] {
        page.tab.set_visible(false);
    }
    // 每次切换保留约 650 ms。采样标记后的 400 ms 也属于停留时间。
    let settle = |start: Instant, pages: &mut [Page]| {
        while start.elapsed() < Duration::from_millis(250) {
            for page in &mut *pages {
                let (_, actions) = page.tab.poll();
                assert!(!actions.contains(&TabAction::RendererExited));
            }
            thread::sleep(Duration::from_millis(10));
        }
    };
    settle(Instant::now(), pages);
    stage("single", pages);
    let mut front = 0;
    for (step, phase) in [
        "python_first",
        "wiki_first",
        "github_first",
        "python_again",
        "wiki_again",
        "github_again",
    ]
    .into_iter()
    .enumerate()
    {
        let next = (front + 1) % pages.len();
        let start = Instant::now();
        pages[front].tab.set_visible(false);
        pages[next].tab.set_visible(true);
        // 首个前台脚本应答是切换终点，排除下方完整内容核验及人为停留。
        let visibility = pages[next].eval("document.hidden ? 'hidden' : 'visible'");
        let micros = start.elapsed().as_micros();
        assert_eq!(visibility, "visible");
        println!("\nVERVE_SWITCH {phase} {next} {micros}");
        inspect_public_tabs(phase, pages, Some(next), step / 3 + 1);
        settle(start, pages);
        stage(phase, pages);
        front = next;
    }
}

fn measure_public_tabs(switching: bool) {
    let end = deadline() + Duration::from_secs(17);
    let profile = BrowserCookies::new();
    let mut pages = load_public_tabs(&profile, end);
    let pids: Vec<_> = pages
        .iter()
        .map(|p| {
            p.tab
                .renderer_pid()
                .expect("loaded public tab has a renderer process")
        })
        .collect();
    let stage = |phase: &str, pages: &[Page]| {
        let mut ids = String::new();
        for (i, page) in pages.iter().enumerate() {
            assert_eq!(page.tab.renderer_pid(), Some(pids[i]));
            ids.push_str(&format!(" {}", pids[i]));
        }
        println!("\nVERVE_WINDOWS {phase} {}{ids}", std::process::id());
        io::stdout()
            .flush()
            .expect("flush the renderer sampling marker");
        thread::sleep(Duration::from_millis(400));
    };
    inspect_public_tabs("visible", &pages, None, 0);
    stage("visible", &pages);
    if switching {
        switch_public_tabs(&mut pages, stage);
    }
    for page in &mut pages {
        page.tab.set_visible(false);
        if !switching {
            let _ = page.tab.request_early_freeze();
        }
    }
    // 继续消费回执，不能通过 eval 唤醒后台页面。保活拒绝的页面只计作隐藏。
    let hidden = Instant::now();
    while hidden.elapsed() < Duration::from_secs(5) {
        for page in &mut pages {
            let (_, actions) = page.tab.poll();
            assert!(!actions.contains(&TabAction::RendererExited));
        }
        thread::sleep(Duration::from_millis(25));
    }
    let frozen: Vec<bool> = pages.iter().map(|p| p.tab.is_frozen()).collect();
    println!(
        "\nVERVE_FROZEN {}",
        serde_json::to_string(&frozen).expect("serialize the frozen state of each public tab")
    );
    stage("hidden", &pages);
    for page in &mut pages {
        page.tab.set_visible(true);
    }
    inspect_public_tabs("awake", &pages, None, if switching { 3 } else { 1 });
    thread::sleep(Duration::from_millis(500));
    stage("awake", &pages);
}

#[test]
fn automatic_freeze_protects_form_drafts_without_text_input() {
    let url = "data:text/html,<title>Form</title><input id=box type=checkbox><textarea>old</textarea><input type=hidden>";
    let mut page = Page::lazy(44, url.into(), &BrowserCookies::new(), deadline());
    let pid = page.loaded("Form");
    page.eval(
        r#"document.querySelector('textarea').value = 'old';
           document.getElementById('box').checked = false;
           document.querySelector('input[type=hidden]').value = 'script-token';
           'ready'"#,
    );
    page.tab.set_visible(false);
    assert!(page.tab.request_early_freeze());
    page.wait("freeze unchanged form", |tab, _| tab.is_frozen());
    assert!(page.tab.can_discard_automatically());
    assert!(page.tab.can_discard_duplicate());

    page.tab.set_visible(true);
    page.eval(
        r#"document.onfreeze = () => { document.querySelector('textarea').value = '未提交' };
           'ready'"#,
    );
    page.tab.set_visible(false);
    assert!(page.tab.request_early_freeze());
    page.wait("freeze edited form", |tab, _| tab.is_frozen());
    assert!(page.tab.has_edited_input());
    assert!(!page.tab.can_discard_automatically());
    assert!(!page.tab.discard_duplicate());
    assert!(!page.tab.discard());
    page.tab.set_visible(true);
    assert_eq!(
        page.eval("document.querySelector('textarea').value"),
        "未提交"
    );
    assert_eq!(page.tab.renderer_pid(), Some(pid));
    page.tab.reload();
    assert_ne!(page.loaded("Form"), pid);
    assert!(!page.tab.has_edited_input());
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
    assert_eq!(
        page.eval(
            r#"(() => {
                const field = document.querySelector('input');
                const undo = [field.value];
                field.value += '未保存';
                field.setSelectionRange(1, 4);
                window.undoDraft = () => { field.value = undo.pop(); return field.value };
                const bytes = new Uint8Array(16 * 1024 * 1024);
                bytes.fill(73);
                const tail = new Uint8Array(bytes.buffer, bytes.length - 2, 2);
                tail[1] = 91;
                document.addEventListener('resume', () => {
                    const first = bytes[0], last = tail[1];
                    tail[0] = 37;
                    window.resumed = [first, bytes[8388608], last, bytes[bytes.length - 2],
                        bytes.buffer === tail.buffer, field.value, field.selectionStart,
                        field.selectionEnd].join('|');
                });
                return field.value;
            })()"#
        ),
        "草稿未保存"
    );
    page.tab.set_visible(false);
    assert!(!page.tab.discard());
    assert!(page.tab.toggle_background_freeze());
    page.wait("freeze", |tab, _| {
        tab.is_frozen() && tab.can_toggle_background_freeze()
    });
    assert_eq!(page.tab.renderer_pid(), Some(pid));
    assert!(!page.tab.discard());
    page.tab.set_viewport(376., 204., 1.);
    page.tab.set_visible(true);
    page.wait("resized frame after resume", |_, frame| {
        frame
            .and_then(|v| v.update.as_ref())
            .is_some_and(|u| u.snapshot.viewport == (376., 204.))
    });
    assert_eq!(page.tab.renderer_pid(), Some(pid));
    assert_eq!(page.tab.generation(), generation + 1);
    assert_eq!(
        page.eval("window.resumed"),
        "73|73|91|37|true|草稿未保存|1|4"
    );
    assert_eq!(
        page.eval("document.querySelector('input').value"),
        "草稿未保存"
    );
    assert_eq!(page.eval("window.undoDraft()"), "草稿");
    assert_eq!(page.eval("document.querySelector('input').value"), "草稿");
    page.tab
        .navigate(InternalPage::Settings.url().into(), false);
    assert!(page.tab.renderer_pid().is_none());
    page.tab.navigate(START_URL.into(), false);
    assert!(page.tab.renderer_pid().is_none());
    assert_eq!(page.eval("document.URL").trim_end_matches('/'), START_URL);
}
