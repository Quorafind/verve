//! The `Referer` of what a document loads, and `document.referrer`.

use verve::browser_net::{PageReferrer, RequestSource};

use super::*;

/// What the last request of `path` was referred by.
fn referer(fake: &Fake, path: &str) -> Option<String> {
    let requests = fake.requests();
    let request = requests
        .iter()
        .rfind(|r| r.url.path() == path)
        .unwrap_or_else(|| panic!("no request of {path}"));
    header(request, "referer").map(str::to_owned)
}

fn html(markup: &str) -> Answer {
    Answer::ok(markup).header("content-type", "text/html")
}

fn answer(path: &str) -> Answer {
    match path {
        "/style.css" => Answer::ok("p { color: red }").header("content-type", "text/css"),
        "/frame" => html(
            "<iframe srcdoc=\"<script>parent.parent.out.push('srcdoc ' + document.referrer)</script>\"></iframe>
             <script>parent.out.push('frame ' + document.referrer); fetch('/from-frame')</script>",
        ),
        "/quiet-frame" => {
            html("<script>parent.out.push('quiet [' + document.referrer + ']')</script>")
        }
        _ => Answer::ok(""),
    }
}

#[test]
fn everything_a_document_loads_is_referred_from_it() {
    on_page(|| {
        let fake = Fake::new(|request| match request.url.path() {
            "/page" => html(
                "<!doctype html><script>window.out = ['page ' + document.referrer]</script>
                 <link rel=stylesheet href=/style.css>
                 <script src=/script.js></script>
                 <script src=/none.js referrerpolicy=no-referrer></script>
                 <img src=/picture.png><img src=http://other.test/there.png>
                 <img src=/origin.png referrerpolicy=origin>
                 <iframe src=/frame></iframe>
                 <iframe src=/quiet-frame referrerpolicy=no-referrer></iframe>
                 <script>fetch('/data')</script>",
            ),
            path => answer(path),
        });
        let mut page = page_on(&fake);
        page.document.navigate_initial_from(
            &mut page.runtime,
            "http://page.test/page?q=1#part",
            RequestSource {
                origin: Some("http://before.test".into()),
                referrer: Some(PageReferrer {
                    url: "http://before.test/path?secret".into(),
                    policy: String::new(),
                }),
                ..Default::default()
            },
        );
        page.eval("window.out ??= []");
        assert_eq!(
            outcome(&mut page, 4),
            [
                "frame http://page.test/page?q=1",
                "page http://before.test/",
                "quiet []",
                "srcdoc http://page.test/frame",
            ],
            "{}",
            page.console()
        );
        assert_eq!(
            referer(&fake, "/page").as_deref(),
            Some("http://before.test/")
        );
        let whole = Some("http://page.test/page?q=1");
        for path in [
            "/style.css",
            "/script.js",
            "/picture.png",
            "/frame",
            "/data",
        ] {
            assert_eq!(referer(&fake, path).as_deref(), whole, "{path}");
        }
        let origin = Some("http://page.test/");
        assert_eq!(referer(&fake, "/there.png").as_deref(), origin);
        assert_eq!(referer(&fake, "/origin.png").as_deref(), origin);
        assert_eq!(referer(&fake, "/none.js"), None);
        assert_eq!(referer(&fake, "/quiet-frame"), None);
        assert_eq!(
            referer(&fake, "/from-frame").as_deref(),
            Some("http://page.test/frame")
        );
    });
}

#[test]
fn a_document_says_how_much_of_its_address_goes_along() {
    on_page(|| {
        // The header first, then the `<meta>`, which stands over it; what is asked for ahead of
        // the parser heeds the `<meta>` too.
        for (header, meta, expected) in [
            ("no-referrer", "", None),
            ("bogus, origin", "", Some("http://page.test/")),
            ("no-referrer", "always", Some("http://page.test/page")),
            ("", "never", None),
            ("", "bogus", Some("http://page.test/page")),
        ] {
            let markup = format!(
                "<!doctype html><head><meta name=referrer content='{meta}'>
                 <script src=/holds.js></script><script src=/ahead.js></script>
                 <script>fetch('/data').then(() => out.push('done'))</script>"
            );
            let policy = header.to_owned();
            let fake = Fake::new(move |request| match request.url.path() {
                "/page" => html(&markup).header("referrer-policy", &policy),
                path => answer(path),
            });
            let mut page = page_on(&fake);
            page.eval("globalThis.out = []");
            page.document
                .navigate_initial(&mut page.runtime, "http://page.test/page");
            assert_eq!(outcome(&mut page, 1), ["done"], "{}", page.console());
            for path in ["/holds.js", "/ahead.js", "/data"] {
                assert_eq!(
                    referer(&fake, path).as_deref(),
                    expected,
                    "{path} with {header:?} and {meta:?}"
                );
            }
        }
    });
}

#[test]
fn a_link_carries_its_page_unless_it_says_not_to() {
    on_page(|| {
        let mut page = page_on(&Fake::new(|_| Answer::status(404)));
        page.document.load_html(
            &mut page.runtime,
            "https://page.test/list?p=2#top",
            "<!doctype html><a id=plain href=/next>1</a><a id=quiet rel='nofollow NoReferrer' \
             href=/next>2</a><a id=origin referrerpolicy=origin href=/next>3</a>",
        );
        page.settle();
        let mut followed = |script: &str| {
            page.eval(script);
            let asked = page.document.take_requests_with_sources();
            let navigation = asked
                .into_iter()
                .find(|(request, _)| matches!(request, verve_dom::Request::Navigate { .. }));
            navigation.expect("a navigation").1.referrer
        };
        let page_with = |policy: &str| {
            Some(PageReferrer {
                url: "https://page.test/list?p=2#top".into(),
                policy: policy.into(),
            })
        };
        assert_eq!(
            followed("document.getElementById('plain').click()"),
            page_with("")
        );
        assert_eq!(
            followed("document.getElementById('quiet').click()"),
            page_with("no-referrer")
        );
        assert_eq!(
            followed("document.getElementById('origin').click()"),
            page_with("origin")
        );
        assert_eq!(followed("location.href = '/next'"), page_with(""));
    });
}
