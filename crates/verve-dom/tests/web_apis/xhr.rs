//! `XMLHttpRequest` to the standard (`docs/xhr.md`): its checks, its events in their order, a
//! body that comes in chunks, `abort()`, `timeout`, the response types, and the request body,
//! against a server on the loopback.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::time::Duration;

use crate::common::{Page, on_page};
use verve_dom::Options;

/// Answers one request on `stream`.
///
/// - `/echo`: the method, each header (name lower-cased) and the body, a line each.
/// - `/chunks?<n>`: `n` chunks of `ab`, 80 ms apart, with no length.
/// - `/bytes?<type>&<hex>`: the bytes `hex` as `type` (`-` for no `Content-Type`).
/// - `/split?<hex>,<hex>…`: each `hex` a chunk of its own, 50 ms apart, as `text/plain`.
/// - `/once`: `once`, kept alive, then the connection is closed after 150 ms unread.
/// - `/wire`: the request's header lines as they came, names in their case.
/// - `/auth`: `401`, challenging for `Basic`, until a request carries `Authorization`; then
///   what it carries.
/// - `/asis?<name>`: a head as no strict parser takes it: lines that end in a bare LF (`lf`),
///   cut short by the connection's end (`cut`), or with a NUL in a value (`nul`).
/// - `/slow`: `late` after two seconds.
/// - `/headers`: headers to combine and sort.
#[allow(clippy::too_many_lines)]
fn answer(stream: TcpStream) {
    let mut reader = BufReader::new(stream.try_clone().expect("a second handle"));
    let mut first = String::new();
    reader.read_line(&mut first).unwrap_or_default();
    let mut headers = Vec::new();
    let mut raw = Vec::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or_default() == 0 || line == "\r\n" {
            break;
        }
        raw.push(line.trim_end().to_owned());
        if let Some((name, value)) = line.trim_end().split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
            headers.push(format!("{}: {}", name.to_ascii_lowercase(), value.trim()));
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap_or_default();
    let mut parts = first.split(' ');
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or("/").to_owned();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let mut stream = stream;
    let reply = |stream: &mut TcpStream, head: &str, body: &[u8]| {
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\n{head}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(body);
    };
    match path {
        "/echo" => {
            let text = format!(
                "{method}\n{}\n{}",
                headers.join("\n"),
                String::from_utf8_lossy(&body)
            );
            reply(&mut stream, "content-type: text/plain\r\n", text.as_bytes());
        }
        "/chunks" => {
            let count: usize = query.parse().unwrap_or(3);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
            );
            for _ in 0..count {
                let _ = write!(stream, "2\r\nab\r\n");
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(80));
            }
            let _ = write!(stream, "0\r\n\r\n");
        }
        "/bytes" => {
            let (kind, hex) = query.split_once('&').unwrap_or((query, ""));
            let bytes: Vec<u8> = (0..hex.len() / 2)
                .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex bytes"))
                .collect();
            let kind = kind.replace("%20", " ");
            let head = if kind == "-" {
                String::new()
            } else {
                format!("content-type: {kind}\r\n")
            };
            reply(&mut stream, &head, &bytes);
        }
        "/split" => {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
            );
            for hex in query.split(',') {
                let bytes: Vec<u8> = (0..hex.len() / 2)
                    .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex bytes"))
                    .collect();
                let _ = write!(stream, "{:x}\r\n", bytes.len());
                let _ = stream.write_all(&bytes);
                let _ = write!(stream, "\r\n");
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = write!(stream, "0\r\n\r\n");
        }
        "/once" => {
            // Kept alive by its head, then hung up on without a word.
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 4\r\n\r\nonce"
            );
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(150));
        }
        "/wire" => reply(
            &mut stream,
            "content-type: text/plain\r\n",
            raw.join("\n").as_bytes(),
        ),
        "/auth" => {
            match headers
                .iter()
                .find_map(|h| h.strip_prefix("authorization: "))
            {
                Some(given) => reply(
                    &mut stream,
                    "content-type: text/plain\r\n",
                    given.as_bytes(),
                ),
                None => {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Basic realm=\"t\"\r\ncontent-length: 4\r\nconnection: close\r\n\r\nnope"
                    );
                }
            }
        }
        "/asis" => {
            let head: &[u8] = match query {
                "lf" => b"HTTP/1.1 200 YAY\nfoo-TEST: 1\nheya: , \x0b\x0c, 1\nno colon\nLen: \xe2\x80\xa6\ncontent-length: 2\n\nhi",
                "cut" => b"HTTP/1.0 200 NANA\nCONTENT-LENGTH: 0\n",
                _ => b"HTTP/1.1 200 OK\r\nA: b\0c\r\ncontent-length: 1\r\n\r\nx",
            };
            let _ = stream.write_all(head);
        }
        "/slow" => {
            std::thread::sleep(Duration::from_secs(2));
            reply(&mut stream, "content-type: text/plain\r\n", b"late");
        }
        "/headers" => reply(
            &mut stream,
            "content-type: text/plain\r\nX-B: 1\r\nab: 3\r\na_b: 2\r\nx-b: 4\r\n",
            b"h",
        ),
        "/redirect" => {
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nlocation: {query}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
        "/base.xml" => reply(
            &mut stream,
            "content-type: application/xml\r\nlast-modified: Wed, 21 Oct 2015 07:28:00 GMT\r\n",
            br#"<base xmlns="http://www.w3.org/1999/xhtml" href="https://example.com/"/>"#,
        ),
        "/worker-final.js" => reply(
            &mut stream,
            "content-type: text/javascript\r\n",
            br#"
            onmessage = (e) => {
              importScripts(e.data.cross, e.data.blob);
              const x = new XMLHttpRequest();
              x.open('GET', 'echo', false);
              x.send();
              const ref = x.responseText.split('\n').find((l) => l.startsWith('referer: ')) || '';
              postMessage([location.href, ref, self.crossLoaded, self.blobLoaded].join('|'));
            };
            "#,
        ),
        "/cross-lib.js" => reply(
            &mut stream,
            "content-type: text/javascript\r\n",
            b"self.crossLoaded = 42;",
        ),
        _ => {
            let _ = write!(
                stream,
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    }
}

fn serve() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a loopback port");
    let port = listener.local_addr().expect("its address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    });
    port
}

/// A page at `http://127.0.0.1:<port>/page` that may reach the network, with `out` to fill.
fn page() -> (Page, u16) {
    let port = serve();
    let mut page = Page::new(Options {
        url: format!("http://127.0.0.1:{port}/page"),
        web_security: true,
        ..Options::default()
    });
    page.runtime.set_permissions(verve::Permissions::all());
    page.eval("globalThis.out = []; globalThis.done = false;");
    (page, port)
}

/// Runs the page until its script says `done`, then answers `out`.
fn run(page: &mut Page) -> Vec<String> {
    for _ in 0..800 {
        page.settle();
        page.runtime.run_network_until(None);
        if page.eval("done") == "true" {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let so_far = page.eval("JSON.stringify(out)");
    assert_eq!(page.eval("done"), "true", "{so_far} {}", page.console());
    serde_json::from_str(&page.eval("JSON.stringify(out)")).expect("a list of results")
}

/// Records each event of `x` (and its upload's) as the WPT event-order helper does.
const RECORD: &str = "const record = (x) => {
    x.addEventListener('readystatechange', () => out.push(String(x.readyState)));
    for (const name of ['loadstart', 'progress', 'abort', 'timeout', 'error', 'load', 'loadend']) {
        const note = (e) => out.push((e.target === x ? '' : 'upload.') + e.type + '(' + e.loaded + ',' + e.total + ',' + e.lengthComputable + ')');
        x.addEventListener(name, note);
        x.upload.addEventListener(name, note);
    }
};";

#[test]
fn open_checks_its_method_and_address_and_says_opened_once() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const x = new XMLHttpRequest();
             const name = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };
             x.onreadystatechange = () => out.push('state ' + x.readyState);
             out.push(name(() => x.open('a b', '/echo')));
             out.push(name(() => x.open('TRACE', '/echo')));
             out.push(name(() => x.open('GET', 'http://[')));
             out.push(name(() => x.send()));
             x.open('GET', '/echo');
             x.open('get', '/echo');
             x.timeout = 5;
             out.push(name(() => x.open('GET', '/echo', false)));
             out.push(name(() => new XMLHttpRequest().setRequestHeader('a', 'b')));
             out.push(name(() => x.setRequestHeader('a b', 'c')));
             out.push(name(() => x.setRequestHeader('a', 'c\\r\\nd')));
             out.push(name(() => { x.responseType = 'nonsense'; }) + ' ' + JSON.stringify(x.responseType));
             out.push(String(XMLHttpRequest.DONE) + ' ' + String(x.LOADING));
             out.push(String(x.upload instanceof XMLHttpRequestUpload));
             done = true;",
        );
        assert_eq!(
            run(&mut page),
            [
                "SyntaxError",
                "SecurityError",
                "SyntaxError",
                "InvalidStateError",
                "state 1",
                "InvalidAccessError",
                "InvalidStateError",
                "SyntaxError",
                "SyntaxError",
                "ok \"\"",
                "4 3",
                "true",
            ]
        );
    });
}

