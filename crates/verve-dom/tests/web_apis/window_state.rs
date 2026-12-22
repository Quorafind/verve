//! What the window tells the document (visibility, focus, where lines were painted) and what
//! the document asks of it (`scrollIntoView`).

use crate::common::{Page, on_page};
use verve_dom::{Align, Options, Rect, Request, ScrollRequest};

#[test]
fn visibility_and_window_focus_are_told_and_heard() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"window.heard = [];
               document.addEventListener('visibilitychange', () => heard.push(document.visibilityState));
               window.addEventListener('blur', () => heard.push('blur:' + document.hasFocus()));
               window.addEventListener('focus', () => heard.push('focus:' + document.hasFocus()));"#,
        );
        page.document.set_visibility(&mut page.runtime, true);
        page.document.set_visibility(&mut page.runtime, true);
        page.document.set_window_focus(&mut page.runtime, false);
        page.document.set_window_focus(&mut page.runtime, true);
        page.document.set_visibility(&mut page.runtime, false);
        assert_eq!(
            page.eval("heard.join(' ') + ' ' + document.hidden"),
            "hidden blur:false focus:true visible false"
        );
    });
}

#[test]
fn scroll_into_view_says_where_to_line_the_box_up() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        page.eval("el.scrollIntoView(); el.scrollIntoView(false); el.scrollIntoViewIfNeeded()");
        page.eval("el.scrollIntoView({ block: 'center', inline: 'end', behavior: 'smooth' })");
        let revealed: Vec<_> = page
            .document
            .take_requests()
            .into_iter()
            .filter_map(|request| match request {
                Request::Scroll(ScrollRequest::Reveal {
                    block,
                    inline,
                    smooth,
                    ..
                }) => Some((block, inline, smooth)),
                _ => None,
            })
            .collect();
        assert_eq!(
            revealed,
            [
                (Align::Start, Align::Nearest, false),
                (Align::End, Align::Nearest, false),
                (Align::Center, Align::Nearest, false),
                (Align::Center, Align::End, true),
            ]
        );
    });
}

#[test]
fn an_inline_box_has_a_rectangle_per_line() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.span = document.body.appendChild(document.createElement('span'))");
        let span = page.find("span");
        let line = |y| Rect::new(0., y, 50., 10.);
        page.document
            .set_layout(&mut page.runtime, [(span, Rect::new(0., 0., 50., 30.))]);
        assert_eq!(page.eval("span.getClientRects().length"), "1");
        page.document
            .set_fragments([(span, vec![line(0.), line(10.), line(20.)])]);
        assert_eq!(
            page.eval("[...span.getClientRects()].map(r => r.top).join()"),
            "0,10,20"
        );
    });
}

#[test]
fn a_page_keeps_its_window_in_each_way_beforeunload_allows() {
    // Each script, and whether the page lets the window close after it.
    let cases = [
        ("", true),
        ("addEventListener('beforeunload', () => {})", true),
        (
            "addEventListener('beforeunload', (e) => e.preventDefault())",
            false,
        ),
        (
            "addEventListener('beforeunload', (e) => { e.returnValue = false; })",
            false,
        ),
        (
            "addEventListener('beforeunload', (e) => { e.returnValue = 'stay'; })",
            false,
        ),
        (
            "addEventListener('beforeunload', (e) => { e.returnValue = ''; })",
            true,
        ),
        ("onbeforeunload = () => 'stay'", false),
        ("onbeforeunload = () => false", false),
        // Any answer but `null` and `undefined` sets the canceled flag, the empty string too.
        ("onbeforeunload = () => ''", false),
        ("onbeforeunload = () => undefined", true),
        ("onbeforeunload = () => null", true),
    ];
    for (script, proceeds) in cases {
        on_page(move || {
            let mut page = Page::new(Options::default());
            page.eval(script);
            let proceed = page.document.before_unload(&mut page.runtime);
            assert_eq!(proceed, proceeds, "{script}");
        });
    }
}

#[test]
fn the_return_value_of_a_beforeunload_event_is_text() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"window.seen = [];
               addEventListener('beforeunload', (e) => {
                 seen.push(JSON.stringify(e.returnValue));
                 e.returnValue = false;
                 seen.push(JSON.stringify(e.returnValue));
               });"#,
        );
        page.document.before_unload(&mut page.runtime);
        assert_eq!(page.eval("seen.join(' ')"), r#""" "false""#);
    });
}

