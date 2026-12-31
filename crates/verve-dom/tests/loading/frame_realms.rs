//! A realm per frame: a frame's window is a global object of its own, with its own built-ins and
//! classes, its own `document`, `location`, `parent`, `top` and `frameElement`; the scripts and
//! handlers of its document run there, its events end there, and its timers go with it.

use crate::common::{Page, on_page};
use verve_dom::Options;

/// Evaluates each of `steps` on a loaded page at `http://page/`, the timers due within a second
/// run after each, and answers what each evaluated to.
fn steps(steps: &[&str]) -> Vec<String> {
    let steps: Vec<String> = steps.iter().map(|s| (*s).to_owned()).collect();
    on_page(move || {
        let mut page = Page::new(Options::default());
        page.document
            .load_html(&mut page.runtime, "http://page/", "<body></body>");
        page.settle();
        steps
            .iter()
            .map(|step| {
                let answer = page.eval(step);
                page.settle();
                answer
            })
            .collect()
    })
}

/// Appends a frame named `name` to the window's body, as `f`.
const FRAME: &str = "var f = document.createElement('iframe'); f.name = 'kid'; \
                     document.body.appendChild(f); ";

#[test]
fn a_frames_window_is_a_realm_of_its_own() {
    let probe = format!(
        "{FRAME} const w = f.contentWindow, d = f.contentDocument; \
         [w !== window, w.Array !== Array, w.document === d, d.defaultView === w, \
          f.contentWindow === w, d.body instanceof w.HTMLBodyElement, \
          d.body instanceof HTMLBodyElement, document.body instanceof HTMLBodyElement, \
          w.parent === window, w.top === window, w.frameElement === f, w.name, \
          window.length, w.length, typeof w.process, typeof w.Buffer, w.self === w].join()"
    );
    assert_eq!(
        steps(&[&probe])[0],
        "true,true,true,true,true,true,false,true,true,true,true,kid,1,0,undefined,undefined,true"
    );
}

#[test]
fn a_script_put_in_a_frames_document_runs_in_the_frame() {
    let probe = format!(
        "{FRAME} const d = f.contentDocument; const s = d.createElement('script'); \
         s.textContent = 'var here = document.URL; var up = parent === top && parent !== window;'; \
         d.body.appendChild(s); \
         [f.contentWindow.here, typeof window.here, f.contentWindow.up].join()"
    );
    assert_eq!(steps(&[&probe])[0], "about:blank,undefined,true");
}

#[test]
fn a_frames_handlers_and_events_are_its_own() {
    let probe = format!(
        "{FRAME} const d = f.contentDocument; \
         d.body.innerHTML = '<button id=b onclick=\"window.hit = this.ownerDocument === document\">x</button>'; \
         const seen = []; \
         f.contentWindow.addEventListener('click', () => seen.push('frame')); \
         window.addEventListener('click', () => seen.push('window')); \
         d.getElementById('b').click(); \
         [f.contentWindow.hit, typeof window.hit, seen.join(' ')].join()"
    );
    assert_eq!(steps(&[&probe])[0], "true,undefined,frame");
}

#[test]
fn a_removed_frames_timers_stop_and_the_others_go_on() {
    let answers = steps(&[
        &format!(
            "{FRAME} var g = document.createElement('iframe'); document.body.appendChild(g); \
             f.contentWindow.setTimeout(() => {{ window.gone = 1; }}, 10); \
             g.contentWindow.setTimeout(() => {{ window.kept = 1; }}, 10); \
             f.remove(); String(f.contentWindow)"
        ),
        "[typeof gone, typeof kept, window.length].join()",
    ]);
    assert_eq!(answers, ["null", "undefined,number,1"]);
}

#[test]
fn a_window_names_its_frames_and_the_elements_of_its_own_document() {
    let probe = format!(
        "{FRAME} const w = f.contentWindow; w.document.body.innerHTML = '<p id=inner>x</p>';          document.body.insertAdjacentHTML('beforeend', '<p id=outer>y</p>');          [window[0] === w, frames[0] === w, window.kid === w, 0 in window, 1 in window,           w.inner === w.document.getElementById('inner'), typeof w.outer, typeof window.inner,           typeof window.outer].join()"
    );
    assert_eq!(
        steps(&[&probe])[0],
        "true,true,true,true,false,true,undefined,undefined,object"
    );
}

