//! A page's `fetch`, `XMLHttpRequest` and the loads the standard makes `cors` under the
//! same-origin policy (`docs/cors.md`), against a server on the loopback that answers each path
//! its own way.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::common::{Page, on_page};
use verve_dom::{LoadRequest, LoadResult, Loader, Options};

/// Two other origins on the server's port: every name under it is the loopback.
const OTHER: &str = "cors.verve-test.invalid";

/// Serves on the loopback, forever: `/plain` answers without CORS, `/open` allows any origin
/// and exposes `x-shown`, `/origin` answers the request's `Origin`, `/to?<url>` redirects there.
/// A preflight of `/put` allows `PUT` with `x-custom` for a minute, one of `/deny` allows
/// nothing; `/preflights` counts the preflights. `/cookie` answers the request's `Cookie` and
/// `/set?<v>` sets `s=<v>`, both allowing the request's origin with credentials.
#[allow(clippy::too_many_lines)]
fn serve() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port");
    let port = listener.local_addr().expect("its address").port();
    let preflights = Arc::new(AtomicUsize::new(0));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let preflights = Arc::clone(&preflights);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("a second handle"));
                let mut first = String::new();
                reader.read_line(&mut first).unwrap_or_default();
                let mut origin = "none".to_owned();
                let mut cookie = "none".to_owned();
                let mut echoed = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or_default() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("origin") {
                            origin = value.trim().to_owned();
                        } else if name.eq_ignore_ascii_case("cookie") {
                            cookie = value.trim().to_owned();
                        } else if name.to_ascii_lowercase().starts_with("val") {
                            let val = value.trim_matches([' ', '\t', '\r', '\n']);
                            echoed.push_str(&format!(
                                "x-request-{}: {val}\r\n",
                                name.to_ascii_lowercase()
                            ));
                        }
                    }
                }
                let target = first.split(' ').nth(1).unwrap_or("/").to_owned();
                let open = "access-control-allow-origin: *\r\n".to_owned();
                let credentialed = format!(
                    "access-control-allow-origin: {origin}\r\naccess-control-allow-credentials: true\r\n"
                );
                let (status, headers, body) = if first.starts_with("OPTIONS ") {
                    preflights.fetch_add(1, Ordering::SeqCst);
                    let allowed = if target == "/put" {
                        "access-control-allow-methods: PUT\r\naccess-control-allow-headers: X-Custom\r\naccess-control-max-age: 60\r\n"
                    } else {
                        ""
                    };
                    ("204 No Content", format!("{open}{allowed}"), String::new())
                } else if target == "/preflights" {
                    (
                        "200 OK",
                        open,
                        preflights.load(Ordering::SeqCst).to_string(),
                    )
                } else if target == "/put" {
                    let method = first.split(' ').next().unwrap_or_default().to_owned();
                    ("200 OK", open, format!("put {method}"))
                } else {
                    match target.split_once('?') {
                    Some(("/to", to)) => ("302 Found", format!("location: {to}\r\naccess-control-allow-origin: *\r\n"), String::new()),
                    Some(("/set", v)) => ("200 OK", format!("{credentialed}set-cookie: s={v}\r\n"), String::new()),
                    _ => match target.as_str() {
                        "/plain" => ("200 OK", "x-hidden: 1\r\nset-cookie: a=b\r\n".to_owned(), "secret".to_owned()),
                        "/open" => ("200 OK", "access-control-allow-origin: *\r\nx-hidden: 1\r\nx-shown: 2\r\naccess-control-expose-headers: X-Shown\r\n".to_owned(), "open".to_owned()),
                        "/origin" => ("200 OK", "access-control-allow-origin: *\r\n".to_owned(), origin),
                        "/cookie" => ("200 OK", credentialed, cookie),
                        "/open.js" => ("200 OK", "access-control-allow-origin: *\r\n".to_owned(), "out.push('ran open')".to_owned()),
                        "/closed.js" => ("200 OK", String::new(), "out.push('ran closed')".to_owned()),
                        "/echo-headers" => ("200 OK", format!("{open}{echoed}"), String::new()),
                        "/redir-no-loc" => ("302 Found", open, String::new()),
                        _ => ("404 Not Found", String::new(), String::new()),
                    },
                }
                };
                let kind = if target.ends_with(".js") {
                    "text/javascript"
                } else {
                    "text/plain"
                };
                let mut stream = stream;
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    port
}

