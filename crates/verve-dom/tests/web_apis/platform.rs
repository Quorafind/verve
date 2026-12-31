//! The web platform's pieces libraries test for, beside the DOM proper — ported from
//! su-editor's Obsidian host's own tests, less what is Obsidian's.

use crate::common;
use crate::common::{Page, on_page};
use verve_dom::Options;

#[test]
fn review_navigation_and_forms_only_queue_http_urls() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://example.test/app/".into(),
            ..Options::default()
        });
        page.eval(r#"
            for (const url of ['javascript:alert(1)', 'file:///C:/Windows/win.ini', 'data:text/html,x', 'custom:x', 'http://[']) {
                try { location.href = url; } catch (_) {}
                const a = document.createElement('a'); a.href = url;
                try { a.click(); } catch (_) {}
                const f = document.createElement('form'); f.action = url; document.body.append(f);
                try { f.submit(); } catch (_) {}
                try { f.requestSubmit(); } catch (_) {}
            }
        "#);
        assert!(page.document.take_requests().is_empty());
        page.eval("location.href = '/next'; window.open('https://example.test/ok'); const f = document.createElement('form'); f.action = '/send'; f.submit(); document.body.append(f); f.submit()");
        let requests = page.document.take_requests();
        assert_eq!(requests.len(), 3);
        assert!(
            matches!(&requests[0], verve_dom::Request::Navigate { url, .. } if url == "https://example.test/next")
        );
        assert!(
            matches!(&requests[1], verve_dom::Request::Open { url, name, features } if url == "https://example.test/ok" && name.is_empty() && features.is_empty())
        );
        // A form in no document goes nowhere; the address is the form's as it is submitted.
        let sent = |request: &verve_dom::Request| matches!(request, verve_dom::Request::Navigate { url, .. } if url == "https://example.test/send?");
        assert!(sent(&requests[2]), "{:?}", requests[2]);
        page.eval("f.submit(); f.action = 'file:///C:/Windows/win.ini'; f.submit()");
        let requests = page.document.take_requests();
        assert!(requests.len() == 1 && sent(&requests[0]), "{requests:?}");
    });
}