#[test]
fn a_request_goes_with_its_method_and_joined_headers_and_without_forbidden_ones() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const x = new XMLHttpRequest();
             x.open('xUnIcOrN', '/echo');
             x.setRequestHeader('X-A', ' 1 ');
             x.setRequestHeader('x-a', '2');
             x.setRequestHeader('Cookie', 'no');
             x.setRequestHeader('Sec-Thing', 'no');
             x.onload = () => {
                const lines = x.responseText.split('\\n');
                out.push(lines[0], ...lines.filter((l) => /^(x-a|cookie|sec-thing)/.test(l)));
                done = true;
             };
             x.send();",
        );
        assert_eq!(run(&mut page), ["xUnIcOrN", "x-a: 1, 2"]);
    });
}

#[test]
fn the_events_come_in_the_standards_order() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(&format!(
            "{RECORD}
             const x = new XMLHttpRequest();
             record(x);
             x.onloadend = () => {{ done = true; }};
             x.open('POST', '/bytes?text/plain&546573742048657265');
             x.send('Test Message');"
        ));
        assert_eq!(
            run(&mut page),
            [
                "1",
                "loadstart(0,0,false)",
                "upload.loadstart(0,12,true)",
                "upload.progress(12,12,true)",
                "upload.load(12,12,true)",
                "upload.loadend(12,12,true)",
                "2",
                "3",
                "progress(9,9,true)",
                "4",
                "load(9,9,true)",
                "loadend(9,9,true)",
            ]
        );
    });
}