#[test]
fn a_node_out_of_any_tree_keeps_the_document_that_made_it_or_held_it() {
    let probe = format!(
        "{FRAME} const w = f.contentWindow, d = f.contentDocument;          d.body.innerHTML = '<div id=r><p></p></div>';          const det = d.getElementById('r').cloneNode(true); const frag = d.createDocumentFragment();          const p = d.querySelector('p'); p.remove();          const made = [det, frag, p, d.createTextNode('t'), d.createComment('c'), new w.Text('t'),                        d.importNode(document.body, false)];          const before = made.every(n => n.ownerDocument === d);          const lists = [det.querySelectorAll('p') instanceof w.NodeList,                         frag.querySelectorAll('p') instanceof w.NodeList];          document.adoptNode(det);          [before, ...lists, det.ownerDocument === document,           new Text('t').ownerDocument === document].join()"
    );
    assert_eq!(steps(&[&probe])[0], "true,true,true,true,true");
}

#[test]
fn a_sandboxed_frame_runs_no_script_and_without_allow_same_origin_is_out_of_reach() {
    let probe = "const f = document.createElement('iframe');          f.setAttribute('sandbox', 'allow-same-origin'); document.body.appendChild(f);          const d = f.contentDocument;          d.body.innerHTML = '<b id=b onclick=\"top.ran = 1\">x</b>';          const s = d.createElement('script'); s.textContent = 'top.ran = 2'; d.body.appendChild(s);          d.getElementById('b').click();          const g = document.createElement('iframe'); g.setAttribute('sandbox', 'allow-scripts');          document.body.appendChild(g);          [typeof ran, d.getElementById('b').onclick, g.contentDocument, g.contentWindow !== null].join()";
    assert_eq!(steps(&[probe])[0], "undefined,,,true");
}

#[test]
fn a_message_says_who_posted_it_and_is_heard_in_the_window_posted_to() {
    let answers = steps(&[
        &format!(
            "{FRAME} var w = f.contentWindow; var got = []; \
             addEventListener('message', e => got.push(['top', e.data.n, e.origin, \
                 e.source === w, e.ports.length].join(':'))); \
             w.eval(\"addEventListener('message', e => {{ top.got.push(['frame', e.data.n, e.origin, \
                 e.source === parent, e.data instanceof Object].join(':')); \
                 parent.postMessage({{n: 2}}, '*'); }})\"); \
             w.postMessage({{n: 1}}, '/'); [w.origin, origin].join()"
        ),
        "got.join(' ')",
    ]);
    assert_eq!(
        answers,
        [
            "http://page,http://page",
            "frame:1:http://page:true:true top:2:http://page:true:0"
        ]
    );
}

#[test]
fn a_message_for_another_origin_is_dropped_and_a_bad_target_origin_throws() {
    let answers = steps(&[
        "var r = []; try { postMessage(1, 'nope') } catch (e) { r.push(e.name) } \
         addEventListener('message', e => r.push(e.data + ':' + e.ports.length)); \
         const ch = new MessageChannel(); \
         postMessage('a', 'http://other'); postMessage('b', {targetOrigin: 'http://page/x'}); \
         postMessage('c'); postMessage('d', '*', [ch.port1]); r.join()",
        "r.join()",
    ]);
    assert_eq!(answers, ["SyntaxError", "SyntaxError,b:0,c:0,d:1"]);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "Input coordinates and related targets depend on the same iframe event sequence"
)]
fn iframe_input_uses_frame_realm_local_coordinates_and_sanitizes_related_target() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.document.load_html(
            &mut page.runtime,
            "https://page.example/",
            r#"<body><div id="outer">out</div><iframe id="f" name="kid"></iframe></body>"#,
        );
        page.settle();
        page.eval(
            r#"
            const f = document.getElementById('f');
            const w = f.contentWindow, d = f.contentDocument;
            d.body.innerHTML = '<button id="btn">Go</button><input id="inp">';
            w.events = [];
            d.getElementById('btn').addEventListener('mouseover', (e) => {
                w.events.push([
                    'over',
                    e instanceof w.MouseEvent,
                    e.view === w,
                    e.clientX,
                    e.clientY,
                    e.relatedTarget === null,
                ].join(':'));
            });
            d.getElementById('btn').addEventListener('click', (e) => {
                w.events.push([
                    'click',
                    e instanceof w.MouseEvent,
                    e.view === w,
                    e.clientX,
                    e.clientY,
                ].join(':'));
            });
            "#,
        );
        let (html, body, outer, iframe, frame_html, frame_body, btn, inp) = {
            let dom = page.document.dom();
            let outer = dom.query(dom.document, "#outer").expect("outer");
            let iframe = dom.query(dom.document, "#f").expect("iframe");
            let fdoc = dom.iframe_document(iframe).expect("frame doc");
            let fhtml = dom.children(fdoc)[0];
            let fbody = dom.query(fdoc, "body").expect("frame body");
            let btn = dom.query(fdoc, "#btn").expect("btn");
            let inp = dom.query(fdoc, "#inp").expect("inp");
            (dom.html, dom.body, outer, iframe, fhtml, fbody, btn, inp)
        };
        let r = verve_dom::Rect::new;
        page.document.set_layout(
            &mut page.runtime,
            [
                (html, r(0., 0., 800., 600.)),
                (body, r(0., 0., 800., 600.)),
                (outer, r(10., 10., 60., 30.)),
                (iframe, r(100., 50., 320., 180.)),
                (frame_html, r(100., 50., 320., 180.)),
                (frame_body, r(100., 50., 320., 180.)),
                (btn, r(120., 75., 80., 30.)),
                (inp, r(120., 120., 100., 24.)),
            ],
        );

        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const f = document.getElementById('f');
                    const w = f.contentWindow, d = f.contentDocument;
                    const rect = d.getElementById('btn').getBoundingClientRect();
                    return [
                        w.innerWidth,
                        w.innerHeight,
                        rect.left,
                        rect.top,
                        rect.width,
                        rect.height,
                        document.elementFromPoint(140, 85)?.id,
                        d.elementFromPoint(40, 35)?.id,
                    ].join('|');
                })()
                "#
            ),
            "320|180|20|25|80|30|f|btn"
        );

        // Move from parent #outer into framed #btn and click it.
        let p_outer = verve_dom::Pointer {
            x: 20.,
            y: 20.,
            ..Default::default()
        };
        let p_btn = verve_dom::Pointer {
            x: 140.,
            y: 85.,
            ..Default::default()
        };
        page.document.pointer_move(&mut page.runtime, &p_outer);
        page.document.pointer_move(&mut page.runtime, &p_btn);
        page.document.pointer_down(&mut page.runtime, &p_btn);
        page.document.pointer_up(&mut page.runtime, &p_btn);

        assert_eq!(
            page.eval("document.getElementById('f').contentWindow.events.join(' | ')"),
            "over:true:true:40:35:true | click:true:true:40:35"
        );

        // Clicking framed input focuses it inside the frame while parent sees activeElement === iframe.
        let p_inp = verve_dom::Pointer {
            x: 140.,
            y: 130.,
            ..Default::default()
        };
        page.document.pointer_down(&mut page.runtime, &p_inp);
        page.document.pointer_up(&mut page.runtime, &p_inp);
        assert_eq!(
            page.eval(
                r#"
                (() => {
                    const f = document.getElementById('f');
                    return [
                        document.activeElement === f,
                        f.contentDocument.activeElement?.id,
                    ].join('|');
                })()
                "#
            ),
            "true|inp"
        );
    });
}