/// A page at `http://127.0.0.1:<port>/page` that may reach the network.
fn page_at(port: u16, web_security: bool) -> Page {
    verve::map_host(OTHER, Ipv4Addr::LOCALHOST.into());
    let mut page = Page::new(Options {
        url: format!("http://127.0.0.1:{port}/page"),
        web_security,
        ..Options::default()
    });
    page.runtime.set_permissions(verve::Permissions::all());
    page
}

/// A loader that answers no scheme itself: every load of the page goes through `fetch`.
struct ThroughFetch;

impl Loader for ThroughFetch {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        done(LoadResult::failed(request.url, -2, "ERR_FAILED"));
    }

    fn handles(&self, _scheme: &str) -> bool {
        false
    }
}

/// A page at `http://127.0.0.1:<port>/page` that loads what it names, through `fetch`.
fn loading_page_at(port: u16) -> Page {
    verve::map_host(OTHER, Ipv4Addr::LOCALHOST.into());
    let url = format!("http://127.0.0.1:{port}/page");
    let mut page = Page::new(Options {
        url: url.clone(),
        loader: Some(Box::new(ThroughFetch)),
        ..Options::default()
    });
    page.runtime.set_permissions(verve::Permissions::all());
    page.document.load_html(
        &mut page.runtime,
        &url,
        "<!doctype html><title>cors</title>",
    );
    page
}

