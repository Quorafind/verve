//! Integration tests for asynchronous CSS `<link>` patterns:
//! - `<link rel="stylesheet" media="print" onload="this.media='all'">`
//! - `<link rel="preload" as="style" onload="this.rel='stylesheet'">`
//! - late-assigned `link.rel` / `link.href` after `appendChild`
//! - live `link.disabled` / `link.media` / `link.href` toggling
#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::common::{Page, on_page, style};
use verve_dom::{CorsMode, LoadError, LoadRequest, LoadResult, Loader, Options};

type FetchCounts = Rc<RefCell<HashMap<String, usize>>>;
type PendingFetch = (LoadRequest, Box<dyn FnOnce(LoadResult)>);
type PendingQueue = Rc<RefCell<Vec<PendingFetch>>>;

struct QueueLoader {
    files: HashMap<String, Vec<u8>>,
    counts: FetchCounts,
    queue: PendingQueue,
}

struct SharedLoader(Rc<QueueLoader>);

impl Loader for SharedLoader {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        self.0.queue.borrow_mut().push((request, done));
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "app"
    }
}

impl QueueLoader {
    fn answer(&self, request: LoadRequest) -> LoadResult {
        let path = request.url.path().trim_start_matches('/').to_owned();
        *self.counts.borrow_mut().entry(path.clone()).or_default() += 1;
        let mime = if path.ends_with(".html") {
            "text/html"
        } else {
            "text/css"
        };
        match self.files.get(&path) {
            Some(body) => LoadResult {
                status: 200,
                url: request.url,
                mime: Some(mime.to_owned()),
                headers: Vec::new(),
                body: Ok(body.clone()),
            },
            None => LoadResult {
                status: 404,
                url: request.url,
                mime: None,
                headers: Vec::new(),
                body: Err(LoadError {
                    code: -6,
                    description: "ERR_FILE_NOT_FOUND".into(),
                }),
            },
        }
    }
}

fn setup(files: &[(&str, &str)]) -> (Page, Rc<QueueLoader>, FetchCounts, PendingQueue) {
    let counts = Rc::new(RefCell::new(HashMap::new()));
    let queue = Rc::new(RefCell::new(Vec::new()));
    let loader = Rc::new(QueueLoader {
        files: files
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
            .collect(),
        counts: Rc::clone(&counts),
        queue: Rc::clone(&queue),
    });
    let page = Page::new(Options {
        loader: Some(Box::new(SharedLoader(Rc::clone(&loader)))),
        ..Options::default()
    });
    (page, loader, counts, queue)
}

fn drain(page: &mut Page, loader: &QueueLoader, queue: &RefCell<Vec<PendingFetch>>) {
    for _ in 0..50 {
        page.document.pump_loads(&mut page.runtime);
        page.settle();
        let batch = std::mem::take(&mut *queue.borrow_mut());
        if batch.is_empty() {
            if !page.document.pump_loads(&mut page.runtime) {
                break;
            }
            continue;
        }
        for (req, done) in batch {
            done(loader.answer(req));
        }
    }
    page.document.pump_loads(&mut page.runtime);
    page.settle();
}

