//! A worker script at the host's own address, fetched through `set_worker_host`: the address
//! resolved against the document the host names (never the page's own `location`, which a script
//! can replace), a script of another origin refused at once, the thread started when the script
//! arrives (messages posted before wait for it, in order), an `error` event when it never comes,
//! and no thread for a worker terminated first.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use verve::{FetchedWorkerScript, Runtime, WorkerHost, WorkerScript, WorkerScriptKind};

type Pending = Rc<RefCell<Vec<(String, WorkerScriptKind, WorkerScript)>>>;

/// The origin of an address as a host with the standard schemes `app`, `http` and `https` says
/// it: a scheme and a host in lower case, and `null` for any other address.
fn origin(url: &url::Url) -> String {
    match (url.scheme(), url.host_str()) {
        (scheme @ ("app" | "http" | "https"), Some(host)) => {
            let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
            format!("{scheme}://{}{port}", host.to_ascii_lowercase())
        }
        _ => "null".to_owned(),
    }
}

fn realm_at(document: &str) -> (Runtime, Pending) {
    let pending: Pending = Rc::default();
    let mut rt = Runtime::new();
    let held = Rc::clone(&pending);
    let document = url::Url::parse(document).unwrap();
    rt.set_worker_host(Some(WorkerHost {
        document: Rc::new(move || Some(document.clone())),
        origin: Rc::new(origin),
        source: Rc::new(move |url, kind, done| {
            held.borrow_mut().push((url.to_string(), kind, done));
        }),
    }));
    rt.eval("globalThis.heard = [];").unwrap();
    (rt, pending)
}

fn realm() -> (Runtime, Pending) {
    realm_at("app://host/dir/index.html")
}

