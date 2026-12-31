//! 页面触发下载时，标签不能离开用户正在看的文档。

use std::io::Write;
use std::net::TcpListener;

use verve::browser_net::PageReferrer;

use super::*;
use crate::downloads::Request;

const PAGE: &str = r#"<!doctype html><title>Files</title><body>
    <a id="attachment" href="/report">Report</a>
    <a id="named" href="/named.txt" download="Renamed.txt">Named</a>
    <a id="archive" href="/archive.zip">Archive</a>
    <a id="page" href="/next">Next</a>
    <a id="missing" href="/missing.zip">Missing</a>
    <input id="field" value="">"#;

fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
    let base = format!("http://{}", listener.local_addr().expect("local address"));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    base
}

fn answer(mut stream: std::net::TcpStream) {
    use std::io::BufRead;
    let mut lines = std::io::BufReader::new(&stream).lines();
    let Some(Ok(first)) = lines.next() else {
        return;
    };
    while lines
        .next()
        .is_some_and(|line| line.is_ok_and(|l| !l.is_empty()))
    {}
    drop(lines);
    let path = first.split(' ').nth(1).unwrap_or("/");
    let (status, headers, body) = match path {
        "/report" => (
            "200 OK",
            "Content-Type: text/html\r\nContent-Disposition: attachment; filename=\"q3.html\"",
            "<title>Not shown</title>",
        ),
        "/archive.zip" => ("200 OK", "Content-Type: application/zip", "PK"),
        "/missing.zip" => (
            "404 Not Found",
            "Content-Type: text/html",
            "<title>Missing</title>gone",
        ),
        "/next" => (
            "200 OK",
            "Content-Type: text/html",
            "<title>Next</title>next",
        ),
        "/frame" => (
            "200 OK",
            "Content-Type: text/html",
            "<title>Outer</title><iframe src=\"/report\"></iframe>",
        ),
        _ => ("200 OK", "Content-Type: text/html", PAGE),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\n{headers}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

struct Page {
    tab: TabSession,
    actions: Vec<TabAction>,
    frames: usize,
}

impl Page {
    fn open(url: String) -> Self {
        Self {
            tab: TabSession::new_with_activation(
                TabInit {
                    id: 1,
                    url,
                    viewport: (800.0, 600.0, 1.0),
                    dark: false,
                    visible: true,
                    measurer: Arc::new(HeadlessMeasurer),
                    cookies: BrowserCookies::new(),
                    remote_fonts: false,
                    wake: Arc::new(|| {}),
                },
                true,
            ),
            actions: Vec::new(),
            frames: 0,
        }
    }

    fn wait(&mut self, what: &str, mut ready: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let (view, actions) = self.tab.poll();
            self.frames += usize::from(view.is_some_and(|view| view.display_list.is_some()));
            self.actions.extend(actions);
            if ready(self) {
                return;
            }
            assert!(
                Instant::now() < end,
                "{what}: {} {:?} {:?}",
                self.tab.url(),
                self.tab.title(),
                self.actions
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn titled(&mut self, title: &str) {
        self.wait(title, |page| {
            !page.tab.is_loading() && page.tab.title() == title
        });
    }

    fn run(&self, script: &str) -> String {
        self.tab
            .eval_blocking(script.to_owned(), Duration::from_secs(5))
            .expect("page script")
    }

    fn download(&mut self) -> (Request, bool) {
        let mut found = None;
        self.wait("download", |page| {
            found = page
                .actions
                .iter()
                .position(|action| matches!(action, TabAction::Download { .. }));
            found.is_some()
        });
        match self.actions.remove(found.expect("download")) {
            TabAction::Download { request, abandoned } => (*request, abandoned),
            _ => unreachable!(),
        }
    }
}

#[test]
fn a_link_that_only_yields_a_file_leaves_the_page_and_its_state_in_place() {
    let base = serve();
    let mut page = Page::open(base.clone());
    page.titled("Files");
    let generation = page.tab.generation();
    page.run("field.value = 'draft'; window.kept = 7");

    for (id, path) in [("attachment", "/report"), ("archive", "/archive.zip")] {
        page.run(&format!("document.getElementById('{id}').click()"));
        let (request, abandoned) = page.download();
        assert_eq!(request.url, format!("{base}{path}"));
        assert!(!abandoned, "{id} came from a page that is still shown");
        assert_eq!(page.tab.generation(), generation);
        assert_eq!(page.tab.url(), format!("{base}/"));
        assert!(!page.tab.is_loading() && !page.tab.can_back());
        assert_eq!(page.run("field.value + window.kept"), "draft7");
        // 回到前台的页面要继续绘制，不能一直当自己在后台。
        page.wait("page is shown again", |page| {
            page.run("document.visibilityState") == "visible"
        });
        page.frames = 0;
        page.run("document.body.style.background = document.body.style.background ? '' : 'red'");
        page.wait("fresh frame", |page| page.frames > 0);
    }

    // 原页面仍能正常导航，历史里没有留下下载地址。
    page.run("document.getElementById('page').click()");
    page.titled("Next");
    assert!(page.tab.can_back());
    page.tab.back();
    page.titled("Files");
    assert!(!page.tab.can_back());
}

#[test]
fn an_error_page_for_a_file_address_is_shown_instead_of_saved() {
    let mut page = Page::open(serve());
    page.titled("Files");
    page.run("document.getElementById('missing').click()");
    page.titled("Missing");
    assert!(
        !page
            .actions
            .iter()
            .any(|action| matches!(action, TabAction::Download { .. }))
    );
}

#[test]
fn a_page_may_start_one_download_by_itself_and_the_rest_wait_for_the_user() {
    let base = serve();
    let mut page = Page::open(base.clone());
    page.titled("Files");
    page.run("document.getElementById('named').click()");
    let (first, abandoned) = page.download();
    assert_eq!(first.filename.as_deref(), Some("Renamed.txt"));
    assert!(first.allowed && !abandoned);
    page.run(
        "const link = document.createElement('a');
         link.download = 'made.txt';
         link.href = URL.createObjectURL(new Blob(['made here'], {type: 'text/plain'}));
         link.click(); URL.revokeObjectURL(link.href)",
    );
    let (second, _) = page.download();
    assert!(!second.allowed);
    assert_eq!(second.file.expect("blob content").bytes, b"made here");
}

#[test]
fn a_new_tab_that_only_downloads_is_reported_as_abandoned() {
    let base = serve();
    let mut page = Page::open(format!("{base}/report"));
    let (request, abandoned) = page.download();
    assert!(abandoned && request.allowed);
    assert_eq!(request.url, format!("{base}/report"));
}

#[test]
fn an_attachment_in_a_frame_is_saved_without_touching_the_outer_page() {
    let base = serve();
    let mut page = Page::open(format!("{base}/frame"));
    let (request, abandoned) = page.download();
    assert_eq!(request.url, format!("{base}/report"));
    assert!(!abandoned);
    page.titled("Outer");
}

#[test]
fn the_menu_saves_addresses_at_once_and_reads_page_made_files_from_the_page() {
    let base = serve();
    let mut page = Page::open(base.clone());
    page.titled("Files");
    // 页面用掉自己的一次机会后，用户的选择仍不需要确认。
    page.run("document.getElementById('named').click()");
    page.download();
    let url = format!("{base}/archive.zip");
    let referrer = Some(PageReferrer {
        url: base.clone(),
        policy: String::new(),
    });
    let source = RequestSource {
        origin: Some(base.clone()),
        user_activated: true,
        referrer: referrer.clone(),
    };
    let request = page
        .tab
        .save(url.clone(), &source)
        .expect("network address");
    assert_eq!((request.url, request.file), (url, None));
    assert_eq!(request.referrer, referrer);
    assert!(request.allowed && request.page.starts_with(&base));

    let blob = page.run("URL.createObjectURL(new Blob(['made here'], { type: 'image/png' }))");
    assert!(page.tab.save(blob.clone(), &source).is_none());
    let (request, abandoned) = page.download();
    let file = request.file.expect("page file");
    assert_eq!(
        (file.mime.as_str(), file.bytes.as_slice()),
        ("image/png", b"made here".as_slice())
    );
    assert!(request.allowed && !abandoned);

    page.run(&format!("URL.revokeObjectURL('{blob}')"));
    assert!(page.tab.save(blob.clone(), &source).is_none());
    let (request, _) = page.download();
    assert_eq!((request.url, request.file), (blob, None));
}
