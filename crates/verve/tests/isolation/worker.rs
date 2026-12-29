//! Web Workers: a script from a blob address, run in a realm of its own on a thread of its own,
//! spoken to by messages that are copied across — and a page that never waits for one.

use verve::Runtime;

fn js(rt: &mut Runtime, source: &str) -> String {
    let value = rt.eval(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    verve::print(&value)
}

#[test]
fn a_worker_answers_its_page() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        globalThis.heard = [];
        const code = `
            console.log('worker up');
            self.onmessage = (e) => {
                const { n, when, tags, bytes } = e.data;
                setTimeout(() => postMessage({
                    doubled: n * 2,
                    year: when.getUTCFullYear(),
                    tags: tags.get('a'),
                    sum: bytes.reduce((a, b) => a + b, 0),
                    isDate: when instanceof Date,
                }), 0);
            };
            addEventListener('message', (e) => { if (e.data === 'bye') close(); });
        `;
        const url = URL.createObjectURL(new Blob([code], { type: 'application/javascript' }));
        globalThis.worker = new Worker(url, { name: 'doubler' });
        worker.onmessage = (e) => heard.push(JSON.stringify(e.data));
        worker.postMessage({ n: 21, when: new Date(Date.UTC(2024, 0, 1)), tags: new Map([['a', 'x']]), bytes: new Uint8Array([1, 2, 3]) });
        'sent'
    "#,
    );
    // Not yet: a message waits for the beat.
    assert_eq!(js(&mut rt, "heard.length"), "0");
    assert!(rt.next_due().is_some(), "the worker has work waiting");
    for _ in 0..50 {
        rt.wait_for_workers(std::time::Duration::from_millis(100));
        rt.run_workers();
        if js(&mut rt, "heard.length") != "0" {
            break;
        }
    }
    assert_eq!(
        js(&mut rt, "heard[0]"),
        r#"{"doubled":42,"year":2024,"tags":"x","sum":6,"isDate":true}"#
    );
    let console: Vec<String> = rt.take_console().into_iter().map(|l| l.text).collect();
    assert!(
        console.iter().any(|l| l == "[worker] worker up"),
        "{console:?}"
    );
    // A worker that closes itself is gone.
    js(&mut rt, "worker.postMessage('bye')");
    for _ in 0..50 {
        rt.wait_for_workers(std::time::Duration::from_millis(100));
        rt.run_workers();
        if rt.next_due().is_none() {
            break;
        }
    }
    assert!(rt.next_due().is_none());
}

/// A worker busy for a long time keeps its page free: the page is answered on a later beat,
/// and every beat in between returns at once.
#[test]
fn a_busy_worker_does_not_hold_its_page() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        globalThis.heard = [];
        const code = `
            self.onmessage = (e) => {
                const until = Date.now() + e.data;
                while (Date.now() < until) {}
                postMessage({ done: e.data, cycle: (() => { const a = { name: 'a' }; a.self = a; return a; })() });
            };
        `;
        const url = URL.createObjectURL(new Blob([code]));
        globalThis.worker = new Worker(url);
        worker.onmessage = (e) => heard.push(e.data.done + ' ' + (e.data.cycle.self === e.data.cycle));
        worker.postMessage(300);
    "#,
    );
    let started = std::time::Instant::now();
    let mut beats = 0;
    while js(&mut rt, "heard.length") == "0" {
        let beat = std::time::Instant::now();
        rt.run_workers();
        assert!(
            beat.elapsed() < std::time::Duration::from_millis(50),
            "a beat waited for the worker"
        );
        // Looked in on again at once, until it answers.
        if js(&mut rt, "heard.length") == "0" {
            let due = rt.next_due();
            let now = rt.now();
            assert!(
                due.is_some_and(|due| due <= now),
                "a worker at work is worth looking in on: {due:?} at {now}"
            );
        }
        beats += 1;
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the worker never answered"
        );
    }
    assert!(
        beats > 5,
        "the page ran {beats} beats while the worker worked"
    );
    assert_eq!(js(&mut rt, "heard[0]"), "300 true");
}

/// A worker's own script is work its page waits on: what it posts as it starts is heard, though
/// the page has sent it nothing — and a worker whose script failed is waited on no longer.
#[test]
fn a_worker_is_heard_from_its_script_alone() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        globalThis.heard = [];
        const url = URL.createObjectURL(new Blob(['postMessage("up")']));
        globalThis.worker = new Worker(url);
        worker.onmessage = (e) => heard.push(e.data);
        URL.revokeObjectURL(url);
        const broken = URL.createObjectURL(new Blob(['this is not javascript']));
        globalThis.brokenWorker = new Worker(broken);
    "#,
    );
    for _ in 0..50 {
        rt.wait_for_workers(std::time::Duration::from_millis(100));
        rt.run_workers();
        if js(&mut rt, "heard.length") != "0" {
            break;
        }
    }
    assert_eq!(js(&mut rt, "heard.join()"), "up");
    // The broken worker's script is done with, failed: nothing of it is waited for.
    let started = std::time::Instant::now();
    rt.wait_for_workers(std::time::Duration::from_secs(5));
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
    js(&mut rt, "worker.terminate(); brokenWorker.terminate()");
}