fn js(rt: &mut Runtime, source: &str) -> String {
    let value = rt.eval(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    verve::print(&value)
}

fn beat(rt: &mut Runtime, until: &str) {
    for _ in 0..50 {
        rt.wait_for_workers(Duration::from_millis(100));
        rt.run_workers();
        if js(rt, until) == "true" {
            return;
        }
    }
    panic!("not true: {until}");
}

#[test]
fn a_relative_script_is_fetched_and_the_early_messages_arrive_in_order() {
    let (mut rt, pending) = realm();
    js(
        &mut rt,
        "globalThis.w = new Worker('w.js'); w.onmessage = (e) => heard.push(e.data);
         w.postMessage(1); w.postMessage(2); w.postMessage(3);",
    );
    let (url, _, done) = pending.borrow_mut().pop().unwrap();
    assert_eq!(url, "app://host/dir/w.js");
    done(Ok("onmessage = (e) => postMessage(e.data);"
        .to_owned()
        .into()));
    beat(&mut rt, "heard.length == 3");
    assert_eq!(js(&mut rt, "heard.join()"), "1,2,3");
}

#[test]
fn the_page_cannot_move_the_documents_address_by_replacing_its_location() {
    let (mut rt, pending) = realm();
    js(
        &mut rt,
        "globalThis.location = { href: 'http://other.test/x/index.html' }; new Worker('w.js');",
    );
    let (url, _, _) = pending.borrow_mut().pop().unwrap();
    assert_eq!(url, "app://host/dir/w.js");
    let out = js(
        &mut rt,
        "try { new Worker('http://other.test/w.js'); 'no' } catch (e) { e.name }",
    );
    assert_eq!(out, "SecurityError");
}

#[test]
fn a_script_of_another_origin_throws_a_security_error_at_once() {
    let (mut rt, pending) = realm();
    let out = js(
        &mut rt,
        "try { new Worker('http://other.test/w.js'); 'no' } catch (e) { e.name + ': ' + e.message }",
    );
    assert_eq!(
        out,
        "SecurityError: Failed to construct 'Worker': Script at 'http://other.test/w.js' cannot be accessed from origin 'app://host'."
    );
    assert!(pending.borrow().is_empty());
}

#[test]
fn the_host_decides_which_addresses_have_the_same_origin() {
    let (mut rt, pending) = realm_at("app://Host/index.html");
    // The host says `app://host` for both spellings of the host, as Chromium's standard schemes do.
    js(&mut rt, "new Worker('app://HOST/w.js');");
    assert_eq!(pending.borrow().len(), 1);
    // An origin the host calls `null` is no origin the page's worker may come from.
    let (mut rt, pending) = realm_at("zzz://h/index.html");
    let out = js(
        &mut rt,
        "try { new Worker('zzz://h/w.js'); 'no' } catch (e) { e.name + ': ' + e.message }",
    );
    assert_eq!(
        out,
        "SecurityError: Failed to construct 'Worker': Script at 'zzz://h/w.js' cannot be accessed from origin 'null'."
    );
    assert!(pending.borrow().is_empty());
}

#[test]
fn a_data_script_is_read_here_whatever_the_origin() {
    let (mut rt, pending) = realm_at("zzz://h/index.html");
    js(
        &mut rt,
        "globalThis.w = new Worker('data:text/javascript,postMessage(7)'); w.onmessage = (e) => heard.push(e.data);",
    );
    beat(&mut rt, "heard.length == 1");
    assert_eq!(js(&mut rt, "heard[0]"), "7");
    assert!(pending.borrow().is_empty());
}

#[test]
fn a_script_that_does_not_come_fires_an_error_event_at_the_worker_and_nothing_runs() {
    let (mut rt, pending) = realm();
    js(
        &mut rt,
        "globalThis.w = new Worker('/gone.js');
         w.onerror = (e) => heard.push([e.type, e.constructor.name, e.target === w, e.currentTarget === w, e.isTrusted].join());",
    );
    let (_, _, done) = pending.borrow_mut().pop().unwrap();
    done(Err("404".to_owned()));
    beat(&mut rt, "heard.length == 1");
    assert_eq!(js(&mut rt, "heard[0]"), "error,Event,true,true,true");
}

#[test]
fn removing_an_error_listener_removes_it_and_leaves_a_message_listener_of_the_same_function() {
    let (mut rt, pending) = realm();
    js(
        &mut rt,
        "globalThis.w = new Worker('/gone.js');
         const f = (e) => heard.push(e.type);
         w.addEventListener('error', f); w.addEventListener('message', f);
         w.removeEventListener('error', f);
         w.addEventListener('error', () => heard.push('other'));",
    );
    let (_, _, done) = pending.borrow_mut().pop().unwrap();
    done(Err("404".to_owned()));
    beat(&mut rt, "heard.length == 1");
    assert_eq!(js(&mut rt, "heard.join()"), "other");
    // The message listener is still there: a message reaches it.
    let (mut rt, pending) = realm();
    js(
        &mut rt,
        "globalThis.w = new Worker('w.js');
         const f = (e) => heard.push(e.type);
         w.addEventListener('message', f); w.addEventListener('error', f);
         w.removeEventListener('error', f); w.postMessage(1);",
    );
    let (_, _, done) = pending.borrow_mut().pop().unwrap();
    done(Ok("onmessage = () => postMessage(2);".to_owned().into()));
    beat(&mut rt, "heard.length == 1");
    assert_eq!(js(&mut rt, "heard.join()"), "message");
}

#[test]
fn a_worker_terminated_before_its_script_arrives_never_starts() {
    let (mut rt, pending) = realm();
    js(
        &mut rt,
        "globalThis.w = new Worker('w.js'); w.onmessage = (e) => heard.push(e.data); w.terminate();",
    );
    let (_, _, done) = pending.borrow_mut().pop().unwrap();
    done(Ok("postMessage('started');".to_owned().into()));
    std::thread::sleep(Duration::from_millis(300));
    rt.run_workers();
    assert_eq!(js(&mut rt, "heard.length"), "0");
}

#[test]
fn a_module_worker_at_a_host_address_loads_static_and_dynamic_same_origin_imports() {
    let (mut rt, pending) = realm();
    js(
        &mut rt,
        "globalThis.w = new Worker('w.mjs', { type: 'module' });
         w.onmessage = (e) => heard.push(e.data);
         w.onerror = () => heard.push('error');",
    );
    let (url, _, done) = pending.borrow_mut().pop().unwrap();
    assert_eq!(url, "app://host/dir/w.mjs");
    done(Ok("import { base } from './dep.mjs';
         const lazy = await import('./lazy.mjs');
         postMessage(import.meta.url + '|' + (base + lazy.extra));"
        .to_owned()
        .into()));

    // Pump until the worker asks for dep.mjs and lazy.mjs, answering each via the host hook.
    for _ in 0..80 {
        rt.wait_for_workers(Duration::from_millis(50));
        rt.run_workers();
        while let Some((req, _, reply)) = pending.borrow_mut().pop() {
            match req.as_str() {
                "app://host/dir/dep.mjs" => reply(Ok("export const base = 40;".to_owned().into())),
                "app://host/dir/lazy.mjs" => reply(Ok("export const extra = 2;".to_owned().into())),
                other => reply(Err(format!("unexpected {other}"))),
            }
        }
        if js(&mut rt, "heard.length == 1") == "true" {
            break;
        }
    }
    assert_eq!(js(&mut rt, "heard[0]"), "app://host/dir/w.mjs|42");
}

#[test]
fn a_module_worker_at_a_host_address_refuses_cross_origin_imports() {
    let (mut rt, pending) = realm();
    js(
        &mut rt,
        "globalThis.w = new Worker('w.mjs', { type: 'module' });
         w.onerror = () => heard.push('error');",
    );
    let (_, _, done) = pending.borrow_mut().pop().unwrap();
    done(Ok("import 'http://other.test/bad.mjs';".to_owned().into()));
    beat(&mut rt, "heard.length == 1");
    assert_eq!(js(&mut rt, "heard[0]"), "error");
    assert!(pending.borrow().is_empty());
}

#[test]
fn a_standalone_http_module_worker_fetches_entry_and_relative_imports() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body = if req.starts_with("GET /worker.mjs ") {
                "import { v } from './helper.mjs'; postMessage(import.meta.url + ':' + v);"
            } else if req.starts_with("GET /helper.mjs ") {
                "export const v = 'ok';"
            } else {
                ""
            };
            let status = if body.is_empty() {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let mut rt = Runtime::new();
    let mut perms = verve::Permissions::default();
    perms.outbound.push(verve::NetworkRule {
        host: Some("127.0.0.1".into()),
        port: Some(addr.port()),
    });
    rt.set_permissions(perms.clone());
    rt.set_worker_permissions(perms);
    rt.eval("globalThis.heard = [];").unwrap();
    let entry = format!("http://{addr}/worker.mjs");
    js(
        &mut rt,
        &format!(
            "globalThis.w = new Worker('{entry}', {{ type: 'module' }});
             w.onmessage = (e) => heard.push(e.data);"
        ),
    );
    beat(&mut rt, "heard.length == 1");
    assert_eq!(js(&mut rt, "heard[0]"), format!("{entry}:ok"));
    let _ = server.join();
}

#[test]
fn a_file_script_is_for_a_file_document_and_a_web_script_is_not() {
    let dir = std::env::temp_dir().join("verve-worker-source-test");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("w.js"), "postMessage('from file')").unwrap();
    let page = url::Url::from_file_path(dir.join("index.html")).unwrap();
    let (mut rt, pending) = realm_at(page.as_str());
    // A relative address on a `file:` page is a file next to it, read at once.
    js(
        &mut rt,
        "globalThis.w = new Worker('w.js'); w.onmessage = (e) => heard.push(e.data);",
    );
    beat(&mut rt, "heard.length == 1");
    assert_eq!(js(&mut rt, "heard[0]"), "from file");
    // A web address is a script that never comes, which the worker hears as an `error` event.
    js(
        &mut rt,
        "globalThis.v = new Worker('http://a.test/w.js'); v.onerror = () => heard.push('error');",
    );
    beat(&mut rt, "heard.length == 2");
    assert_eq!(js(&mut rt, "heard[1]"), "error");
    assert!(pending.borrow().is_empty());
    // A document that is not a file's gets none of the disk.
    let (mut rt, _) = realm();
    let file = url::Url::from_file_path(dir.join("w.js")).unwrap();
    let out = js(
        &mut rt,
        &format!("try {{ new Worker('{file}'); 'no' }} catch (e) {{ e.name }}"),
    );
    assert_eq!(out, "SecurityError");
}

