//! 本机页面提供真实的 HTTP 来源，供 Peek、站点 Boost 和快照测试使用。
//! 每个测试有自己的端口和临时工作区，所有资源来自本进程。
use super::{Window, capture_session};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const SOURCE: &str = r#"<!doctype html><meta charset="utf-8"><title>Source</title>
    <a style="display:block;position:absolute;left:10px;top:10px;width:180px;height:80px"
       href="/preview">Preview</a>"#;
const PREVIEW: &str = r#"<!doctype html><title>Preview</title>
    <body style="background:#def"><h1>Preview</h1>Side by side</body>"#;

const CLICK: &str = r##"<!doctype html><title>Waiting</title>
    <style>body{margin:0;background:#e0e0e0}</style>
    <script>
      let count = 0;
      document.addEventListener("click", () => {
        count++;
        document.body.style.background = count === 1 ? "#c04040" : "#287848";
        document.title = count === 1 ? "Changed" : "Verified";
      });
    </script>"##;

fn respond(mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut request = String::new();
    BufReader::new(&stream).read_line(&mut request)?;
    let body = if request.starts_with("GET /click ") {
        CLICK
    } else if request.starts_with("GET /preview ") {
        PREVIEW
    } else {
        SOURCE
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn run(script: &str) -> Window {
    let root = tempfile::tempdir().expect("isolated site storage");
    with_site(|url| capture_session(Some(url), Some(script), (1200, 800), Some(root.path())))
}

fn with_site<T>(visit: impl FnOnce(&str) -> T) -> T {
    let server = TcpListener::bind("127.0.0.1:0").expect("bind loopback test server");
    server.set_nonblocking(true).expect("configure test server");
    let url = format!(
        "http://{}/",
        server.local_addr().expect("local page address")
    );
    thread::scope(|scope| {
        // 包括断言失败在内，窗口离开作用域即断开通道，服务器随之退出。
        let (_stop, rx) = mpsc::channel::<()>();
        scope.spawn(move || {
            while matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                match server.accept() {
                    Ok((stream, _)) => {
                        let _ = respond(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("loopback page server: {e}"),
                }
            }
        });
        visit(&url)
    })
}

// 窗口合成的过渡帧与 sRGB 舍入会带来少量通道误差。
fn assert_background(window: &Window, at: (u32, u32), expected: [u8; 3]) {
    let pixel = window.frame.get_pixel(at.0, at.1);
    let rgb = [pixel[0], pixel[1], pixel[2]];
    assert!(
        rgb.into_iter()
            .zip(expected)
            .all(|(v, target)| v.abs_diff(target) <= 3),
        "pixel at {at:?}: {rgb:?}, expected {expected:?}"
    );
}

#[test]
fn page_ready_waits_for_pixels_of_the_latest_click() {
    let root = tempfile::tempdir().expect("isolated click test");
    let window = with_site(|url| {
        let page = format!("{url}click");
        capture_session(
            [page.as_str()],
            Some("rune-click-pixels.json"),
            (1200, 800),
            Some(root.path()),
        )
    });
    assert!(window.element("page-title:Verified").is_some());
    // 标题通知可以先到。此时不能截图到第一次点击的红色画面。
    assert_background(&window, (750, 400), [0x28, 0x78, 0x48]);
}

#[test]
fn an_expired_background_tab_can_be_restored_as_a_new_session() {
    use verve_browser::url_bar::START_URL;
    use verve_browser::workspace::{SavedTab, Tier, WorkspaceFile};

    with_site(|url| {
        let dir = tempfile::tempdir().expect("isolated archive");
        let root = dir.path();
        let (file, state) =
            WorkspaceFile::open(root, async_channel::bounded(1).0).expect("workspace");
        let mut workspace = state.workspace;
        workspace.current_mut().selected = Some(1);
        // 两项都已过期。只应归档后台网址，当前标签必须保留。
        let expired = SavedTab {
            id: 2,
            space: workspace.active,
            profile: workspace.current().profile,
            tier: Tier::Today,
            pin: None,
            title: "Source".into(),
            url: url.into(),
            last_seen: 1,
        };
        let visible = SavedTab {
            id: 1,
            title: "New Tab".into(),
            url: START_URL.into(),
            ..expired.clone()
        };
        file.save(workspace, vec![visible, expired]);
        drop(file);

        let window = capture_session(None, Some("rune-archive.json"), (1200, 800), Some(root));
        assert!(window.element("page-title:Source").is_some());
        let state = WorkspaceFile::read(root).expect("restored workspace");
        assert!(state.workspace.archive.is_empty());
        assert!(state.tabs.iter().any(|t| t.id == 1 && t.url == START_URL));
        let restored = state
            .tabs
            .iter()
            .find(|t| t.url == url)
            .expect("restored page");
        assert_ne!(restored.id, 2);
        assert_eq!(state.workspace.current().selected, Some(restored.id));
    });
}

#[test]
fn double_clicking_a_restorable_pin_can_change_its_name_without_renaming_the_page() {
    let window = run("rune-pin.json");
    assert_eq!(
        window.element("tab-1").expect("pinned tab")["label"],
        "调研手册"
    );
    assert!(window.element("page-title:Source").is_some());
    assert!(window.element("command-palette").is_none());
}

#[test]
fn preview_link_and_shift_click_share_peek_and_can_open_a_split() {
    let window = run("rune-peek.json");
    let [divider, ..] = window.rect("divider-0");
    assert!(window.rect("viewport-1")[0] < divider);
    assert!(window.rect("viewport")[0] > divider);
    assert_background(&window, (940, 400), [221, 238, 255]);
}

#[test]
fn applying_a_css_boost_changes_webpage_pixels() {
    let window = run("rune-boost.json");
    assert_background(&window, (450, 320), [56, 68, 170]);
}

#[test]
fn saved_page_opens_in_a_viewer_with_visible_actions() {
    let window = run("rune-snapshot.json");
    let [_, y, _, h] = window.rect("snapshot-viewer");
    let [_, preview, _, height] = window.rect("snapshot-ready");
    for name in ["snapshot-files", "snapshot-copy", "snapshot-open"] {
        let [_, top, _, button_height] = window.rect(name);
        assert!(
            top >= preview + height && top + button_height <= y + h,
            "{name}"
        );
    }
}