#[test]
fn an_empty_body_still_says_its_progress_once() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(&format!(
            "{RECORD}
             const x = new XMLHttpRequest();
             record(x);
             x.onloadend = () => {{ done = true; }};
             x.open('GET', '/bytes?text/plain&');
             x.send();"
        ));
        assert_eq!(
            run(&mut page),
            [
                "1",
                "loadstart(0,0,false)",
                "2",
                "progress(0,0,false)",
                "4",
                "load(0,0,false)",
                "loadend(0,0,false)",
            ]
        );
    });
}

#[test]
fn a_body_in_chunks_is_read_as_it_comes() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const x = new XMLHttpRequest();
             let loading = 0, last = -1, grew = true;
             x.onreadystatechange = () => {
                if (x.readyState === 3) { loading++; out.push('text ' + x.responseText); }
             };
             x.onprogress = (e) => { grew = grew && e.loaded > last; last = e.loaded; };
             x.onload = () => {
                out.push('loading more than once ' + (loading > 1), 'progress grew ' + grew, 'end ' + x.responseText);
                done = true;
             };
             x.open('GET', '/chunks?3');
             x.send();",
        );
        let out = run(&mut page);
        assert_eq!(out[0], "text ab", "{out:?}");
        assert_eq!(
            out[out.len() - 3..],
            [
                "loading more than once true",
                "progress grew true",
                "end ababab"
            ]
        );
    });
}

#[test]
fn abort_while_loading_ends_the_request_and_it_may_be_sent_again() {
    on_page(|| {
        let (mut page, port) = page();
        page.eval(&format!(
            "{RECORD}
             const x = new XMLHttpRequest();
             let aborted = false;
             x.onprogress = () => {{
                if (aborted) return;
                aborted = true;
                record(x);
                x.abort();
                out.push('after abort ' + x.readyState + ' ' + x.status + ' ' + JSON.stringify(x.responseText));
                x.open('GET', '/echo?again');
                x.onprogress = null;
                x.onload = () => {{ out.push('again ' + x.responseURL); done = true; }};
                x.send();
             }};
             x.open('GET', '/chunks?6');
             x.send();"
        ));
        let out = run(&mut page);
        let again = format!("again http://127.0.0.1:{port}/echo?again");
        assert!(out.contains(&again), "{out:?}");
        assert_eq!(
            out[..5],
            [
                "4",
                "abort(0,0,false)",
                "loadend(0,0,false)",
                "after abort 0 0 \"\"",
                "1",
            ]
        );
    });
}

#[test]
fn a_timeout_ends_the_request_with_a_timeout_event() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(&format!(
            "{RECORD}
             const x = new XMLHttpRequest();
             record(x);
             x.onloadend = () => {{ out.push('status ' + x.status); done = true; }};
             x.open('GET', '/slow');
             x.timeout = 100;
             x.send();"
        ));
        assert_eq!(
            run(&mut page),
            [
                "1",
                "loadstart(0,0,false)",
                "4",
                "timeout(0,0,false)",
                "loadend(0,0,false)",
                "status 0",
            ]
        );
    });
}

#[test]
fn the_response_is_the_type_asked_for_and_text_is_decoded_by_its_charset() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const get = (url, type, before) => new Promise((resolve) => {
                const x = new XMLHttpRequest();
                x.open('GET', url);
                if (type) x.responseType = type;
                if (before) before(x);
                x.onloadend = () => resolve(x);
                x.send();
             });
             (async () => {
                // {\"a\":1}
                let x = await get('/bytes?application/json&7b2261223a317d', 'json');
                out.push('json ' + x.response.a);
                try { x.responseText; } catch (e) { out.push('responseText ' + e.name); }
                x = await get('/bytes?application/json&7b2261', 'json');
                out.push('bad json ' + x.response);
                x = await get('/bytes?text/plain&616263', 'arraybuffer');
                out.push('arraybuffer ' + x.response.byteLength + ' ' + (x.response === x.response));
                x = await get('/bytes?text/plain;charset=utf-8&616263', 'blob');
                out.push('blob ' + x.response.size + ' ' + x.response.type);
                // <title>t</title>
                x = await get('/bytes?text/html&3c7469746c653e743c2f7469746c653e', 'document');
                out.push('document ' + x.response.title + ' ' + (x.responseXML === x.response));
                x = await get('/bytes?text/html&3c7469746c653e743c2f7469746c653e');
                out.push('html as text ' + x.responseXML);
                // <root><a>1</a></root>
                x = await get('/bytes?application/xml&3c726f6f743e3c613e313c2f613e3c2f726f6f743e');
                out.push('xml ' + x.responseXML.documentElement.nodeName.toLowerCase());
                // <!DOCTYPE html><html><p></p></html>, as XML
                x = await get('/bytes?text/html&3c21444f43545950452068746d6c3e3c68746d6c3e3c703e3c2f703e3c2f68746d6c3e', '', (x) => x.overrideMimeType('text/xml'));
                out.push('doctype ' + x.responseXML.querySelector('p').nodeName.toLowerCase());
                // <root><a></root>
                x = await get('/bytes?text/xml&3c726f6f743e3c613e3c2f726f6f743e');
                out.push('bad xml ' + x.responseXML);
                x = await get('/bytes?text/plain;charset=windows-1252&e9');
                out.push('latin ' + x.responseText);
                x = await get('/bytes?text/plain&e9', '', (x) => x.overrideMimeType('text/plain;charset=windows-1252'));
                out.push('overridden ' + x.responseText);
                x = await get('/bytes?text/plain;charset=windows-1252&efbbbf50');
                out.push('bom ' + x.responseText);
                done = true;
             })();",
        );
        assert_eq!(
            run(&mut page),
            [
                "json 1",
                "responseText InvalidStateError",
                "bad json null",
                "arraybuffer 3 true",
                "blob 3 text/plain;charset=utf-8",
                "document t true",
                "html as text null",
                "xml root",
                "doctype p",
                "bad xml null",
                "latin é",
                "overridden é",
                "bom P",
            ]
        );
    });
}

