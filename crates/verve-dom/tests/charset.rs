//! A page's encoding: the one its bytes are read in (a byte order mark, its `Content-Type`, a
//! `<meta>`, else the default), what `characterSet` says, the scripts and sheets read in it, and
//! the queries of the URLs it makes.

#![allow(
    clippy::unwrap_used,
    reason = "the helpers outside a `#[test]` build fixtures; a failure there is the test failing"
)]

mod common;

use std::collections::HashMap;

use common::{Page, on_page};
use verve_dom::{LoadRequest, LoadResult, Loader, Options};

/// Answers `http://page/<name>` and `app://page/<name>` with bytes and a `Content-Type`.
struct Served(HashMap<String, (Vec<u8>, &'static str)>);

impl Loader for Served {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        let name = request.url.path().trim_start_matches('/');
        let (body, mime) = self.0.get(name).cloned().unwrap();
        done(LoadResult {
            status: 200,
            url: request.url,
            mime: Some(mime.to_owned()),
            headers: Vec::new(),
            body: Ok(body),
        });
    }

    fn handles(&self, scheme: &str) -> bool {
        matches!(scheme, "http" | "app")
    }
}

/// Loads `url`, its page and what it asks for answered from `served`, and answers what `probe`
/// evaluates to then.
fn loaded(url: &str, served: &[(&str, &[u8], &'static str)], probe: &str) -> String {
    let served = served
        .iter()
        .map(|(name, body, mime)| ((*name).to_owned(), (body.to_vec(), *mime)))
        .collect();
    let url = url.to_owned();
    let probe = probe.to_owned();
    on_page(move || {
        let mut page = Page::new(Options {
            loader: Some(Box::new(Served(served))),
            ..Options::default()
        });
        page.document.navigate_initial(&mut page.runtime, &url);
        for _ in 0..200 {
            page.document.pump_loads(&mut page.runtime);
            if !page.document.is_loading() {
                break;
            }
        }
        page.eval(&probe)
    })
}

const READ: &str = "[document.characterSet, document.charset, document.inputEncoding, \
                    document.getElementById('p').textContent].join()";

#[test]
fn a_page_is_read_in_the_encoding_its_meta_or_its_type_names() {
    // `あ` in Shift_JIS, then in EUC-KR (`한`).
    let sjis: &[u8] = b"<meta charset=shift_jis><p id=p>\x82\xa0</p>";
    assert_eq!(
        loaded("http://page/a.html", &[("a.html", sjis, "text/html")], READ),
        "Shift_JIS,Shift_JIS,Shift_JIS,\u{3042}"
    );
    let euc_kr: &[u8] = b"<meta charset=shift_jis><p id=p>\xc7\xd1</p>";
    assert_eq!(
        loaded(
            "http://page/a.html",
            &[("a.html", euc_kr, "text/html; charset=EUC-KR")],
            READ
        ),
        "EUC-KR,EUC-KR,EUC-KR,\u{d55c}"
    );
    // A byte order mark wins over both.
    let bom: &[u8] = b"\xef\xbb\xbf<meta charset=shift_jis><p id=p>\xe2\x82\xac</p>";
    assert_eq!(
        loaded(
            "http://page/a.html",
            &[("a.html", bom, "text/html; charset=EUC-KR")],
            READ
        ),
        "UTF-8,UTF-8,UTF-8,\u{20ac}"
    );
}

#[test]
fn a_page_that_says_nothing_is_windows_1252_from_the_network_and_sniffed_when_local() {
    let euro: &[u8] = b"<p id=p>\xe2\x82\xac</p>";
    assert_eq!(
        loaded("http://page/a.html", &[("a.html", euro, "text/html")], READ),
        "windows-1252,windows-1252,windows-1252,\u{e2}\u{201a}\u{ac}"
    );
    assert_eq!(
        loaded("app://page/a.html", &[("a.html", euro, "text/html")], READ),
        "UTF-8,UTF-8,UTF-8,\u{20ac}"
    );
}

#[test]
fn scripts_and_sheets_are_read_in_the_page_encoding_unless_they_say_otherwise() {
    let page: &[u8] = b"<meta charset=windows-1251><link rel=stylesheet href=s.css>\
        <p id=p></p><script src=a.js></script><script src=b.js charset=koi8-r></script>";
    let probe =
        "[window.a, window.b, getComputedStyle(document.getElementById('p')).fontFamily].join()";
    assert_eq!(
        loaded(
            "http://page/a.html",
            &[
                ("a.html", page, "text/html"),
                ("a.js", b"window.a = '\xe6';", "text/javascript"),
                ("b.js", b"window.b = '\xd6';", "text/javascript"),
                ("s.css", b"p { font-family: \xe6 }", "text/css"),
            ],
            probe,
        ),
        "\u{436},\u{436},\u{436}"
    );
}

#[test]
fn a_url_the_page_makes_has_its_query_in_the_page_encoding() {
    let page: &[u8] = b"<meta charset=shift_jis><a id=p href='/x?\x82\xa0'>x</a>";
    let probe = "const a = document.createElement('a'); a.href = 'http://example.com/\u{3042}?\u{3042}\u{d55c}'; \
                 const b = document.createElement('a'); b.href = 'http://example.com/?\u{3000}'; \
                 [a.pathname, a.search, document.getElementById('p').search, new URL('?\u{3042}', 'http://x/').search, \
                  b.search].join()";
    assert_eq!(
        loaded(
            "http://page/a.html",
            &[("a.html", page, "text/html")],
            probe
        ),
        // An ideographic space at the end is part of the query: only ASCII space is trimmed.
        "/%E3%81%82,?%82%A0%26%2354620%3B,?%82%A0,?%E3%81%82,?%81@"
    );
}
