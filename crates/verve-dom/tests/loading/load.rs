//! A page loaded through a `Loader`: the order scripts run in, what blocks what, and the events
//! a page hears — against pages in `tests/fixtures/load/` whose order was observed in Chromium
//! (Electron 39.8.10, Chromium 142.0.7444.265, `loadFile` in a hidden window), which the
//! expected logs below are copied from.

#![allow(
    clippy::unwrap_used,
    reason = "the helpers outside a `#[test]` build fixtures; a failure there is the test failing"
)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use crate::common::Page;
use url::Url;
use verve_dom::{
    Destination, LoadError, LoadEvent, LoadRequest, LoadResult, Loader, Options, Ready,
};

/// Answers `app://page/<name>` from the fixture folder, or from `extra`, at once.
struct Fixtures {
    extra: HashMap<String, Vec<u8>>,
}

thread_local! {
    /// The documents that asked for something, per request, on this test's thread.
    static INITIATORS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

impl Loader for Fixtures {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        if let Some(initiator) = &request.initiator {
            INITIATORS.with(|seen| seen.borrow_mut().push(initiator.to_string()));
        }
        let mut name = request.url.path().trim_start_matches('/').to_owned();
        let mut url = request.url.clone();
        // `go/x` is answered from `x`, as if it had redirected to `dir/x`.
        if let Some(target) = name.strip_prefix("go/").map(str::to_owned) {
            url = Url::parse(&format!("app://page/dir/{target}")).expect("a URL");
            name = target;
        }
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/load");
        let bytes = self
            .extra
            .get(&name)
            .or_else(|| self.extra.get(url.path().trim_start_matches('/')))
            .cloned()
            .or_else(|| std::fs::read(folder.join(&name)).ok());
        let mime = request.destination == Destination::Fetch;
        done(match bytes {
            Some(body) => LoadResult {
                status: 200,
                url,
                mime: mime.then(|| "application/json".to_owned()),
                headers: Vec::new(),
                body: Ok(body),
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
        });
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "app"
    }
}

fn page(extra: &[(&str, &str)]) -> Page {
    let extra = extra
        .iter()
        .map(|(name, text)| ((*name).to_owned(), text.as_bytes().to_vec()))
        .collect();
    Page::new(Options {
        loader: Some(Box::new(Fixtures { extra })),
        ..Options::default()
    })
}

impl Page {
    /// Pumps the load until nothing is left.
    fn finish_loading(&mut self) {
        for _ in 0..200 {
            self.document.pump_loads(&mut self.runtime);
            if !self.document.is_loading() {
                return;
            }
        }
        panic!("still loading: {}", self.console());
    }

    fn initiators(&self) -> Vec<String> {
        INITIATORS.with(|seen| seen.borrow().clone())
    }

    fn log(&mut self) -> Vec<String> {
        let json = self.eval("JSON.stringify(window.__log)");
        serde_json::from_str(&json).expect("a log")
    }
}

/// Loads fixture `name` and answers what the page logged.
fn logged(name: &str) -> Vec<String> {
    let mut page = page(&[]);
    page.document
        .navigate_initial(&mut page.runtime, &format!("app://page/{name}"));
    page.finish_loading();
    page.log()
}

#[test]
fn scripts_run_in_the_order_chromium_runs_them() {
    assert_eq!(
        logged("order.html"),
        [
            "inline-head:loading",
            "sync-a:loading",
            "inline-body:loading",
            "sync-b:loading",
            "sees-after:true",
            "rsc:interactive",
            "defer-1:interactive",
            "module-1:interactive",
            "defer-2:interactive",
            "inline-module:interactive",
            "DCL",
            "rsc:complete",
            "load:complete"
        ]
    );
}

#[test]
fn an_async_script_does_not_hold_the_parser_and_runs_before_load() {
    assert_eq!(
        logged("async.html"),
        ["inline", "async-1:interactive", "load"]
    );
}

#[test]
fn a_script_waits_for_the_sheet_before_it_and_the_sheets_load_comes_after_it() {
    assert_eq!(
        logged("styles.html"),
        ["script-sees:rgb(1, 2, 3)", "link-load"]
    );
}

#[test]
fn document_write_goes_in_where_the_parser_is() {
    assert_eq!(
        logged("write.html"),
        ["seen", "after-write", "next:written"]
    );
}

#[test]
fn current_script_is_the_running_classic_script() {
    assert_eq!(
        logged("current.html"),
        ["inline:one", "external:two", "module:null", "after:null"]
    );
}

#[test]
fn scripts_put_in_the_page_run_as_chromium_runs_them() {
    assert_eq!(
        logged("dynamic.html"),
        [
            "before",
            "dynamic-inline",
            "after",
            "error:missing",
            "ordered-a:interactive",
            "ordered-b:interactive",
            "onload-b",
            "load"
        ]
    );
}

#[test]
fn a_script_that_throws_is_an_error_event_and_the_parse_goes_on() {
    assert_eq!(
        logged("onerror.html"),
        ["error-event:Uncaught Error: boom", "after-error"]
    );
}

#[test]
fn an_image_has_its_size_when_it_loads_and_load_waits_for_it() {
    let mut page = page(&[]);
    page.document
        .navigate_initial(&mut page.runtime, "app://page/image.html");
    page.finish_loading();
    // 成功和失败都应在文档 load 之前可见，后续泵定时器也不能重发。
    let log = page.log();
    assert_eq!(log.len(), 3, "{log:?}");
    assert_eq!(log.last().unwrap(), "load:true");
    assert!(log.contains(&"img-load:3x2:true".to_owned()), "{log:?}");
    assert!(log.contains(&"img-error".to_owned()), "{log:?}");
    page.settle_for(10.);
    assert_eq!(page.log(), log);
}

#[test]
fn an_elements_load_stops_at_the_document_and_never_reaches_the_window() {
    // web-vitals' `whenReady`: a capturing window `load` listener that adds itself again while
    // the page is not complete. Had an image's `load` reached the window, each image would have
    // doubled the listeners.
    let html = r#"<!doctype html><html><head><script>
window.__log = [];
function whenReady() {
  if (document.readyState !== 'complete') addEventListener('load', whenReady, true);
  __log.push('window:' + document.readyState);
}
whenReady();
__log.length = 0;
document.addEventListener('load', e => __log.push('document:' + e.target.nodeName), true);
</script></head><body><img src="dot.png"><img src="dot.png?2"><img src="dot.png?3"></body></html>"#;
    let mut page = page(&[("capture.html", html)]);
    page.document
        .navigate_initial(&mut page.runtime, "app://page/capture.html");
    page.finish_loading();
    page.settle_for(10.);
    let log = page.log();
    assert_eq!(
        log.iter().filter(|l| *l == "document:IMG").count(),
        3,
        "a capturing document listener hears each image: {log:?}"
    );
    assert_eq!(
        log.iter().filter(|l| l.starts_with("window:")).count(),
        1,
        "the window hears its own load alone: {log:?}"
    );
}

#[test]
fn a_module_graph_loads_through_an_import_map() {
    assert_eq!(
        logged("modules.html"),
        ["classic", "module:xy:modules.html"]
    );
}

#[test]
fn an_imported_sheet_comes_before_the_sheet_that_imports_it() {
    assert_eq!(logged("cascade.html"), ["p:rgb(255, 0, 0):rgb(0, 128, 0)"]);
}

#[test]
fn the_page_reports_its_stages_in_order() {
    let mut page = page(&[]);
    page.document
        .navigate_initial(&mut page.runtime, "app://page/order.html");
    page.finish_loading();
    assert_eq!(
        page.document.take_load_events(),
        [
            LoadEvent::Started,
            LoadEvent::Committed("app://page/order.html".into()),
            LoadEvent::FirstPaintable,
            LoadEvent::Title("order".into()),
            LoadEvent::DomContentLoaded,
            LoadEvent::Loaded,
        ]
    );
    assert_eq!(page.eval("document.readyState"), "complete");
}

#[test]
fn a_page_that_cannot_be_fetched_fails_with_the_loaders_code() {
    let mut page = page(&[]);
    page.document
        .navigate_initial(&mut page.runtime, "app://page/nowhere.html");
    page.finish_loading();
    assert_eq!(
        page.document.take_load_events(),
        [
            LoadEvent::Started,
            LoadEvent::Failed {
                code: -6,
                description: "ERR_FILE_NOT_FOUND".into(),
                url: "app://page/nowhere.html".into()
            }
        ]
    );
}

#[test]
fn markup_in_hand_loads_without_a_loader() {
    let mut page = Page::new(Options::default());
    let html =
        "<title>t</title><p id=a>x</p><script>document.getElementById('a').id = 'b'</script>";
    page.document
        .load_html(&mut page.runtime, "https://example.test/", html);
    assert_eq!(page.eval("document.getElementById('b') !== null"), "true");
    assert_eq!(page.eval("document.readyState"), "complete");
    assert!(
        page.document
            .take_load_events()
            .contains(&LoadEvent::Loaded)
    );
}

#[test]
fn a_page_without_a_loader_is_complete_and_loads_nothing() {
    let mut page = Page::new(Options::default());
    assert_eq!(page.eval("document.readyState"), "complete");
    page.eval("document.body.innerHTML = '<script>window.ran = 1</script>'; var s = document.createElement('script'); s.textContent = 'window.ran = 2'; document.body.appendChild(s)");
    assert_eq!(page.eval("typeof window.ran"), "undefined");
    assert!(!page.document.is_loading());
}

#[test]
fn a_page_in_the_document_never_runs_what_innerhtml_made() {
    let mut page = page(&[]);
    page.document
        .load_html(&mut page.runtime, "app://page/x.html", "<div id=d></div>");
    page.eval("document.getElementById('d').innerHTML = '<script>window.ran = 1</script>'");
    page.finish_loading();
    assert_eq!(page.eval("typeof window.ran"), "undefined");
}

#[test]
fn fetch_and_xhr_of_a_relative_address_go_to_the_loader() {
    let mut page = page(&[("x.json", "{\"a\": 7}")]);
    let html = "<script>window.__log = [];
        fetch('x.json').then(r => r.json()).then(j => __log.push('fetch:' + j.a));
        var x = new XMLHttpRequest(); x.open('GET', 'x.json');
        x.onload = () => __log.push('xhr:' + JSON.parse(x.responseText).a); x.send();
        fetch('missing.json').catch(e => __log.push('rejected:' + e.name));</script>";
    page.document
        .load_html(&mut page.runtime, "app://page/f.html", html);
    page.finish_loading();
    page.settle_for(10.);
    page.finish_loading();
    let mut log = page.log();
    log.sort();
    assert_eq!(log, ["fetch:7", "rejected:TypeError", "xhr:7"]);
}

#[test]
fn the_title_and_icons_are_reported_once_the_head_is_read() {
    let mut page = page(&[]);
    let html = "<title> A  page </title><link rel='icon' href='/i.png'><link rel='shortcut icon' href='j.ico'><p>x";
    page.document
        .load_html(&mut page.runtime, "app://page/dir/p.html", html);
    page.finish_loading();
    let events = page.document.take_load_events();
    assert!(
        events.contains(&LoadEvent::Title("A page".into())),
        "{events:?}"
    );
    let icons = LoadEvent::Icons(vec![
        "app://page/i.png".into(),
        "app://page/dir/j.ico".into(),
    ]);
    assert!(events.contains(&icons), "{events:?}");
}

#[test]
fn a_base_element_moves_what_relative_addresses_resolve_against() {
    let mut page = page(&[("sub/a.js", "window.__log = ['from-base']")]);
    let html = "<base href='sub/'><script src='a.js'></script>";
    page.document
        .load_html(&mut page.runtime, "app://page/p.html", html);
    page.finish_loading();
    assert_eq!(page.log(), ["from-base"]);
    assert_eq!(page.eval("document.baseURI"), "app://page/sub/");
}

#[test]
fn a_page_may_navigate_to_a_file_or_a_scheme_the_loader_answers() {
    let mut page = page(&[]);
    page.document
        .load_html(&mut page.runtime, "file:///app/index.html", "<p>x");
    page.eval("location.href = 'page2.html'");
    let requests = page.document.take_requests();
    let wanted = verve_dom::Request::Navigate {
        url: Url::parse("file:///app/page2.html").unwrap().to_string(),
        replace: false,
    };
    assert_eq!(requests, [wanted]);
}

#[test]
fn what_the_loader_does_not_claim_goes_through_the_realms_own_fetch() {
    let mut page = page(&[]);
    let html = "<script>window.__log = [];</script>
        <script src='data:text/javascript,__log.push(%22from-data%22)'></script>
        <script>__log.push('after')</script>";
    page.document
        .load_html(&mut page.runtime, "app://page/d.html", html);
    page.finish_loading();
    assert_eq!(page.log(), ["from-data", "after"]);
}

#[test]
fn window_open_asks_the_embedder_with_its_name_and_features() {
    let mut page = page(&[]);
    page.document
        .load_html(&mut page.runtime, "https://example.test/", "<p>x");
    page.eval("window.open('/other', 'side', 'width=300')");
    assert_eq!(
        page.document.take_requests(),
        [verve_dom::Request::Open {
            url: "https://example.test/other".into(),
            name: "side".into(),
            features: "width=300".into()
        }]
    );
}

#[test]
fn the_ready_state_names() {
    let names = [
        (Ready::Loading, "loading"),
        (Ready::Interactive, "interactive"),
        (Ready::Complete, "complete"),
    ];
    for (ready, name) in names {
        assert_eq!(ready.name(), name);
    }
    assert_eq!(Ready::default(), Ready::Complete);
}

#[test]
fn a_page_may_not_send_itself_to_data_or_to_a_file_unless_it_is_one() {
    let mut page = page(&[]);
    page.document
        .load_html(&mut page.runtime, "app://page/p.html", "<p>x");
    // Chromium throws nothing: it says why on the console, and the page stays.
    page.eval("location.href = 'file:///app/other.html'");
    page.eval("location.href = 'data:text/html,x'");
    assert!(page.document.take_requests().is_empty());
    let console = page.console();
    assert!(
        console.contains("Not allowed to load local resource: file:///app/other.html"),
        "{console}"
    );
    assert!(
        console.contains("Not allowed to navigate top frame to data URL: data:text/html,x"),
        "{console}"
    );
    page.document
        .load_html(&mut page.runtime, "file:///app/p.html", "<p>x");
    page.eval("location.href = 'data:text/html,x'");
    assert!(page.document.take_requests().is_empty());
}

#[test]
fn what_a_page_asks_for_says_which_document_asked() {
    let mut page = page(&[("x.json", "1")]);
    let html = "<script>fetch('x.json')</script>";
    page.document
        .load_html(&mut page.runtime, "app://page/f.html", html);
    page.finish_loading();
    assert_eq!(page.initiators(), ["app://page/f.html"]);
}

type Waiting = Vec<(LoadRequest, Box<dyn FnOnce(LoadResult)>)>;

/// A loader that holds every request until the test answers them, in the order it likes.
#[derive(Clone, Default)]
struct Held {
    files: Rc<HashMap<String, String>>,
    queue: Rc<RefCell<Waiting>>,
}

impl Loader for Held {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        self.queue.borrow_mut().push((request, done));
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "app"
    }
}

