//! 表单从页面提交到标签、历史和下载的完整过程。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;

use super::*;

/// 服务器收到的请求：首行、`Referer`、`Content-Type` 和内容。
#[derive(Debug, PartialEq)]
struct Asked {
    line: String,
    referer: String,
    content: String,
}

const PAGE: &str = r#"<!doctype html><title>Form</title><body>
    <form id="find" action="/find"><input name="q" value="two words"></form>
    <form id="send" action="/send" method="post"><input name="name" value="中"></form>
    <form id="export" action="/export" method="post"><input name="all" value="1"></form>
    <form id="tab" action="/send" method="post" target="_blank"><input name="a" value="b"></form>
    <form id="needed" action="/send" method="post"><input name="name" required></form>"#;

fn answer(mut stream: TcpStream, asked: &mpsc::Sender<Asked>) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let (mut referer, mut length) = (String::new(), 0);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        match name.to_ascii_lowercase().as_str() {
            "referer" => referer = value.to_owned(),
            "content-length" => length = value.parse().ok()?,
            _ => {}
        }
    }
    let mut content = vec![0; length];
    reader.read_exact(&mut content).ok()?;
    let line = first.trim_end().trim_end_matches(" HTTP/1.1").to_owned();
    if line.ends_with("favicon.ico") {
        return None;
    }
    let (headers, body) = if line.ends_with("/export") {
        let file = "Content-Type: text/csv\r\nContent-Disposition: attachment; filename=all.csv";
        (file, "a,b".to_owned())
    } else if line.contains("/form") {
        ("Content-Type: text/html", PAGE.to_owned())
    } else {
        let title = format!("<!doctype html><title>{line}</title>done");
        ("Content-Type: text/html", title)
    };
    let _ = asked.send(Asked {
        line,
        referer,
        content: String::from_utf8(content).ok()?,
    });
    let length = body.len();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\n{headers}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
    )
    .ok()
}

struct Page {
    tab: TabSession,
    asked: mpsc::Receiver<Asked>,
    actions: Vec<TabAction>,
    base: String,
}

impl Page {
    fn open() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let base = format!("http://{}", listener.local_addr().expect("local address"));
        let (tx, asked) = mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let tx = tx.clone();
                std::thread::spawn(move || answer(stream, &tx));
            }
        });
        let mut page = Self {
            tab: TabSession::new_with_activation(init(format!("{base}/form")), true),
            asked,
            actions: Vec::new(),
            base,
        };
        page.titled("Form");
        assert_eq!(page.next().line, "GET /form");
        page
    }

    fn wait(&mut self, what: &str, mut ready: impl FnMut(&mut Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            self.actions.extend(self.tab.poll().1);
            if ready(self) {
                return;
            }
            let (url, title) = (self.tab.url(), self.tab.title());
            assert!(Instant::now() < end, "{what}: {url} {title:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn titled(&mut self, title: &str) {
        self.wait(title, |page| {
            !page.tab.is_loading() && page.tab.title() == title
        });
    }

    fn next(&self) -> Asked {
        self.asked
            .recv_timeout(Duration::from_secs(5))
            .expect("a request")
    }

    fn run(&self, script: &str) -> String {
        self.tab
            .eval_blocking(script.to_owned(), Duration::from_secs(5))
            .expect("page script")
    }
}

fn init(url: String) -> TabInit {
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
    }
}

#[test]
fn a_search_form_opens_its_results_and_keeps_where_it_came_from() {
    let mut page = Page::open();
    let form = format!("{}/form", page.base);
    let results = || Asked {
        line: "GET /find?q=two+words".into(),
        referer: form.clone(),
        content: String::new(),
    };
    page.run("find.requestSubmit()");
    page.titled("GET /find?q=two+words");
    assert_eq!(page.next(), results());
    // 刷新和前进沿用打开它时的来源，与页面读到的一致。
    page.tab.reload();
    page.titled("GET /find?q=two+words");
    assert_eq!(page.next(), results());
    assert_eq!(page.run("document.referrer"), form);
    let shown = page.tab.generation();
    page.run("location.reload()");
    page.wait("reload", |page| page.tab.generation() != shown);
    page.titled("GET /find?q=two+words");
    assert_eq!(page.next(), results());
    assert!(page.tab.back());
    page.titled("Form");
    assert_eq!(page.next().referer, "");
    assert!(page.tab.forward());
    page.titled("GET /find?q=two+words");
    assert_eq!(page.next(), results());
}

