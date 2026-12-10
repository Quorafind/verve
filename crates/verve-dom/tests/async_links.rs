//! Integration tests for asynchronous CSS `<link>` patterns:
//! - `<link rel="stylesheet" media="print" onload="this.media='all'">`
//! - `<link rel="preload" as="style" onload="this.rel='stylesheet'">`
//! - late-assigned `link.rel` / `link.href` after `appendChild`
//! - live `link.disabled` / `link.media` / `link.href` toggling
#![allow(clippy::unwrap_used)]

mod common;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use common::{Page, on_page, style};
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
