//! DOM-integrated Web Messaging tests: `window.postMessage` validation & cross-iframe `MessagePort`
//! transfer, immediate `contentWindow` on connected `<iframe src>`, and `BroadcastChannel` origin
//! serialization, cross-frame ordering, detached-frame isolation, and `data:`/`blob:` worker sharing.

#![allow(
    clippy::unwrap_used,
    reason = "test fixture helpers panic directly on setup failure"
)]

use std::collections::HashMap;
use std::time::Duration;

use crate::common::{Page, on_page};
use verve_dom::{LoadRequest, LoadResult, Loader, Options};

struct Served(HashMap<String, (Vec<u8>, &'static str)>);

impl Loader for Served {
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>) {
        if request.url.scheme() == "data" {
            let result = match verve::encoding::data_url(&request.url) {
                Ok((mime, bytes)) => LoadResult {
                    status: 200,
                    url: request.url,
                    mime: Some(mime),
                    headers: Vec::new(),
                    body: Ok(bytes),
                },
                Err(message) => LoadResult {
                    status: 0,
                    url: request.url,
                    mime: None,
                    headers: Vec::new(),
                    body: Err(verve_dom::LoadError {
                        code: -1,
                        description: message,
                    }),
                },
            };
            done(result);
            return;
        }
        let name = request.url.path().trim_start_matches('/');
        let (status, body, mime) = match self.0.get(name) {
            Some((body, mime)) => (200, body.clone(), *mime),
            None => (404, b"<p>missing</p>".to_vec(), "text/html"),
        };
        done(LoadResult {
            status,
            url: request.url,
            mime: Some(mime.to_owned()),
            headers: Vec::new(),
            body: Ok(body),
        });
    }

    fn handles(&self, scheme: &str) -> bool {
        matches!(scheme, "http" | "data")
    }
}

fn settle(page: &mut Page) {
    for _ in 0..200 {
        let pumped = page.document.pump_loads(&mut page.runtime);
        page.settle();
        if !pumped && !page.document.is_loading() {
            break;
        }
    }
}

fn open(page_html: &str, served: &[(&str, &[u8], &'static str)]) -> Page {
    let mut map: HashMap<String, (Vec<u8>, &'static str)> = served
        .iter()
        .map(|(k, v, m)| ((*k).to_owned(), (v.to_vec(), *m)))
        .collect();
    map.insert(
        "index.html".to_owned(),
        (page_html.as_bytes().to_vec(), "text/html"),
    );
    let options = Options {
        url: "http://site.example/index.html".to_owned(),
        loader: Some(Box::new(Served(map))),
        ..Options::default()
    };
    let mut page = Page::new(options);
    page.document
        .navigate_initial(&mut page.runtime, "http://site.example/index.html");
    settle(&mut page);
    page
}

#[test]
fn window_post_message_validation_undefined_data_and_cross_origin_port_transfer() {
    let answer = on_page(|| {
        let mut page = open(
            r#"<!doctype html>
            <iframe id="child" src="http://other.example/echo.html"></iframe>
            <script>
                globalThis.earlyWin = document.getElementById("child").contentWindow;
            </script>"#,
            &[(
                "echo.html",
                br#"<!doctype html><script>
                    window.onmessage = (e) => {
                        if (e.ports.length > 0) {
                            e.ports[0].postMessage("TRANSFERRED");
                            e.ports[0].onmessage = (ev) => e.ports[0].postMessage("ECHO:" + ev.data);
                        }
                    };
                </script>"#,
                "text/html",
            )],
        );
        page.eval(
            r#"
            const throwsType = (fn) => {
                try { fn(); return false; } catch (e) { return e instanceof TypeError; }
            };
            const chBad = new MessageChannel();
            chBad[0] = chBad.port1;
            chBad.length = 1;

            // Exceptions from a same-origin iframe's postMessage must come from that iframe's realm.
            const sameIfr = document.createElement("iframe");
            document.body.appendChild(sameIfr);
            const sameWin = sameIfr.contentWindow;
            const throwsInRealm = (fn, name) => {
                try { fn(); return false; } catch (e) {
                    return e instanceof sameWin.DOMException && e.name === name;
                }
            };
            const chDup = new MessageChannel();
            globalThis.checks = {
                earlyNotNull: earlyWin !== null,
                earlyStable: earlyWin === document.getElementById("child").contentWindow,
                zeroArgs: throwsType(() => window.postMessage()),
                optNullTransfer: throwsType(() => window.postMessage("", { transfer: null })),
                argNullTransfer: throwsType(() => window.postMessage("", "*", null)),
                numTransfer: throwsType(() => window.postMessage("", "*", 1)),
                arrayLikeTransfer: throwsType(() => window.postMessage("", "*", { length: 1 })),
                channelTransfer: throwsType(() => window.postMessage("", "*", chBad)),
                sameOriginSyntaxRealm: throwsInRealm(() => sameWin.postMessage("x", "not-a-url"), "SyntaxError"),
                sameOriginDupRealm: throwsInRealm(() => sameWin.postMessage("x", "*", [chDup.port1, chDup.port1]), "DataCloneError"),
                sameOriginFnRealm: throwsInRealm(() => sameWin.postMessage(() => {}, "*"), "DataCloneError"),
            };

            globalThis.selfEvent = null;
            window.addEventListener("message", (e) => {
                selfEvent = {
                    isUndef: e.data === undefined,
                    trusted: e.isTrusted,
                    frozen: Object.isFrozen(e.ports),
                };
            }, { once: true });
            window.postMessage(undefined, "*");

            // Transfer port1 to cross-origin iframe: port1 becomes unusable on sending side.
            globalThis.portLog = [];
            const ch = new MessageChannel();
            ch.port2.onmessage = (e) => {
                portLog.push(e.data);
                if (e.data === "TRANSFERRED") {
                    ch.port2.postMessage("hello");
                }
            };
            ch.port1.postMessage("PING");
            earlyWin.postMessage("go", "*", [ch.port1]);
            ch.port1.postMessage("SHOULD_NOT_DELIVER");
            "#,
        );
        settle(&mut page);
        page.eval("JSON.stringify({ checks, selfEvent, portLog })")
    });
    assert_eq!(
        answer,
        r#"{"checks":{"earlyNotNull":true,"earlyStable":true,"zeroArgs":true,"optNullTransfer":true,"argNullTransfer":true,"numTransfer":true,"arrayLikeTransfer":true,"channelTransfer":true,"sameOriginSyntaxRealm":true,"sameOriginDupRealm":true,"sameOriginFnRealm":true},"selfEvent":{"isUndef":true,"trusted":true,"frozen":true},"portLog":["PING","TRANSFERRED","ECHO:hello"]}"#,
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn broadcast_channel_origin_cross_frame_detached_and_data_blob_worker() {
    let answer = on_page(|| {
        let mut page = open(
            "<!doctype html><body></body>",
            &[
                (
                    "same.html",
                    br#"<!doctype html><script>
                        const bc = new BroadcastChannel("room");
                        bc.onmessage = (e) => bc.postMessage("same-reply:" + e.data + "@" + e.origin);
                    </script>"#,
                    "text/html",
                ),
                (
                    "cross.html",
                    br#"<!doctype html><script>
                        const bc = new BroadcastChannel("room");
                        bc.postMessage("from-cross");
                    </script>"#,
                    "text/html",
                ),
            ],
        );
        page.eval(
            r#"
            globalThis.roomMsgs = [];
            const mainBc = new BroadcastChannel("room");
            mainBc.onmessage = (e) => roomMsgs.push({
                data: e.data,
                origin: e.origin,
                trusted: e.isTrusted,
                originOk: Origin.from(e).isSameOrigin(Origin.from("http://site.example")),
            });

            const sameFrame = document.createElement("iframe");
            sameFrame.src = "/same.html";
            document.body.appendChild(sameFrame);

            const crossFrame = document.createElement("iframe");
            crossFrame.src = "http://other.example/cross.html";
            document.body.appendChild(crossFrame);

            // Detached iframe should neither send nor receive.
            const detFrame = document.createElement("iframe");
            document.body.appendChild(detFrame);
            const detBc = new detFrame.contentWindow.BroadcastChannel("room");
            globalThis.detGot = [];
            detBc.onmessage = (e) => detGot.push(e.data);
            detFrame.remove();
            detBc.postMessage("from-detached");
            "#,
        );
        settle(&mut page);
        page.eval(
            r#"
            const sender = new BroadcastChannel("room");
            sender.postMessage("hi");

            // Opaque data: iframe + its own blob: Worker share the same opaque origin.
            globalThis.opaqueResult = null;
            window.addEventListener("message", (e) => { opaqueResult = e.data; }, { once: true });
            const dataFrame = document.createElement("iframe");
            dataFrame.src = "data:text/html,<script>"
                + "const bc = new BroadcastChannel('opaque-ch');"
                + "bc.onmessage = (e) => {"
                + "  if (e.data === 'ping') bc.postMessage('pong');"
                + "  else parent.postMessage({ workerOrigin: e.data, frameOrigin: e.origin }, '*');"
                + "};"
                + "const wsrc = \"const bc2 = new BroadcastChannel('opaque-ch'); bc2.onmessage = (e) => { bc2.postMessage(e.origin); bc2.close(); self.close(); }; bc2.postMessage('ping');\";"
                + "new Worker(URL.createObjectURL(new Blob([wsrc], { type: 'text/javascript' })));"
                + "<\/script>";
            document.body.appendChild(dataFrame);
            "#,
        );
        for _ in 0..80 {
            settle(&mut page);
            page.runtime.wait_for_workers(Duration::from_millis(50));
            page.runtime.run_workers();
            page.settle();
            if page.eval("opaqueResult !== null") == "true" {
                break;
            }
        }
        page.eval("JSON.stringify({ roomMsgs, detGot, opaqueResult })")
    });
    assert_eq!(
        answer,
        r#"{"roomMsgs":[{"data":"hi","origin":"http://site.example","trusted":true,"originOk":true},{"data":"same-reply:hi@http://site.example","origin":"http://site.example","trusted":true,"originOk":true}],"detGot":[],"opaqueResult":{"workerOrigin":"null","frameOrigin":"null"}}"#,
    );
}