#[test]
fn response_headers_are_lower_cased_joined_and_sorted() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const x = new XMLHttpRequest();
             x.onload = () => {
                out.push(...x.getAllResponseHeaders().split('\\r\\n'));
                out.push('x-b ' + x.getResponseHeader('X-b'), 'none ' + x.getResponseHeader('none'));
                done = true;
             };
             x.open('GET', '/headers');
             x.send();",
        );
        assert_eq!(
            run(&mut page),
            [
                "ab: 3",
                "a_b: 2",
                "connection: close",
                "content-length: 1",
                "content-type: text/plain",
                "x-b: 1, 4",
                "",
                "x-b 1, 4",
                "none null",
            ]
        );
    });
}

#[test]
fn a_body_goes_with_the_content_type_the_standard_gives_it() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const post = (body, type) => new Promise((resolve) => {
                const x = new XMLHttpRequest();
                x.open('POST', '/echo');
                if (type) x.setRequestHeader('Content-Type', type);
                x.onload = () => {
                    const lines = x.responseText.split('\\n');
                    resolve(lines.filter((l) => l.startsWith('content-type')).join() + ' | ' + lines[lines.length - 1]);
                };
                x.send(body);
             });
             (async () => {
                out.push(await post('a'));
                out.push(await post('a', 'text/plain;charset=latin1'));
                out.push(await post('a', 'text/x-thing'));
                out.push(await post(new URLSearchParams('b=1')));
                out.push(await post(new Blob(['c'], { type: 'text/x-c' })));
                const doc = new DOMParser().parseFromString('<p>d</p>', 'text/html');
                out.push((await post(doc)).split(' | ')[0]);
                try { new XMLHttpRequest().send(new Uint8Array(new SharedArrayBuffer(1))); } catch (e) { out.push(e.name); }
                done = true;
             })();",
        );
        assert_eq!(
            run(&mut page),
            [
                "content-type: text/plain;charset=UTF-8 | a",
                "content-type: text/plain;charset=UTF-8 | a",
                "content-type: text/x-thing | a",
                "content-type: application/x-www-form-urlencoded;charset=UTF-8 | b=1",
                "content-type: text/x-c | c",
                "content-type: text/html;charset=UTF-8",
                "TypeError",
            ]
        );
    });
}

#[test]
fn a_byte_order_mark_split_across_chunks_still_says_the_encoding() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const get = (chunks) => new Promise((resolve) => {
                const x = new XMLHttpRequest();
                x.open('GET', '/split?' + chunks);
                x.onloadend = () => resolve(x.status + ' ' + JSON.stringify(x.responseText));
                x.send();
             });
             (async () => {
                out.push(await get('ef,bbbf50'));
                out.push(await get('ff,fe5000'));
                out.push(await get('50,efbbbf'));
                done = true;
             })();",
        );
        assert_eq!(
            run(&mut page),
            ["200 \"P\"", "200 \"P\"", "200 \"P\u{feff}\""]
        );
    });
}

#[test]
fn a_synchronous_request_waits_in_send_and_fires_only_its_end() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(&format!(
            "{RECORD}
             const x = new XMLHttpRequest();
             record(x);
             Promise.resolve().then(() => out.push('microtask'));
             setTimeout(() => out.push('timer'), 0);
             x.open('POST', '/bytes?text/plain&546573742048657265', false);
             x.send('Test Message');
             out.push('sent ' + x.readyState + ' ' + x.status + ' ' + x.responseText);
             setTimeout(() => {{ done = true; }}, 10);"
        ));
        assert_eq!(
            run(&mut page),
            [
                "1",
                "4",
                "load(9,9,true)",
                "loadend(9,9,true)",
                "sent 4 200 Test Here",
                "microtask",
                "timer",
            ]
        );
    });
}

#[test]
fn a_synchronous_request_holds_what_the_page_started_before_it() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const a = new XMLHttpRequest();
             let last = 0;
             a.onreadystatechange = () => {
                if (a.readyState !== last) out.push('async ' + a.readyState);
                last = a.readyState;
             };
             a.onloadend = () => { done = true; };
             a.open('GET', '/chunks?2');
             a.send();
             const s = new XMLHttpRequest();
             s.onreadystatechange = () => out.push('sync ' + s.readyState);
             s.open('GET', '/chunks?3', false);
             s.send();
             out.push('sync ' + s.responseText);",
        );
        assert_eq!(
            run(&mut page),
            [
                "async 1",
                "sync 1",
                "sync 4",
                "sync ababab",
                "async 2",
                "async 3",
                "async 4"
            ]
        );
    });
}