#[test]
fn failed_sheet_reports_only_to_capture_and_target_before_window_load() {
    on_page(|| {
        let html = r#"<!doctype html>
            <script>
              const seen = [];
              addEventListener('error', () => seen.push('bubble'));
              addEventListener('error', () => seen.push('capture'), true);
              addEventListener('load', () => seen.push('window'));
              const link = document.createElement('link');
              link.rel = 'stylesheet';
              link.href = '/missing.css';
              link.onerror = event => seen.push(event.type, event.bubbles,
                  event.cancelable, event.composed, link.sheet === null);
              document.head.appendChild(link);
            </script>"#;
        let (mut page, loader, counts, queue) = setup(&[("index.html", html)]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        assert_eq!(counts.borrow().get("missing.css"), Some(&1));
        assert_eq!(
            page.eval("seen.join(',')"),
            "capture,error,false,false,false,true,window"
        );
    });
}

#[test]
fn http_error_keeps_an_empty_sheet_but_never_parses_the_error_body() {
    on_page(|| {
        let html = r#"<!doctype html>
            <script>
              const seen = [], sheets = document.styleSheets;
              addEventListener('load', () => seen.push('window'));
            </script>
            <link title="Light" rel="stylesheet" href="/missing.css"
              onerror="seen.push('error', sheets[0] === this.sheet)">
            <script>
              const link = document.querySelector('link'), saved = link.sheet;
              seen.push(sheets.length, saved.title, saved.cssRules.length);
            </script>
            <p id="p">hello</p>"#;
        let (mut page, loader, _, queue) =
            setup(&[("index.html", html), ("a.css", "#p { margin-top: 9px }")]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        let (request, done) = queue.borrow_mut().pop().unwrap();
        done(loader.answer(request));
        page.document.pump_loads(&mut page.runtime);
        let (request, done) = queue.borrow_mut().pop().unwrap();
        let mut response = loader.answer(request);
        response.body = Ok(b"#p { margin-top: 23px }".to_vec());
        response.mime = Some("text/css".into());
        done(response);
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("seen.join(',')"), "1,Light,0,error,true,window");
        assert_ne!(style(&mut page, "p", "margin-top"), "23px");
        page.eval("link.href = '/a.css'");
        assert_eq!(
            page.eval("String(sheets[0] === undefined && saved.ownerNode === null)"),
            "true"
        );
        drain(&mut page, &loader, &queue);
        assert_eq!(
            page.eval("String(sheets[0] === link.sheet && saved !== link.sheet)"),
            "true"
        );
        assert_eq!(style(&mut page, "p", "margin-top"), "9px");
    });
}

#[test]
fn stylesheet_request_mode_is_fixed_before_attribute_changes() {
    on_page(|| {
        let (mut page, loader, _, queue) = setup(&[
            ("index.html", "<!doctype html><head></head>"),
            ("a.css", "p { color: red }"),
        ]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        page.eval(
            "const link = document.createElement('link');
             link.rel = 'stylesheet'; link.href = 'app://other/a.css';
             document.head.appendChild(link); link.crossOrigin = 'anonymous';",
        );
        let (request, done) = queue.borrow_mut().pop().unwrap();
        assert_eq!(request.cors, CorsMode::NoCors);
        done(loader.answer(request));
        drain(&mut page, &loader, &queue);
        assert_eq!(
            page.eval("(() => { try { link.sheet.cssRules; return 'none' } catch (e) { return e.name } })()"),
            "SecurityError"
        );
        page.eval(
            "const same = document.createElement('link');
             same.rel = 'stylesheet'; same.crossOrigin = 'anonymous';
             same.href = '/a.css'; document.head.appendChild(same);
             same.removeAttribute('crossorigin');",
        );
        let (request, done) = queue.borrow_mut().pop().unwrap();
        assert_eq!(request.cors, CorsMode::Cors { credentials: false });
        done(loader.answer(request));
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("String(same.sheet.cssRules.length)"), "1");
    });
}

#[test]
fn network_error_sheet_is_empty_and_not_origin_clean() {
    on_page(|| {
        let (mut page, loader, _, queue) = setup(&[("index.html", "<!doctype html><head></head>")]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        page.eval(
            "const link = document.createElement('link');
             link.rel = 'stylesheet'; link.href = '/broken.css';
             let event = ''; link.onerror = () => event = 'error';
             document.head.appendChild(link);",
        );
        let (request, done) = queue.borrow_mut().pop().unwrap();
        done(LoadResult::failed(request.url, -2, "ERR_FAILED"));
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("event"), "error");
        assert_eq!(
            page.eval("String(document.styleSheets[0] === link.sheet)"),
            "true"
        );
        assert_eq!(
            page.eval("(() => { try { link.sheet.cssRules; return 'none' } catch (e) { return e.name } })()"),
            "SecurityError"
        );
    });
}

#[test]
fn wrong_mime_stylesheet_reports_error_without_exposing_response() {
    on_page(|| {
        let (mut page, loader, _, queue) = setup(&[
            ("index.html", "<!doctype html><head></head>"),
            ("a.css", "p { color: red }"),
        ]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        page.eval(
            "let event = ''; const link = document.createElement('link');
             link.rel = 'stylesheet'; link.href = '/a.css';
             link.onerror = () => event = 'error';
             document.head.appendChild(link);",
        );
        let (request, done) = queue.borrow_mut().pop().unwrap();
        let mut response = loader.answer(request);
        response.mime = Some("text/plain".into());
        done(response);
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("event"), "error");
        assert_eq!(
            page.eval("(() => { try { link.sheet.cssRules; return 'none' } catch (e) { return e.name } })()"),
            "SecurityError"
        );
    });
}

#[test]
fn same_custom_origin_without_mime_loads_and_remains_readable() {
    on_page(|| {
        let (mut page, loader, _, queue) = setup(&[
            ("index.html", "<!doctype html><head></head>"),
            ("a.css", "p { color: red }"),
        ]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        page.eval(
            "let event = ''; const link = document.createElement('link');
             link.rel = 'stylesheet'; link.href = '/a.css';
             link.onload = () => event = 'load';
             document.head.appendChild(link);",
        );
        let (request, done) = queue.borrow_mut().pop().unwrap();
        let mut response = loader.answer(request);
        response.mime = None;
        done(response);
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("event"), "load");
        assert_eq!(page.eval("String(link.sheet.cssRules.length)"), "1");
    });
}

#[test]
fn cross_origin_stylesheet_cors_accepts_only_allowed_response() {
    on_page(|| {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{Ipv4Addr, TcpListener};

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten().take(2) {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let allow = if first.contains("/allowed.css") {
                    "Access-Control-Allow-Origin: *\r\n"
                } else {
                    ""
                };
                let body = "p { color: red }";
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\n{allow}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let (mut page, _, _, _) = setup(&[("index.html", "<!doctype html><head></head>")]);
        page.runtime.set_permissions(verve::Permissions::all());
        page.document.load_html(
            &mut page.runtime,
            &format!("http://localhost:{port}/page"),
            "<!doctype html><head></head>",
        );
        page.eval(&format!(
            "let events = [];
             function add(path) {{
               const link = document.createElement('link');
               link.rel = 'stylesheet'; link.crossOrigin = 'anonymous';
               link.href = 'http://127.0.0.1:{port}/' + path;
               link.onload = () => events.push(path + ':load');
               link.onerror = () => events.push(path + ':error');
               document.head.appendChild(link); return link;
             }}
             const allowed = add('allowed.css'), denied = add('denied.css');"
        ));
        for _ in 0..500 {
            page.settle();
            page.runtime.run_network_until(None);
            page.document.pump_loads(&mut page.runtime);
            if page.eval("String(events.length)") == "2" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            page.eval("events.sort().join(',')"),
            "allowed.css:load,denied.css:error"
        );
        assert_eq!(page.eval("String(allowed.sheet.cssRules.length)"), "1");
        assert_eq!(
            page.eval("(() => { try { denied.sheet.cssRules; return 'none' } catch (e) { return e.name } })()"),
            "SecurityError"
        );
    });
}

#[test]
fn loopback_stylesheet_redirect_chain_preserves_origin_clean() {
    on_page(|| {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{Ipv4Addr, TcpListener};

        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let second = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let first_port = first.local_addr().unwrap().port();
        let second_port = second.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in first.incoming().flatten().take(4) {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let location = if request.contains(" /same.css ") {
                    Some(format!("http://127.0.0.1:{first_port}/same-final.css"))
                } else if request.contains(" /cross.css ") {
                    Some(format!("http://127.0.0.1:{second_port}/middle.css"))
                } else {
                    None
                };
                if let Some(location) = location {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                } else if request.contains(" /same-final.css ")
                    || request.contains(" /cross-final.css ")
                {
                    let body = if request.contains(" /same-final.css ") {
                        "#p { margin-left: 21px }"
                    } else {
                        "#p { margin-right: 37px }"
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                } else {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                }
            }
        });
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = second.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                if request.contains(" /middle.css ") {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{first_port}/cross-final.css\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                } else {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                }
            }
        });
        let (mut page, _, _, _) = setup(&[]);
        page.runtime.set_permissions(verve::Permissions::all());
        page.document.load_html(
            &mut page.runtime,
            &format!("http://127.0.0.1:{first_port}/page"),
            "<!doctype html><head></head><body><p id='p'>hello</p></body>",
        );
        page.eval(
            "let events = [];
             function add(href) {
               const link = document.createElement('link');
               link.rel = 'stylesheet'; link.href = href;
               link.onload = () => events.push(href + ':load');
               link.onerror = () => events.push(href + ':error');
               document.head.appendChild(link); return link;
             }
             const same = add('/same.css'), cross = add('/cross.css');",
        );
        for _ in 0..500 {
            page.settle();
            page.runtime.run_network_until(None);
            page.document.pump_loads(&mut page.runtime);
            if page.eval("String(events.length)") == "2" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            page.eval("events.sort().join(',')"),
            "/cross.css:load,/same.css:load"
        );
        assert_eq!(style(&mut page, "p", "margin-left"), "21px");
        assert_eq!(style(&mut page, "p", "margin-right"), "37px");
        assert_eq!(page.eval("String(same.sheet.cssRules.length)"), "1");
        assert_eq!(
            page.eval("['cssRules', 'insertRule', 'deleteRule'].map(name => { try { if (name === 'cssRules') cross.sheet.cssRules; else if (name === 'insertRule') cross.sheet.insertRule('p {}', 0); else cross.sheet.deleteRule(0); return 'none' } catch (error) { return error.name } }).join(',')"),
            "SecurityError,SecurityError,SecurityError"
        );
        assert_eq!(
            page.eval("cross.sheet.href"),
            format!("http://127.0.0.1:{first_port}/cross.css")
        );
    });
}