#[test]
fn a_posted_form_is_sent_once_and_a_reload_only_asks_for_the_address() {
    let mut page = Page::open();
    page.run("send.requestSubmit()");
    page.titled("POST /send");
    let asked = page.next();
    assert_eq!(asked.line, "POST /send");
    assert_eq!(asked.content, "name=%E4%B8%AD");
    assert_eq!(asked.referer, format!("{}/form", page.base));
    page.tab.reload();
    page.titled("GET /send");
    let asked = page.next();
    assert_eq!(
        (asked.line.as_str(), asked.content.as_str()),
        ("GET /send", "")
    );
}

#[test]
fn a_file_that_answers_a_form_is_saved_from_what_came() {
    let mut page = Page::open();
    page.run("document.title = 'Still here'; document.getElementById('export').requestSubmit()");
    let mut saved = None;
    page.wait("download", |page| {
        saved = page.actions.iter().find_map(|action| match action {
            TabAction::Download { request, abandoned } => Some((request.clone(), *abandoned)),
            _ => None,
        });
        saved.is_some()
    });
    let (request, abandoned) = saved.unwrap();
    assert!(!abandoned);
    assert_eq!(request.filename.as_deref(), Some("all.csv"));
    let file = request.file.expect("the answer");
    assert_eq!(
        (file.mime.as_str(), file.bytes.as_slice()),
        ("text/csv", b"a,b".as_slice())
    );
    assert_eq!(page.next().line, "POST /export");
    assert!(page.asked.recv_timeout(Duration::from_millis(100)).is_err());
    // 标签仍停在原来的页面。
    page.titled("Still here");
}

#[test]
fn a_form_for_another_tab_is_sent_when_that_tab_is_shown() {
    let mut page = Page::open();
    page.run("tab.requestSubmit()");
    let mut opened = None;
    page.wait("new tab", |page| {
        opened = page.actions.iter().find_map(|action| match action {
            TabAction::OpenTab { url, opening } => Some((url.clone(), opening.clone())),
            _ => None,
        });
        opened.is_some()
    });
    let (url, opening) = opened.unwrap();
    assert!(page.asked.recv_timeout(Duration::from_millis(100)).is_err());
    let workspace = crate::workspace::Workspace::default();
    let tier = crate::workspace::Tier::Today;
    page.tab = init(url).open(&workspace, tier, String::new(), true, opening);
    page.tab.set_visible(true);
    page.titled("POST /send");
    let asked = page.next();
    assert_eq!(
        (asked.line.as_str(), asked.content.as_str()),
        ("POST /send", "a=b")
    );
    assert_eq!(asked.referer, format!("{}/form", page.base));
}

#[test]
fn a_missing_field_is_named_and_a_form_too_large_is_not_sent() {
    let mut page = Page::open();
    let notice = |page: &mut Page| {
        let mut said = None;
        page.wait("notice", |page| {
            said = page.actions.iter().find_map(|action| match action {
                TabAction::Notice(message) => Some(message.clone()),
                _ => None,
            });
            said.is_some()
        });
        page.actions.clear();
        said.unwrap()
    };
    page.run("needed.requestSubmit()");
    assert_eq!(notice(&mut page), "Please fill out this field.");
    page.run(
        "document.querySelector('#needed input').setCustomValidity(' Too\\n long '.repeat(99));
         needed.requestSubmit()",
    );
    let long = notice(&mut page);
    assert!(
        long.starts_with("Too long Too") && long.chars().count() <= 161,
        "{long}"
    );
    // 调试构建中构造并校验 33 MiB 表单可能超出普通脚本的 5 秒预算。
    page.tab
        .eval_blocking(
            "send.elements[0].value = 'x'.repeat(33 << 20); send.requestSubmit()".into(),
            Duration::from_secs(30),
        )
        .expect("submit oversized form");
    assert_eq!(
        notice(&mut page),
        "This form is too large to send. The limit is 32 MB."
    );
    assert!(page.asked.recv_timeout(Duration::from_millis(100)).is_err());
    assert_eq!(page.tab.title(), "Form");
}