/// Runs the page until `done` holds, then answers `JSON.stringify(out)`.
fn outcome(page: &mut Page, count: usize) -> Vec<String> {
    for _ in 0..500 {
        page.settle();
        page.runtime.run_network_until(None);
        page.document.pump_loads(&mut page.runtime);
        if page.eval(&format!("out.length >= {count}")) == "true" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut out: Vec<String> =
        serde_json::from_str(&page.eval("JSON.stringify(out)")).expect("a list of strings");
    out.sort();
    out
}

#[test]
fn a_page_reads_another_origin_only_as_cors_allows() {
    on_page(|| {
        let port = serve();
        let mut page = page_at(port, true);
        page.eval(&format!(
            r#"
            globalThis.out = [];
            const same = 'http://127.0.0.1:{port}', a = 'http://a.{OTHER}:{port}', b = 'http://b.{OTHER}:{port}';
            const show = async (label, r) => out.push([label, r.type, r.status, r.url === '' ? 'no url' : 'url',
                r.headers.get('x-hidden'), r.headers.get('x-shown'), r.headers.get('set-cookie'), await r.text()].join(' '));
            const fail = (label) => (e) => out.push(label + ' ' + e.name + ': ' + e.message);
            fetch(a + '/plain').then(r => show('plain', r), fail('plain'));
            fetch(a + '/open').then(r => show('open', r), fail('open'));
            fetch(a + '/plain', {{mode: 'no-cors'}}).then(r => show('no-cors', r), fail('no-cors'));
            fetch(a + '/open', {{mode: 'same-origin'}}).then(r => show('same-mode', r), fail('same-mode'));
            fetch(same + '/plain').then(r => show('same', r), fail('same'));
            // From the page's origin to another, the origin stays; from another to a third, it is null.
            fetch(same + '/to?' + a + '/origin').then(r => show('kept', r), fail('kept'));
            fetch(a + '/to?' + b + '/origin').then(r => show('tainted', r), fail('tainted'));
            for (const path of ['/plain', '/open']) {{
                const xhr = new XMLHttpRequest();
                xhr.onload = () => out.push('xhr ' + path + ' load ' + xhr.status + ' ' + xhr.responseText);
                xhr.onerror = () => out.push('xhr ' + path + ' error ' + xhr.status);
                xhr.open('GET', a + path);
                xhr.send();
            }}
            "#
        ));
        let out = outcome(&mut page, 9);
        assert_eq!(
            out,
            [
                format!("kept cors 200 url    http://127.0.0.1:{port}"),
                "no-cors opaque 0 no url    ".to_owned(),
                "open cors 200 url  2  open".to_owned(),
                "plain TypeError: Failed to fetch".to_owned(),
                "same basic 200 url 1   secret".to_owned(),
                "same-mode TypeError: Failed to fetch".to_owned(),
                "tainted cors 200 url    null".to_owned(),
                "xhr /open load 200 open".to_owned(),
                "xhr /plain error 0".to_owned(),
            ]
        );
        let console = page.console();
        assert!(
            console.contains(&format!(
                "Access to fetch at 'http://a.{OTHER}:{port}/plain' from origin \
                 'http://127.0.0.1:{port}' has been blocked by CORS policy: No \
                 'Access-Control-Allow-Origin' header"
            )),
            "{console}"
        );
    });
}

#[test]
fn a_request_that_is_not_simple_is_asked_about_first_and_the_answer_is_kept() {
    on_page(|| {
        let port = serve();
        let mut page = page_at(port, true);
        page.eval(&format!(
            r#"
            globalThis.out = [];
            const a = 'http://a.{OTHER}:{port}';
            const put = () => fetch(a + '/put', {{method: 'PUT', headers: {{'x-custom': '1'}}}}).then(r => r.text());
            put().then(text => {{ out.push('first ' + text); return put(); }})
                .then(text => out.push('again ' + text), e => out.push('again ' + e.message));
            fetch(a + '/deny', {{method: 'PUT'}}).then(() => out.push('deny went'), e => out.push('deny ' + e.message));
            "#
        ));
        assert_eq!(
            outcome(&mut page, 3),
            ["again put PUT", "deny Failed to fetch", "first put PUT"]
        );
        // The second `PUT` went on the first answer, kept for its minute.
        page.eval(&format!(
            "out = []; fetch('http://a.{OTHER}:{port}/preflights').then(r => r.text()).then(n => out.push(n))"
        ));
        assert_eq!(outcome(&mut page, 1), ["2"]);
        let console = page.console();
        assert!(
            console.contains(
                "Method PUT is not allowed by Access-Control-Allow-Methods in preflight response."
            ),
            "{console}"
        );
    });
}

#[test]
fn a_module_or_a_crossorigin_script_of_another_origin_runs_only_as_cors_allows() {
    on_page(|| {
        let port = serve();
        let mut page = loading_page_at(port);
        page.eval(&format!(
            r#"
            globalThis.out = [];
            const a = 'http://a.{OTHER}:{port}';
            const add = (label, src, how) => {{
                const script = document.createElement('script');
                how(script);
                script.onload = () => out.push(label + ' load');
                script.onerror = () => out.push(label + ' error');
                script.src = a + src;
                document.head.appendChild(script);
            }};
            add('module-open', '/open.js', s => s.type = 'module');
            add('module-closed', '/closed.js', s => s.type = 'module');
            add('classic-cors', '/closed.js', s => s.crossOrigin = 'anonymous');
            add('classic', '/closed.js', () => {{}});
            "#
        ));
        assert_eq!(
            outcome(&mut page, 6),
            [
                "classic load",
                "classic-cors error",
                "module-closed error",
                "module-open load",
                "ran closed",
                "ran open"
            ]
        );
        let console = page.console();
        assert!(
            console.contains(&format!(
                "Access to script at 'http://a.{OTHER}:{port}/closed.js' from origin \
                 'http://127.0.0.1:{port}' has been blocked by CORS policy"
            )),
            "{console}"
        );
    });
}

#[test]
fn without_web_security_a_page_reads_any_origin() {
    on_page(|| {
        let port = serve();
        let mut page = page_at(port, false);
        page.eval(&format!(
            r#"
            globalThis.out = [];
            fetch('http://a.{OTHER}:{port}/plain').then(async r => out.push(r.type + ' ' + await r.text()),
                e => out.push(e.message));
            "#
        ));
        assert_eq!(outcome(&mut page, 1), ["basic secret"]);
    });
}

/// A jar that keeps each cookie as its host and its `name=value`.
#[derive(Default)]
struct Jar(Mutex<Vec<(String, String)>>);

impl verve::browser_net::CookieJar for Jar {
    fn header(&self, url: &url::Url) -> String {
        let host = url.host_str().unwrap_or_default();
        let jar = self.0.lock().expect("the jar's lock");
        let pairs: Vec<&str> = jar
            .iter()
            .filter(|(h, _)| h == host)
            .map(|(_, pair)| pair.as_str())
            .collect();
        pairs.join("; ")
    }

    fn store(&self, url: &url::Url, line: &str) {
        let pair = line.split(';').next().unwrap_or_default().to_owned();
        self.0
            .lock()
            .expect("the jar's lock")
            .push((url.host_str().unwrap_or_default().to_owned(), pair));
    }
}

#[test]
fn a_request_carries_cookies_and_keeps_new_ones_as_its_credentials_mode_says() {
    on_page(|| {
        let port = serve();
        let mut page = page_at(port, true);
        let a = format!("a.{OTHER}");
        let jar = Arc::new(Jar::default());
        jar.0
            .lock()
            .unwrap()
            .push(("127.0.0.1".to_owned(), "mine=1".to_owned()));
        jar.0
            .lock()
            .unwrap()
            .push((a.clone(), "theirs=2".to_owned()));
        page.runtime.set_cookie_jar(Some(
            Arc::clone(&jar) as Arc<dyn verve::browser_net::CookieJar>
        ));
        page.eval(&format!(
            r#"
            globalThis.out = [];
            const same = 'http://127.0.0.1:{port}', a = 'http://{a}:{port}';
            const sent = (label, url, init) => fetch(url, init).then(r => r.text())
                .then(text => out.push(label + ' ' + text), e => out.push(label + ' ' + e.message));
            sent('same', same + '/cookie');
            sent('same-omit', same + '/cookie', {{credentials: 'omit'}});
            sent('cross', a + '/cookie');
            sent('cross-include', a + '/cookie', {{credentials: 'include'}});
            sent('away', same + '/to?' + a + '/cookie');
            sent('set-same', same + '/set?1');
            sent('set-cross', a + '/set?2');
            sent('set-include', a + '/set?3', {{credentials: 'include'}});
            const xhr = new XMLHttpRequest();
            xhr.onload = () => out.push('xhr ' + xhr.responseText);
            xhr.open('GET', a + '/cookie');
            xhr.withCredentials = true;
            xhr.send();
            "#
        ));
        assert_eq!(
            outcome(&mut page, 9),
            [
                "away none",
                "cross none",
                "cross-include theirs=2",
                "same mine=1",
                "same-omit none",
                "set-cross ",
                "set-include ",
                "set-same ",
                "xhr theirs=2",
            ]
        );
        // A cross-origin response sets its cookie only for a request that included credentials.
        let mut kept = jar.0.lock().unwrap().clone();
        kept.sort();
        assert_eq!(
            kept,
            [
                ("127.0.0.1".to_owned(), "mine=1".to_owned()),
                ("127.0.0.1".to_owned(), "s=1".to_owned()),
                (a.clone(), "s=3".to_owned()),
                (a, "theirs=2".to_owned()),
            ]
        );
    });
}

#[test]
fn a_worker_request_shares_its_pages_cookie_jar() {
    on_page(|| {
        let port = serve();
        let mut page = page_at(port, true);
        page.runtime
            .set_worker_permissions(verve::Permissions::all());
        let a = format!("a.{OTHER}");
        let jar = Arc::new(Jar::default());
        jar.0
            .lock()
            .unwrap()
            .push(("127.0.0.1".to_owned(), "mine=1".to_owned()));
        jar.0
            .lock()
            .unwrap()
            .push((a.clone(), "theirs=2".to_owned()));
        page.runtime.set_cookie_jar(Some(
            Arc::clone(&jar) as Arc<dyn verve::browser_net::CookieJar>
        ));
        let worker_src = format!(
            r#"
            (async () => {{
              const same = 'http://127.0.0.1:{port}', a = 'http://{a}:{port}';
              const r1 = await (await fetch(same + '/cookie')).text();
              const r2 = await (await fetch(same + '/cookie', {{ credentials: 'omit' }})).text();
              const r3 = await (await fetch(a + '/cookie', {{ credentials: 'include' }})).text();
              await fetch(same + '/set?9');
              const x = new XMLHttpRequest();
              x.open('GET', a + '/cookie', false);
              x.withCredentials = true;
              x.send();
              postMessage([r1, r2, r3, x.responseText].join('|'));
            }})();
            "#
        );
        page.eval(&format!(
            "globalThis.out = [];
             const w = new Worker(URL.createObjectURL(new Blob([{:?}], {{ type: 'text/javascript' }})));
             w.onmessage = (e) => out.push(e.data);",
            worker_src
        ));
        for _ in 0..200 {
            page.runtime
                .wait_for_workers(std::time::Duration::from_millis(50));
            page.runtime.run_workers();
            if page.eval("out.length >= 1") == "true" {
                break;
            }
        }
        assert_eq!(page.eval("out[0]"), "mine=1|none|theirs=2|theirs=2");
        let kept = jar.0.lock().unwrap().clone();
        assert!(kept.contains(&("127.0.0.1".to_owned(), "s=9".to_owned())));
    });
}

#[test]
fn bad_ports_are_blocked_and_stream_creation_ignores_object_prototype() {
    on_page(|| {
        let port = serve();
        let mut page = page_at(port, true);
        page.eval(&format!(
            r#"
            globalThis.out = [];
            (async () => {{
              for (const bad of [0, 22, 6667, 10080]) {{
                try {{
                  await fetch(`http://127.0.0.1:${{bad}}/x`, {{ mode: 'no-cors' }});
                  out.push('allowed-' + bad);
                }} catch (e) {{
                  out.push(e.name + '-' + bad);
                }}
              }}
              try {{
                await fetch('http://127.0.0.1:{port}/to?http://127.0.0.1:25/x');
                out.push('redirect-allowed');
              }} catch (e) {{
                out.push('redirect-' + e.name);
              }}
              for (const prop of ['start', 'type', 'size', 'highWaterMark']) {{
                Object.defineProperty(Object.prototype, prop, {{
                  get() {{ throw new Error('touched ' + prop); }},
                  configurable: true,
                }});
                try {{
                  const r = await fetch('http://127.0.0.1:{port}/open');
                  const text = await r.text();
                  const reqText = await new Request('http://127.0.0.1:{port}/open', {{ method: 'POST', body: 'hi' }}).text();
                  const respText = await new Response('bye').text();
                  const emptyResp = await new Response().text();
                  const emptyReq = await new Request('http://127.0.0.1:{port}/open').text();
                  out.push(prop + ':' + text + ':' + reqText + ':' + respText + ':' + emptyResp.length + ':' + emptyReq.length);
                }} finally {{
                  delete Object.prototype[prop];
                }}
              }}
              Object.prototype.start = c => c.error(new Error('polluted start'));
              try {{
                const text = await (await fetch('http://127.0.0.1:{port}/open')).text();
                out.push('start-fn:' + text);
              }} finally {{
                delete Object.prototype.start;
              }}
            }})();
            "#
        ));
        assert_eq!(
            outcome(&mut page, 10),
            [
                "TypeError-0",
                "TypeError-10080",
                "TypeError-22",
                "TypeError-6667",
                "highWaterMark:open:hi:bye:0:0",
                "redirect-TypeError",
                "size:open:hi:bye:0:0",
                "start-fn:open",
                "start:open:hi:bye:0:0",
                "type:open:hi:bye:0:0",
            ]
        );
    });
}

#[test]
fn a_page_may_not_set_what_only_the_browser_sets_nor_read_set_cookie() {
    on_page(|| {
        let port = serve();
        let mut page = page_at(port, true);
        page.eval(&format!(
            r#"
            globalThis.out = [];
            const names = (headers) => [...headers.keys()].join(',');
            out.push('request ' + names(new Request('/x', {{headers: {{Cookie: 'a=b', Host: 'h', 'Sec-Thing': '1', 'X-Custom': '1'}}}}).headers));
            out.push('no-cors ' + names(new Request('/x', {{mode: 'no-cors', headers: {{'X-Custom': '1', Accept: 'text/html'}}}}).headers));
            out.push('response ' + names(new Response(null, {{headers: {{'Set-Cookie': 'a=b', 'X-A': '1'}}}}).headers));
            out.push('headers ' + names(new Headers({{Cookie: 'a=b'}})));
            fetch('http://127.0.0.1:{port}/cookie', {{headers: {{Cookie: 'forged=1'}}}})
                .then(r => r.text()).then(text => out.push('sent ' + text));
            const xhr = new XMLHttpRequest();
            xhr.open('GET', 'http://127.0.0.1:{port}/cookie');
            xhr.withCredentials = true;
            xhr.send();
            try {{ xhr.withCredentials = false; out.push('changed'); }} catch (e) {{ out.push('xhr ' + e.name); }}
            "#
        ));
        assert_eq!(
            outcome(&mut page, 6),
            [
                "headers cookie",
                "no-cors accept",
                "request x-custom",
                "response x-a",
                "sent none",
                "xhr InvalidStateError",
            ]
        );
    });
}

#[test]
fn fetch_and_xhr_preserve_control_char_header_values_and_strip_whitespace() {
    on_page(|| {
        let port = serve();
        let mut page = page_at(port, true);
        page.eval(&format!(
            r#"
            globalThis.out = [];
            (async () => {{
              const url = 'http://127.0.0.1:{port}/echo-headers';
              const r = await fetch(url, {{
                headers: {{ val1: '\x01', val2: 'x\x1f', val3: '\n', val4: '\rx\t' }}
              }});
              out.push('fetch:' + [1, 2, 3, 4].map(i => encodeURI(r.headers.get('x-request-val' + i))).join(','));
              const xhr = new XMLHttpRequest();
              xhr.open('POST', url);
              xhr.setRequestHeader('val1', '\x01');
              xhr.setRequestHeader('val2', 'x\x1f');
              xhr.setRequestHeader('val3', '\r');
              xhr.setRequestHeader('val4', ' x\n');
              xhr.onload = () => {{
                out.push('xhr:' + [1, 2, 3, 4].map(i => encodeURI(xhr.getResponseHeader('x-request-val' + i))).join(','));
              }};
              xhr.send();
            }})();
            "#
        ));
        assert_eq!(
            outcome(&mut page, 2),
            ["fetch:%01,x%1F,,x", "xhr:%01,x%1F,,x",]
        );
    });
}

#[test]
fn manual_redirect_without_location_is_opaque_and_204_trailing_bytes_do_not_poison_pool() {
    on_page(|| {
        let port = serve();
        // A tiny keep-alive server that sends illegal trailing bytes on 204 responses, as WPT status.py does.
        let ka_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let ka_port = ka_listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut stream in ka_listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    loop {
                        let mut first = String::new();
                        if reader.read_line(&mut first).unwrap_or_default() == 0 {
                            break;
                        }
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or_default() == 0
                                || line == "\r\n"
                            {
                                break;
                            }
                        }
                        if write!(
                            stream,
                            "HTTP/1.1 204 No Content\r\naccess-control-allow-origin: *\r\naccess-control-allow-methods: GET, POST, OPTIONS\r\n\r\nhello-world"
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        let mut page = page_at(port, true);
        page.eval(&format!(
            r#"
            globalThis.out = [];
            (async () => {{
              const m = await fetch('http://127.0.0.1:{port}/redir-no-loc', {{ redirect: 'manual' }});
              out.push('manual:' + m.type + ':' + m.status);
              const f = await fetch('http://127.0.0.1:{port}/redir-no-loc', {{ redirect: 'follow' }});
              out.push('follow:' + f.type + ':' + f.status);
              for (const method of ['GET', 'POST', 'OPTIONS']) {{
                const r = await fetch('http://127.0.0.1:{ka_port}/204', {{ method }});
                out.push(method + ':' + r.status + ':' + (r.body === null) + ':' + (await r.text()).length);
              }}
            }})();
            "#
        ));
        assert_eq!(
            outcome(&mut page, 5),
            [
                "GET:204:true:0",
                "OPTIONS:204:true:0",
                "POST:204:true:0",
                "follow:basic:302",
                "manual:opaqueredirect:0",
            ]
        );
    });
}
