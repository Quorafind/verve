//! Forms that are sent: where they go, what they take along, and what stops them.

use verve_dom::{FormBody, Navigation, Request};

use super::*;

/// A page at `https://page.test/form?old=1` of `markup`.
fn page_of(markup: &str) -> Page {
    let mut page = page_on(&Fake::new(|_| Answer::status(404)));
    page.document
        .load_html(&mut page.runtime, "https://page.test/form?old=1", markup);
    page.settle();
    page.document.take_requests();
    page
}

/// What the page asked of its window when `script` had run, but for what it drew.
fn asked(page: &mut Page, script: &str) -> Vec<Request> {
    page.eval(script);
    let mut asked = page.document.take_requests();
    asked.retain(|request| !matches!(request, Request::Frame | Request::Scroll(_)));
    asked
}

fn went_to(url: &str) -> Vec<Request> {
    vec![Request::Navigate {
        url: url.to_owned(),
        replace: false,
    }]
}

const SEARCH: &str = "<!doctype html><form id=f action='/find?gone=1#part'>
    <input name=q value='two words&amp;more'><textarea name=t>a\nb</textarea>
    <input name=off value=1 disabled><input type=checkbox name=c checked><input value=unnamed>
    <button id=go name=how value=fast>Go</button><button id=other formaction=/other name=how
    value=slow>Other</button></form>";

#[test]
fn a_form_sent_with_get_takes_its_fields_in_the_address() {
    on_page(|| {
        let mut page = page_of(SEARCH);
        let fields = "q=two+words%26more&t=a%0D%0Ab&c=on";
        assert_eq!(
            asked(&mut page, "document.getElementById('go').click()"),
            went_to(&format!("https://page.test/find?{fields}&how=fast#part"))
        );
        assert_eq!(
            asked(&mut page, "document.getElementById('other').click()"),
            went_to(&format!("https://page.test/other?{fields}&how=slow"))
        );
        // Its button is not `submit()`'s, and a form that names no address goes to its page's.
        assert_eq!(
            asked(&mut page, "f.removeAttribute('action'); f.submit()"),
            went_to(&format!("https://page.test/form?{fields}"))
        );
        assert_eq!(
            asked(&mut page, "f.onsubmit = () => false; f.requestSubmit()"),
            []
        );
        assert_eq!(
            asked(
                &mut page,
                "f.onsubmit = null; f.target = 'side'; f.requestSubmit()"
            ),
            [Request::Open {
                url: format!("https://page.test/form?{fields}"),
                name: "side".into(),
                features: String::new()
            }]
        );
    });
}

#[test]
fn a_form_sent_with_post_takes_them_as_its_enctype_says() {
    on_page(|| {
        let mut page = page_of(
            "<!doctype html><form id=f method=POST action=/send><input name=a value='1 é'>
             <input type=file name=up><button id=b formtarget=_blank>Go</button></form>",
        );
        let mut sent = |script: &str| {
            let mut requests = asked(&mut page, script);
            assert_eq!(requests.len(), 1, "{requests:?}");
            match requests.remove(0) {
                Request::Submit { url, window, body } => {
                    assert_eq!(url, "https://page.test/send");
                    (window, body)
                }
                other => panic!("{other:?}"),
            }
        };
        let text = |body: &FormBody| String::from_utf8(body.bytes.clone()).unwrap();
        let (window, body) = sent("f.submit()");
        assert_eq!(window, None);
        assert_eq!(body.content_type, "application/x-www-form-urlencoded");
        assert_eq!(text(&body), "a=1+%C3%A9&up=");
        let (window, body) = sent("f.enctype = 'text/plain'; b.click()");
        assert_eq!(window.as_deref(), Some(""));
        assert_eq!(text(&body), "a=1 é\r\nup=\r\n");

        let (_, body) = sent(
            "f.enctype = 'multipart/form-data';
             f.onformdata = e => e.formData.set('up', new File(['bytes'], 'n.txt', { type: 'text/x' }));
             f.requestSubmit()",
        );
        let boundary = body
            .content_type
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        assert_eq!(
            text(&body),
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1 é\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"up\"; \
                 filename=\"n.txt\"\r\nContent-Type: text/x\r\n\r\nbytes\r\n--{boundary}--\r\n"
            )
        );
    });
}

#[test]
fn a_form_goes_in_its_own_encoding_or_the_one_it_accepts() {
    on_page(|| {
        let mut page = page_of(
            "<!doctype html><form id=f action=/find accept-charset='bogus gbk'>
             <input name=q value='中文😀'></form>",
        );
        assert_eq!(
            asked(&mut page, "f.submit()"),
            went_to("https://page.test/find?q=%D6%D0%CE%C4%26%23128512%3B")
        );
        assert_eq!(
            asked(&mut page, "f.removeAttribute('accept-charset'); f.submit()"),
            went_to("https://page.test/find?q=%E4%B8%AD%E6%96%87%F0%9F%98%80")
        );
    });
}

#[test]
fn a_form_with_a_wrong_field_stays_and_says_why() {
    on_page(|| {
        let mut page = page_of(
            "<!doctype html><form id=f action=/find><input name=ok value=1><input id=need name=need \
             required><button id=b>Go</button><button id=any formnovalidate>Any</button></form>
             <script>window.out = []; f.onsubmit = () => out.push('submit');
             need.oninvalid = () => out.push('invalid')</script>",
        );
        let refused = [Request::InvalidField {
            message: "Please fill out this field.".into(),
        }];
        assert_eq!(asked(&mut page, "b.click()"), refused);
        assert_eq!(
            page.eval("out.join() + document.activeElement.id"),
            "invalidneed"
        );
        // A page that says it itself is left to.
        assert_eq!(
            asked(
                &mut page,
                "need.addEventListener('invalid', e => e.preventDefault()); b.click()"
            ),
            []
        );
        assert_eq!(asked(&mut page, "any.click()").len(), 1);
        assert_eq!(asked(&mut page, "f.noValidate = true; b.click()").len(), 1);
        assert_eq!(page.eval("out.join()"), "invalid,invalid,submit,submit");
    });
}