#[test]
fn a_synchronous_request_that_fails_throws_a_network_error() {
    on_page(|| {
        let (mut page, port) = page();
        page.eval(&format!(
            "{RECORD}
             const fail = (url, method) => {{
                const x = new XMLHttpRequest();
                x.open(method || 'GET', url, false);
                record(x);
                try {{ x.send('Test Message'); out.push('sent'); }}
                catch (e) {{ out.push(e.name + ' ' + x.readyState + ' ' + x.status); }}
             }};
             fail('http://127.0.0.1:1/');
             fail('http://localhost:{port}/echo');
             done = true;"
        ));
        assert_eq!(run(&mut page), ["NetworkError 4 0", "NetworkError 4 0"]);
    });
}

#[test]
fn a_request_on_a_kept_connection_the_server_closed_is_sent_again() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "(async () => {
                for (let i = 0; i < 2; i++) {
                    const r = await fetch('/once').then((r) => r.text(), (e) => e.message);
                    out.push(r);
                }
                done = true;
             })();",
        );
        assert_eq!(run(&mut page), ["once", "once"]);
    });
}

#[test]
fn a_page_sends_its_header_names_as_given_and_its_user_agent() {
    on_page(|| {
        let (mut page, port) = page();
        page.eval(
            "const x = new XMLHttpRequest();
             x.open('GET', '/wire');
             x.setRequestHeader('X-Given-Case', 'v');
             x.setRequestHeader('x-given-case', 'w');
             x.setRequestHeader('X-Empty', '');
             x.setRequestHeader('x-empty', '');
             x.onload = () => {
                const lines = x.responseText.split('\\n');
                out.push(...lines.filter((l) => /^(x-given|x-empty|accept:|referer)/i.test(l)).map(JSON.stringify));
                out.push(String(lines.includes('User-Agent: ' + navigator.userAgent)));
                done = true;
             };
             x.send();",
        );
        let referer = format!("\"Referer: http://127.0.0.1:{port}/page\"");
        assert_eq!(
            run(&mut page),
            [
                "\"X-Given-Case: v, w\"",
                "\"X-Empty: ,\"",
                referer.as_str(),
                "\"Accept: */*\"",
                "true"
            ]
        );
    });
}

#[test]
fn a_response_head_is_read_as_chromium_reads_one() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const get = (what) => new Promise((resolve) => {
                const x = new XMLHttpRequest();
                x.open('GET', '/asis?' + what);
                x.onloadend = () => resolve(x);
                x.send();
             });
             (async () => {
                let x = await get('lf');
                out.push(x.status + ' ' + x.statusText + ' ' + x.responseText);
                out.push(JSON.stringify(x.getAllResponseHeaders()));
                x = await get('cut');
                out.push(x.status + ' ' + x.statusText + ' ' + x.getResponseHeader('content-length'));
                x = await get('nul');
                out.push(String(x.status));
                done = true;
             })();",
        );
        assert_eq!(
            run(&mut page),
            [
                "200 YAY hi",
                "\"content-length: 2\\r\\nfoo-test: 1\\r\\nheya: , \\u000b\\f, 1\\r\\nlen: \u{e2}\u{80}\u{a6}\\r\\n\"",
                "200 NANA 0",
                "0",
            ]
        );
    });
}

#[test]
fn data_and_blob_addresses_answer_as_the_standard_says() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const get = (url, range) => new Promise((resolve) => {
                const x = new XMLHttpRequest();
                x.open('GET', url);
                if (range !== undefined) x.setRequestHeader('Range', range);
                x.onloadend = () => resolve(x.status + ' ' + JSON.stringify(x.getAllResponseHeaders()) + ' ' + x.responseText);
                x.send();
             });
             (async () => {
                out.push(await get('data:,a%20b'));
                out.push(await get('data:;base64,SGVsbG8=='));
                const url = URL.createObjectURL(new Blob(['Hello, World!'], { type: 'text/x-hi' }));
                out.push(await get(url));
                out.push(await get(url, 'bytes=-6'));
                out.push(await get(url, 'bytes=13-'));
                done = true;
             })();",
        );
        assert_eq!(
            run(&mut page),
            [
                "200 \"content-type: text/plain;charset=US-ASCII\\r\\n\" a b",
                "0 \"\" ",
                "200 \"content-length: 13\\r\\ncontent-type: text/x-hi\\r\\n\" Hello, World!",
                "206 \"content-length: 6\\r\\ncontent-range: bytes 7-12/13\\r\\ncontent-type: text/x-hi\\r\\n\" World!",
                "0 \"\" ",
            ]
        );
    });
}

#[test]
fn a_challenge_is_answered_with_the_credentials_open_was_given_and_they_are_kept() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const get = (user, password) => {
                const x = new XMLHttpRequest();
                x.open('GET', '/auth', false, user, password);
                x.send();
                out.push(x.status + ' ' + x.responseText + ' ' + x.responseURL.includes('@'));
             };
             get();
             get('us er', 'p:ss');
             get();
             done = true;",
        );
        assert_eq!(
            run(&mut page),
            [
                "401 nope false",
                "200 Basic dXMgZXI6cDpzcw== false",
                "200 Basic dXMgZXI6cDpzcw== false",
            ]
        );
    });
}