#[test]
fn a_script_that_cannot_be_read_is_an_error_event_not_a_throw() {
    let dir = std::env::temp_dir().join("verve-worker-source-missing");
    std::fs::create_dir_all(&dir).unwrap();
    let page = url::Url::from_file_path(dir.join("index.html")).unwrap();
    let (mut rt, _) = realm_at(page.as_str());
    // Electron 39.8.10: a script of a `file:` page that is not there, and a `data:` address that
    // does not decode, fire `error` at the `Worker`.
    js(
        &mut rt,
        "globalThis.w = new Worker('missing.js'); w.onerror = () => heard.push('file');
         globalThis.v = new Worker('blob:null/not-made'); v.onerror = () => heard.push('blob');",
    );
    beat(&mut rt, "heard.length == 2");
    assert_eq!(js(&mut rt, "heard.slice().sort().join()"), "blob,file");
}

#[test]
fn import_scripts_supports_cross_origin_blob_and_redirected_worker_url() {
    let (mut rt, pending) = realm_at("http://a.test/dir/index.html");
    rt.set_worker_permissions(verve::Permissions::all());
    js(
        &mut rt,
        r#"
        globalThis.pageBlob = URL.createObjectURL(new Blob(["self.fromPageBlob = 10;"], { type: "text/javascript" }));
        globalThis.w = new Worker("redirect.js");
        w.onmessage = (e) => heard.push(e.data);
        "#,
    );
    let (url, kind, done) = pending.borrow_mut().pop().unwrap();
    assert_eq!(url, "http://a.test/dir/redirect.js");
    assert_eq!(kind, WorkerScriptKind::SameOrigin);
    let page_blob = js(&mut rt, "pageBlob");
    // Final URL after redirect updates the worker's `location.href`.
    done(Ok(FetchedWorkerScript {
        text: format!(
            r#"
            const ownBlob = URL.createObjectURL(new Blob(["self.fromOwnBlob = 5;"]));
            importScripts({page_blob:?}, ownBlob, "http://b.test/cross.js");
            URL.revokeObjectURL(ownBlob);
            let revoked = "ok";
            try {{ importScripts(ownBlob); }} catch (e) {{ revoked = e.name; }}
            postMessage([location.href, self.fromPageBlob, self.fromOwnBlob, self.fromCross, revoked].join("|"));
            "#
        ),
        url: Some(url::Url::parse("http://a.test/sub/final.js").unwrap()),
    }));

    for _ in 0..80 {
        rt.wait_for_workers(Duration::from_millis(50));
        rt.run_workers();
        while let Some((req, req_kind, reply)) = pending.borrow_mut().pop() {
            assert_eq!(req, "http://b.test/cross.js");
            assert_eq!(req_kind, WorkerScriptKind::Classic);
            reply(Ok("self.fromCross = 27;".to_owned().into()));
        }
        if js(&mut rt, "heard.length == 1") == "true" {
            break;
        }
    }
    assert_eq!(
        js(&mut rt, "heard[0]"),
        "http://a.test/sub/final.js|10|5|27|NetworkError"
    );

    // Without outbound worker permissions, cross-origin http(s) importScripts is refused.
    let (mut confined, pending) = realm_at("http://a.test/index.html");
    js(
        &mut confined,
        r#"
        globalThis.w = new Worker("w.js");
        w.onmessage = (e) => heard.push(e.data);
        "#,
    );
    let (_, _, done) = pending.borrow_mut().pop().unwrap();
    done(Ok(
        "try { importScripts('http://b.test/x.js'); postMessage('ok'); } catch (e) { postMessage(e.name); }"
            .to_owned()
            .into(),
    ));
    beat(&mut confined, "heard.length == 1");
    assert_eq!(js(&mut confined, "heard[0]"), "NetworkError");
    assert!(pending.borrow().is_empty());

    // A module worker refuses importScripts() with TypeError.
    let (mut mod_rt, pending) = realm_at("http://a.test/index.html");
    js(
        &mut mod_rt,
        r#"
        globalThis.w = new Worker("m.mjs", { type: "module" });
        w.onmessage = (e) => heard.push(e.data);
        "#,
    );
    let (_, _, done) = pending.borrow_mut().pop().unwrap();
    done(Ok(
        "try { importScripts('data:text/javascript,1'); postMessage('ok'); } catch (e) { postMessage(e.name); }"
            .to_owned()
            .into(),
    ));
    beat(&mut mod_rt, "heard.length == 1");
    assert_eq!(js(&mut mod_rt, "heard[0]"), "TypeError");
}

#[test]
fn blob_module_worker_imports_same_origin_hosted_module_and_reports_secure_origin() {
    let (mut rt, pending) = realm_at("https://a.test/app/index.html");
    js(
        &mut rt,
        r#"
        const src = `
            import { val } from 'https://a.test/app/dep.mjs';
            postMessage([val, self.origin, self.isSecureContext].join('|'));
        `;
        const url = URL.createObjectURL(new Blob([src], { type: 'text/javascript' }));
        globalThis.w = new Worker(url, { type: 'module' });
        w.onmessage = (e) => heard.push(e.data);
        "#,
    );
    let mut served = false;
    for _ in 0..80 {
        rt.run_workers();
        if !served && !pending.borrow().is_empty() {
            let (url, kind, done) = pending.borrow_mut().remove(0);
            assert_eq!(url.as_str(), "https://a.test/app/dep.mjs");
            assert_eq!(kind, WorkerScriptKind::SameOrigin);
            done(Ok("export const val = 77;".to_owned().into()));
            served = true;
        }
        if js(&mut rt, "heard.length") == "1" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        served,
        "blob module worker should request dep.mjs via WorkerHost"
    );
    assert_eq!(js(&mut rt, "heard[0]"), "77|https://a.test|true");
}