#[test]
fn window_open_and_links_with_a_target_ask_the_embedder_for_any_address_but_javascript() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "file:///app/index.html".into(),
            ..Options::default()
        });
        page.eval(
            r#"
            window.open('javascript:alert(1)');
            window.open('about:blank');
            window.open('data:text/html,x', 'side', 'width=1');
            const a = document.createElement('a');
            a.href = 'https://example.test/x';
            a.target = '_blank';
            a.click();
            a.target = '_self';
            a.click();
        "#,
        );
        let requests = page.document.take_requests();
        let opens: Vec<_> = requests
            .iter()
            .filter_map(|r| match r {
                verve_dom::Request::Open {
                    url,
                    name,
                    features,
                } => Some((url.as_str(), name.as_str(), features.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            opens,
            [
                ("about:blank", "", ""),
                ("data:text/html,x", "side", "width=1"),
                ("https://example.test/x", "", "")
            ]
        );
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, verve_dom::Request::Navigate { .. }))
        );
    });
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "one table of scripts, a library's feature test each; splitting it would only move rows"
)]
fn the_webs_pieces_libraries_test_for_are_there() {
    on_page(|| {
        let mut page = Page::new(Options {
            url: "https://example.test/app/index.html".into(),
            ..Options::default()
        });
        let cases = [
            (
                "(() => { const t = new EventTarget(); let n = 0; t.addEventListener('x', () => n++); t.dispatchEvent(new Event('x'));
                   class Bus extends EventTarget {} const b = new Bus(); b.addEventListener('y', e => n += 10, { once: true });
                   b.dispatchEvent(new CustomEvent('y')); b.dispatchEvent(new CustomEvent('y')); return n })()",
                "11",
            ),
            ("'oninput' in document.createElement('div')", "true"),
            (
                "(() => { const el = document.createElement('button'); let n = 0; el.onclick = () => n++; el.click(); el.onclick = null; el.click(); return n })()",
                "1",
            ),
            ("(() => { const f = document.createElement('a'); f.onclick = () => false; return f.dispatchEvent(new MouseEvent('click', { cancelable: true })) })()", "false"),
            ("new Image(3, 4).outerHTML", "<img width=\"3\" height=\"4\">"),
            ("new Image() instanceof HTMLImageElement", "true"),
            ("new Option('A', 'a').value", "a"),
            ("new XMLSerializer().serializeToString(document.implementation.createHTMLDocument('t'))", "<!DOCTYPE html><html><head><title>t</title></head><body></body></html>"),
            (
                "(() => { const ns = 'http://www.w3.org/2000/svg'; const s = document.createElementNS(ns, 'svg'), p = document.createElementNS(ns, 'clipPath');
                   s.appendChild(p); return [s instanceof SVGSVGElement, p instanceof SVGElement, p.tagName, p.namespaceURI === ns, s.outerHTML].join(' ') })()",
                "true true clipPath true <svg><clipPath></clipPath></svg>",
            ),
            (
                "(() => { const s = document.createElement('style'); s.textContent = '.a { color: red }'; document.head.appendChild(s);
                   s.sheet.insertRule('.b { color: blue }', 1); const n = s.sheet.cssRules.length; const sel = s.sheet.cssRules[1].selectorText;
                   s.remove(); return n + ' ' + sel })()",
                "2 .b",
            ),
            #[cfg(feature = "gpu")]
            ("document.createElement('canvas').getContext('webgl') instanceof WebGLRenderingContext", "true"),
            #[cfg(not(feature = "gpu"))]
            ("document.createElement('canvas').getContext('webgl')", "null"),
            #[cfg(feature = "canvas")]
            ("document.createElement('canvas').getContext('2d').measureText('hello').width > 0", "true"),
            #[cfg(not(feature = "canvas"))]
            ("document.createElement('canvas').getContext('2d')", "null"),
            ("(() => { const a = document.createElement('div'), b = document.createElement('p'); a.append(b); return a.compareDocumentPosition(b) + ' ' + b.compareDocumentPosition(a) })()", "20 10"),
            (
                "(() => { const host = document.createElement('div'); const root = host.attachShadow({ mode: 'open' });
                   root.innerHTML = '<p id=x>in</p>'; return [host.shadowRoot === root, root.host === host, host.children.length, root.getElementById('x').textContent, root instanceof ShadowRoot].join(' ') })()",
                "true true 0 in true",
            ),
            ("matchMedia('(prefers-color-scheme: dark)') instanceof EventTarget", "true"),
            ("matchMedia('(min-width: 600px)').matches + ' ' + matchMedia('(max-width: 600px)').matches", "true false"),
            ("top === window && parent === window && window instanceof Window && window instanceof EventTarget", "true"),
            ("new URL('main.js', document.baseURI).href", "https://example.test/app/main.js"),
            ("location.pathname + ' ' + location.origin", "/app/index.html https://example.test"),
            (
                "(() => { const d = document.createElement('a'); d.setAttribute('href', 'x'); d.className = 'c';
                   return [...d.attributes].map(a => a.name + '=' + a.value).join(',') + ' ' + d.attributes.href.value + ' ' + d.href })()",
                "href=x,class=c x https://example.test/app/x",
            ),
            (
                "(() => { class Badge extends HTMLElement { connectedCallback() { this.textContent = 'hi' } }
                   customElements.define('su-badge', Badge); const e = document.createElement('su-badge'); document.body.appendChild(e);
                   return [e instanceof Badge, e.tagName, customElements.get('su-badge') === Badge, e.textContent].join(' ') })()",
                "true SU-BADGE true hi",
            ),
            (
                "(() => { const f = document.createRange().createContextualFragment('<b>a</b>c'); return f.childNodes.length + ' ' + getSelection().rangeCount })()",
                "2 0",
            ),
            ("(() => { const t = document.createElement('table'); t.createTBody().insertRow().insertCell().textContent = 'x'; return t.outerHTML })()", "<table><tbody><tr><td>x</td></tr></tbody></table>"),
            ("(() => { const d = document.createElement('div'), s = document.createElement('span'); d.append(s); s.outerHTML = '<i>q</i>'; return d.innerHTML })()", "<i>q</i>"),
            ("CSS.escape('a b#1')", "a\\ b\\#1"),
            (
                "(() => { localStorage.setItem('k', 'v'); localStorage.other = 1; sessionStorage.setItem('s', 't');
                   return [localStorage.getItem('k'), localStorage.length, Object.keys(localStorage).join(','), localStorage.other, sessionStorage.s, 'k' in localStorage].join(' ') })()",
                "v 2 k,other 1 t true",
            ),
            (
                "(() => { const t = document.createElement('template'); t.innerHTML = '<li>a</li><li>b</li>';
                   const copy = t.content.cloneNode(true); return [t.childNodes.length, t.content.childNodes.length, copy.childNodes.length, t.content instanceof DocumentFragment].join(' ') })()",
                "0 2 2 true",
            ),
            ("(() => { const e = document.createElement('div'); e.dataset.fooBar = 'x'; return e.getAttribute('data-foo-bar') + ' ' + JSON.stringify({ ...e.dataset }) })()", "x {\"fooBar\":\"x\"}"),
            ("(() => { const e = document.createElement('p'); e.style.backgroundColor = 'red'; e.style.setProperty('--gap', '2px'); e.style.cssFloat = 'left'; return e.getAttribute('style') + ' | ' + e.style.length + ' ' + e.style[0] })()", "background-color: red; --gap: 2px; float: left; | 3 background-color"),
            ("(() => { try { document.querySelector('a[') } catch (e) { return e.name + ' ' + (e instanceof DOMException) } })()", "SyntaxError true"),
            ("(() => { try { document.body.appendChild(document.documentElement) } catch (e) { return e.name } })()", "HierarchyRequestError"),
            ("(() => { const w = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT); document.body.innerHTML = '<p>a<b>b</b></p>c'; const out = []; while (w.nextNode()) out.push(w.currentNode.data); return out.join('') })()", "abc"),
            ("(() => { let n = 0; requestAnimationFrame(() => n++); return typeof requestAnimationFrame + ' ' + typeof cancelAnimationFrame + ' ' + n })()", "function function 0"),
            ("new DOMMatrix('translate(10px, 5px) scale(2)').transformPoint({ x: 1, y: 1 }).x", "12"),
            ("document.createElement('div') instanceof HTMLDivElement && document instanceof HTMLDocument && document instanceof Document", "true"),
            ("document.documentElement.namespaceURI + ' ' + document.createElement('x-y').localName", "http://www.w3.org/1999/xhtml x-y"),
            ("history.pushState({ a: 1 }, '', '/next?q=1'); location.href + ' ' + history.state.a + ' ' + history.length", "https://example.test/next?q=1 1 2"),
            (
                "(() => { \
                    const seen = []; \
                    const cancel = (e) => { seen.push([e.cancelable, e.destination.sameDocument, e.downloadRequest, URL.parse(e.destination.url)?.pathname].join('|')); e.preventDefault(); }; \
                    navigation.addEventListener('navigate', cancel); \
                    location.assign('/blocked'); \
                    navigation.removeEventListener('navigate', cancel); \
                    return [navigation instanceof Navigation, navigation instanceof EventTarget, navigation.currentEntry.url, navigation.entries().length, navigation.canGoBack, navigation.canGoForward, seen.join(',')].join(' '); \
                 })()",
                "true true https://example.test/next?q=1 2 true false true|false||/blocked",
            ),
            (
                "(() => { \
                    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg'); \
                    svg.innerHTML = '<path d=\"M0 0L10 0\"/><path d=\"M0 5L10 5\"/><circle cx=\"5\" cy=\"5\" r=\"2\"/>'; \
                    return [svg.children.length, svg.children[0].children.length, svg.children[1].namespaceURI, svg.children[2].tagName].join(' '); \
                 })()",
                "3 0 http://www.w3.org/2000/svg circle",
            ),
        ];
        for (source, expected) in cases {
            let answer = page.eval(source);
            assert_eq!(answer.trim_matches('"'), expected, "{source}");
        }
        assert!(
            page.document.take_requests().is_empty(),
            "prevented navigation must not request host load"
        );
        page.settle();
        assert_eq!(page.console(), "");
    });
}

