//! 真实浏览器独立渲染进程端到端交互与状态栏回归测试。
//! 防止性能或跨进程优化导致行内链接、JS 控件、表单或滚动后元素失去点击与悬停来源投影。
#![cfg(any(feature = "gpui", feature = "rune"))]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{LoadStage, TabAction, TabInit, TabSession, process};
use verve_browser::shell::navigation::{StatusPill, StatusPillKind};
use verve_dom::{Pointer, Snapshot};
use verve_layout::{Cursor, DisplayList, HeadlessMeasurer};
use verve_page::{PageInput, PageView, PointerKind};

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
    Instant::now() + Duration::from_secs(30)
}

struct LiveTab {
    tab: TabSession,
    wake: mpsc::Receiver<()>,
    end: Instant,
    list: Option<Arc<DisplayList>>,
    snapshot: Option<Snapshot>,
    applied: u64,
    dialogs: Vec<verve_browser::page_guest::DialogCall>,
}

impl LiveTab {
    fn open(id: u64, url: String, viewport: (f32, f32), end: Instant) -> Self {
        let (tx, wake) = mpsc::sync_channel(1);
        let tab = TabSession::new_with_activation(
            TabInit {
                id,
                url,
                viewport: (viewport.0, viewport.1, 1.),
                dark: false,
                visible: true,
                cookies: BrowserCookies::new(),
                measurer: Arc::new(HeadlessMeasurer),
                remote_fonts: false,
                wake: Arc::new(move || {
                    let _ = tx.try_send(());
                }),
            },
            true,
        );
        Self {
            tab,
            wake,
            end,
            list: None,
            snapshot: None,
            applied: 0,
            dialogs: Vec::new(),
        }
    }

    fn poll_once(&mut self) -> Option<PageView> {
        let (view, actions) = self.tab.poll();
        assert!(
            !actions.contains(&TabAction::RendererExited),
            "renderer exited unexpectedly"
        );
        for action in &actions {
            if let TabAction::Dialog(call) = action {
                self.dialogs.push(call.clone());
            }
        }
        if actions
            .iter()
            .any(|action| matches!(action, TabAction::DocumentChanged(_)))
        {
            self.list = None;
            self.snapshot = None;
            self.applied = 0;
        }
        if let Some(ref pv) = view {
            self.applied = self.applied.max(pv.applied);
            if let Some(list) = &pv.display_list {
                self.list = Some(Arc::clone(list));
            }
            if let Some(update) = &pv.update {
                self.snapshot = Some(update.snapshot.clone());
            }
        }
        view
    }