#[test]
fn custom_loader_imports_keep_cross_origin_rules_protected() {
    on_page(|| {
        let html = r#"<!doctype html><head>
            <style>@import "app://site/same.css"; @import "app://other/cross.css";</style>
            </head><body><p id="p">hello</p></body>"#;
        let (mut page, loader, counts, queue) = setup(&[
            ("index.html", html),
            ("same.css", "#p { margin-left: 23px }"),
            ("cross.css", "#p { margin-right: 41px }"),
        ]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        assert_eq!(counts.borrow().get("same.css"), Some(&1));
        assert_eq!(counts.borrow().get("cross.css"), Some(&1));
        assert_eq!(style(&mut page, "p", "margin-left"), "23px");
        assert_eq!(style(&mut page, "p", "margin-right"), "41px");
        assert_eq!(
            page.eval("const rules = document.querySelector('style').sheet.cssRules; const same = rules[0].styleSheet, cross = rules[1].styleSheet; String(same.cssRules.length)"),
            "1"
        );
        assert_eq!(
            page.eval("['cssRules', 'insertRule', 'deleteRule'].map(name => { try { if (name === 'cssRules') cross.cssRules; else if (name === 'insertRule') cross.insertRule('p {}', 0); else cross.deleteRule(0); return 'none' } catch (error) { return error.name } }).join(',')"),
            "SecurityError,SecurityError,SecurityError"
        );
        assert_eq!(style(&mut page, "p", "margin-right"), "41px");
    });
}

#[test]
fn preferred_set_follows_insertion_not_tree_order_or_removal() {
    on_page(|| {
        let html = r#"<!doctype html><style title="">#p { margin-top: 7px }</style>
            <p id="p">hello</p>
            <script>
              function titled(title, left) {
                const node = document.createElement('style');
                node.title = title;
                node.textContent = '#p { margin-left: ' + left + 'px }';
                document.head.prepend(node);
                return node;
              }
              const first = titled('Day', 12);
              const second = titled('day', 25);
              const sheets = document.styleSheets;
            </script>"#;
        let (mut page, loader, _, queue) = setup(&[("index.html", html)]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        assert_eq!(
            page.eval(
                "Array.from(sheets, sheet => [sheet.title, sheet.disabled].join(':')).join(',')"
            ),
            "day:true,Day:false,:false"
        );
        assert_eq!(style(&mut page, "p", "margin-top"), "7px");
        page.eval("first.remove()");
        assert_eq!(page.eval("String(sheets.length)"), "2");
        assert_eq!(style(&mut page, "p", "margin-left"), "0px");
        page.eval("second.sheet.disabled = false");
        assert_eq!(style(&mut page, "p", "margin-left"), "25px");
        page.eval("second.sheet.disabled = true; titled('Day', 17)");
        assert_eq!(style(&mut page, "p", "margin-left"), "17px");
    });
}

#[test]
fn titled_links_and_imports_share_the_inline_preferred_set() {
    on_page(|| {
        let html = r#"<!doctype html><style title="Day">#p { margin-top: 7px }</style>
            <link rel="stylesheet" title="Day" href="/a.css">
            <link rel="stylesheet" title="Night" href="/b.css">
            <style title="Night">@import "/c.css"; #p { margin-top: 18px }</style>
            <p id="p">hello</p>"#;
        let files = [
            ("index.html", html),
            ("a.css", "#p { margin-left: 12px }"),
            ("b.css", "#p { margin-left: 25px }"),
            ("c.css", "#p { margin-right: 40px }"),
        ];
        let (mut page, loader, counts, queue) = setup(&files);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        assert_eq!(style(&mut page, "p", "margin-top"), "7px");
        assert_eq!(style(&mut page, "p", "margin-left"), "12px");
        assert_eq!(style(&mut page, "p", "margin-right"), "0px");
        assert_eq!(
            page.eval(
                "const sheets = document.styleSheets, night = sheets[2];
                 const nightLink = night.ownerNode;
                 [sheets.length, night.title, night.disabled, nightLink.sheet === night].join(',')"
            ),
            "4,Night,true,true"
        );
        page.eval("sheets[3].disabled = false; night.ownerNode.setAttribute('title', '')");
        assert_eq!(
            page.eval("String(night.title === null && !night.disabled)"),
            "true"
        );
        assert_eq!(style(&mut page, "p", "margin-left"), "25px");
        assert_eq!(style(&mut page, "p", "margin-right"), "40px");
        page.eval("nightLink.rel = 'alternate stylesheet'; nightLink.title = 'Night'");
        assert_eq!(style(&mut page, "p", "margin-left"), "12px");
        page.eval("nightLink.disabled = true; nightLink.disabled = false");
        assert_eq!(style(&mut page, "p", "margin-left"), "25px");
        assert_eq!(counts.borrow().get("b.css"), Some(&1));
    });
}

#[test]
fn media_print_onload_swap_fetches_nonblocking_and_applies_once() {
    on_page(|| {
        let html = r#"<!doctype html>
            <head>
              <link id="css" rel="stylesheet" href="/async.css" media="print" onload="this.media='all'; window.log.push('onload')">
              <script>window.log = ['head'];</script>
            </head>
            <body><p id="p">hi</p></body>"#;
        let files = [
            ("index.html", html),
            ("async.css", "#p { margin-top: 24px; }"),
        ];
        let (mut page, loader, counts, queue) = setup(&files);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");

        // Deliver only index.html: print stylesheet must NOT block inline `<head>` script.
        page.document.pump_loads(&mut page.runtime);
        let first = std::mem::take(&mut *queue.borrow_mut());
        for (req, done) in first {
            done(loader.answer(req));
        }
        page.document.pump_loads(&mut page.runtime);
        assert_eq!(page.eval("window.log.join(',')"), "head");
        assert!(!page.document.has_blocking_sheets());
        assert_eq!(style(&mut page, "p", "margin-top"), "16px");

        // Deliver async.css: `onload` fires, switches `media` to `all`, and styles apply with 1 fetch.
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("window.log.join(',')"), "head,onload");
        assert_eq!(style(&mut page, "p", "margin-top"), "24px");
        assert_eq!(counts.borrow().get("async.css").copied(), Some(1));
    });
}

#[test]
fn preload_as_style_onload_promotes_without_refetching() {
    on_page(|| {
        let html = r#"<!doctype html>
            <head>
              <link id="pre" rel="preload" as="style" href="/pre.css" onload="this.rel='stylesheet'; window.fired = true">
              <script>window.ranHead = true;</script>
            </head>
            <body><p id="p">hi</p></body>"#;
        let files = [
            ("index.html", html),
            ("pre.css", "#p { padding-left: 33px; }"),
        ];
        let (mut page, loader, counts, queue) = setup(&files);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);

        assert_eq!(page.eval("String(window.ranHead)"), "true");
        assert_eq!(page.eval("String(window.fired)"), "true");
        assert_eq!(style(&mut page, "p", "padding-left"), "33px");
        assert_eq!(counts.borrow().get("pre.css").copied(), Some(1));
        assert_eq!(
            page.eval("String(document.getElementById('pre').sheet.cssRules.length)"),
            "1"
        );
    });
}