#[test]
fn xml_http_request_is_answered_through_fetch_on_the_hosts_beat() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            globalThis.out = [];
            const xhr = new XMLHttpRequest();
            xhr.onreadystatechange = () => out.push('state ' + xhr.readyState);
            xhr.addEventListener('load', () => out.push('load ' + xhr.status + ' ' + xhr.response.method + ' ' + xhr.getResponseHeader('Content-Type')));
            xhr.onloadend = () => out.push('end');
            xhr.open('GET', 'data:application/json,{"method":"GET"}');
            xhr.responseType = 'json';
            xhr.setRequestHeader('X-Test', '1');
            xhr.send();
            // The network is denied to a realm by default: an error, as an unreachable host's.
            const bad = new XMLHttpRequest();
            bad.onerror = () => out.push('error ' + bad.status);
            bad.open('GET', 'http://127.0.0.1:9/nope');
            bad.send();
            "#,
        );
        for _ in 0..50 {
            page.settle();
            page.runtime.run_network_until(None);
            if page.eval("out.includes('end') && out.some(l => l.startsWith('error'))") == "true" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let out: Vec<String> = serde_json::from_str(&page.eval("JSON.stringify(out)")).unwrap();
        assert!(
            out.contains(&"load 200 GET application/json".to_owned()),
            "{out:?}"
        );
        assert!(out.contains(&"error 0".to_owned()), "{out:?}");
        let first = out.iter().position(|l| l == "state 1").unwrap();
        let done = out.iter().position(|l| l == "state 4").unwrap();
        let end = out.iter().position(|l| l == "end").unwrap();
        assert!(first < done && done < end, "{out:?}");
    });
}