    fn wait(&mut self, goal: &str, mut ready: impl FnMut(&mut Self) -> bool) {
        let until = self.end.min(Instant::now() + Duration::from_secs(8));
        loop {
            self.poll_once();
            if ready(self) {
                return;
            }
            let left = until.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero() && self.wake.recv_timeout(left).is_ok(),
                "timed out waiting for {goal} (url={:?} title={:?} loading={} stage={:?} applied={})",
                self.tab.url(),
                self.tab.title(),
                self.tab.is_loading(),
                self.tab.load_stage(),
                self.applied
            );
        }
    }

    fn wait_loaded(&mut self, title: &str) {
        self.wait(title, |this| {
            this.list
                .as_deref()
                .is_some_and(process::is_projected_frame)
                && this.snapshot.is_some()
                && !this.tab.is_loading()
                && this.tab.title() == title
        });
        let pid = self.tab.renderer_pid().expect("live renderer process");
        assert_ne!(pid, std::process::id());
    }

    fn eval(&self, js: &str) -> String {
        let left = self.end.saturating_duration_since(Instant::now());
        self.tab
            .eval_blocking(js.into(), left.min(Duration::from_secs(4)))
            .expect("renderer eval reply")
    }

    fn center_of(&self, id: &str) -> (f32, f32) {
        let raw = self.eval(&format!(
            "(() => {{ const r = document.getElementById({id:?}).getBoundingClientRect(); return (r.left + r.width / 2) + ',' + (r.top + r.height / 2); }})()"
        ));
        let (x, y) = raw.split_once(',').expect("bounding rect center");
        (x.parse().expect("cx"), y.parse().expect("cy"))
    }

    fn click_point(&mut self, x: f32, y: f32) {
        let generation = self.tab.generation();
        let down = self.tab.send_input(PageInput::Pointer {
            kind: PointerKind::Down,
            pointer: Pointer {
                x,
                y,
                button: 0,
                buttons: 1,
                count: 1,
                ..Default::default()
            },
            target: None,
        });
        let up = self.tab.send_input(PageInput::Pointer {
            kind: PointerKind::Up,
            pointer: Pointer {
                x,
                y,
                button: 0,
                buttons: 0,
                count: 1,
                ..Default::default()
            },
            target: None,
        });
        let serial = down.max(up);
        assert!(serial > 0, "click input should be dispatched");
        self.wait("click ack or navigation", |this| {
            this.tab.generation() != generation || this.applied >= serial
        });
    }

    fn assert_projected_link(&self, x: f32, y: f32, expected_url: &str, label: &str) {
        let list = self.list.as_deref().expect("projected display list");
        let snapshot = self.snapshot.as_ref().expect("projected snapshot");
        let node = list
            .hit_test(x, y, &|_| None)
            .unwrap_or_else(|| panic!("{label}: host hit_test missed at ({x:.1}, {y:.1})"));
        let href = verve_webview::link::of(snapshot, node);
        assert_eq!(
            href.as_deref(),
            Some(expected_url),
            "{label}: host projected link mismatch at ({x:.1}, {y:.1})"
        );
        let top_hit = list
            .resolved_hitboxes(&|_| None)
            .into_iter()
            .rev()
            .find(|hit| {
                x >= hit.bounds.x
                    && x <= hit.bounds.x + hit.bounds.width
                    && y >= hit.bounds.y
                    && y <= hit.bounds.y + hit.bounds.height
            })
            .unwrap_or_else(|| panic!("{label}: missing resolved hitbox at ({x:.1}, {y:.1})"));
        assert_eq!(
            top_hit.cursor,
            Cursor::Pointer,
            "{label}: projected cursor should be Pointer"
        );
    }
}

struct Request {
    line: String,
    headers: std::collections::BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn path(&self) -> &str {
        self.line.split_whitespace().nth(1).expect("request target")
    }
}

fn read_request(stream: &TcpStream) -> io::Result<Option<Request>> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    // 保留同一个缓冲区，避免解析头部时丢掉已预读的表单正文。
    let mut reader = BufReader::new(stream).take(16 * 1024);
    let mut lines = reader.by_ref().lines();
    let Some(line) = lines.next().transpose()? else {
        return Ok(None);
    };
    let mut headers = std::collections::BTreeMap::new();
    for line in lines {
        let line = line?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').expect("header");
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let len = headers
        .get("content-length")
        .map_or(0, |n| n.parse::<usize>().expect("content length"));
    assert!(len <= 16 * 1024);
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    Ok(Some(Request {
        line,
        headers,
        body,
    }))
}

fn write_response(mut stream: TcpStream, content_type: &str, body: &[u8]) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nCache-Control: no-store\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)
}

