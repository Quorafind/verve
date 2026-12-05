//! Frames that name a place: the loader brings the document, which is read in its own encoding,
//! keeps its own address and origin, and holds back the window's `load`; its scripts do not run
//! in the window.

#![allow(
    clippy::unwrap_used,
    reason = "the helpers outside a `#[test]` build fixtures; a failure there is the test failing"
)]

mod common;

use std::collections::HashMap;

use common::{Page, on_page};
use verve_dom::{LoadRequest, LoadResult, Loader, Options};

/// Answers `http://<any host>/<path>` with bytes and a `Content-Type`, and 404 for the rest.
struct Served(HashMap<String, (Vec<u8>, &'static str)>);

impl Loader for Served {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        let name = request.url.path().trim_start_matches('/');
        let (status, body, mime) = match self.0.get(name) {
            Some((body, mime)) => (200, body.clone(), *mime),
            None => (404, b"<p id=p>gone</p>".to_vec(), "text/html"),
        };
        done(LoadResult {
            status,
            url: request.url,
            mime: Some(mime.to_owned()),
            headers: Vec::new(),
            body: Ok(body),
        });
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "http"
    }
}

/// Loads `http://page/a.html` with `page` as its markup, the rest of `served` answering what it
/// asks for; then evaluates each of `steps`, letting what it asked for come in after it, and
/// answers what each evaluated to.
fn session(page: &str, served: &[(&str, &[u8], &'static str)], steps: &[&str]) -> Vec<String> {
    let mut served: HashMap<String, (Vec<u8>, &'static str)> = served
        .iter()
        .map(|(name, body, mime)| ((*name).to_owned(), (body.to_vec(), *mime)))
        .collect();
    served.insert("a.html".to_owned(), (page.as_bytes().to_vec(), "text/html"));
    let steps: Vec<String> = steps.iter().map(|s| (*s).to_owned()).collect();
    on_page(move || {
        let mut page = Page::new(Options {
            loader: Some(Box::new(Served(served))),
            ..Options::default()
        });
        page.document
            .navigate_initial(&mut page.runtime, "http://page/a.html");
        let settle = |page: &mut Page| {
            for _ in 0..200 {
                if !page.document.pump_loads(&mut page.runtime) && !page.document.is_loading() {
                    break;
                }
            }
        };
        settle(&mut page);
        steps
            .iter()
            .map(|step| {
                let answer = page.eval(step);
                settle(&mut page);
                answer
            })
            .collect()
    })
}

/// What `probe` evaluates to once the page has loaded.
fn loaded(page: &str, served: &[(&str, &[u8], &'static str)], probe: &str) -> String {
    session(page, served, &[probe]).remove(0)
}

#[test]
fn a_frame_shows_the_document_its_src_names_before_the_window_loads() {
    let page = "<script>var order = []; addEventListener('load', () => order.push('window'));</script>\
                <iframe id=f src=sub/c.html onload=\"order.push('frame')\"></iframe>";
    let child: &[u8] =
        b"<meta charset=shift_jis><p id=p>\x82\xa0</p><a id=a href=x.html?\x82\xa0>x</a>";
    let probe = "const d = f.contentDocument; \
                 [order.join(' '), d.getElementById('p').textContent, d.characterSet, d.URL, \
                  d.getElementById('a').href, d.baseURI, f.contentWindow.document === d, \
                  f.contentWindow.location.pathname, document.URL].join()";
    assert_eq!(
        loaded(page, &[("sub/c.html", child, "text/html")], probe),
        "frame window,\u{3042},Shift_JIS,http://page/sub/c.html,http://page/sub/x.html?%82%A0,\
         http://page/sub/c.html,true,/sub/c.html,http://page/a.html"
    );
}

#[test]
fn a_frame_that_says_no_encoding_is_in_its_parents_when_they_share_an_origin() {
    let page = "<meta charset=euc-kr><iframe id=f src=c.html></iframe><iframe id=g src=//other/c.html></iframe>";
    let child: &[u8] = b"<p id=p>\xc7\xd1</p>";
    let probe = "[f.contentDocument.characterSet, f.contentDocument.getElementById('p').textContent, \
                 g.contentDocument, g.contentWindow.document, g.contentWindow.location.href].join()";
    // The other origin's frame is shown, but its document is its own.
    assert_eq!(
        loaded(page, &[("c.html", child, "text/html")], probe),
        "EUC-KR,\u{d55c},,,http://other/c.html"
    );
}

#[test]
fn text_is_shown_as_text_in_the_encoding_its_type_names() {
    let page = "<iframe id=f src=t.txt></iframe>";
    let text: &[u8] = b"a < b && \xc6\n<p>";
    let probe = "const d = f.contentDocument; \
                 [d.characterSet, d.body.firstElementChild.tagName, d.body.textContent].join('|')";
    assert_eq!(
        loaded(
            page,
            &[("t.txt", text, "text/plain; charset=koi8-r")],
            probe
        ),
        "KOI8-R|PRE|a < b && \u{444}\n<p>"
    );
}

#[test]
fn a_frames_scripts_and_handlers_do_not_run_in_the_window() {
    let page = "<iframe id=f src=c.html></iframe>";
    let child: &[u8] =
        b"<body onload='window.handled = 1'><script>window.ran = 1</script><p id=p>x</p>";
    let probe =
        "[typeof ran, typeof handled, f.contentDocument.getElementById('p').textContent].join()";
    assert_eq!(
        loaded(page, &[("c.html", child, "text/html")], probe),
        "undefined,undefined,x"
    );
}

#[test]
fn a_frame_that_would_show_a_document_it_is_in_is_refused() {
    // The child frames itself, and the window: neither goes in, and the page still loads.
    let page = "<iframe id=f src=c.html></iframe>";
    let child: &[u8] = b"<iframe id=g src=c.html#again></iframe><iframe id=h src=a.html></iframe>";
    let probe = "const d = f.contentDocument; \
                 [document.readyState, d.getElementById('g').contentDocument, \
                  d.getElementById('h').contentDocument].join()";
    assert_eq!(
        loaded(page, &[("c.html", child, "text/html")], probe),
        "complete,,"
    );
}

#[test]
fn a_frame_goes_where_its_src_and_its_links_send_it() {
    let page = "<iframe id=f src=b.html></iframe>";
    let b: &[u8] = b"<p id=p>b</p>";
    let c: &[u8] = b"<p id=p>c</p><a id=a href=d.html>d</a>";
    let d: &[u8] = b"<p id=p>d</p>";
    let read = "f.contentDocument.getElementById('p').textContent";
    // A new `src` is a navigation; so is a click on a link in the frame's document, which takes
    // the frame along, not the window.
    let steps = [
        read,
        "f.src = 'c.html'",
        read,
        "f.contentDocument.getElementById('a').click()",
        &format!("[{read}, f.contentDocument.URL, f.getAttribute('src'), document.URL].join()"),
    ];
    let served: [(&str, &[u8], &'static str); 3] = [
        ("b.html", b, "text/html"),
        ("c.html", c, "text/html"),
        ("d.html", d, "text/html"),
    ];
    let answers = session(page, &served, &steps);
    assert_eq!(
        [&answers[0], &answers[2], &answers[4]],
        ["b", "c", "d,http://page/d.html,c.html,http://page/a.html"]
    );
}

#[test]
fn a_missing_document_and_a_picture_are_documents_too() {
    let page = "<iframe id=f src=nothing.html></iframe><iframe id=g src=p.png></iframe>";
    let probe = "[f.contentDocument.getElementById('p').textContent, \
                 g.contentDocument.querySelector('img').src].join()";
    assert_eq!(
        loaded(page, &[("p.png", b"\x89PNG", "image/png")], probe),
        "gone,http://page/p.png"
    );
}

#[test]
fn a_frames_location_and_history_move_the_frame_alone() {
    let page = "<iframe id=f src=sub/c.html></iframe>";
    let c: &[u8] = b"<p id=p>c</p>";
    let d: &[u8] = b"<p id=p>d</p>";
    let answers = session(
        page,
        &[
            ("sub/c.html", c, "text/html"),
            ("sub/d.html", d, "text/html"),
        ],
        &[
            "var w = f.contentWindow; w.location.hash = 'x';              [w.location.href, w.document.URL, document.URL].join()",
            "w.history.pushState(null, '', 'e.html?q');              [w.location.pathname, w.location.search, document.URL].join()",
            "w.location.href = 'd.html'; ''",
            "[f.contentDocument.getElementById('p').textContent,               f.contentWindow.location.pathname, f.contentWindow !== w, document.URL].join()",
        ],
    );
    assert_eq!(
        answers,
        [
            "http://page/sub/c.html#x,http://page/sub/c.html#x,http://page/a.html",
            "/sub/e.html,?q,http://page/a.html",
            "",
            "d,/sub/d.html,true,http://page/a.html",
        ]
    );
}