impl Held {
    /// Answers what is held, last asked first. Answers how many.
    fn release_reversed(&self) -> usize {
        let held: Vec<_> = self.queue.borrow_mut().drain(..).collect();
        self.answer(held.into_iter().rev().collect())
    }

    /// Answers the held request for `name` alone, if there is one.
    fn release(&self, name: &str) -> usize {
        let mut queue = self.queue.borrow_mut();
        let at = queue
            .iter()
            .position(|(request, _)| request.url.path().trim_start_matches('/') == name);
        let held: Vec<_> = at.map(|at| queue.remove(at)).into_iter().collect();
        drop(queue);
        self.answer(held)
    }

    fn answer(&self, held: Waiting) -> usize {
        let count = held.len();
        for (request, done) in held {
            let name = request.url.path().trim_start_matches('/').to_owned();
            let body = self.files.get(&name).map(|text| text.as_bytes().to_vec());
            done(LoadResult {
                status: 200,
                url: request.url,
                mime: None,
                headers: Vec::new(),
                body: body.ok_or(LoadError {
                    code: -6,
                    description: "ERR_FILE_NOT_FOUND".into(),
                }),
            });
        }
        count
    }
}

fn held_page(files: &[(&str, &str)], html: &str) -> (Page, Held) {
    let files = files
        .iter()
        .map(|(n, t)| ((*n).to_owned(), (*t).to_owned()))
        .collect();
    let held = Held {
        files: Rc::new(files),
        ..Held::default()
    };
    let mut page = Page::new(Options {
        loader: Some(Box::new(held.clone())),
        ..Options::default()
    });
    page.document
        .load_html(&mut page.runtime, "app://page/h.html", html);
    (page, held)
}