fn with_server(
    handler: impl Fn(Request, TcpStream) + Send + Sync + 'static,
    visit: impl FnOnce(String),
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    listener.set_nonblocking(true).expect("nonblocking");
    let base = format!("http://{}", listener.local_addr().expect("local addr"));
    let handler = Arc::new(handler);
    thread::scope(|scope| {
        let (_stop, rx) = mpsc::channel::<()>();
        scope.spawn(move || {
            while matches!(
                rx.recv_timeout(Duration::from_millis(2)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = Arc::clone(&handler);
                        scope.spawn(move || {
                            if let Ok(Some(request)) = read_request(&stream) {
                                handler(request, stream);
                            }
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => panic!("test server accept failed: {e}"),
                }
            }
        });
        visit(base);
    });
}

#[test]
fn discourse_hidden_login_form_posts_and_redirects() {
    const LOGIN: &str = r#"<!doctype html><title>Login</title>
        <button id="google" type="button">Sign in with Google</button>
        <script>
        document.getElementById('google').onclick = async () => {
            const field = await (await fetch('/prepare')).text();
            const form = document.createElement('form');
            form.hidden = true;
            form.setAttribute('method', 'post');
            form.setAttribute('action', '/auth/google_oauth2');
            for (const [name, value] of [['authenticity_token', field], ['origin', '/t/a b']]) {
                const input = document.createElement('input');
                input.setAttribute('name', name);
                input.setAttribute('value', value);
                form.appendChild(input);
            }
            document.body.appendChild(form);
            form.submit();
        };
        </script>"#;
    let end = deadline();
    for status in ["302 Found", "303 See Other"] {
        let (tx, rx) = mpsc::channel();
        with_server(
            move |request, mut stream| match request.path() {
                "/login" => write_response(stream, "text/html", LOGIN.as_bytes()).unwrap(),
                "/prepare" => {
                    // 预备请求和文档 POST 分属不同渲染进程，必须沿用同一份站点状态。
                    let data = "sample +/=&";
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\n\
                         Set-Cookie: login_state=prepared; Path=/; HttpOnly; SameSite=Lax\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{data}",
                        data.len()
                    )
                    .unwrap();
                }
                "/auth/google_oauth2" => {
                    tx.send(request).unwrap();
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nLocation: /choose\r\n\
                         Set-Cookie: login_state=temporary; Path=/; HttpOnly; SameSite=Lax\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                }
                "/choose" => {
                    tx.send(request).unwrap();
                    write_response(
                        stream,
                        "text/html",
                        b"<title>Choose account</title><p>Choose</p>",
                    )
                    .unwrap();
                }
                _ => {
                    let _ = write_response(stream, "text/plain", b"");
                }
            },
            |site| {
                let mut page = LiveTab::open(3, format!("{site}/login"), (480., 240.), end);
                page.wait_loaded("Login");
                let (x, y) = page.center_of("google");
                page.click_point(x, y);
                page.wait_loaded("Choose account");
                assert_eq!(page.tab.url(), format!("{site}/choose"));
                let post = rx.try_recv().expect("form submission");
                assert_eq!(post.line, "POST /auth/google_oauth2 HTTP/1.1");
                assert_eq!(
                    post.headers["content-type"],
                    "application/x-www-form-urlencoded"
                );
                assert_eq!(post.headers["origin"], site);
                assert_eq!(post.headers["cookie"], "login_state=prepared");
                assert_eq!(post.headers["sec-fetch-site"], "same-origin");
                assert_eq!(post.headers["sec-fetch-mode"], "navigate");
                assert_eq!(post.headers["sec-fetch-user"], "?1");
                assert_eq!(
                    post.body,
                    b"authenticity_token=sample+%2B%2F%3D%26&origin=%2Ft%2Fa+b"
                );
                let get = rx.try_recv().expect("redirect");
                assert_eq!(get.line, "GET /choose HTTP/1.1");
                assert_eq!(get.headers["cookie"], "login_state=temporary");
                assert!(get.body.is_empty());
                assert!(!get.headers.contains_key("content-type"));
                assert!(!get.headers.contains_key("origin"));
                assert!(
                    get.headers
                        .values()
                        .all(|v| !v.contains("sample") && !v.contains("authenticity_token"))
                );
            },
        );
    }
}

const INTERACTIVE_PAGE: &str = r#"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>HN Ready</title>
<style>
body { margin: 0; font-family: sans-serif; font-size: 16px; line-height: 24px; }
#hnmain { width: 85%; margin: 0 auto; border-collapse: collapse; background: #f6f6ef; }
.nav { background: #ff6600; padding: 6px 8px; }
.overlay-wrap { position: relative; display: inline-block; margin: 8px 0; }
.overlay-ghost { position: absolute; inset: 0; pointer-events: none; color: transparent; }
.spacer { height: 700px; }
</style>
</head>
<body>
<table id="hnmain">
  <tr>
    <td class="nav">
      <span class="pagetop">
        <b class="hnname"><a id="brand" href="/item">Hacker News</a></b>
        &nbsp;<a id="newest" href="/newest">new</a> |
        <a id="login" href="/login"><b>login</b></a>
      </span>
    </td>
  </tr>
  <tr>
    <td style="padding: 10px">
      <div>
        <span id="inline-btn" onclick="window.__hits.push('attr'); document.title='attr:' + window.__hits.length">toggle</span>
        &nbsp;|&nbsp;
        <a id="js-link" href="/newest">js-action</a>
        &nbsp;|&nbsp;
        <a id="box-link" href="/newest"><span style="display:inline-block;width:24px;height:18px;background:#09f;vertical-align:middle"></span></a>
      </div>
      <div class="overlay-wrap">
        <a id="under-overlay" href="/newest">under-link</a>
        <span class="overlay-ghost">ghost overlay</span>
      </div>
      <div style="margin-top:8px">
        <textarea id="comment" style="width:200px;height:40px"></textarea>
        <button id="submit" type="button">add comment</button>
      </div>
      <div class="spacer">spacer</div>
      <div><a id="bottom-link" href="/newest">bottom-next</a></div>
    </td>
  </tr>
</table>
<script>
window.__hits = [];
document.getElementById('js-link').addEventListener('click', function (e) {
  e.preventDefault();
  window.__hits.push('listener');
  document.title = 'listener:' + window.__hits.length;
});
document.getElementById('submit').addEventListener('click', function () {
  document.title = 'submitted:' + document.getElementById('comment').value;
});
</script>
</body>
</html>"#;

#[test]
fn inline_links_js_controls_and_scroll_remain_interactive_in_renderer_process() {
    let end = deadline();
    with_server(
        |request, stream| {
            let body = match request.path() {
                "/newest" => "<title>Newest</title><h1>Newest</h1>",
                "/login" => "<title>Login</title><h1>Login</h1>",
                _ => INTERACTIVE_PAGE,
            };
            let _ = write_response(stream, "text/html; charset=utf-8", body.as_bytes());
        },
        |site| {
            let mut page = LiveTab::open(1, format!("{site}/item"), (760., 420.), end);
            page.wait_loaded("HN Ready");

            // 1. 顶部表格导航栏、嵌套 <b><a>、行内 JS 控件与 pointer-events: none 下方链接
            //    均须被 document.elementFromPoint 精确命中，绝不能穿透落到 TD/DIV/BODY。
            for (id, expected_closest) in [
                ("brand", "brand"),
                ("newest", "newest"),
                ("login", "login"),
                ("inline-btn", "inline-btn"),
                ("js-link", "js-link"),
                ("under-overlay", "under-overlay"),
            ] {
                let (cx, cy) = page.center_of(id);
                let hit = page.eval(&format!(
                    "(() => {{ const el = document.elementFromPoint({cx}, {cy}); return el ? (el.closest('#{expected_closest}') ? '{expected_closest}' : el.tagName + '#' + el.id) : 'null'; }})()"
                ));
                assert_eq!(
                    hit, expected_closest,
                    "elementFromPoint missed inline target #{id} at ({cx:.1}, {cy:.1})"
                );
            }

            // 2. 跨进程宿主投影必须包含行内链接与原子盒链接的命中框、手型光标与解析后完整 URL。
            let (nx, ny) = page.center_of("newest");
            page.assert_projected_link(nx, ny, &format!("{site}/newest"), "#newest");
            let (lx, ly) = page.center_of("login");
            page.assert_projected_link(lx, ly, &format!("{site}/login"), "#login");
            let (ux, uy) = page.center_of("under-overlay");
            page.assert_projected_link(ux, uy, &format!("{site}/newest"), "#under-overlay");
            let (bx, by) = page.center_of("box-link");
            page.assert_projected_link(bx, by, &format!("{site}/newest"), "#box-link");

            // 3. 真实坐标点击（target: None）必须触发行内 onclick 与 addEventListener，且 preventDefault 不误跳。
            let (ix, iy) = page.center_of("inline-btn");
            page.click_point(ix, iy);
            page.wait("inline onclick title", |this| this.tab.title() == "attr:1");

            let (jx, jy) = page.center_of("js-link");
            page.click_point(jx, jy);
            page.wait("js addEventListener title", |this| {
                this.tab.title() == "listener:2"
            });
            assert_eq!(page.tab.url(), format!("{site}/item"));

            // 4. 真实坐标点击 textarea 聚焦 -> 文本输入 -> 点击按钮提交。
            let (tx, ty) = page.center_of("comment");
            page.click_point(tx, ty);
            let typed = page.tab.send_input(PageInput::Text("hello verve".into()));
            page.wait("typed text ack", |this| this.applied >= typed);
            let (sx, sy) = page.center_of("submit");
            page.click_point(sx, sy);
            page.wait("comment submitted", |this| {
                this.tab.title() == "submitted:hello verve"
            });

            // 5. 向下滚轮后，新滚入视口的底部行内链接同样必须在宿主投影可见且真实点击跳转。
            let wheel_rev = page.list.as_ref().expect("list").revision;
            let wheel = page.tab.send_input(PageInput::Wheel {
                pointer: Pointer {
                    x: 380.,
                    y: 200.,
                    ..Default::default()
                },
                dx: 0.,
                dy: 800.,
                target: None,
                smooth: None,
            });
            page.wait("scrolled display list", |this| {
                this.applied >= wheel
                    && this
                        .list
                        .as_ref()
                        .is_some_and(|list| list.revision != wheel_rev)
            });
            let (fx, fy) = page.center_of("bottom-link");
            assert!(
                fy > 0. && fy < 420.,
                "bottom link should be scrolled into viewport, got y={fy}"
            );
            page.assert_projected_link(fx, fy, &format!("{site}/newest"), "#bottom-link");
            page.click_point(fx, fy);
            page.wait_loaded("Newest");
            assert_eq!(page.tab.url(), format!("{site}/newest"));
        },
    );
}

struct Gate {
    tx: mpsc::Sender<()>,
}

impl Gate {
    fn release(&self) {
        let _ = self.tx.send(());
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.release();
    }
}

#[test]
fn loading_status_milestones_and_hover_overlay_transition_cleanly() {
    let end = deadline();
    let (doc_seen_tx, doc_seen_rx) = mpsc::channel::<()>();
    let (doc_go_tx, doc_go_rx) = mpsc::channel::<()>();
    let (img_seen_tx, img_seen_rx) = mpsc::channel::<()>();
    let (img_go_tx, img_go_rx) = mpsc::channel::<()>();
    let doc_go_rx = Arc::new(std::sync::Mutex::new(doc_go_rx));
    let img_go_rx = Arc::new(std::sync::Mutex::new(img_go_rx));
    let doc_gate = Gate { tx: doc_go_tx };
    let img_gate = Gate { tx: img_go_tx };

    // 最小合法 1×1 PNG，确保图片子资源正常结束 load。
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    with_server(
        move |request, stream| match request.path() {
            "/slow" => {
                let _ = doc_seen_tx.send(());
                let _ = doc_go_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
                let html = r#"<!doctype html><html><head><title>Slow Page</title></head><body style="margin:0;font-size:18px"><a id="dest" href="/target">destination</a><img src="/slow-img.png" width="8" height="8"></body></html>"#;
                let _ = write_response(stream, "text/html; charset=utf-8", html.as_bytes());
            }
            "/slow-img.png" => {
                let _ = img_seen_tx.send(());
                let _ = img_go_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
                let _ = write_response(stream, "image/png", TINY_PNG);
            }
            _ => {
                let _ = write_response(stream, "text/html; charset=utf-8", b"<title>Other</title>");
            }
        },
        |site| {
            let slow_url = format!("{site}/slow");
            let mut page = LiveTab::open(2, slow_url.clone(), (480., 240.), end);
            doc_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("renderer requested /slow");

            // 1. 响应尚未提交：左下角显示等待目标主机响应。
            assert_eq!(page.tab.load_stage(), LoadStage::Connecting);
            let connecting =
                StatusPill::from_state("", page.tab.url(), page.tab.load_stage()).expect("pill");
            assert_eq!(
                connecting.kind,
                StatusPillKind::Loading(LoadStage::Connecting)
            );
            assert!(
                connecting.text.starts_with("Waiting for 127.0.0.1:"),
                "unexpected connecting label: {}",
                connecting.text
            );
            assert_eq!(connecting.progress(), Some(0.25));

            // 2. 放行主文档但挂起图片：DOMContentLoaded 到达后进入 Finishing，且悬停链接优先覆盖。
            doc_gate.release();
            img_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("renderer requested /slow-img.png");
            page.wait("dom ready while image pending", |this| {
                this.tab.load_stage() == LoadStage::Finishing
                    && this.list.is_some()
                    && this.snapshot.is_some()
            });
            let finishing =
                StatusPill::from_state("", page.tab.url(), page.tab.load_stage()).expect("pill");
            assert_eq!(
                finishing.kind,
                StatusPillKind::Loading(LoadStage::Finishing)
            );
            assert!(
                finishing.text.starts_with("Finishing 127.0.0.1:"),
                "unexpected finishing label: {}",
                finishing.text
            );
            assert_eq!(finishing.progress(), Some(0.85));

            let (dx, dy) = page.center_of("dest");
            let target_url = format!("{site}/target");
            page.assert_projected_link(dx, dy, &target_url, "#dest during load");
            let hovered =
                StatusPill::from_state(&target_url, page.tab.url(), page.tab.load_stage())
                    .expect("hover pill");
            assert_eq!(hovered.kind, StatusPillKind::Hover);
            assert_eq!(hovered.text, target_url);
            assert_eq!(hovered.progress(), None);

            // 3. 放行图片后加载完成：未悬停自动收起，悬停链接仍显示完整来源 URL。
            img_gate.release();
            page.wait_loaded("Slow Page");
            assert_eq!(page.tab.load_stage(), LoadStage::Idle);
            assert_eq!(
                StatusPill::from_state("", page.tab.url(), page.tab.load_stage()),
                None
            );
            let hovered_idle =
                StatusPill::from_state(&target_url, page.tab.url(), page.tab.load_stage())
                    .expect("idle hover pill");
            assert_eq!(hovered_idle.text, target_url);
        },
    );
}

/// 表单内容远大于单批事件的上限，要分块送出，再随新文档送进另一个进程。
#[test]
fn a_large_form_reaches_the_server_through_both_renderer_processes() {
    const SIZE: usize = 20 << 20;
    let end = deadline();
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let base = format!("http://{}", listener.local_addr().expect("local addr"));
    let (tx, received) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            thread::spawn(move || upload(stream, &tx));
        }
    });
    let mut tab = LiveTab::open(941, format!("{base}/form"), (640., 480.), end);
    tab.wait_loaded("Form");
    tab.eval(&format!(
        "const form = document.forms[0];
         form.addEventListener('formdata', e => e.formData.set('file', new File([new Uint8Array({SIZE}).fill(97)], 'a.bin')));
         form.requestSubmit()"
    ));
    tab.wait_loaded("Received");
    let (line, length) = received
        .recv_timeout(Duration::from_secs(5))
        .expect("upload");
    assert_eq!(line, "POST /upload HTTP/1.1");
    assert!(length > SIZE, "{length}");
    assert_eq!(tab.eval("document.referrer"), format!("{base}/form"));
}

