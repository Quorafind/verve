use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::common::{Page, on_page};
use verve_dom::{LoadRequest, LoadResult, Loader, Options};

struct TimingLoader(Rc<RefCell<HashMap<String, usize>>>);

impl Loader for TimingLoader {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        let path = request.url.path().to_owned();
        *self.0.borrow_mut().entry(path.clone()).or_default() += 1;
        let (mime, body) = if path.ends_with(".html") {
            ("text/html", "<!doctype html><head></head><body></body>")
        } else {
            ("text/css", "body { color: green }")
        };
        done(LoadResult {
            status: 200,
            url: request.url,
            mime: Some(mime.to_owned()),
            headers: Vec::new(),
            body: Ok(body.as_bytes().to_vec()),
        });
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "app"
    }
}

fn open() -> (Page, Rc<RefCell<HashMap<String, usize>>>) {
    let counts = Rc::new(RefCell::new(HashMap::new()));
    let mut page = Page::new(Options {
        loader: Some(Box::new(TimingLoader(Rc::clone(&counts)))),
        ..Options::default()
    });
    page.document
        .navigate_initial(&mut page.runtime, "app://site/index.html");
    settle(&mut page);
    (page, counts)
}

fn settle(page: &mut Page) {
    for _ in 0..100 {
        let pumped = page.document.pump_loads(&mut page.runtime);
        page.settle();
        if !pumped && !page.document.is_loading() {
            break;
        }
    }
}

#[test]
fn resource_entries_belong_to_the_document_that_loaded_them() {
    on_page(|| {
        let (mut page, counts) = open();
        page.eval(
            "window.frame = document.createElement('iframe');
             document.body.appendChild(frame);
             window.child = frame.contentWindow;
             performance.clearResourceTimings();
             child.performance.clearResourceTimings();
             const parentLink = document.createElement('link');
             parentLink.rel = 'stylesheet';
             parentLink.href = 'app://site/parent.css';
             document.head.appendChild(parentLink);
             const childLink = child.document.createElement('link');
             childLink.rel = 'stylesheet';
             childLink.href = 'app://site/child.css';
             child.document.head.appendChild(childLink);",
        );
        settle(&mut page);
        assert_eq!(counts.borrow().get("/parent.css"), Some(&1));
        assert_eq!(counts.borrow().get("/child.css"), Some(&1));
        assert_eq!(
            page.eval(
                "(() => {
                   const parent = performance.getEntriesByType('resource');
                   const inner = child.performance.getEntriesByType('resource');
                   const result = [parent.length, inner.length,
                     parent[0]?.name, inner[0]?.name,
                     parent[0]?.initiatorType, inner[0]?.initiatorType,
                     parent[0]?.responseEnd >= parent[0]?.startTime,
                     inner[0]?.responseEnd >= inner[0]?.startTime];
                   child.performance.clearResourceTimings();
                   result.push(performance.getEntriesByType('resource').length,
                     child.performance.getEntriesByType('resource').length);
                   return result.join('|');
                 })()"
            ),
            "1|1|app://site/parent.css|app://site/child.css|link|link|true|true|1|0"
        );
    });
}

#[test]
fn preload_consumed_as_a_stylesheet_is_counted_once() {
    on_page(|| {
        let (mut page, counts) = open();
        page.eval(
            "performance.clearResourceTimings();
             window.link = document.createElement('link');
             link.rel = 'preload';
             link.as = 'style';
             link.href = 'app://site/shared.css';
             document.head.appendChild(link);",
        );
        settle(&mut page);
        assert_eq!(counts.borrow().get("/shared.css"), Some(&1));
        assert_eq!(
            page.eval("performance.getEntriesByName(link.href, 'resource').length"),
            "1"
        );
        page.eval("link.rel = 'stylesheet'");
        settle(&mut page);
        assert_eq!(counts.borrow().get("/shared.css"), Some(&1));
        assert_eq!(
            page.eval(
                "(() => {
                   const entries = performance.getEntriesByName(link.href, 'resource');
                   return [entries.length, entries[0]?.initiatorType,
                     entries[0]?.responseEnd >= entries[0]?.startTime].join('|');
                 })()"
            ),
            "1|link|true"
        );
    });
}

#[test]
fn resource_timing_exposes_status_and_sizes_with_timing_allow_origin_guard() {
    struct MultiOriginLoader;
    impl Loader for MultiOriginLoader {
        fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
            let url = request.url.clone();
            let (status, mime, headers, body): (u16, &str, Vec<(String, String)>, &str) =
                match (url.host_str(), url.path()) {
                    (Some("a.test"), "/index.html") => (
                        200,
                        "text/html",
                        vec![],
                        "<!doctype html><head></head><body></body>",
                    ),
                    (Some("a.test"), "/same.js") => (
                        200,
                        "text/javascript",
                        vec![("Content-Length".into(), "14".into())],
                        "window.ok = 1;",
                    ),
                    (Some("b.test"), "/blocked.js") => (
                        200,
                        "text/javascript",
                        vec![("Content-Length".into(), "14".into())],
                        "window.x1 = 1;",
                    ),
                    (Some("b.test"), "/allowed.js") => (
                        200,
                        "text/javascript",
                        vec![
                            ("Content-Length".into(), "14".into()),
                            ("Timing-Allow-Origin".into(), "*".into()),
                        ],
                        "window.x2 = 1;",
                    ),
                    _ => (404, "text/plain", vec![], "nope"),
                };
            done(LoadResult {
                status,
                url,
                mime: Some(mime.to_owned()),
                headers,
                body: Ok(body.as_bytes().to_vec()),
            });
        }
        fn handles(&self, scheme: &str) -> bool {
            scheme == "https"
        }
    }

    on_page(|| {
        let mut page = Page::new(Options {
            loader: Some(Box::new(MultiOriginLoader)),
            ..Options::default()
        });
        page.document
            .navigate_initial(&mut page.runtime, "https://a.test/index.html");
        settle(&mut page);
        page.eval(
            r#"
            performance.clearResourceTimings();
            for (const src of [
                'https://a.test/same.js',
                'https://b.test/blocked.js',
                'https://b.test/allowed.js',
            ]) {
                const s = document.createElement('script');
                s.src = src;
                document.head.appendChild(s);
            }
            "#,
        );
        settle(&mut page);
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const byName = (u) => performance.getEntriesByName(u, 'resource')[0];
                    const same = byName('https://a.test/same.js');
                    const blocked = byName('https://b.test/blocked.js');
                    const allowed = byName('https://b.test/allowed.js');
                    const json = same.toJSON();
                    return [
                        same.responseStatus,
                        same.decodedBodySize,
                        same.encodedBodySize,
                        same.transferSize > same.encodedBodySize,
                        same.secureConnectionStart >= same.startTime,
                        json.responseStatus,
                        blocked.responseStatus,
                        blocked.decodedBodySize,
                        blocked.transferSize,
                        allowed.responseStatus,
                        allowed.decodedBodySize,
                    ].join('|');
                })()
                "#
            ),
            "200|14|14|true|true|200|0|0|0|200|14"
        );
    });
}