#[test]
fn fullscreen_updates_top_layer_pseudo_class_and_events() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            const style = document.createElement('style');
            style.textContent = `
              #box { width: 200px; height: 100px; position: relative; }
              #box:fullscreen .label { color: rgb(255, 0, 0); }
              #box:-webkit-full-screen { border-top-width: 3px; }
            `;
            document.head.appendChild(style);
            const box = document.createElement('div');
            box.id = 'box';
            const label = document.createElement('span');
            label.className = 'label';
            box.appendChild(label);
            document.body.appendChild(box);
            window.events = [];
            document.addEventListener('fullscreenchange', () => {
              events.push('std:' + (document.fullscreenElement === box));
            });
            document.addEventListener('webkitfullscreenchange', () => {
              events.push('wk:' + (document.webkitFullscreenElement === box));
            });
            "#,
        );
        let box_id = page.find("#box");
        let label_id = page.find(".label");

        assert!(!page.document.is_fullscreen());
        assert_eq!(page.eval("document.fullscreenEnabled"), "true");
        assert_eq!(page.eval("document.webkitFullscreenEnabled"), "true");

        // 1. Standard requestFullscreen() -> Top Layer + :fullscreen UA/author rules + event.
        page.eval("document.getElementById('box').requestFullscreen()");
        assert!(page.document.is_fullscreen());
        let snap = page.document.snapshot();
        assert!(snap.dom.is_fullscreen(box_id));
        assert!(snap.dom.is_in_top_layer(box_id));
        assert_eq!(snap.styles.get(box_id, "position"), Some("fixed"));
        assert_eq!(snap.styles.get(box_id, "width"), Some("100%"));
        assert_eq!(snap.styles.get(box_id, "border-top-width"), Some("3px"));
        assert_eq!(snap.styles.get(label_id, "color"), Some("rgb(255, 0, 0)"));
        assert_eq!(page.eval("document.querySelector(':fullscreen').id"), "box");
        assert_eq!(page.eval("document.webkitIsFullScreen"), "true");

        // 2. document.exitFullscreen() clears Top Layer, :fullscreen, and fires event.
        page.eval("document.exitFullscreen()");
        assert!(!page.document.is_fullscreen());
        let snap = page.document.snapshot();
        assert!(!snap.dom.is_fullscreen(box_id));
        assert!(!snap.dom.is_in_top_layer(box_id));
        assert_eq!(snap.styles.get(box_id, "position"), Some("relative"));

        // 3. WebKit prefixed API + host exit_fullscreen() (e.g. pressing Escape).
        page.eval("document.getElementById('box').webkitRequestFullscreen()");
        assert!(page.document.is_fullscreen());
        assert_eq!(
            page.eval("document.webkitCurrentFullScreenElement.id"),
            "box"
        );
        assert!(page.document.exit_fullscreen(&mut page.runtime));
        assert!(!page.document.is_fullscreen());
        assert_eq!(
            page.eval("events.join(' ')"),
            "std:true std:false wk:true wk:false"
        );
    });
}

#[test]
fn request_idle_callback_defers_until_load_and_respects_cancel_and_timeout() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use verve_dom::{LoadRequest, LoadResult, Loader};

    type PendingLoad = (url::Url, Box<dyn FnOnce(LoadResult)>);

    #[derive(Clone, Default)]
    struct HoldLoader(Rc<RefCell<Vec<PendingLoad>>>);

    impl Loader for HoldLoader {
        fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
            self.0.borrow_mut().push((request.url, done));
        }
        fn handles(&self, scheme: &str) -> bool {
            scheme == "app"
        }
    }

    on_page(|| {
        let hold = HoldLoader::default();
        let mut page = Page::new(Options {
            loader: Some(Box::new(hold.clone())),
            ..Options::default()
        });
        let html = r#"
            <script>
              window.__log = [];
              requestIdleCallback((d) => __log.push('deferred:' + d.didTimeout));
              const dropped = requestIdleCallback(() => __log.push('canceled'));
              cancelIdleCallback(dropped);
              requestIdleCallback((d) => __log.push('timed:' + d.didTimeout), { timeout: 10 });
              document.addEventListener('DOMContentLoaded', () => __log.push('dcl'));
              window.addEventListener('load', () => __log.push('load'));
            </script>
            <script src="app://page/hold.js"></script>
        "#;
        page.document
            .load_html(&mut page.runtime, "app://page/index.html", html);
        // Document is blocked on `hold.js`: advancing 50ms fires the explicit timeout(10ms),
        // while the normal idle callback stays deferred and the canceled one never runs.
        page.settle_for(50.);
        assert_eq!(page.eval("__log.join(',')"), "timed:true");

        // Release `hold.js` and finish loading.
        for (url, done) in hold.0.borrow_mut().drain(..) {
            done(LoadResult {
                status: 200,
                url,
                mime: Some("text/javascript".into()),
                headers: Vec::new(),
                body: Ok(b"__log.push('hold');".to_vec()),
            });
        }
        while page.document.pump_loads(&mut page.runtime) {}
        page.settle();
        assert_eq!(
            page.eval("__log.join(',')"),
            "timed:true,hold,dcl,load,deferred:false"
        );

        // Once Complete, new idle callbacks run immediately on a 1ms timer.
        page.eval("requestIdleCallback((d) => __log.push('post:' + d.didTimeout));");
        page.settle_for(5.);
        assert_eq!(
            page.eval("__log.join(',')"),
            "timed:true,hold,dcl,load,deferred:false,post:false"
        );
    });
}