/// Pumps and answers, last asked first, until the page is loaded.
fn settle_reversed(page: &mut Page, held: &Held) {
    for _ in 0..50 {
        page.document.pump_loads(&mut page.runtime);
        if held.release_reversed() == 0 && !page.document.is_loading() {
            return;
        }
    }
    panic!("still loading: {}", page.console());
}

#[test]
fn module_scripts_that_share_modules_load_when_answers_come_in_any_order() {
    let files = [
        (
            "app.js",
            "import './lib.js'; (window.__log ||= []).push('app');",
        ),
        (
            "lib.js",
            "import './deep.js'; (window.__log ||= []).push('lib');",
        ),
        ("deep.js", "(window.__log ||= []).push('deep');"),
        (
            "other.js",
            "import './deep.js'; (window.__log ||= []).push('other');",
        ),
    ];
    let html = "<script type=module src=app.js></script><script type=module src=lib.js></script>
        <script type=module src=app.js></script><script type=module src=other.js></script>";
    let (mut page, held) = held_page(&files, html);
    settle_reversed(&mut page, &held);
    assert_eq!(page.log(), ["deep", "lib", "app", "other"]);
    assert_eq!(page.eval("document.readyState"), "complete");
}

#[test]
fn defer_scripts_keep_their_order_when_they_arrive_out_of_order() {
    let files = [
        ("a.js", "(window.__log ||= []).push('a')"),
        ("b.js", "(window.__log ||= []).push('b')"),
        ("c.js", "(window.__log ||= []).push('c')"),
    ];
    let html = "<script defer src=a.js></script><script defer src=b.js></script><script defer src=c.js></script>";
    let (mut page, held) = held_page(&files, html);
    settle_reversed(&mut page, &held);
    assert_eq!(page.log(), ["a", "b", "c"]);
}

#[test]
fn the_page_is_shown_before_the_scripts_that_waited_for_its_sheet_run() {
    let files = [
        ("s.css", "p { color: rgb(1, 2, 3) }"),
        ("a.js", "(window.__log ||= []).push('a')"),
        ("b.js", "(window.__log ||= []).push('b')"),
    ];
    let html = "<link rel=stylesheet href=s.css><script defer src=a.js></script>
        <script defer src=b.js></script><p>text";
    let (mut page, held) = held_page(&files, html);
    let _ = page.document.take_load_events();
    // The scripts and the sheet all come at once, as from the cache.
    assert_eq!(held.release_reversed(), 3);
    page.document.pump_loads(&mut page.runtime);
    assert!(
        page.document
            .take_load_events()
            .contains(&LoadEvent::FirstPaintable)
    );
    // The embedder shows the page before the scripts run, and is told there is more to do.
    assert_eq!(page.eval("String(window.__log)"), "undefined");
    assert!(page.document.pending_loads() > 0);
    page.finish_loading();
    assert_eq!(page.log(), ["a", "b"]);
}