/// Electron 39.8.10 (a hidden window; probe `p24` round 3, `probe-svg/out.txt`): HTML serialization
/// writes start and end tags for every element that is not void, SVG and MathML ones too; only
/// `XMLSerializer` self-closes an empty element, and it says the namespace where it changes.
#[test]
fn html_serialization_does_not_self_close_but_xml_serialization_does() {
    common::on_page(|| {
        let mut page = common::Page::new(verve_dom::Options::default());
        assert_eq!(
            page.eval(
                "document.body.innerHTML = '<svg><circle></circle></svg><math><mi></mi></math>'; document.body.innerHTML"
            ),
            "<svg><circle></circle></svg><math><mi></mi></math>"
        );
        assert_eq!(
            page.eval("new XMLSerializer().serializeToString(document.body.firstChild)"),
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><circle/></svg>"
        );
    });
}

#[test]
fn a_file_page_may_change_its_query_and_fragment_but_not_its_path() {
    // Chromium's CanChangeToUrlForHistoryApi: a local or opaque origin may rewrite its address
    // to the same one but for its query and fragment.
    on_page(|| {
        let mut page = Page::new(Options {
            url: "file:///C:/app/doc/page.html".into(),
            ..Options::default()
        });
        assert_eq!(
            page.eval(
                "history.replaceState(null, '', location.pathname + '?v=2#x'); location.href"
            ),
            "file:///C:/app/doc/page.html?v=2#x"
        );
        assert_eq!(
            page.eval(
                "try { history.pushState(null, '', 'other.html'); 'moved' } catch (e) { e.name }"
            ),
            "SecurityError"
        );
    });
}