#[test]
fn dynamic_link_late_attrs_disabled_media_and_href_updates_work() {
    on_page(|| {
        let html = r#"<!doctype html><head></head><body><p id="p">hi</p></body>"#;
        let files = [
            ("index.html", html),
            ("a.css", "#p { margin-left: 19px; }"),
            ("b.css", "#p { margin-left: 42px; }"),
        ];
        let (mut page, loader, counts, queue) = setup(&files);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        assert_eq!(style(&mut page, "p", "margin-left"), "0px");

        // Append empty `<link>`, then assign `rel` and `href` afterwards.
        page.eval(
            "const l = document.createElement('link');
             l.id = 'dyn';
             document.head.appendChild(l);
             l.rel = 'stylesheet';
             l.href = '/a.css';",
        );
        drain(&mut page, &loader, &queue);
        assert_eq!(style(&mut page, "p", "margin-left"), "19px");
        assert_eq!(counts.borrow().get("a.css").copied(), Some(1));

        // Toggle `disabled` on and off without refetching.
        page.eval("document.getElementById('dyn').disabled = true;");
        assert_eq!(style(&mut page, "p", "margin-left"), "0px");
        page.eval("document.getElementById('dyn').disabled = false;");
        assert_eq!(style(&mut page, "p", "margin-left"), "19px");
        assert_eq!(counts.borrow().get("a.css").copied(), Some(1));

        // Toggle `media` to non-matching and back without refetching.
        page.eval("document.getElementById('dyn').media = 'print';");
        assert_eq!(style(&mut page, "p", "margin-left"), "0px");
        page.eval("document.getElementById('dyn').media = 'screen';");
        assert_eq!(style(&mut page, "p", "margin-left"), "19px");
        assert_eq!(counts.borrow().get("a.css").copied(), Some(1));

        // Switch `href` to a new stylesheet: fetches b.css and replaces a.css rules.
        page.eval("document.getElementById('dyn').href = '/b.css';");
        drain(&mut page, &loader, &queue);
        assert_eq!(style(&mut page, "p", "margin-left"), "42px");
        assert_eq!(counts.borrow().get("b.css").copied(), Some(1));
    });
}