/// A message posted and at once waited on is waited for, whether the worker answers it straight
/// away or arms a timer to answer later: no moment of the worker's picking it up and answering
/// it looks like nothing being worked on.
#[test]
fn a_page_waiting_at_once_hears_the_answer() {
    for reply in [
        "postMessage(e.data + 1)",
        "setTimeout(() => postMessage(e.data + 1), 30)",
    ] {
        let mut rt = Runtime::new();
        js(
            &mut rt,
            &format!(
                r#"
                globalThis.heard = [];
                const url = URL.createObjectURL(new Blob(['self.onmessage = (e) => {{ {reply} }}']));
                globalThis.worker = new Worker(url);
                worker.onmessage = (e) => heard.push(e.data);
            "#
            ),
        );
        // The worker's script is waited out first, then a message posted and waited on at once.
        rt.wait_for_workers(std::time::Duration::from_secs(5));
        js(&mut rt, "worker.postMessage(1)");
        assert!(
            rt.wait_for_workers(std::time::Duration::from_secs(5)),
            "no answer from {reply}"
        );
        rt.run_workers();
        assert_eq!(js(&mut rt, "heard.join()"), "2", "{reply}");
        js(&mut rt, "worker.terminate()");
    }
}

/// A worker that posts what cannot be cloned says so on the page's console in Node's words, not
/// as an object.
#[test]
fn a_worker_that_posts_what_cannot_be_cloned_says_why() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        const code = `postMessage(() => 1);`;
        const url = URL.createObjectURL(new Blob([code], { type: 'application/javascript' }));
        globalThis.worker = new Worker(url);
        'started'
    "#,
    );
    let mut said = String::new();
    for _ in 0..50 {
        rt.wait_for_workers(std::time::Duration::from_millis(100));
        rt.run_workers();
        said = rt
            .take_console()
            .into_iter()
            .map(|l| l.text)
            .find(|l| l.starts_with("[worker] "))
            .unwrap_or_default();
        if !said.is_empty() {
            break;
        }
    }
    assert!(said.contains("DataCloneError"), "{said}");
    assert!(said.contains("() => 1 could not be cloned."), "{said}");
    assert!(!said.contains("Failed to execute"), "{said}");
}

#[test]
fn only_a_blob_file_or_data_address_is_a_script() {
    let mut rt = Runtime::new();
    for address in ["https://h/a,b.js", "a:"] {
        let outcome = js(
            &mut rt,
            &format!("try {{ new Worker('{address}'); 'made' }} catch (e) {{ e.message }}"),
        );
        assert!(
            outcome.contains("is not a script here"),
            "{address}: {outcome}"
        );
    }
}

#[test]
fn a_data_address_is_read_as_a_browser_reads_it() {
    // `;BASE64` in any case and a fragment make a worker; so do a byte that is not UTF-8 and a
    // `%` that starts no escape, which fetch's data: URL processor keeps as they are. Each script
    // says it ran by posting to its page.
    for (address, said) in [
        (
            "data:text/javascript;BASE64,cG9zdE1lc3NhZ2UoJ2Zyb20gYmFzZTY0Jyk=#fragment",
            "from base64",
        ),
        (
            "data:text/javascript,postMessage('from text')//%FF%zz",
            "from text",
        ),
    ] {
        let mut rt = Runtime::new();
        js(
            &mut rt,
            &format!(
                "globalThis.heard = []; globalThis.worker = new Worker(`{address}`); \
                 worker.onmessage = (e) => heard.push(e.data); 'made'"
            ),
        );
        for _ in 0..50 {
            rt.wait_for_workers(std::time::Duration::from_millis(100));
            rt.run_workers();
            if js(&mut rt, "heard.length") != "0" {
                break;
            }
        }
        assert_eq!(js(&mut rt, "heard[0]"), said, "{address}");
    }
}

#[test]
fn worker_post_message_rejects_shared_array_buffer_synchronously() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        const code = `
            let caught = 'none';
            try {
                postMessage({ shared: new SharedArrayBuffer(4) });
            } catch (e) {
                caught = e.name;
            }
            const buf = new ArrayBuffer(8);
            const view = new Float32Array(buf);
            view[0] = 12.5;
            view[1] = -3.25;
            postMessage({ caught, buffer: buf }, [buf]);
        `;
        const url = URL.createObjectURL(new Blob([code], { type: 'application/javascript' }));
        globalThis.got = null;
        globalThis.worker = new Worker(url);
        worker.onmessage = (e) => {
            const nums = Array.from(new Float32Array(e.data.buffer));
            got = e.data.caught + ':' + nums.join(',');
        };
        'started'
    "#,
    );
    for _ in 0..50 {
        rt.wait_for_workers(std::time::Duration::from_millis(100));
        rt.run_workers();
        if js(&mut rt, "got !== null") == "true" {
            break;
        }
    }
    assert_eq!(js(&mut rt, "got"), "DataCloneError:12.5,-3.25");
}