fn upload(stream: TcpStream, received: &mpsc::Sender<(String, usize)>) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = value.parse().ok()?;
        }
    }
    let got = io::copy(&mut reader.take(length), &mut io::sink()).ok()?;
    let page = if length > 0 {
        let _ = received.send((first.trim_end().to_owned(), got as usize));
        "<!doctype html><title>Received</title>done"
    } else {
        "<!doctype html><title>Form</title><form action=/upload method=post enctype=multipart/form-data><input name=a></form>"
    };
    write_response(stream, "text/html", page.as_bytes()).ok()
}

#[test]
fn remote_frame_key_release_navigates_only_the_child() {
    let end = deadline();
    with_server(
        |request, stream| {
            let body = if request.path() == "/next" {
                "<!doctype html><script>alert('child navigated')</script>"
            } else {
                r#"<!doctype html><body>Child<script>
                    let pressed = false;
                    addEventListener('keydown', () => pressed = true);
                    addEventListener('keyup', () => { if (pressed) location.href = '/next' });
                </script>"#
            };
            let _ = write_response(stream, "text/html", body.as_bytes());
        },
        |child| {
            with_server(
                move |_, stream| {
                    let html = format!(
                        r#"<!doctype html><title>Parent</title>
                        <iframe id="remote" src="{child}/" style="border:0;border-radius:16px;width:200px;height:120px"
                         onload="document.title='ChildReady'"></iframe>"#
                    );
                    let _ = write_response(stream, "text/html", html.as_bytes());
                },
                |base| {
                    let mut tab = LiveTab::open(943, format!("{base}/"), (640., 480.), end);
                    tab.wait_loaded("ChildReady");
                    let generation = tab.tab.generation();
                    let (x, y) = tab.center_of("remote");
                    for (kind, buttons) in [(PointerKind::Down, 1), (PointerKind::Up, 0)] {
                        assert_eq!(
                            tab.tab.dispatch_input(PageInput::Pointer {
                                kind,
                                pointer: Pointer {
                                    x,
                                    y,
                                    buttons,
                                    count: 1,
                                    ..Default::default()
                                },
                                target: None,
                            }),
                            Some(0)
                        );
                    }
                    assert_ne!(tab.tab.keyboard_target().2, 0);
                    for down in [true, false] {
                        assert_eq!(
                            tab.tab.dispatch_input(PageInput::Key {
                                down,
                                key: verve_dom::Key::named("Enter"),
                            }),
                            Some(0)
                        );
                    }
                    tab.wait("new child document", |t| !t.dialogs.is_empty());
                    let dialog = tab.dialogs.remove(0);
                    assert_eq!(dialog.message, "child navigated");
                    assert_eq!(tab.tab.generation(), generation);
                    assert_eq!(tab.tab.url(), format!("{base}/"));
                    tab.tab
                        .answer_dialog(&dialog, verve_dom::DialogAnswer::Ok(None), false);
                    tab.tab.close();
                },
            );
        },
    );
}