#[test]
fn webidl_checks_arguments_and_progress_init() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const name = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };
             const x = new XMLHttpRequest();
             out.push(name(() => x.open('GET')));
             x.open('POST', '/echo');
             out.push(name(() => x.setRequestHeader('x-test')));
             out.push(name(() => x.getResponseHeader()));
             const e = new ProgressEvent(null, { lengthComputable: 'hah', loaded: '2' });
             out.push(e.type + ' ' + e.lengthComputable + ' ' + e.loaded + ' ' + e.total);
             out.push(name(() => new ProgressEvent('p', { loaded: NaN })));
             const d = Object.getOwnPropertyDescriptor(ProgressEvent.prototype, 'loaded');
             const m = Object.getOwnPropertyDescriptor(EventTarget.prototype, 'addEventListener');
             out.push(d.enumerable + ' ' + d.configurable + ' ' + m.enumerable + ' ' + m.writable);
             done = true;",
        );
        assert_eq!(
            run(&mut page),
            [
                "TypeError",
                "TypeError",
                "TypeError",
                "null true 2 0",
                "TypeError",
                "true true true true",
            ]
        );
    });
}

#[test]
fn a_lone_surrogate_goes_as_the_replacement_character() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const doc = document.implementation.createHTMLDocument('');
             doc.body.textContent = 'a\\uD800b';
             const x = new XMLHttpRequest();
             x.open('POST', '/echo');
             x.onload = () => {
                const y = new XMLHttpRequest();
                y.open('POST', '/echo');
                y.onload = () => {
                    out.push(x.responseText.includes('a\\uFFFDb') + ' ' + y.responseText.endsWith('c\\uFFFDd'));
                    done = true;
                };
                y.send('c\\uDC00d');
             };
             x.send(doc);",
        );
        assert_eq!(run(&mut page), ["true true"]);
    });
}

#[test]
fn what_a_listener_or_a_timer_throws_is_heard_by_the_window() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const thrown = new Error('oh no');
             let heard = 0;
             window.addEventListener('error', (e) => {
                out.push(e.constructor.name + ' ' + (e.error === thrown) + ' ' + e.message);
                e.preventDefault();
                if (++heard === 1) throw new Error('in the listener');
                if (heard === 2) done = true;
             });
             const x = new XMLHttpRequest();
             x.onload = () => { setTimeout(() => { throw thrown; }); throw thrown; };
             x.open('GET', '/echo');
             x.send();",
        );
        assert_eq!(
            run(&mut page),
            [
                "ErrorEvent true Uncaught Error: oh no",
                "ErrorEvent true Uncaught Error: oh no",
            ]
        );
        assert!(
            page.console().contains("in the listener"),
            "{}",
            page.console()
        );
        assert!(!page.console().contains("oh no"), "{}", page.console());
    });
}

#[test]
fn the_window_stopping_aborts_its_requests_under_way() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(&format!(
            "{RECORD}
             const x = new XMLHttpRequest();
             x.open('GET', '/slow');
             x.send();
             record(x);
             let inside = true;
             x.onabort = () => out.push('inside ' + inside + ' ' + x.status + ' ' + x.readyState);
             x.onloadend = () => {{ done = true; }};
             window.stop();
             inside = false;
             new XMLHttpRequest().abort();"
        ));
        assert_eq!(
            run(&mut page),
            [
                "4",
                "abort(0,0,false)",
                "inside false 0 4",
                "loadend(0,0,false)",
            ]
        );
    });
}

#[test]
fn a_file_reader_reads_a_blob_in_each_of_its_four_ways() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const name = (f) => { try { f(); return 'ok'; } catch (e) { return e.name; } };
             const blob = new Blob(['\\uFEFFh\\u00e9'], { type: 'text/plain' });
             const reads = [
                ['readAsText', blob], ['readAsArrayBuffer', blob], ['readAsBinaryString', new Blob(['\\u00e9'])],
                ['readAsDataURL', new Blob(['hi'])], ['readAsText', new Blob([new Uint8Array([0xe9])]), 'latin1'],
             ];
             const next = () => {
                const read = reads.shift();
                if (!read) {
                    const r = new FileReader();
                    r.onabort = () => out.push('abort ' + r.readyState + ' ' + r.result);
                    r.onload = () => out.push('load after abort');
                    r.onloadend = () => { out.push('loadend ' + r.readyState); done = true; };
                    r.readAsText(blob);
                    out.push(name(() => r.readAsText(blob)) + ' ' + r.readyState);
                    r.abort();
                    return;
                }
                const r = new FileReader();
                const events = [];
                for (const kind of ['loadstart', 'progress', 'load', 'loadend']) {
                    r.addEventListener(kind, (e) => events.push(kind + ':' + e.loaded));
                }
                r.onloadend = () => {
                    const result = r.result instanceof ArrayBuffer ? 'buffer ' + r.result.byteLength : JSON.stringify(r.result);
                    out.push(read[0] + ' ' + result + ' ' + events.join(','));
                    next();
                };
                r[read[0]](read[1], read[2]);
                events.push('sync ' + r.readyState);
             };
             out.push(name(() => new FileReader().readAsText('x')) + ' ' + FileReader.DONE);
             next();",
        );
        assert_eq!(
            run(&mut page),
            [
                "TypeError 2",
                "readAsText \"hé\" sync 1,loadstart:0,progress:6,load:6,loadend:6",
                "readAsArrayBuffer buffer 6 sync 1,loadstart:0,progress:6,load:6,loadend:6",
                "readAsBinaryString \"Ã©\" sync 1,loadstart:0,progress:2,load:2,loadend:2",
                "readAsDataURL \"data:application/octet-stream;base64,aGk=\" sync 1,loadstart:0,progress:2,load:2,loadend:2",
                "readAsText \"é\" sync 1,loadstart:0,progress:1,load:1,loadend:1",
                "InvalidStateError 1",
                "abort 2 null",
                "loadend 2",
            ]
        );
    });
}