#[test]
fn cross_origin_iframe_secure_context_and_worker_use_frame_origin() {
    use verve_dom::{LoadRequest, LoadResult, Loader};

    struct CrossOriginLoader;
    impl Loader for CrossOriginLoader {
        fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
            let url = request.url.clone();
            let (mime, body) = match (url.host_str(), url.path()) {
                (Some("top.example"), "/index.html") => (
                    "text/html",
                    r#"<!doctype html><iframe src="https://child.example/frame.html"></iframe>"#,
                ),
                (Some("child.example"), "/frame.html") => (
                    "text/html",
                    r#"<!doctype html><script>
                        const w = new Worker('/w.js');
                        w.onmessage = (e) => {
                            parent.postMessage({
                                secure: self.isSecureContext,
                                worker: e.data,
                            }, '*');
                        };
                    </script>"#,
                ),
                (Some("child.example"), "/w.js") => (
                    "text/javascript",
                    "postMessage([self.origin, self.isSecureContext, typeof navigator.userAgentData].join(':'));",
                ),
                _ => ("text/plain", "missing"),
            };
            done(LoadResult {
                status: if body == "missing" { 404 } else { 200 },
                url,
                mime: Some(mime.to_owned()),
                headers: Vec::new(),
                body: Ok(body.as_bytes().to_vec()),
            });
        }
        fn handles(&self, scheme: &str) -> bool {
            matches!(scheme, "http" | "https")
        }
    }

    for (top_url, expected_secure, expected_data) in [
        ("https://top.example/index.html", "true", "object"),
        ("http://top.example/index.html", "false", "undefined"),
    ] {
        on_page(move || {
            let mut page = Page::new(Options {
                loader: Some(Box::new(CrossOriginLoader)),
                ..Options::default()
            });
            page.document.navigate_initial(&mut page.runtime, top_url);
            page.eval("window.got = ''; addEventListener('message', e => { window.got = e.data.secure + '|' + e.data.worker + '|' + e.origin; });");
            for _ in 0..80 {
                page.document.pump_loads(&mut page.runtime);
                page.runtime.run_workers();
                page.runtime.run_microtasks();
                page.settle();
                if page.eval("window.got.length > 0") == "true" {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert_eq!(
                page.eval("window.got"),
                format!(
                    "{expected_secure}|https://child.example:{expected_secure}:{expected_data}|https://child.example"
                ),
                "top_url={top_url}"
            );
        });
    }
}