#[test]
fn connected_blank_iframe_exposes_isolated_about_blank_document_and_window() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let summary = page.eval(
            r#"
            const style = document.createElement('style');
            style.textContent = 'body { color: rgb(255, 0, 0); }';
            document.head.appendChild(style);

            const detached = document.createElement('iframe');
            const detachedNull = detached.contentDocument === null && detached.contentWindow === null;

            const iframe = document.createElement('iframe');
            document.body.appendChild(iframe);
            const doc = iframe.contentDocument;
            const win = iframe.contentWindow;
            const sameWin = iframe.contentWindow === win && doc.defaultView === win && win.document === doc;
            const hostMatch = win.parent === window && win.top === window && win.frameElement === iframe;
            win.onbeforeunload = () => {};
            const ownHandler = typeof win.onbeforeunload === 'function' && window.onbeforeunload === null;

            doc.body.innerHTML = '<canvas width="32" height="32"></canvas>';
            const canvas = doc.body.firstChild;
            const ownerMatch = canvas.ownerDocument === doc && canvas.isConnected === true;
            const isolated = document.querySelector('canvas') === null
                && getComputedStyle(doc.body).color !== 'rgb(255, 0, 0)';

            const ctx = canvas.getContext('2d');
            ctx.fillStyle = '#00ff00';
            ctx.fillRect(0, 0, 32, 32);
            const px = Array.from(ctx.getImageData(10, 10, 1, 1).data).join(',');

            iframe.remove();
            const afterRemove = iframe.contentDocument === null && canvas.isConnected === false;

            [detachedNull, sameWin, hostMatch, ownHandler, ownerMatch, isolated, px, afterRemove].join('|');
            "#,
        );
        assert_eq!(summary, "true|true|true|true|true|true|0,255,0,255|true");
    });
}

#[test]
fn detached_blank_iframe_fires_load_when_ancestor_connects() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            globalThis.loads = 0;
            globalThis.sawCanvas = false;
            const host = document.createElement('div');
            const iframe = document.createElement('iframe');
            host.appendChild(iframe);
            globalThis.beforeAttach = iframe.contentDocument === null;
            iframe.onload = () => {
                loads++;
                const body = iframe.contentDocument.body;
                body.innerHTML = '<canvas>';
                sawCanvas = body.firstChild.ownerDocument === iframe.contentDocument;
            };
            document.body.appendChild(host);
            "#,
        );
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("[beforeAttach, loads, sawCanvas].join('|')"),
            "true|1|true"
        );
    });
}

#[test]
fn a_frame_document_written_and_closed_is_parsed_and_loads() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            globalThis.loads = 0;
            const iframe = document.createElement('iframe');
            document.body.appendChild(iframe);
            globalThis.frame = iframe;
            "#,
        );
        page.runtime.run_microtasks();
        page.eval(
            r#"
            frame.onload = () => loads++;
            const doc = frame.contentDocument;
            doc.open();
            for (const ch of '<!DOCTYPE html><title>t</title><p id=a>one<p>two') doc.write(ch);
            globalThis.midway = doc.getElementById('a') !== null;
            doc.close();
            "#,
        );
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval(
                "[midway, loads, frame.contentDocument.doctype && frame.contentDocument.doctype.name, \
                  frame.contentDocument.title, frame.contentDocument.body.innerHTML].join('|')"
            ),
            "true|1|html|t|<p id=\"a\">one</p><p>two</p>"
        );
    });
}

#[test]
fn a_frame_shows_the_blob_its_src_names_and_its_srcdoc() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            globalThis.seen = [];
            const blob = new Blob(['<p>from a blob'], { type: 'text/html' });
            const one = document.createElement('iframe');
            document.body.appendChild(one);
            one.onload = () => seen.push(one.contentDocument.body.textContent);
            one.src = URL.createObjectURL(blob);
            const two = document.createElement('iframe');
            two.srcdoc = '<b>from srcdoc</b>';
            two.onload = () => seen.push(two.contentDocument.body.textContent);
            document.body.appendChild(two);
            "#,
        );
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("seen.sort().join('|')"),
            "from a blob|from srcdoc"
        );
    });
}