/// 独立渲染进程里的 `alert`/`confirm`/`prompt` 经管道双向往返，切页或勾选拦截后都能恢复。
#[test]
fn page_dialogs_roundtrip_across_the_renderer_process() {
    use verve_dom::{DialogAnswer, DialogKind};

    let end = deadline();
    let html = r#"<!doctype html><title>DialogProc</title>
        <button id="ask" style="position:absolute;left:10px;top:10px;width:120px;height:40px">Ask</button>
        <script>
          var out = [];
          ask.onclick = () => {
            alert('hi');
            const ok = confirm('proceed?');
            const name = prompt('name?', 'verve');
            const blocked = confirm('again?');
            out.push([ok, name, blocked]);
            document.title = 'DialogDone';
          };
        </script>"#;
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let base = format!("http://{}", listener.local_addr().expect("local addr"));
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let _ = write_response(stream, "text/html", html.as_bytes());
        }
    });
    let mut tab = LiveTab::open(942, format!("{base}/"), (640., 480.), end);
    tab.wait_loaded("DialogProc");
    let (x, y) = tab.center_of("ask");
    for (kind, buttons) in [(PointerKind::Down, 1), (PointerKind::Up, 0)] {
        tab.tab.send_input(PageInput::Pointer {
            kind,
            pointer: Pointer {
                x,
                y,
                button: 0,
                buttons,
                count: 1,
                ..Default::default()
            },
            target: None,
        });
    }
    let next_dialog = |tab: &mut LiveTab, name: &str| {
        tab.wait(name, |this| !this.dialogs.is_empty());
        tab.dialogs.remove(0)
    };
    let d1 = next_dialog(&mut tab, "alert");
    assert_eq!(d1.kind, DialogKind::Alert);
    assert_eq!(d1.message, "hi");
    assert!(!d1.repeated);
    tab.tab.answer_dialog(&d1, DialogAnswer::Ok(None), false);

    let d2 = next_dialog(&mut tab, "confirm");
    assert_eq!(d2.kind, DialogKind::Confirm);
    assert!(d2.repeated);
    tab.tab.answer_dialog(&d2, DialogAnswer::Ok(None), false);

    let d3 = next_dialog(&mut tab, "prompt");
    assert_eq!(
        d3.kind,
        DialogKind::Prompt {
            default: "verve".into()
        }
    );
    tab.tab
        .answer_dialog(&d3, DialogAnswer::Ok(Some("browser".into())), true);

    tab.wait("dialog done", |this| this.tab.title() == "DialogDone");
    assert_eq!(
        tab.eval("JSON.stringify(out)"),
        r#"[[true,"browser",false]]"#
    );
}