#[test]
fn a_dialogs_form_closes_it_with_the_button_that_was_pressed() {
    on_page(|| {
        let mut page = page_of(
            "<!doctype html><dialog id=d><form method=dialog><button id=yes value=yes>Yes</button>
             </form></dialog><script>window.out = []; d.onclose = () => out.push(d.returnValue);
             d.showModal()</script>",
        );
        assert_eq!(asked(&mut page, "yes.click()"), []);
        assert_eq!(page.eval("out.join() + d.open"), "yesfalse");
    });
}

#[test]
fn forms_and_links_go_to_the_frame_they_name() {
    on_page(|| {
        let fake = Fake::new(|request| {
            let said = format!("{} {}", request.method, request.url.path());
            match request.url.path() {
                "/moved" => Answer::redirect(303, "/after"),
                _ => Answer::ok(&format!(
                    "<!doctype html><script>parent.out.push('{said}')</script>"
                ))
                .header("content-type", "text/html"),
            }
        });
        let mut page = page_on(&fake);
        page.document.load_html(
            &mut page.runtime,
            "http://page.test/page",
            "<!doctype html><base target=side><script>window.out = []</script>
             <iframe name=side></iframe><iframe name=shut sandbox srcdoc='<form action=/no></form>'>
             </iframe><a id=l href=/link>Link</a>
             <form id=f method=post action=/moved><input name=a value=b></form>",
        );
        page.settle();
        page.eval("l.click()");
        assert_eq!(outcome(&mut page, 1), ["GET /link"], "{}", page.console());
        page.eval("f.submit()");
        assert_eq!(
            outcome(&mut page, 2),
            ["GET /after", "GET /link"],
            "{}",
            page.console()
        );
        assert!(
            !page
                .document
                .take_requests()
                .iter()
                .any(|r| matches!(r, Request::Navigate { .. } | Request::Open { .. }))
        );
        let requests = fake.requests();
        let post = requests.iter().find(|r| r.url.path() == "/moved").unwrap();
        assert_eq!(post.method, "POST");
        assert_eq!(post.body.as_deref(), Some(b"a=b".as_slice()));
        assert_eq!(
            header(post, "content-type"),
            Some("application/x-www-form-urlencoded")
        );
        assert_eq!(header(post, "origin"), Some("http://page.test"));
        assert_eq!(header(post, "referer"), Some("http://page.test/page"));
        assert_eq!(header(post, "sec-fetch-mode"), None, "plain http");
        let after = requests.iter().find(|r| r.url.path() == "/after").unwrap();
        assert_eq!((after.method.as_str(), &after.body), ("GET", &None));
        assert_eq!(header(after, "content-type"), None);
    });
}

#[test]
fn a_file_that_answers_a_posted_form_is_not_asked_for_again() {
    on_page(|| {
        let fake = Fake::new(|_| {
            Answer::ok("a,b")
                .header("content-type", "text/csv")
                .header("content-disposition", "attachment; filename=all.csv")
        });
        let mut page = page_on(&fake);
        page.document.navigate_initial_as(
            &mut page.runtime,
            "http://page.test/export",
            Navigation {
                body: Some(FormBody::default()),
                ..Default::default()
            },
            |_| {},
        );
        let mut requests = Vec::new();
        for _ in 0..400 {
            page.settle();
            page.runtime.run_network_until(None);
            page.document.pump_loads(&mut page.runtime);
            requests.extend(page.document.take_requests());
            let saved = |r: &Request| matches!(r, Request::Download { .. });
            if requests.iter().any(saved) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            requests.iter().any(|request| *request
                == Request::Download {
                    url: "http://page.test/export".into(),
                    filename: None,
                    disposition: Some("attachment; filename=all.csv".into()),
                    blob: Some((b"a,b".to_vec(), "text/csv".into())),
                }),
            "{requests:?}"
        );
        assert_eq!(fake.requests().len(), 1);
    });
}

#[test]
fn a_posted_form_loads_the_page_that_answers_it() {
    on_page(|| {
        let fake = Fake::new(|request| {
            let body = String::from_utf8(request.body.clone().unwrap()).unwrap();
            Answer::ok(&format!(
                "<!doctype html><script>window.out = ['{} {body} ' + document.referrer]</script>",
                request.method
            ))
            .header("content-type", "text/html")
        });
        let mut page = page_on(&fake);
        page.document.navigate_initial_as(
            &mut page.runtime,
            "http://page.test/send",
            Navigation {
                source: verve::browser_net::RequestSource {
                    origin: Some("http://page.test".into()),
                    user_activated: true,
                    referrer: Some(verve::browser_net::PageReferrer {
                        url: "http://page.test/form".into(),
                        policy: String::new(),
                    }),
                },
                body: Some(FormBody {
                    content_type: "text/plain".into(),
                    bytes: b"a=b".to_vec(),
                }),
                headers: vec![("X-Mark".into(), "own".into())],
            },
            |_| {},
        );
        page.eval("window.out ??= []");
        assert_eq!(
            outcome(&mut page, 1),
            ["POST a=b http://page.test/form"],
            "{}",
            page.console()
        );
        assert_eq!(header(&fake.requests()[0], "x-mark"), Some("own"));
    });
}
