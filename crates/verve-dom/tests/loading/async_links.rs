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
use verve_dom::{LoadError, LoadRequest, LoadResult, Loader, Options};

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
