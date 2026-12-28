//! 用可控的传输层延迟 CSS 响应，区分在途合并和缓存命中。

use std::sync::{Arc, Mutex};

use crate::common::{Page, on_page};
use verve::transport::{Transport, TransportReply, TransportRequest};
use verve_dom::Options;

#[derive(Default)]
struct Pending(Mutex<Vec<(TransportRequest, TransportReply)>>);

impl Transport for Pending {
    fn start(&self, request: TransportRequest, reply: TransportReply) {
        self.0.lock().expect("pending").push((request, reply));
    }
    fn pull(&self, _: u64) {}
    fn cancel(&self, _: u64) {}
}

impl Pending {
    fn take(&self) -> Vec<(TransportRequest, TransportReply)> {
        std::mem::take(&mut *self.0.lock().expect("pending"))
    }
}

fn load(html: &str) -> (Page, Arc<Pending>) {
    let mut page = Page::new(Options::default());
    let pending = Arc::new(Pending::default());
    page.runtime.set_permissions(verve::Permissions::all());
    page.runtime.set_transport(Some(pending.clone()));
    page.document
        .load_html(&mut page.runtime, "https://site.test/", html);
    pump(&mut page);
    (page, pending)
}

fn pump(page: &mut Page) {
    for _ in 0..24 {
        page.runtime.run_network_until(None);
        page.runtime.run_microtasks();
        page.document.pump_loads(&mut page.runtime);
    }
}

fn answer(reply: TransportReply) {
    reply.head(
        200,
        "OK".into(),
        vec![
            ("Content-Type".into(), "text/css".into()),
            (
                "Access-Control-Allow-Origin".into(),
                "https://site.test".into(),
            ),
            ("Access-Control-Allow-Credentials".into(), "true".into()),
        ],
    );
    reply.chunk(b"body { color: green }".to_vec());
    reply.end();
}

#[test]
fn each_parser_link_gets_its_own_sheet_and_event_on_one_request() {
    on_page(|| {
        let (mut page, pending) = load(
            r#"<!doctype html>
            <script>window.events = []; window.onload = () => events.push("window")</script>
            <link id=a rel=stylesheet href="https://cdn.test/a.css" crossorigin onload="events.push('a')">
            <link id=b rel=stylesheet href="https://cdn.test/a.css" crossorigin=anonymous onload="events.push('b')">
            <body><link id=c rel=stylesheet href="https://cdn.test/a.css" crossorigin onload="events.push('c')">"#,
        );
        assert!(page.document.has_blocking_sheets());
        let mut requests = pending.take();
        assert_eq!(requests.len(), 1);
        let (request, reply) = requests.pop().expect("one stylesheet");
        assert!(!request.credentials);
        answer(reply);
        pump(&mut page);
        assert!(!page.document.has_blocking_sheets());
        assert!(!page.document.is_loading());
        assert_eq!(page.eval("events.join(',')"), "a,b,c,window");
        assert_eq!(page.eval("document.styleSheets.length"), "3");
        assert_eq!(
            page.eval("document.querySelector('#a').sheet !== document.querySelector('#b').sheet"),
            "true"
        );
        assert_eq!(
            page.eval("performance.getEntriesByType('resource').length"),
            "1"
        );
    });
}

#[test]
fn failure_releases_each_waiter_and_allows_retry() {
    on_page(|| {
        let (mut page, pending) = load(
            r#"<!doctype html>
            <script>window.errors = 0</script>
            <link rel=stylesheet href=/a.css onerror="errors++">
            <link rel=stylesheet href=/a.css onerror="errors++">
            <script>window.ran = true</script>"#,
        );
        let mut requests = pending.take();
        assert_eq!(requests.len(), 1);
        requests
            .pop()
            .expect("request")
            .1
            .fail("ECONNRESET", "reset".into());
        pump(&mut page);
        assert_eq!(
            page.eval("[errors,window.ran,document.readyState].join()"),
            "2,true,complete"
        );
        page.eval("const retry = document.createElement('link'); retry.rel='stylesheet'; retry.href='/a.css'; document.head.appendChild(retry)");
        pump(&mut page);
        let mut requests = pending.take();
        assert_eq!(requests.len(), 1);
        answer(requests.pop().expect("retry").1);
        pump(&mut page);
        assert_eq!(page.eval("!!retry.sheet"), "true");
    });
}