#[test]
fn what_is_inside_a_template_neither_runs_nor_loads() {
    let mut page = page(&[]);
    let html = "<script>window.__log = [];</script><template><script>__log.push('ran')</script>
        <link rel=stylesheet href=s.css><img src=dot.png onerror=\"__log.push('img')\"></template><p>x";
    page.document
        .load_html(&mut page.runtime, "app://page/t.html", html);
    page.finish_loading();
    page.settle_for(10.);
    assert_eq!(page.log(), Vec::<String>::new());
    assert!(page.initiators().is_empty(), "{:?}", page.initiators());
}

/// Loads `html` as a page at `app://page/p.html` and finishes loading it.
fn loaded(extra: &[(&str, &str)], html: &str) -> Page {
    let mut page = page(extra);
    page.document
        .load_html(&mut page.runtime, "app://page/p.html", html);
    page.finish_loading();
    page
}

const LOG: &str = "<script>window.__log = [];</script>";

fn body_order(page: &mut Page) -> String {
    page.eval("[...document.body.children].map(e => e.id || e.tagName).join()")
}

#[test]
fn two_writes_join_before_they_are_read() {
    let html = format!(
        "{LOG}<script>document.write('<div class=\"'); document.write('a\">x</div>');</script>"
    );
    let mut page = loaded(&[], &html);
    assert_eq!(
        page.eval("document.querySelector('div.a').textContent"),
        "x"
    );
}

#[test]
fn a_write_after_a_script_that_blocks_waits_for_it() {
    let files = [("a.js", "__log.push('a')")];
    let html = format!(
        "{LOG}<script>document.write('<script src=a.js><\\/script><p id=one></p>'); \
         document.write('<p id=two></p>'); __log.push('writer-done');</script>\
         <script>__log.push('after')</script>"
    );
    let mut page = loaded(&files, &html);
    assert_eq!(page.log(), ["writer-done", "a", "after"]);
    let order = body_order(&mut page);
    assert!(order.contains("one,two"), "{order}");
}

#[test]
fn a_write_from_a_script_inside_a_write_goes_after_that_script() {
    let html = format!(
        "{LOG}<script>document.write('<script>document.write(\"<i id=in></i>\")<\\/script><b id=out></b>');</script>"
    );
    let mut page = loaded(&[], &html);
    let order = body_order(&mut page);
    assert!(order.contains("in,out"), "{order}");
}

#[test]
fn an_async_script_cannot_write_into_the_page() {
    let files = [
        (
            "w.js",
            "document.write('<p id=late></p>'); __log.push('ran')",
        ),
        ("slow.js", ""),
    ];
    let html = format!(
        "{LOG}<script async src=w.js></script><script src=slow.js></script><p id=early></p>"
    );
    let (mut page, held) = held_page(&files, &html);
    page.document.pump_loads(&mut page.runtime);
    // The async script is here while the parser waits for the one before `<p>`.
    held.release("w.js");
    page.document.pump_loads(&mut page.runtime);
    held.release("slow.js");
    settle_reversed(&mut page, &held);
    assert_eq!(page.log(), ["ran"]);
    assert_eq!(page.eval("String(document.getElementById('late'))"), "null");
    assert!(
        page.console()
            .contains("asynchronously-loaded external script")
    );
}

#[test]
fn a_body_handler_attribute_is_read_and_goes_where_html_says() {
    let html = format!(
        "{LOG}<body onload=\"__log.push('load')\" onclick=\"__log.push('click')\" \
         onmessage=\"__log.push('message')\"><p id=p onclick=\"__log.push('p')\">"
    );
    let mut page = loaded(&[], &html);
    assert_eq!(page.log(), ["load"]);
    assert_eq!(page.eval("typeof document.body.onclick"), "function");
    assert_eq!(page.eval("typeof window.onclick"), "object");
    assert_eq!(page.eval("typeof window.onmessage"), "function");
}

#[test]
fn moving_an_element_leaves_the_handler_a_script_set() {
    let html = format!("{LOG}<p id=p onclick=\"__log.push('attr')\">x</p><div id=d></div>");
    let mut page = loaded(&[], &html);
    page.eval("var p = document.getElementById('p'), d = document.getElementById('d'); p.onclick = () => __log.push('set'); d.appendChild(p); p.click()");
    assert_eq!(page.log(), ["set"]);
    page.eval("var p = document.getElementById('p'); p.setAttribute('onclick', \"__log.push('again')\"); p.click()");
    assert_eq!(page.log(), ["set", "again"]);
}

#[test]
fn a_redirected_page_resolves_what_it_names_against_where_it_ended() {
    let files = [
        ("r.html", "<script src=s.js></script>"),
        ("dir/s.js", "window.found = document.currentScript.src"),
    ];
    let mut page = page(&files);
    page.document
        .navigate_initial(&mut page.runtime, "app://page/go/r.html");
    page.finish_loading();
    assert_eq!(page.document.url(), "app://page/dir/r.html");
    assert_eq!(page.eval("window.found"), "app://page/dir/s.js");
}

#[test]
fn a_page_that_wraps_fetch_does_not_see_its_own_subresources() {
    let html = "<script>window.seen = 0; const f = window.fetch; \
        window.fetch = (...a) => { seen++; return f(...a); };</script>\
        <script src=\"data:text/javascript,window.ran=1\"></script>";
    let mut page = loaded(&[], html);
    assert_eq!(page.eval("String(window.ran)"), "1");
    assert_eq!(page.eval("String(window.seen)"), "0");
}

#[test]
fn a_script_with_nothing_to_run_runs_when_it_has_something() {
    let html = format!("{LOG}<div id=d></div>");
    let mut page = loaded(&[("x.js", "__log.push('src')")], &html);
    page.eval(
        "var d = document.getElementById('d'); var s = document.createElement('script'); d.appendChild(s); s.text = '__log.push(\"text\")'; \
         var t = document.createElement('script'); d.appendChild(t); t.src = 'x.js';",
    );
    page.finish_loading();
    assert_eq!(page.log(), ["text", "src"]);
}

#[test]
fn a_script_a_page_makes_is_async_until_it_says_otherwise() {
    let mut page = loaded(&[], "<p>x");
    assert_eq!(
        page.eval("String(document.createElement('script').async)"),
        "true"
    );
    assert_eq!(
        page.eval("var s = document.createElement('script'); s.async = false; String(s.async)"),
        "false"
    );
}

#[test]
fn nomodule_only_drops_classic_scripts() {
    let html = format!(
        "{LOG}<script nomodule>__log.push('classic')</script>\
         <script type=module nomodule>__log.push('module')</script>"
    );
    let mut page = loaded(&[], &html);
    assert_eq!(page.log(), ["module"]);
}