#[test]
fn a_request_of_a_frame_that_is_gone_is_refused_and_its_answer_unheard() {
    on_page(|| {
        let (mut page, _) = page();
        page.eval(
            "const name = (f) => { try { f(); return 'ok'; } catch (e) { return e.name + ' ' + (e instanceof frame.DOMException); } };
             const make = () => { const f = document.createElement('iframe'); document.body.append(f); return f; };
             let iframe = make();
             var frame = iframe.contentWindow;
             const a = new frame.XMLHttpRequest();
             const b = new frame.XMLHttpRequest();
             b.open('GET', '/echo');
             const c = new frame.XMLHttpRequest();
             c.open('GET', '/slow');
             c.send();
             c.onerror = () => out.push('error ' + c.readyState + ' ' + c.status + ' ' + JSON.stringify(c.responseText));
             c.onloadend = () => { done = true; };
             iframe.remove();
             out.push(name(() => a.open('GET', '/echo')));
             out.push(name(() => b.send()));
             const own = new XMLHttpRequest();
             out.push(name(() => own.open('GET', '/echo')));",
        );
        assert_eq!(
            run(&mut page),
            [
                "InvalidStateError true",
                "InvalidStateError true",
                "ok",
                "error 4 0 \"\"",
            ]
        );
    });
}

#[test]
fn a_frame_sent_to_a_javascript_address_runs_it_in_its_window() {
    on_page(|| {
        let (mut page, port) = page();
        page.eval(
            "const iframe = document.createElement('iframe');
             document.body.append(iframe);
             iframe.src = \"javascript:var x = new XMLHttpRequest(); x.open('GET', 'echo?%20q', false); x.send(); parent.out.push((window !== parent) + ' ' + x.responseURL); '<p>made</p>'\";
             out.push('after ' + out.length);
             setTimeout(function wait() {
                if (iframe.contentDocument.body.innerHTML !== '<p>made</p>') return setTimeout(wait, 5);
                out.push(iframe.contentDocument.URL);
                done = true;
             });",
        );
        assert_eq!(
            run(&mut page),
            [
                "after 0".to_owned(),
                format!("true http://127.0.0.1:{port}/echo?%20q"),
                "about:blank".to_owned(),
            ]
        );
    });
}