#[test]
fn reattached_stylesheet_does_not_reuse_orphaned_cssom_rules() {
    on_page(|| {
        let files = [
            (
                "index.html",
                "<!doctype html><link rel='stylesheet' href='/a.css'><p id='p'>hi</p>",
            ),
            ("a.css", "#p { margin-left: 19px }"),
        ];
        let (mut page, loader, _, queue) = setup(&files);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        page.eval(
            "const link = document.querySelector('link'), saved = link.sheet;
             saved.cssRules[0].style.marginLeft = '27px';
             link.media = 'print'; link.media = 'screen';",
        );
        assert_eq!(style(&mut page, "p", "margin-left"), "27px");
        assert_eq!(page.eval("String(link.sheet === saved)"), "true");
        page.eval("link.remove()");
        assert_eq!(style(&mut page, "p", "margin-left"), "0px");
        page.eval("document.head.append(link)");
        drain(&mut page, &loader, &queue);
        assert_eq!(style(&mut page, "p", "margin-left"), "19px");
        assert_eq!(
            page.eval("String(saved.ownerNode === null && saved !== link.sheet)"),
            "true"
        );
    });
}

#[test]
fn parser_reuses_data_css_but_not_its_sheet_or_load_event() {
    on_page(|| {
        let html = r#"<!doctype html>
            <script>let loads = 0;</script>
            <link rel="stylesheet" href="data:text/css,*{}" onload="loads++">
            <script>
              const before = loads;
              document.write('<link rel="stylesheet" href="data:text/css,*{}" onload="loads++">');
              const sheets = document.styleSheets;
              const seen = [sheets.length, sheets[0] !== sheets[1], loads === before];
              addEventListener('load', () => seen.push(loads));
            </script>"#;
        let (mut page, loader, _, queue) = setup(&[("index.html", html)]);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("seen.join(',')"), "2,true,true,2");
    });
}

