//! Frames that name a place: the loader brings the document, which is read in its own encoding,
//! keeps its own address and origin, and holds back the window's `load`; a parser of its own reads
//! it, and its scripts run in order in the frame's realm, not the window's.

#![allow(
    clippy::unwrap_used,
    reason = "the helpers outside a `#[test]` build fixtures; a failure there is the test failing"
)]

mod common;

use std::collections::HashMap;

use common::{Page, on_page};
use verve_dom::{LoadRequest, LoadResult, Loader, Options};

/// Answers `http://<any host>/<path>` with bytes and a `Content-Type`, and 404 for the rest; each
/// `h-<name>=<value>` of the query is a header of the answer.
struct Served(HashMap<String, (Vec<u8>, &'static str)>);

impl Loader for Served {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        let name = request.url.path().trim_start_matches('/');
        let (status, body, mime) = match self.0.get(name) {
            Some((body, mime)) => (200, body.clone(), *mime),
            None => (404, b"<p id=p>gone</p>".to_vec(), "text/html"),
        };
        let headers = request
            .url
            .query_pairs()
            .filter_map(|(name, value)| {
                let name = name.strip_prefix("h-")?.to_owned();
                Some((name, value.into_owned()))
            })
            .collect();
        done(LoadResult {
            status,
            url: request.url,
            mime: Some(mime.to_owned()),
            headers,
            body: Ok(body),
        });
    }

    fn handles(&self, scheme: &str) -> bool {
        scheme == "http"
    }
}

/// Loads `http://page/a.html` with `page` as its markup, the rest of `served` answering what it
/// asks for; then evaluates each of `steps`, letting what it asked for come in (and the timers due
/// within a second run) after it, and answers what each evaluated to.
fn session(page: &str, served: &[(&str, &[u8], &'static str)], steps: &[&str]) -> Vec<String> {
    let steps: Vec<String> = steps.iter().map(|s| (*s).to_owned()).collect();
    let served = serve(page, served);
    on_page(move || {
        let mut page = open(served, |_| ());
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

/// What `served` answers, with `page` at `a.html`.
fn serve(
    page: &str,
    served: &[(&str, &[u8], &'static str)],
) -> HashMap<String, (Vec<u8>, &'static str)> {
    let mut served: HashMap<String, (Vec<u8>, &'static str)> = served
        .iter()
        .map(|(name, body, mime)| ((*name).to_owned(), (body.to_vec(), *mime)))
        .collect();
    served.insert("a.html".to_owned(), (page.as_bytes().to_vec(), "text/html"));
    served
}

/// The page at `http://page/a.html`, loaded, with the options `embedder` sets.
fn open(served: HashMap<String, (Vec<u8>, &'static str)>, embedder: fn(&mut Options)) -> Page {
    let mut options = Options {
        loader: Some(Box::new(Served(served))),
        ..Options::default()
    };
    embedder(&mut options);
    let mut page = Page::new(options);
    page.document
        .navigate_initial(&mut page.runtime, "http://page/a.html");
    settle(&mut page);
    page
}

/// Lets what the page asked for come in, and the timers due within a second run.
fn settle(page: &mut Page) {
    for _ in 0..200 {
        let pumped = page.document.pump_loads(&mut page.runtime);
        page.settle();
        if !pumped && !page.document.is_loading() {
            break;
        }
    }
}

/// Loads `page` (its frames answered by `c.html`, with the headers their query names), with the
/// options `embedder` sets; answers what `probe` evaluates to, the text of the document each frame
/// (`#f`, `#g`, ...) shows, and the console.
fn framing(page: &str, embedder: fn(&mut Options), probe: &str) -> (String, Vec<String>, String) {
    let served = serve(page, &[("c.html", b"<p id=p>c</p>", "text/html")]);
    let probe = probe.to_owned();
    on_page(move || {
        let mut page = open(served, embedder);
        let answer = page.eval(&probe);
        let texts = {
            let dom = page.document.dom();
            ["#f", "#g", "#h", "#i"]
                .iter()
                .filter_map(|selector| dom.query(dom.document, selector))
                .map(|iframe| {
                    dom.iframe_document(iframe)
                        .map_or_else(String::new, |doc| dom.text_content(doc))
                })
                .collect()
        };
        (answer, texts, page.console())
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
    let probe = "var reach = (step) => { try { return step() } catch (e) { return e.name } }; \
                 [f.contentDocument.characterSet, f.contentDocument.getElementById('p').textContent, \
                 g.contentDocument, reach(() => g.contentWindow.document), \
                 reach(() => g.contentWindow.location.href)].join()";
    // The other origin's frame is shown, but its document is its own.
    assert_eq!(
        loaded(page, &[("c.html", child, "text/html")], probe),
        "EUC-KR,\u{d55c},,SecurityError,SecurityError"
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
fn a_frames_scripts_and_handlers_run_in_the_frame_not_the_window() {
    let page = "<iframe id=f src=c.html></iframe>";
    let child: &[u8] =
        b"<body onload='window.handled = 1'><script>window.ran = 1</script><p id=p>x</p>";
    let probe = "const w = f.contentWindow; \
                 [typeof ran, typeof handled, w.ran, w.handled, \
                  f.contentDocument.getElementById('p').textContent].join()";
    assert_eq!(
        loaded(page, &[("c.html", child, "text/html")], probe),
        "undefined,undefined,1,1,x"
    );
}

#[test]
fn a_frames_parser_runs_its_scripts_in_order_and_waits_for_those_it_fetches() {
    let page = "<iframe id=f src=c.html></iframe>";
    let child: &[u8] = b"<script>var order = ['a:' + document.readyState]; \
        document.addEventListener('DOMContentLoaded', () => order.push('dcl')); \
        addEventListener('load', () => order.push('load:' + document.readyState));</script>\
        <script src=s.js></script>\
        <script>order.push('c:' + fromS + ':' + document.getElementById('late'))</script>\
        <p id=late></p><script defer src=d.js></script>\
        <script>document.write('<i id=w>w</i>'); \
        order.push('w:' + !!document.getElementById('w') + ':' + (document.currentScript !== null))\
        </script>";
    let served: &[(&str, &[u8], &'static str)] = &[
        ("c.html", child, "text/html"),
        (
            "s.js",
            b"var fromS = document.scripts.length; order.push('s');",
            "text/javascript",
        ),
        (
            "d.js",
            b"order.push('defer:' + document.readyState)",
            "text/javascript",
        ),
    ];
    let probe = "[f.contentWindow.order.join(' '), typeof order, document.currentScript].join('|')";
    assert_eq!(
        loaded(page, served, probe),
        "a:loading s c:2:null w:true:true defer:interactive dcl load:complete|undefined|"
    );
}

#[test]
fn a_frame_loads_before_its_iframe_and_the_window_hear_load() {
    let page = "<script>var seen = []; addEventListener('load', () => seen.push('window'));</script>\
                <iframe id=f src=c.html onload=\"seen.push('iframe:' + f.contentDocument.readyState)\"></iframe>";
    let child: &[u8] = b"<script>document.addEventListener('DOMContentLoaded', () => parent.seen.push('dcl')); \
        addEventListener('load', () => parent.seen.push('frame')); \
        parent.seen.push('frame says ' + parent.document.readyState);</script><script src=slow.js></script>";
    let served: &[(&str, &[u8], &'static str)] = &[
        ("c.html", child, "text/html"),
        ("slow.js", b"parent.seen.push('slow')", "text/javascript"),
    ];
    assert_eq!(
        loaded(page, served, "seen.join()"),
        "frame says interactive,slow,dcl,frame,iframe:complete,window"
    );
}

#[test]
fn a_srcdoc_frames_scripts_run_there_after_it_is_put_in() {
    let page = "<body>";
    let probe = "var f = document.createElement('iframe'); \
                 f.srcdoc = '<script>parent.hits = (parent.hits || 0) + 1; var mine = document.URL<' + '/script><p id=p>'; \
                 document.body.appendChild(f); typeof hits";
    let answers = session(
        page,
        &[],
        &[
            probe,
            "[hits, f.contentWindow.mine, f.contentDocument.readyState].join()",
        ],
    );
    assert_eq!(answers, ["undefined", "1,about:srcdoc,complete"]);
}

#[test]
fn a_sandboxed_frames_parser_runs_none_of_its_scripts() {
    let page = "<iframe id=f sandbox=allow-same-origin src=c.html></iframe>";
    let child: &[u8] = b"<script>parent.ran = 1</script><p id=p>x</p>";
    let probe = "[typeof ran, f.contentDocument.getElementById('p').textContent, \
                  f.contentDocument.readyState].join()";
    assert_eq!(
        loaded(page, &[("c.html", child, "text/html")], probe),
        "undefined,x,complete"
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
            "[f.contentDocument.getElementById('p').textContent,               f.contentWindow.location.pathname, f.contentWindow === w, document.URL].join()",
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

#[test]
fn a_frame_of_another_origin_is_reached_by_messages_both_ways() {
    let page = "<script>var got = []; addEventListener('message', e => \
                got.push([JSON.stringify(e.data), e.origin, e.source === f.contentWindow].join('|')));\
                </script><iframe id=f src=//other/c.html></iframe>";
    let child: &[u8] = b"<script>addEventListener('message', e => \
        e.source.postMessage({echo: e.data, from: e.origin, self: origin}, e.origin)); \
        parent.postMessage('ready', '*');</script>";
    let answers = session(
        page,
        &[("c.html", child, "text/html")],
        &[
            "f.contentWindow.postMessage('hi', 'http://other'); \
             f.contentWindow.postMessage('wrong', 'http://page'); String(f.contentDocument)",
            "got.join(' ')",
        ],
    );
    assert_eq!(
        answers,
        [
            "null",
            "\"ready\"|http://other|true \
             {\"echo\":\"hi\",\"from\":\"http://page\",\"self\":\"http://other\"}|http://other|true"
        ]
    );
}

#[test]
fn a_frames_window_is_one_object_whatever_the_frame_shows() {
    let page = "<iframe id=f src=c.html></iframe>";
    let c: &[u8] = b"<p id=p>c</p>";
    let d: &[u8] = b"<p id=p>d</p>";
    let answers = session(
        page,
        &[("c.html", c, "text/html"), ("d.html", d, "text/html")],
        &[
            "var w = f.contentWindow; w.location.href = '//other/d.html'; ''",
            "[f.contentWindow === w, frames[0] === w, window[0] === w, f.contentDocument].join()",
            "try { w.document; 'reached' } catch (e) { e.name + ': ' + e.message.slice(0, 104) }",
            "w.location.href = 'http://page/c.html'; ''",
            "[f.contentWindow === w, w.document.getElementById('p').textContent].join()",
            "var g = f, d = f.contentDocument; g.remove(); \
             [w.closed, g.contentWindow, w.document === d, w.status, w.parent, w.top].join()",
            "document.body.append(g); ''",
            "[g.contentWindow !== w, g.contentWindow.parent === window, w.closed, w.parent].join()",
        ],
    );
    assert_eq!(
        answers,
        [
            "",
            "true,true,true,",
            "SecurityError: Blocked a frame with origin \"http://page\" from accessing a \
             cross-origin frame with origin \"http://other\"",
            "",
            "true,c",
            "true,,true,,,",
            "",
            "true,true,true,",
        ]
    );
}

#[test]
fn a_frames_own_code_sees_its_window_as_its_parent_does() {
    let page = "<iframe id=f src=c.html></iframe>";
    let c: &[u8] = b"<p id=p>c</p>";
    let probe = "var w = f.contentWindow; [w.eval(\"[this === window, globalThis === window, \
        self === window, frames === window, document.defaultView === window, \
        (function () { return this })() === window, parent.frames[0] === window].join()\"), \
        w.eval(\"var r; addEventListener('x', function (e) { r = [e.target === window, \
        e.currentTarget === window, this === window].join() }); dispatchEvent(new Event('x')); r\"), \
        [w.window === w, w.parent === window, w.top === window, w.document.defaultView === w, \
        w instanceof w.Window].join()].join(' | ')";
    assert_eq!(
        loaded(page, &[("c.html", c, "text/html")], probe),
        "true,true,true,true,true,true,true | true,true,true | true,true,true,true,true"
    );
}

#[test]
fn a_window_of_another_origin_offers_only_what_crosses() {
    let page = "<script>var got; addEventListener('message', e => got = e.data);</script>\
                <iframe id=f src=//other/c.html></iframe>";
    // The frame looks at the window: its parent, of another origin.
    let child: &[u8] = b"<script>var r = []; try { parent.document } catch (e) { r.push(e.name) } \
        r.push(parent === top, parent.parent === parent, parent.self === parent, parent.length, \
        parent[0] === window, typeof parent.postMessage, parent.opener, parent.then, \
        Object.getPrototypeOf(parent)); parent.postMessage(r.join(), '*');</script>";
    let answers = session(
        page,
        &[("c.html", child, "text/html")],
        &[
            "got",
            "var w = f.contentWindow; [w.postMessage === w.postMessage, w.location === w.location, \
             w.window === w, w.parent === window, w.top === window, w.closed, w.length, \
             Object.getPrototypeOf(w), Object.isExtensible(w), \
             Object.getOwnPropertyNames(w).join(' ')].join()",
            "var errors = []; for (const step of [() => w.location.href, () => w.name, \
             () => { w.foo = 1 }, () => Object.defineProperty(w, 'foo', {value: 1}), \
             () => delete w.location, () => 'foo' in w, () => w.location.hash]) \
             { try { step(); errors.push('ok') } catch (e) { errors.push(e.name) } } errors.join()",
        ],
    );
    assert_eq!(
        answers,
        [
            "SecurityError,true,true,true,1,true,function,,,",
            "true,true,true,true,true,false,0,,true,window self location close closed focus blur \
             frames length top opener parent postMessage then",
            "SecurityError,SecurityError,SecurityError,SecurityError,SecurityError,SecurityError,\
             SecurityError",
        ]
    );
}

#[test]
fn a_frame_its_x_frame_options_refuses_says_why_and_reaches_no_one() {
    let page = "<iframe id=f src='c.html?h-x-frame-options=DENY'></iframe>\
                <iframe id=g src='//other/c.html?h-x-frame-options=sameorigin'></iframe>\
                <iframe id=h src='c.html?h-x-frame-options=sameorigin'></iframe>\
                <iframe id=i src='c.html?h-x-frame-options=deny,allowall'></iframe>";
    let probe = "var reach = (step) => { try { return step() } catch (e) { return e.name } }; \
                 [f.contentDocument, g.contentDocument, h.contentDocument.body.textContent, \
                 reach(() => f.contentWindow.location.href)].join()";
    let (answer, texts, console) = framing(page, |_| (), probe);
    assert_eq!(answer, ",,c,SecurityError");
    assert!(
        texts[0].contains("no page may show it in a frame"),
        "{}",
        texts[0]
    );
    assert!(
        texts[1].contains("only pages of its own origin may show it in a frame")
            && texts[1].contains("http://page"),
        "{}",
        texts[1]
    );
    assert_eq!(texts[2], "c");
    assert!(texts[3].contains("contradict"), "{}", texts[3]);
    assert!(
        console.contains(
            "Refused to display 'http://page/c.html?h-x-frame-options=DENY' in a frame because \
             it set 'X-Frame-Options' to 'deny'."
        ),
        "{console}"
    );
}

#[test]
fn frame_ancestors_decides_over_x_frame_options() {
    let page = "<iframe id=f src=\"c.html?h-content-security-policy=frame-ancestors+'self'\"></iframe>\
                <iframe id=g src=\"//other/c.html?h-content-security-policy=frame-ancestors+'self'\"></iframe>\
                <iframe id=h src=\"//other/c.html?h-content-security-policy=frame-ancestors+http://*.page+http://page&h-x-frame-options=deny\"></iframe>\
                <iframe id=i src=\"//other/c.html?h-content-security-policy=frame-ancestors+https:\"></iframe>";
    let (_, texts, console) = framing(page, |_| (), "''");
    assert_eq!(texts[0], "c");
    // A source with a path names no origin; `/` is no path.
    let paths = "<iframe id=f src=\"c.html?h-content-security-policy=frame-ancestors+http://page/a.html\"></iframe>\
                 <iframe id=g src=\"c.html?h-content-security-policy=frame-ancestors+http://page/\"></iframe>";
    let (_, path_texts, _) = framing(paths, |_| (), "''");
    assert!(path_texts[0].contains("refused"), "{}", path_texts[0]);
    assert_eq!(path_texts[1], "c");
    assert!(
        texts[1].contains("frame-ancestors 'self'") && texts[1].contains("http://page"),
        "{}",
        texts[1]
    );
    assert_eq!(texts[2], "c");
    assert!(texts[3].contains("frame-ancestors https:"), "{}", texts[3]);
    assert!(
        console.contains(
            "Refused to frame 'http://other/c.html?h-content-security-policy=frame-ancestors+%27self%27' \
             because an ancestor violates the following Content Security Policy directive: \
             \"frame-ancestors 'self'\"."
        ),
        "{console}"
    );
}

#[test]
fn an_embedder_lets_the_origins_it_names_be_framed() {
    let page = "<iframe id=f src='//other/c.html?h-x-frame-options=deny'></iframe>\
                <iframe id=g src='//elsewhere/c.html?h-x-frame-options=deny'></iframe>";
    let allow = |options: &mut Options| options.framing_allowed = vec!["http://other".to_owned()];
    let (_, texts, _) = framing(page, allow, "''");
    assert_eq!(texts[0], "c");
    assert!(texts[1].contains("refused"), "{}", texts[1]);
}

#[test]
fn without_web_security_every_frame_reaches_into_every_other() {
    let page = "<iframe id=f src='//other/c.html'></iframe>\
                <iframe id=g src='//other/c.html?h-x-frame-options=deny'></iframe>\
                <iframe id=h sandbox=allow-scripts srcdoc='<p>s</p>'></iframe>";
    let probe = "var reach = (step) => { try { return String(step()) } catch (e) { return e.name } }; \
                 [reach(() => f.contentDocument && f.contentDocument.body.textContent), \
                 reach(() => f.contentWindow.location.href), \
                 reach(() => f.contentWindow.eval('frameElement.id')), \
                 reach(() => f.contentWindow.eval('parent.document.title = \"t\"')), \
                 reach(() => g.contentDocument && g.contentDocument.title), \
                 reach(() => h.contentDocument && h.contentDocument.body.textContent)].join()";
    let off = |options: &mut Options| options.web_security = false;
    let (answer, texts, _) = framing(page, off, probe);
    assert_eq!(
        answer,
        "c,http://other/c.html,f,t,other refused to be framed,s"
    );
    // `X-Frame-Options` still holds.
    assert!(texts[1].contains("refused"), "{}", texts[1]);
    // With it, none of that crosses.
    let (answer, _, _) = framing(page, |_| (), probe);
    assert_eq!(
        answer,
        "null,SecurityError,SecurityError,SecurityError,null,null"
    );
}

/// The page's frame events, each as `Debug` writes it.
fn frame_events(page: &Page) -> Vec<String> {
    page.document
        .take_load_events()
        .into_iter()
        .filter_map(|event| match event {
            verve_dom::LoadEvent::Frame(event) => Some(format!("{event:?}")),
            _ => None,
        })
        .collect()
}

#[test]
fn an_embedder_hears_each_frame_made_sent_loaded_refused_and_gone() {
    let served = serve(
        "<iframe id=f name=one src='b.html'></iframe>\
         <iframe id=g src='//other/c.html?h-x-frame-options=deny'></iframe>",
        &[
            (
                "b.html",
                b"<iframe name=inner srcdoc='<p>i</p>'></iframe>",
                "text/html",
            ),
            ("c.html", b"<p>c</p>", "text/html"),
        ],
    );
    let (loaded, removed, worlds) = on_page(move || {
        let mut page = open(served, |_| ());
        let loaded = frame_events(&page);
        let mut worlds = |page: &mut Page| {
            (1..=3)
                .map(|frame| {
                    page.document
                        .frame_world(&mut page.runtime, frame)
                        .is_some()
                })
                .collect::<Vec<_>>()
        };
        let before = worlds(&mut page);
        page.eval("f.remove()");
        settle(&mut page);
        let removed = frame_events(&page);
        (loaded, removed, (before, worlds(&mut page)))
    });
    // A frame's document is said before the frames it makes; each is read once.
    let (loads, said): (Vec<&String>, Vec<&String>) =
        loaded.iter().partition(|event| event.starts_with("Loaded"));
    assert_eq!(
        said,
        [
            r#"Created { frame: 1, parent: None, name: "one" }"#,
            r#"Created { frame: 2, parent: None, name: "" }"#,
            r#"Navigated { frame: 1, url: "http://page/b.html", origin: "http://page", status: 200, name: "one" }"#,
            r#"Created { frame: 3, parent: Some(1), name: "inner" }"#,
            r#"Navigated { frame: 3, url: "about:srcdoc", origin: "http://page", status: 200, name: "inner" }"#,
            r#"Failed { frame: 2, code: -27, description: "ERR_BLOCKED_BY_RESPONSE", url: "http://other/c.html?h-x-frame-options=deny" }"#,
        ]
    );
    // Each frame loads once, one in a frame before that frame (the refused frame and the inner one
    // load in either order).
    let at = |frame: u32| {
        loads
            .iter()
            .position(|event| **event == format!("Loaded {{ frame: {frame} }}"))
    };
    assert_eq!(loads.len(), 3, "{loads:?}");
    assert!(at(2).is_some() && at(3) < at(1), "{loads:?}");
    // A frame that goes takes the frames in it along, theirs said first.
    assert_eq!(removed, ["Gone { frame: 3 }", "Gone { frame: 1 }"]);
    // Code runs in a frame while it is there.
    assert_eq!(worlds, (vec![true, true, true], vec![false, true, false]));
}