#[test]
fn a_contextual_fragment_runs_its_scripts_once_in_the_page() {
    let html = format!("{LOG}<div id=d></div>");
    let mut page = loaded(&[], &html);
    page.eval(
        "var d = document.getElementById('d'); var f = document.createRange().createContextualFragment('<script>__log.push(\"frag\")</script>'); \
         d.appendChild(f)",
    );
    assert_eq!(page.log(), ["frag"]);
}

#[test]
fn a_script_in_an_inserted_subtree_runs_once() {
    let html = format!("{LOG}<div id=d></div>");
    let mut page = loaded(&[], &html);
    page.eval(
        "var d = document.getElementById('d'); var o = document.createElement('div'); var s = document.createElement('section'); \
         var svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg'); \
         var n = document.createElementNS('http://www.w3.org/2000/svg', 'script'); \
         n.textContent = '__log.push(\"svg\")'; svg.appendChild(n); s.appendChild(svg); \
         o.appendChild(s); d.appendChild(o)",
    );
    assert_eq!(page.log(), ["svg"]);
}

#[test]
fn fetch_and_xhr_follow_the_base_element() {
    let files = [("sub/x.json", "{\"a\": 1}")];
    let html = "<base href=\"app://page/sub/\"><p>x";
    let mut page = loaded(&files, html);
    page.eval("fetch('x.json').then(r => r.json()).then(j => { window.got = j.a; })");
    page.finish_loading();
    page.settle_for(10.);
    assert_eq!(page.eval("String(window.got)"), "1");
}

fn margin(page: &mut Page) -> String {
    page.eval("getComputedStyle(document.getElementById('p')).marginTop")
}

#[test]
fn imports_go_in_the_order_they_are_written_before_the_sheet_that_imports_them() {
    let files = [
        ("s.css", "@import \"a.css\"; @import \"b.css\";"),
        ("a.css", "p { margin-top: 1px }"),
        ("b.css", "p { margin-top: 2px }"),
    ];
    let html = "<link rel=stylesheet href=s.css><p id=p>x";
    let (mut page, held) = held_page(&files, html);
    settle_reversed(&mut page, &held);
    assert_eq!(margin(&mut page), "2px");
}

/// CSS Cascade 5 §2: an import goes in the layer it names, and only where what it asks is so.
#[test]
fn an_import_goes_in_its_layer_and_only_where_its_conditions_hold() {
    let files = [
        (
            "s.css",
            "@import \"a.css\" layer(low); @import \"b.css\" supports(display: nonsense); \
             @import \"c.css\" supports(display: grid) (width < 1px); p { margin-bottom: 4px }",
        ),
        ("a.css", "p { margin-top: 1px; margin-bottom: 1px }"),
        ("b.css", "p { margin-top: 2px }"),
        ("c.css", "p { margin-top: 3px }"),
    ];
    let html = "<link rel=stylesheet href=s.css><p id=p>x";
    let (mut page, held) = held_page(&files, html);
    settle_reversed(&mut page, &held);
    assert_eq!(margin(&mut page), "1px");
    assert_eq!(
        page.eval("getComputedStyle(document.getElementById('p')).marginBottom"),
        "4px"
    );
}

#[test]
fn a_sheet_that_comes_late_keeps_the_place_of_its_element() {
    let files = [("l.css", "p { margin-top: 9px }")];
    let html = "<link rel=stylesheet href=l.css><style>p { margin-top: 3px }</style><p id=p>x";
    let (mut page, held) = held_page(&files, html);
    page.document.pump_loads(&mut page.runtime);
    // The `<style>` is read and drawn with before the link has come.
    assert_eq!(margin(&mut page), "3px");
    settle_reversed(&mut page, &held);
    assert_eq!(margin(&mut page), "3px");
}

#[test]
fn a_sheet_for_print_is_not_one_for_the_screen() {
    let files = [("pr.css", "p { margin-top: 7px }")];
    let html = "<link rel=stylesheet media=print href=pr.css><p id=p>x";
    let (mut page, held) = held_page(&files, html);
    settle_reversed(&mut page, &held);
    assert_eq!(margin(&mut page), "16px");
}

#[test]
fn only_a_sheet_in_the_head_holds_back_the_scripts_after_it() {
    let files = [("slow.css", "p { margin-top: 5px }")];
    let head =
        format!("{LOG}<link rel=stylesheet href=slow.css><script>__log.push('head')</script>");
    let (mut page, held) = held_page(&files, &head);
    page.document.pump_loads(&mut page.runtime);
    assert_eq!(page.log(), Vec::<String>::new());
    settle_reversed(&mut page, &held);
    assert_eq!(page.log(), ["head"]);

    let body = format!(
        "{LOG}<body><link rel=stylesheet href=slow.css><script>__log.push('body')</script>"
    );
    let (mut page, held) = held_page(&files, &body);
    page.document.pump_loads(&mut page.runtime);
    assert_eq!(page.log(), ["body"]);
    settle_reversed(&mut page, &held);
}

#[test]
fn a_document_that_is_not_the_windows_has_no_handlers() {
    let html = format!("{LOG}<template id=t><p id=tp onclick=\"__log.push('t')\"></p></template>");
    let mut page = loaded(&[], &html);
    page.eval(
        "var d = new DOMParser().parseFromString('<body onfocus=\"__log.push(1)\" onmessage=\"__log.push(2)\"><p id=q onclick=\"__log.push(3)\">', 'text/html'); \
         var e = document.implementation.createHTMLDocument(''); e.body.setAttribute('onblur', \"__log.push(4)\");",
    );
    assert_eq!(page.eval("String(window.onfocus)"), "null");
    assert_eq!(page.eval("String(window.onmessage)"), "null");
    assert_eq!(page.eval("String(window.onblur)"), "null");
    assert_eq!(
        page.eval("typeof new DOMParser().parseFromString('<p onclick=x>', 'text/html').body.firstChild.onclick"),
        "object"
    );
    page.eval("document.getElementById('t').content.getElementById('tp').setAttribute('onclick', \"__log.push('t2')\")");
    assert_eq!(
        page.eval("typeof document.getElementById('t').content.getElementById('tp').onclick"),
        "object"
    );
}

#[test]
fn removing_a_handler_attribute_removes_the_handler() {
    let html =
        format!("{LOG}<body onfocus=\"__log.push('f')\"><p id=p onclick=\"__log.push('p')\">");
    let mut page = loaded(&[], &html);
    assert_eq!(page.eval("typeof window.onfocus"), "function");
    page.eval("document.body.removeAttribute('onfocus'); var p = document.getElementById('p'); p.setAttribute('onclick', ''); ");
    assert_eq!(page.eval("String(window.onfocus)"), "null");
    assert_eq!(
        page.eval("String(document.getElementById('p').onclick)"),
        "null"
    );
    page.eval("document.body.setAttribute('onpageswap', \"1\"); document.body.setAttribute('onpagereveal', \"1\")");
    assert_eq!(
        page.eval("typeof window.onpageswap + typeof window.onpagereveal"),
        "functionfunction"
    );
}