#[test]
fn alternate_link_explicit_enable_and_sheet_detachment() {
    on_page(|| {
        let html = r#"<!doctype html><head>
            <link id="alt" rel="alternate stylesheet" title="alt" disabled href="/a.css">
            </head><body><p id="p">hi</p></body>"#;
        let files = [("index.html", html), ("a.css", "#p { margin-left: 19px; }")];
        let (mut page, loader, _, queue) = setup(&files);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("String(document.styleSheets.length)"), "0");
        page.eval(
            "const link = document.getElementById('alt');
             let loaded = 0;
             link.onload = () => loaded++;
             link.disabled = false;
             link.remove();
             document.head.appendChild(link);",
        );
        drain(&mut page, &loader, &queue);
        assert_eq!(page.eval("String(loaded)"), "1");
        assert_eq!(style(&mut page, "p", "margin-left"), "19px");
        assert_eq!(
            page.eval(
                "const sheet = link.sheet;
                 link.disabled = true;
                 [sheet.ownerNode === null, sheet.disabled, link.sheet === null,
                  document.styleSheets.length].join(',')"
            ),
            "true,false,true,0"
        );
        assert_eq!(style(&mut page, "p", "margin-left"), "0px");
    });
}

#[test]
fn alternate_link_clones_do_not_inherit_explicit_enable() {
    on_page(|| {
        let files = [
            (
                "index.html",
                "<!doctype html><head></head><body><p id='p'>hi</p>",
            ),
            ("a.css", "#p { margin-left: 19px; }"),
        ];
        let (mut page, loader, _, queue) = setup(&files);
        page.document
            .navigate_initial(&mut page.runtime, "app://site/index.html");
        drain(&mut page, &loader, &queue);
        page.eval(
            "const link = document.createElement('link');
             link.rel = 'alternate stylesheet';
             link.href = '/a.css';
             link.disabled = false;
             document.head.appendChild(link);",
        );
        drain(&mut page, &loader, &queue);
        assert_eq!(style(&mut page, "p", "margin-left"), "0px");
        page.eval(
            "link.disabled = true; link.disabled = false;
             const clone = link.cloneNode(true);
             document.head.appendChild(clone);",
        );
        drain(&mut page, &loader, &queue);
        assert_eq!(style(&mut page, "p", "margin-left"), "19px");
        page.eval("link.remove();");
        assert_eq!(style(&mut page, "p", "margin-left"), "0px");
    });
}