#[test]
fn a_worker_has_its_own_requests_and_sends_them_from_its_origin() {
    on_page(|| {
        let (mut page, port) = page();
        verve::map_host("worker-cross.test", Ipv4Addr::LOCALHOST.into());
        page.runtime
            .set_worker_permissions(verve::Permissions::all());
        page.eval(&format!(
            "const body = `
               const out = [self instanceof DedicatedWorkerGlobalScope, location.href.startsWith('blob:'),
                            'responseXML' in XMLHttpRequest.prototype];
               importScripts('data:text/javascript,self.imported%20%3D%201');
               out.push(self.imported);
               const x = new XMLHttpRequest();
               x.open('GET', 'http://127.0.0.1:{port}/echo', false);
               x.timeout = 5000;
               x.responseType = 'document';
               out.push(x.responseType);
               x.send();
               out.push(x.status, x.responseText.split(String.fromCharCode(10))[0]);
               const cross = new XMLHttpRequest();
               cross.open('GET', 'http://worker-cross.test:{port}/echo', false);
               try {{ cross.send(); out.push('read'); }} catch (e) {{ out.push(e.name); }}
               const late = new XMLHttpRequest();
               late.open('GET', 'http://127.0.0.1:{port}/chunks?2');
               Promise.all([
                 fetch('http://worker-cross.test:{port}/echo', {{ mode: 'no-cors' }}).then((r) => r.type),
                 new Promise((done) => {{ late.onloadend = () => done(late.responseText); late.send(); }}),
               ]).then((rest) => postMessage(out.concat(rest).map(String)));
             `;
             const w = new Worker(URL.createObjectURL(new Blob([body])));
             w.onmessage = (e) => {{ out.push(...e.data); done = true; }};"
        ));
        // The page hears its worker on its beat.
        for _ in 0..200 {
            page.runtime.wait_for_workers(Duration::from_millis(50));
            page.runtime.run_workers();
            if page.eval("done") == "true" {
                break;
            }
        }
        assert_eq!(
            run(&mut page),
            [
                "true",
                "true",
                "false",
                "1",
                "",
                "200",
                "GET",
                "NetworkError",
                "opaque",
                "abab"
            ]
        );
    });
}

#[test]
fn response_xml_exposes_url_base_all_cookie_and_last_modified() {
    on_page(|| {
        let (mut page, port) = page();
        page.eval(&format!(
            r#"
            const x = new XMLHttpRequest();
            x.open('GET', 'http://127.0.0.1:{port}/redirect?/base.xml', false);
            x.send();
            const doc = x.responseXML;
            const before = doc.baseURI;
            doc.documentElement.remove();
            const afterRemove = doc.baseURI;
            const b = document.createElement('base');
            b.href = 'https://elsewhere.example/';
            doc.appendChild(b);
            const afterBase = doc.baseURI;
            doc.cookie = 'a=1';
            const lm = doc.lastModified;
            const m = /^(\d\d)\/(\d\d)\/(\d{{4}}) (\d\d):(\d\d):(\d\d)$/.exec(lm);
            const parsedMs = new Date(+m[3], +m[1] - 1, +m[2], +m[4], +m[5], +m[6]).getTime();
            const headerMs = new Date(x.getResponseHeader('Last-Modified')).getTime();
            out.push(
              doc.URL,
              doc.documentURI,
              doc.domain,
              before,
              afterRemove,
              afterBase,
              String(Object.getPrototypeOf(doc.all) === HTMLAllCollection.prototype),
              doc.cookie,
              String(doc.location),
              String(parsedMs === headerMs),
            );
            done = true;
            "#
        ));
        let final_url = format!("http://127.0.0.1:{port}/base.xml");
        assert_eq!(
            run(&mut page),
            [
                final_url.clone(),
                final_url.clone(),
                "127.0.0.1".to_owned(),
                "https://example.com/".to_owned(),
                final_url,
                "https://elsewhere.example/".to_owned(),
                "true".to_owned(),
                "".to_owned(),
                "null".to_owned(),
                "true".to_owned(),
            ]
        );
    });
}

#[test]
fn redirected_worker_updates_referer_and_imports_cross_origin_and_blob_scripts() {
    on_page(|| {
        let (mut page, port) = page();
        verve::map_host("worker-import.test", Ipv4Addr::LOCALHOST.into());
        page.runtime
            .set_worker_permissions(verve::Permissions::all());
        page.document.load_html(
            &mut page.runtime,
            &format!("http://127.0.0.1:{port}/page"),
            "<!doctype html><body></body>",
        );
        page.settle();
        page.eval(&format!(
            r#"
            const blobUrl = URL.createObjectURL(new Blob(['self.blobLoaded = 99;'], {{ type: 'text/javascript' }}));
            const w = new Worker('/redirect?/worker-final.js');
            w.onmessage = (e) => {{ out.push(e.data); done = true; }};
            w.postMessage({{ cross: 'http://worker-import.test:{port}/cross-lib.js', blob: blobUrl }});
            "#
        ));
        for _ in 0..200 {
            page.runtime.run_network_until(None);
            page.document.pump_loads(&mut page.runtime);
            page.runtime.wait_for_workers(Duration::from_millis(50));
            page.runtime.run_workers();
            page.document.pump_loads(&mut page.runtime);
            if page.eval("done") == "true" {
                break;
            }
        }
        let final_url = format!("http://127.0.0.1:{port}/worker-final.js");
        assert_eq!(
            page.eval("out[0]"),
            format!("{final_url}|referer: {final_url}|42|99")
        );
    });
}

#[test]
fn xhr_upload_and_arraybuffer_response_keep_heap_clean_under_gc() {
    on_page(|| {
        let (mut page, port) = page();
        let fallback_before = boa_engine::object::fallback_heap_allocated_bytes();
        page.eval(&format!(
            r#"
            globalThis.__xhr = new XMLHttpRequest();
            globalThis.__xhr.open('GET', 'http://127.0.0.1:{port}/echo?hello', true);
            globalThis.__xhr.responseType = 'arraybuffer';
            globalThis.__xhr.onload = () => {{
                out.push(String(globalThis.__xhr.upload instanceof XMLHttpRequestUpload));
                out.push(String(globalThis.__xhr.response instanceof ArrayBuffer));
                out.push(String(globalThis.__xhr.response.byteLength));
                done = true;
            }};
            "#
        ));
        assert_eq!(
            boa_engine::object::fallback_heap_allocated_bytes(),
            fallback_before,
            "XMLHttpRequest construction must allocate shapes in the Context heap, not the fallback heap"
        );
        // Promote `XMLHttpRequest` and its `XhrData` cell into the old generation before
        // storing a freshly allocated nursery `ArrayBuffer` into `Xhr::object`.
        page.runtime.context().collect_gc();
        page.eval("globalThis.__xhr.send();");
        let got = run(&mut page);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], "true");
        assert_eq!(got[1], "true");
        let byte_len: usize = got[2].parse().expect("numeric byteLength");
        assert!(byte_len > 0, "expected non-empty ArrayBuffer response");
        assert!(
            page.runtime.context().heap_mut().verify(&[]).is_ok(),
            "heap verification must pass after writing nursery ArrayBuffer into old-gen XhrData"
        );
        page.runtime.context().collect_heap_auto();
        page.runtime.context().collect_gc();
        assert!(
            page.runtime.context().heap_mut().verify(&[]).is_ok(),
            "heap verification must pass after minor and full GC"
        );
        assert_eq!(
            page.eval("String(globalThis.__xhr.response.byteLength)"),
            byte_len.to_string()
        );
    });
}