#[test]
fn writes_of_a_script_in_a_write_keep_to_their_place() {
    // Two writes per level: the second goes after the first, before the rest of the outer text.
    let html = format!(
        r#"{LOG}<script>document.write('<script>document.write("<i id=a></i>");document.write("<i id=b></i>")<\/script><b id=c></b>');</script>"#
    );
    let mut page = loaded(&[], &html);
    assert!(body_order(&mut page).contains("a,b,c"));
    // A script in the outer text does not run inside the inner script's write.
    let html = format!(
        r#"{LOG}<script>document.write('<script>document.write("x");__log.push("in1");document.write("y");__log.push("in2")<\/script><script>__log.push("outer")<\/script>');</script>"#
    );
    let mut page = loaded(&[], &html);
    assert_eq!(page.log(), ["in1", "in2", "outer"]);
}

#[test]
fn writes_three_levels_deep_do_not_panic() {
    let html = format!(
        r#"{LOG}<script>
        var s3 = 'document.write("<i id=a></i>");document.write("<i id=b></i>")';
        var s2 = 'document.write(' + JSON.stringify('<script>' + s3 + '<\/script><i id=c></i>').replace(/<\//g, '<\\/') + ');document.write("<i id=d></i>")';
        document.write('<script>' + s2 + '<\/script><i id=e></i>');
        </script><p id=z>"#
    );
    let mut page = loaded(&[], &html);
    let order = body_order(&mut page);
    assert!(order.contains("a,b,c,d,e,z"), "{order}");
}

#[test]
fn a_written_external_script_may_write_twice() {
    let files = [(
        "w.js",
        "document.write('<i id=a></i>'); document.write('<i id=b></i>')",
    )];
    let html = format!(
        r#"{LOG}<script>document.write('<script src=w.js><\/script><i id=c></i>');</script><i id=d></i>"#
    );
    let mut page = loaded(&files, &html);
    let order = body_order(&mut page);
    assert!(order.contains("a,b,c,d"), "{order}");
}

#[test]
fn a_write_to_another_document_is_not_the_parsers() {
    let html = format!(
        "{LOG}<script>var d = document.implementation.createHTMLDocument(''); d.write('<p id=other></p>'); \
         __log.push(String(!!d.getElementById('other')));</script><p id=after></p>"
    );
    let mut page = loaded(&[], &html);
    assert_eq!(page.log(), ["true"]);
    assert_eq!(
        page.eval("String(document.getElementById('other'))"),
        "null"
    );
    assert_eq!(
        page.eval("String(!!document.getElementById('after'))"),
        "true"
    );
    assert!(!page.console().contains("asynchronously-loaded"));
}

#[test]
fn a_scripts_microtasks_run_before_the_next_script_and_before_its_load() {
    let files = [(
        "e.js",
        "Promise.resolve().then(() => __log.push('e-micro'))",
    )];
    let html = format!(
        "{LOG}<script>Promise.resolve().then(() => __log.push('micro'))</script>\
         <script>__log.push('second')</script>\
         <script src=e.js onload=\"__log.push('e-load')\"></script>"
    );
    let mut page = loaded(&files, &html);
    assert_eq!(page.log(), ["micro", "second", "e-micro", "e-load"]);
}

#[test]
fn a_page_that_breaks_the_responses_cannot_stall_its_own_scripts() {
    // The runtime's own `fetch` answers a network address, as the loader asks it to.
    let clock = Rc::new(std::cell::Cell::new(0.));
    let mut runtime = verve::Runtime::with_clock(move || clock.get());
    runtime
        .eval("globalThis.fetch = () => Promise.resolve(new Response('window.__log.push(\"remote\")'))")
        .expect("a fetch");
    let document = verve_dom::install(
        &mut runtime,
        Options {
            loader: Some(Box::new(Fixtures {
                extra: HashMap::new(),
            })),
            ..Options::default()
        },
    )
    .expect("a document");
    let mut page = Page {
        runtime,
        document,
        clock: Rc::new(std::cell::Cell::new(0.)),
    };
    // `y.js` is written dynamically after `Response.prototype.arrayBuffer` is broken so the
    // speculative preload scanner cannot fetch it beforehand while `arrayBuffer` is still intact.
    let html = format!(
        "{LOG}<script src=\"https://example.test/x.js\"></script>\
         <script>\
           Response.prototype.arrayBuffer = function () {{ throw new Error('broken'); }};\
           document.write('<scr' + 'ipt src=\"https://example.test/y.js\" onerror=\"__log.push(\\'error\\')\"></scr' + 'ipt>');\
         </script>\
         <script>__log.push('after')</script>"
    );
    page.document
        .load_html(&mut page.runtime, "app://page/p.html", &html);
    page.finish_loading();
    assert_eq!(page.log(), ["remote", "error", "after"]);
}

#[test]
fn a_dynamic_import_that_cannot_be_fetched_fails_where_the_page_can_catch_it() {
    let files = [("chunk.js", "export const v = 'chunk'")];
    let html = format!(
        "{LOG}<script type=module>\
         const web = /^https?:\\/\\//.test('x'); __log.push('ran');\
         import('./opt.js').catch(() => __log.push('caught'));\
         import('./chunk.js').then(m => __log.push(m.v));\
         </script>"
    );
    let mut page = loaded(&files, &html);
    page.finish_loading();
    let log = page.log();
    assert_eq!(log[0], "ran");
    assert!(log.contains(&"caught".to_owned()), "{log:?}");
    assert!(log.contains(&"chunk".to_owned()), "{log:?}");
}

#[test]
fn a_deferred_or_module_script_cannot_write_into_the_page() {
    let files = [
        (
            "d.js",
            "document.write('<p id=late-defer></p>'); __log.push('defer')",
        ),
        (
            "m.js",
            "document.write('<p id=late-module></p>'); __log.push('module')",
        ),
    ];
    let html = format!(
        "{LOG}<script defer src=d.js></script><script type=module src=m.js></script><p id=early></p>"
    );
    let mut page = loaded(&files, &html);
    assert_eq!(page.log(), ["defer", "module"]);
    assert_eq!(
        page.eval("String(document.getElementById('late-defer'))"),
        "null"
    );
    assert_eq!(
        page.eval("String(document.getElementById('late-module'))"),
        "null"
    );
    let console = page.console();
    assert_eq!(
        console
            .matches("asynchronously-loaded external script unless it is explicitly opened.")
            .count(),
        2,
        "{console}"
    );
    assert!(!console.contains("  "), "{console}");
}

#[test]
fn a_script_in_a_template_runs_when_its_content_is_put_in_the_page() {
    // Observed in Electron 39: the copy and the content itself both run.
    let html = format!(
        "{LOG}<body><template id=t><script>__log.push('tpl')</script></template>\
         <script>var c = document.getElementById('t').content; document.body.append(c.cloneNode(true)); document.body.append(c);</script>"
    );
    let mut page = loaded(&[], &html);
    assert_eq!(page.log(), ["tpl", "tpl"]);
    let copy = format!(
        "{LOG}<body><script>var s = document.createElement('script'); s.text = `__log.push(\"1\")`; document.body.append(s); document.body.append(s.cloneNode(true));</script>"
    );
    let mut page = loaded(&[], &copy);
    assert_eq!(page.log(), ["1"]);
}

#[test]
fn nested_imports_come_before_their_importer_and_the_links_load_waits_for_them() {
    let files = [
        ("s.css", "@import \"a.css\";"),
        ("a.css", "@import \"c.css\"; p { margin-top: 2px }"),
        ("c.css", "p { margin-top: 1px }"),
    ];
    let html = format!(
        "{LOG}<p id=p>x</p><link rel=stylesheet href=s.css \
         onload=\"__log.push(getComputedStyle(document.getElementById('p')).marginTop)\">"
    );
    let (mut page, held) = held_page(&files, &html);
    settle_reversed(&mut page, &held);
    assert_eq!(margin(&mut page), "2px");
    assert_eq!(page.log(), ["2px"]);
}

#[test]
fn a_module_that_throws_when_it_runs_is_loaded_and_one_that_cannot_be_parsed_is_not() {
    let files = [
        ("throws.js", "JSON.parse('{')"),
        ("plain.js", "throw new Error('x')"),
        ("broken.js", "export const = ;"),
    ];
    let html = format!(
        "{LOG}<script type=module src=throws.js onload=\"__log.push('throws:load')\" onerror=\"__log.push('throws:error')\"></script>\
         <script type=module src=plain.js onload=\"__log.push('plain:load')\" onerror=\"__log.push('plain:error')\"></script>\
         <script type=module src=broken.js onload=\"__log.push('broken:load')\" onerror=\"__log.push('broken:error')\"></script>"
    );
    let mut page = loaded(&files, &html);
    assert_eq!(page.log(), ["throws:load", "plain:load", "broken:error"]);
}

#[test]
fn two_import_maps_are_both_in_force() {
    let files = [
        ("a.js", "export default 'a'"),
        ("b.js", "export default 'b'"),
    ];
    let html = format!(
        "{LOG}<script type=importmap>{{\"imports\": {{\"a\": \"/a.js\"}}}}</script>\
         <script type=importmap>{{\"imports\": {{\"b\": \"/b.js\"}}}}</script>\
         <script type=module>import a from 'a'; import b from 'b'; __log.push(a + b);</script>"
    );
    let mut page = loaded(&files, &html);
    assert_eq!(page.log(), ["ab"]);
}

/// A module on disk that sets `window.ran`, and its `file:` address.
fn local_module(name: &str) -> (PathBuf, String) {
    let dir = std::env::temp_dir().join(format!("verve-dom-local-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("m.mjs");
    std::fs::write(&path, "window.ran = 'yes'; export default 1;").unwrap();
    (dir, Url::from_file_path(&path).unwrap().to_string())
}

/// What a page at `page_url` makes of a module script at `target`: whether it ran, and the log.
fn module_from_disk(page_url: &str, target: &str) -> (String, Vec<String>) {
    let html = format!(
        "{LOG}<script type=module src=\"{target}\" onload=\"__log.push('load')\" onerror=\"__log.push('error')\"></script>"
    );
    let mut page = page(&[]);
    page.document.load_html(&mut page.runtime, page_url, &html);
    page.finish_loading();
    (page.eval("String(window.ran)"), page.log())
}

#[test]
fn a_page_that_is_not_a_local_file_cannot_run_a_module_from_disk() {
    let (dir, target) = local_module("refused");
    for page_url in [
        "app://page/p.html",
        "https://example.test/p.html",
        "data:text/html,x",
    ] {
        let (ran, log) = module_from_disk(page_url, &target);
        assert_eq!(ran, "undefined", "{page_url}");
        assert_eq!(log, ["error"], "{page_url}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_local_page_runs_a_module_from_disk() {
    let (dir, target) = local_module("allowed");
    let (ran, log) = module_from_disk("file:///app/p.html", &target);
    assert_eq!((ran.as_str(), log), ("yes", vec!["load".to_owned()]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_page_that_was_local_and_navigates_away_loses_the_disk() {
    let (dir, target) = local_module("navigated");
    let mut page = page(&[]);
    page.document
        .load_html(&mut page.runtime, "file:///app/p.html", "<p>x");
    page.finish_loading();
    let html = format!("<script type=module src=\"{target}\"></script>");
    page.document
        .load_html(&mut page.runtime, "app://page/q.html", &html);
    page.finish_loading();
    assert_eq!(page.eval("String(window.ran)"), "undefined");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_page_installed_but_not_loading_cannot_import_a_local_module() {
    let (dir, target) = local_module("fresh");
    let mut page = page(&[]);
    page.eval(&format!(
        "window.__out = 'pending'; import('{target}').then(() => {{ window.__out = 'imported' }}, e => {{ window.__out = e.name }})"
    ));
    page.runtime.run_microtasks();
    assert_eq!(page.eval("String(window.ran)"), "undefined");
    assert_eq!(page.eval("window.__out"), "TypeError");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_module_that_was_redirected_imports_relative_to_where_it_ended() {
    let files = [
        ("m.js", "import d from './dep.js'; __log.push('m:' + d)"),
        ("dir/dep.js", "export default 'dep'"),
    ];
    let html = format!("{LOG}<script type=module src=go/m.js></script>");
    let mut page = loaded(&files, &html);
    assert_eq!(page.log(), ["m:dep"]);
}

#[test]
fn links_and_the_history_resolve_against_the_base_element() {
    let html = format!(
        "{LOG}<base href=\"sub/\"><a id=a href=\"p.html\">x</a>\
         <script>__log.push(document.getElementById('a').href); history.pushState(null, '', 'q'); __log.push(location.pathname);</script>"
    );
    let mut page = page(&[]);
    page.document
        .load_html(&mut page.runtime, "https://example.test/p.html", &html);
    page.finish_loading();
    assert_eq!(
        page.log(),
        ["https://example.test/sub/p.html", "/sub/q"],
        "{}",
        page.console()
    );
}

#[test]
fn xhr_does_not_go_through_the_fetch_the_page_replaced() {
    let mut page = page(&[("x.json", "{\"a\": 7}")]);
    let html = "<script>window.__log = []; window.fetch = () => { __log.push('page fetch'); return Promise.reject(new Error('no')); };
        var x = new XMLHttpRequest(); x.open('GET', 'x.json');
        x.onload = () => __log.push('xhr:' + JSON.parse(x.responseText).a); x.send();</script>";
    page.document
        .load_html(&mut page.runtime, "app://page/f.html", html);
    page.finish_loading();
    page.settle_for(10.);
    page.finish_loading();
    assert_eq!(page.log(), ["xhr:7"]);
}

#[test]
fn a_picture_a_style_names_is_fetched_even_when_the_embedder_asked_for_requests_first() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'></svg>";
    let mut page = page(&[("m.svg", svg)]);
    let html = "<div style='width:9px;height:9px;mask-image:url(m.svg)'></div>";
    page.document
        .load_html(&mut page.runtime, "app://page/p.html", html);
    page.finish_loading();
    page.document.update();
    // What the embedder takes is for it; the picture stays for the loader.
    assert!(
        (page.document.take_requests().into_iter())
            .all(|r| !matches!(r, verve_dom::Request::Image(_)))
    );
    assert!(page.document.is_loading());
    page.finish_loading();
    assert!(
        page.document
            .update()
            .snapshot
            .images
            .contains_key("app://page/m.svg")
    );
}

#[test]
fn an_empty_script_the_parser_made_runs_when_it_is_given_text() {
    let html = format!(
        "{LOG}<script id=none></script><script id=blank> </script>\
         <script for=window event=onclick>__log.push('click')</script>\
         <script for=' WINDOW ' event='onload()'>__log.push('load')</script>\
         <script>\
         for (const id of ['none', 'blank']) \
           document.getElementById(id).appendChild(document.createTextNode(`__log.push('${{id}}')`));\
         </script>"
    );
    let mut page = loaded(&[], &html);
    assert_eq!(page.log(), ["load", "none"]);
}

#[test]
fn route_load_requests_dispatches_newly_synced_images_without_extra_pump() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'></svg>";
    let (mut page, held) = held_page(&[("cover.svg", svg)], "<div id=d></div>");
    page.finish_loading();
    page.eval(
        "var img = document.createElement('img'); img.setAttribute('src', 'cover.svg'); \
         document.getElementById('d').appendChild(img);",
    );
    // `update()` triggers `sync_images()`, queuing `Request::Image`.
    page.document.update();
    assert!(page.document.route_load_requests(&mut page.runtime));
    assert!(
        held.release_reversed() >= 1,
        "route_load_requests should dispatch newly synced image requests immediately"
    );
    page.finish_loading();
    assert!(
        page.document
            .update()
            .snapshot
            .images
            .contains_key("app://page/cover.svg")
    );
}

#[test]
fn pump_loads_yields_to_publish_when_images_arrive_alongside_ready_scripts() {
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'></svg>";
    let html = format!("{LOG}<img src='cover.svg'><script async src='later.js'></script>");
    let (mut page, held) = held_page(
        &[("cover.svg", svg), ("later.js", "__log.push('ran')")],
        &html,
    );
    // First sync discovers `<img src='cover.svg'>` and queues both requests.
    page.document.update();
    page.document.pump_loads(&mut page.runtime);
    // Release both the image and async script together before one pump turn.
    assert!(held.release_reversed() >= 2);
    let before = page.document.images_generation();
    page.document.pump_loads(&mut page.runtime);
    assert!(page.document.images_generation() > before);
    assert!(
        page.document.needs_resume(),
        "pump_loads should yield once fresh images land while scripts are ready"
    );
    assert!(
        page.log().is_empty(),
        "ready script should wait for next turn after image-arrival yield"
    );
    page.finish_loading();
    assert_eq!(page.log(), ["ran"]);
}

#[test]
fn preload_scanner_fetches_subsequent_css_and_scripts_in_parallel_without_duplicates() {
    let html = format!(
        "{LOG}<head><script src='first.js'></script>\
         <link rel='stylesheet' href='late.css'>\
         <script src='second.js'></script></head><body><p id='t'>hi</p></body>"
    );
    let (mut page, held) = held_page(
        &[
            ("first.js", "__log.push('1')"),
            ("late.css", "#t { color: rgb(1, 2, 3); }"),
            ("second.js", "__log.push('2')"),
        ],
        &html,
    );
    // While `first.js` is still in flight, both `late.css` and `second.js` must already be queued.
    let queued: Vec<String> = held
        .queue
        .borrow()
        .iter()
        .map(|(r, _)| r.url.path().trim_start_matches('/').to_owned())
        .collect();
    assert_eq!(queued, ["first.js", "late.css", "second.js"]);
    // Answer `second.js` first (exercises `PreloadEntry::Done` reuse), then `late.css`, then `first.js`.
    assert_eq!(held.release("second.js"), 1);
    page.document.pump_loads(&mut page.runtime);
    assert_eq!(held.release("late.css"), 1);
    assert_eq!(held.release("first.js"), 1);
    page.finish_loading();
    assert!(
        held.queue.borrow().is_empty(),
        "preloaded CSS and scripts must not be fetched a second time"
    );
    assert_eq!(page.log(), ["1", "2"]);
    assert_eq!(
        page.eval("getComputedStyle(document.getElementById('t')).color"),
        "rgb(1, 2, 3)"
    );
    assert!(!page.document.is_loading());
}

#[test]
fn body_footer_blocking_script_does_not_hold_paint_once_body_has_content() {
    let html = "<head></head><body><h1>Ready</h1><script src='footer.js'></script></body>";
    let (mut page, held) = held_page(&[("footer.js", "window.__done = 1;")], html);
    // `footer.js` is still in flight, but `<body>` already has content and no blocking stylesheets
    // remain, so `holds_paint()` must allow immediate first paint instead of waiting 1s.
    assert!(!page.document.has_blocking_sheets());
    assert!(!page.document.holds_paint());
    assert_eq!(held.release("footer.js"), 1);
    page.finish_loading();
    assert_eq!(page.eval("String(window.__done)"), "1");
}

#[test]
fn awaiting_commit_holds_initial_blank_paint_until_document_arrives() {
    let held = Held {
        files: Rc::new(HashMap::from([(
            "page.html".to_owned(),
            "<!doctype html><body><p>Hello</p></body>".to_owned(),
        )])),
        ..Held::default()
    };
    let mut page = Page::new(Options {
        loader: Some(Box::new(held.clone())),
        ..Options::default()
    });
    page.document
        .navigate_initial(&mut page.runtime, "app://page/page.html");
    assert!(
        page.document.awaiting_commit(),
        "initial navigation must report awaiting_commit before the response arrives"
    );
    assert_eq!(held.release("page.html"), 1);
    page.finish_loading();
    assert!(!page.document.awaiting_commit());
}

#[path = "load/images.rs"]
mod images;