fn check_dialog_requests(requests: &[verve_dom::DialogRequest]) {
    use verve_dom::DialogKind;
    assert_eq!(requests.len(), 8);
    assert_eq!(requests[0].origin, "https://site.test");
    assert_eq!(requests[0].message, "");
    assert_eq!(requests[1].message, "null");
    assert_eq!(
        requests[4].kind,
        DialogKind::Prompt {
            default: "ada".into()
        }
    );
    assert_eq!(
        requests[5].kind,
        DialogKind::Prompt {
            default: String::new()
        }
    );
    assert_eq!(requests[7].origin, "null");
    assert_eq!(requests[7].message, "from-sandbox");
}

fn check_dialogs_without_handler() {
    use verve_dom::Request;
    // Without a handler they fall back to queuing Request::Alert and returning blocked values.
    let mut plain = Page::new(Options {
        url: "https://plain.test/".into(),
        ..Options::default()
    });
    assert_eq!(
        plain.eval("JSON.stringify([alert('a'), confirm('b'), prompt('c', 'd')])"),
        "[null,false,null]"
    );
    assert_eq!(
        plain.document.take_requests(),
        vec![
            Request::Alert("a".into()),
            Request::Alert("b".into()),
            Request::Alert("c".into()),
        ]
    );
}

#[test]
fn alert_confirm_and_prompt_use_the_handler_and_respect_iframe_sandbox() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use verve_dom::{DialogAnswer, DialogKind, DialogRequest};

    on_page(|| {
        check_dialogs_without_handler();

        let mut page = Page::new(Options {
            url: "https://site.test/app".into(),
            ..Options::default()
        });
        let seen = Rc::new(RefCell::new(Vec::<DialogRequest>::new()));
        let log = seen.clone();
        let doc = page.document.clone();
        page.document.set_dialog_handler(move |req| {
            // Re-entrancy check: reading DOM state while inside the handler must not panic.
            let _ = doc.url();
            let answer = match &req.kind {
                DialogKind::Alert => DialogAnswer::Ok(None),
                DialogKind::Confirm => {
                    if req.message == "yes" {
                        DialogAnswer::Ok(None)
                    } else {
                        DialogAnswer::Cancel
                    }
                }
                DialogKind::Prompt { default } => {
                    if req.message == "cancel" {
                        DialogAnswer::Cancel
                    } else {
                        DialogAnswer::Ok(Some(format!("{default}!")))
                    }
                }
            };
            log.borrow_mut().push(req);
            answer
        });

        assert_eq!(
            page.eval(
                r#"
                alert();
                alert(null);
                JSON.stringify([
                    confirm('yes'),
                    confirm('no'),
                    prompt('name', 'ada'),
                    prompt('empty', undefined),
                    prompt('cancel', 'x'),
                ])
                "#
            ),
            r#"[true,false,"ada!","!",null]"#
        );

        // Sandboxed iframe without allow-modals is ignored; with allow-modals it reaches the handler.
        page.document.load_html(
            &mut page.runtime,
            "https://site.test/app",
            r#"<!doctype html><body>
            <iframe id="blocked" sandbox="allow-scripts"
                srcdoc="<script>alert('nope'); confirm('yes'); prompt('name', 'b');</script>"></iframe>
            <iframe id="allowed" sandbox="allow-scripts allow-modals"
                srcdoc="<script>alert('from-sandbox');</script>"></iframe>
            </body>"#,
        );
        for _ in 0..8 {
            page.document.pump_loads(&mut page.runtime);
            page.runtime.run_microtasks();
        }

        check_dialog_requests(&seen.borrow());
        assert!(page.document.take_requests().is_empty());
    });
}