#[test]
fn worker_transfers_array_buffer_and_message_port_bidirectionally() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        const code = `
            self.onmessage = (e) => {
                const port = e.ports[0];
                const sameRef = e.data.port === port;
                const trusted = e.isTrusted;
                const bytes = Array.from(new Uint8Array(e.data.buf));
                port.onmessage = (pe) => {
                    const out = new Uint8Array([pe.data + 1, pe.data + 2]).buffer;
                    port.postMessage({ echoed: pe.data, sameRef, trusted, bytes });
                    postMessage({ out }, { transfer: [out] });
                    postMessage({ detachedInWorker: out.byteLength });
                };
            };
        `;
        const url = URL.createObjectURL(new Blob([code], { type: 'application/javascript' }));
        globalThis.worker = new Worker(url);
        globalThis.log = [];
        const ch = new MessageChannel();
        const buf = new Uint8Array([7, 8, 9]).buffer;
        let badTransfer = '';
        try { worker.postMessage(1, [{}]); } catch (e) { badTransfer = e.name; }
        let dupTransfer = '';
        try { worker.postMessage(1, [buf, buf]); } catch (e) { dupTransfer = e.name; }
        log.push(badTransfer + ':' + dupTransfer);
        worker.postMessage({ buf, port: ch.port2 }, [buf, ch.port2]);
        log.push('mainDetached:' + buf.byteLength);
        ch.port1.onmessage = (e) => {
            log.push('port:' + e.data.echoed + ':' + e.data.sameRef + ':' + e.data.trusted + ':' + e.data.bytes.join(','));
        };
        worker.addEventListener('message', (e) => {
            if (e.data.out) {
                log.push('workerOut:' + Array.from(new Uint8Array(e.data.out)).join(',') + ':' + e.isTrusted);
            } else if ('detachedInWorker' in e.data) {
                log.push('workerDetached:' + e.data.detachedInWorker);
            }
        });
        ch.port1.postMessage(41);
        'started'
    "#,
    );
    for _ in 0..80 {
        rt.wait_for_workers(std::time::Duration::from_millis(50));
        rt.run_workers();
        if js(&mut rt, "log.length >= 5") == "true" {
            break;
        }
    }
    let mut items: Vec<String> = js(&mut rt, "log.join('|')")
        .split('|')
        .map(str::to_owned)
        .collect();
    items.sort();
    assert_eq!(
        items,
        vec![
            "DataCloneError:DataCloneError",
            "mainDetached:0",
            "port:41:true:true:7,8,9",
            "workerDetached:0",
            "workerOut:42,43:true",
        ]
    );
    js(&mut rt, "worker.terminate()");
}

#[test]
fn worker_global_scope_exposes_origin_is_secure_context_and_event_target() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        const code = `
            let customHits = 0;
            self.addEventListener('ping', (e) => { customHits += e.detail; }, { once: true });
            self.dispatchEvent(new CustomEvent('ping', { detail: 5 }));
            self.dispatchEvent(new CustomEvent('ping', { detail: 9 }));
            postMessage([
                self instanceof EventTarget,
                typeof self.origin,
                self.origin,
                typeof self.isSecureContext,
                customHits,
            ].join(':'));
        `;
        const url = URL.createObjectURL(new Blob([code], { type: 'application/javascript' }));
        globalThis.worker = new Worker(url);
        globalThis.got = '';
        let workerCustom = 0;
        worker.addEventListener('custom', () => workerCustom++, { once: true });
        worker.dispatchEvent(new Event('custom'));
        worker.dispatchEvent(new Event('custom'));
        globalThis.meta = (worker instanceof EventTarget) + ':' + workerCustom;
        worker.addEventListener('message', (e) => { got = e.data; }, { once: true });
        'started'
    "#,
    );
    for _ in 0..50 {
        rt.wait_for_workers(std::time::Duration::from_millis(50));
        rt.run_workers();
        if js(&mut rt, "got.length > 0") == "true" {
            break;
        }
    }
    assert_eq!(js(&mut rt, "meta"), "true:1");
    assert_eq!(js(&mut rt, "got"), "true:string:null:boolean:5");
    js(&mut rt, "worker.terminate()");
}

#[test]
fn worker_runtime_exception_dispatches_trusted_error_event() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        const url = URL.createObjectURL(new Blob(['throw new Error("boom-from-worker");']));
        globalThis.worker = new Worker(url);
        globalThis.errInfo = '';
        worker.onerror = (e) => {
            errInfo = [e instanceof ErrorEvent, e.isTrusted, e.message.includes('boom-from-worker')].join(':');
        };
        'started'
    "#,
    );
    for _ in 0..50 {
        rt.wait_for_workers(std::time::Duration::from_millis(50));
        rt.run_workers();
        if js(&mut rt, "errInfo.length > 0") == "true" {
            break;
        }
    }
    assert_eq!(js(&mut rt, "errInfo"), "true:true:true");
    js(&mut rt, "worker.terminate()");
}