#[test]
fn modes_preload_and_late_dynamic_links_remain_separate() {
    on_page(|| {
        let (mut page, pending) = load(
            r#"<!doctype html>
            <link rel=preload as=style href=https://cdn.test/a.css>
            <link rel=stylesheet href=https://cdn.test/a.css>
            <link rel=stylesheet href=https://cdn.test/a.css crossorigin>
            <link rel=stylesheet href=https://cdn.test/a.css crossorigin=use-credentials>
            <link rel=stylesheet href=https://cdn.test/a.css?different>"#,
        );
        page.eval("const late = document.createElement('link'); late.rel='stylesheet'; late.href='https://cdn.test/a.css'; document.head.appendChild(late)");
        pump(&mut page);
        let requests = pending.take();
        assert_eq!(requests.len(), 6);
        for (_, reply) in requests {
            answer(reply);
        }
        pump(&mut page);
        assert!(!page.document.is_loading());
        assert_eq!(page.eval("!!late.sheet"), "true");
    });
}

#[test]
fn style_preload_promotion_rechecks_credentials_and_ignores_stale_replies() {
    on_page(|| {
        for (initial, promoted, completed) in [
            ("anonymous", "use-credentials", false),
            ("use-credentials", "anonymous", true),
        ] {
            let (mut page, pending) = load(&format!(
                r#"<!doctype html>
                <script>window.events = []</script>
                <link id=p rel=preload as=style crossorigin="{initial}" href=https://cdn.test/a.css
                    onload="events.push(this.rel)" onerror="events.push('error')">"#
            ));
            let mut requests = pending.take();
            assert_eq!(requests.len(), 1);
            let (request, reply) = requests.pop().expect("preload");
            assert_eq!(request.credentials, initial == "use-credentials");
            assert!(!page.document.has_blocking_sheets());
            let mut old = Some(reply);
            if completed {
                answer(old.take().expect("initial preload"));
                pump(&mut page);
            }
            page.eval(&format!(
                "const link = document.querySelector('#p'); link.setAttribute('crossorigin', '{promoted}')"
            ));
            pump(&mut page);
            assert!(pending.take().is_empty());
            page.eval("link.rel = 'stylesheet'");
            pump(&mut page);
            let mut requests = pending.take();
            assert_eq!(requests.len(), 1);
            let (request, reply) = requests.pop().expect("promoted stylesheet");
            assert_eq!(request.credentials, promoted == "use-credentials");
            if let Some(old) = old {
                old.fail("ECONNRESET", "obsolete preload".into());
                pump(&mut page);
            }
            assert!(page.document.has_blocking_sheets());
            assert_eq!(
                page.eval("events.join()"),
                if completed { "preload" } else { "" }
            );
            assert_eq!(page.eval("document.styleSheets.length"), "0");
            answer(reply);
            pump(&mut page);
            assert!(!page.document.has_blocking_sheets());
            assert!(pending.take().is_empty());
            assert_eq!(page.eval("document.styleSheets.length"), "1");
            assert_eq!(
                page.eval("events.join()"),
                if completed {
                    "preload,stylesheet"
                } else {
                    "stylesheet"
                }
            );
        }
    });
}

#[test]
fn reattached_style_preload_rechecks_credentials_before_reusing_a_pending_request() {
    on_page(|| {
        let (mut page, pending) = load(
            r#"<!doctype html>
            <script>window.events = []</script>
            <link id=p rel=preload as=style crossorigin=anonymous href=https://cdn.test/a.css
                onload="events.push(this.rel)" onerror="events.push('error')">"#,
        );
        let mut requests = pending.take();
        assert_eq!(requests.len(), 1);
        let (request, old) = requests.pop().expect("anonymous preload");
        assert!(!request.credentials);
        page.eval(
            "const link = document.querySelector('#p');
             link.remove();
             link.setAttribute('crossorigin', 'use-credentials');
             link.rel = 'stylesheet';",
        );
        pump(&mut page);
        assert!(pending.take().is_empty());
        page.eval("document.head.appendChild(link)");
        pump(&mut page);
        let mut requests = pending.take();
        assert_eq!(requests.len(), 1);
        let (request, current) = requests.pop().expect("credentialed stylesheet");
        assert!(request.credentials);
        answer(current);
        pump(&mut page);
        assert_eq!(page.eval("events.join()"), "stylesheet");

        old.fail("ECONNRESET", "obsolete preload".into());
        pump(&mut page);
        assert_eq!(page.eval("events.join()"), "stylesheet");
        assert_eq!(page.eval("link.sheet.cssRules.length"), "1");
        assert!(!page.document.has_blocking_sheets());
    });
}

#[test]
fn style_preload_promotion_reuses_equivalent_anonymous_modes() {
    on_page(|| {
        for completed in [false, true] {
            let (mut page, pending) = load(
                r#"<!doctype html>
                <script>window.events = 0</script>
                <link id=p rel=preload as=style crossorigin href=https://cdn.test/a.css
                    onload="events++">"#,
            );
            let mut requests = pending.take();
            assert_eq!(requests.len(), 1);
            let mut reply = Some(requests.pop().expect("preload").1);
            if completed {
                answer(reply.take().expect("initial preload"));
                pump(&mut page);
            }
            page.eval(
                "const link = document.querySelector('#p');
                 link.setAttribute('crossorigin', 'anonymous'); link.rel = 'stylesheet'",
            );
            if let Some(reply) = reply {
                answer(reply);
            }
            pump(&mut page);
            assert!(pending.take().is_empty());
            assert!(!page.document.has_blocking_sheets());
            assert_eq!(
                page.eval("[events,document.styleSheets.length].join()"),
                "1,1"
            );
        }
    });
}

#[test]
fn removing_one_node_does_not_cancel_its_sibling() {
    on_page(|| {
        let (mut page, pending) = load(
            r#"<!doctype html>
            <script>window.events = []</script>
            <link id=a rel=stylesheet href=/a.css onload="events.push('removed')">
            <link rel=stylesheet href=/a.css onload="events.push('kept')">"#,
        );
        page.eval("document.querySelector('#a').remove()");
        let mut requests = pending.take();
        assert_eq!(requests.len(), 1);
        answer(requests.pop().expect("one request").1);
        pump(&mut page);
        assert_eq!(page.eval("events.join()"), "kept");
        assert!(!page.document.has_blocking_sheets());
        assert!(!page.document.is_loading());
    });
}

#[test]
fn speculative_and_parser_requests_agree_on_anonymous_cors() {
    on_page(|| {
        let (mut page, pending) = load(
            r#"<!doctype html>
            <script src=/delay.js></script>
            <link rel=stylesheet crossorigin href=https://cdn.test/a.css>
            <link rel=stylesheet crossorigin=anonymous href=https://cdn.test/a.css>"#,
        );
        let requests = pending.take();
        assert_eq!(requests.len(), 2);
        let mut sheet = None;
        for (request, reply) in requests {
            if request.url.path() == "/delay.js" {
                reply.head(
                    200,
                    "OK".into(),
                    vec![("Content-Type".into(), "text/javascript".into())],
                );
                reply.end();
            } else {
                assert!(!request.credentials);
                sheet = Some(reply);
            }
        }
        pump(&mut page);
        assert!(page.document.has_blocking_sheets());
        assert!(pending.take().is_empty());
        answer(sheet.expect("preloaded sheet"));
        pump(&mut page);
        assert!(!page.document.is_loading());
        assert_eq!(page.eval("document.styleSheets.length"), "2");
    });
}

#[test]
fn late_response_does_not_replace_changed_href() {
    on_page(|| {
        let (mut page, pending) = load(
            r#"<!doctype html>
            <script>window.events = []</script>
            <link id=a rel=stylesheet href=/old.css onload="events.push('changed')">
            <link rel=stylesheet href=/old.css onload="events.push('kept')">"#,
        );
        let mut requests = pending.take();
        assert_eq!(requests.len(), 1);
        page.eval("document.querySelector('#a').href = '/new.css'");
        pump(&mut page);
        let mut fresh = pending.take();
        assert_eq!(fresh.len(), 1);
        answer(fresh.pop().expect("fresh request").1);
        pump(&mut page);
        assert!(page.document.has_blocking_sheets());
        answer(requests.pop().expect("old request").1);
        pump(&mut page);
        assert_eq!(page.eval("events.join()"), "changed,kept");
        assert!(!page.document.is_loading());
    });
}
