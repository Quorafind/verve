//! WHATWG HTML `Origin` API in a DOM page: `Window`/`WindowProxy`, `Location`, `MessageEvent`
//! (same-origin, cross-origin, sandboxed & reloaded), hyperlink elements (HTML/SVG/MathML), and
//! `data:`/`blob:` Workers.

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
fn origin_from_window_frames_and_location() {
    let answer = on_page(|| {
        let mut page = open(
            r#"<!doctype html>
            <iframe id="same" src="/blank.html"></iframe>
            <iframe id="cross" src="http://other.example/blank.html"></iframe>
            <iframe id="sand" sandbox="allow-scripts" src="/blank.html"></iframe>"#,
            &[("blank.html", b"<!doctype html><p>ok</p>", "text/html")],
        );
        page.eval(
            r#"
            const expected = Origin.from("http://site.example");
            const selfOrigin = Origin.from(window);
            const globalOrigin = Origin.from(globalThis);
            const sameFrameOrigin = Origin.from(document.getElementById("same").contentWindow);
            const throwsTypeError = (fn) => {
                try { fn(); return false; } catch (e) { return e instanceof TypeError; }
            };
            const sand = document.getElementById("sand");
            sand.sandbox.add("allow-forms");
            const sandboxListOk = sand.sandbox.contains("allow-scripts")
                && sand.sandbox.contains("allow-forms")
                && sand.sandbox.length === 2
                && sand.sandbox[0] === "allow-scripts"
                && [...sand.sandbox].join(",") === "allow-scripts,allow-forms";
            JSON.stringify({
                selfOk: !selfOrigin.opaque && selfOrigin.isSameOrigin(expected),
                globalOk: globalOrigin.isSameOrigin(expected),
                sameFrameOk: !sameFrameOrigin.opaque && sameFrameOrigin.isSameOrigin(expected),
                crossThrows: throwsTypeError(() => Origin.from(document.getElementById("cross").contentWindow)),
                sandThrows: throwsTypeError(() => Origin.from(sand.contentWindow)),
                locThrows: throwsTypeError(() => Origin.from(window.location)),
                crossLocThrows: throwsTypeError(() => Origin.from(document.getElementById("cross").contentWindow.location)),
                sandboxListOk,
            })
            "#,
        )
    });
    assert_eq!(
        answer,
        r#"{"selfOk":true,"globalOk":true,"sameFrameOk":true,"crossThrows":true,"sandThrows":true,"locThrows":true,"crossLocThrows":true,"sandboxListOk":true}"#,
    );
}

#[test]
fn origin_from_data_iframe_window_is_stable_opaque() {
    let answer = on_page(|| {
        let mut page = open("<!doctype html><body></body>", &[]);
        page.eval(
            r#"
            globalThis.heard = null;
            window.addEventListener("message", (e) => {
                heard = {
                    data: e.data,
                    eventOpaque: Origin.from(e).opaque,
                };
            });
            const html = `<script>
                const a = Origin.from(globalThis);
                const b = Origin.from(globalThis);
                window.parent.postMessage({ isOpaque: a.opaque, sameOrigin: a.isSameOrigin(b) }, "*");
            <\/script>`;
            const el = document.createElement("iframe");
            el.src = "data:text/html;base64," + btoa(html);
            document.body.appendChild(el);
            "#,
        );
        settle(&mut page);
        page.eval("JSON.stringify(heard)")
    });
    assert_eq!(
        answer,
        r#"{"data":{"isOpaque":true,"sameOrigin":true},"eventOpaque":true}"#,
    );
}

#[test]
fn origin_from_message_events_tuple_opaque_and_reload() {
    let answer = on_page(|| {
        let mut page = open(
            "<!doctype html><body></body>",
            &[(
                "ping.html",
                br#"<!doctype html><script>window.parent.postMessage("ping", "*");</script>"#,
                "text/html",
            )],
        );
        page.eval(
            r#"
            let constructedThrows = false;
            try {
                Origin.from(new MessageEvent("message", { origin: "http://site.example" }));
            } catch (e) {
                constructedThrows = e instanceof TypeError;
            }
            globalThis.events = [];
            window.addEventListener("message", (e) => events.push({ tag: e.data, origin: Origin.from(e) }));

            const same = document.createElement("iframe");
            same.src = "/ping.html";
            document.body.appendChild(same);

            const cross = document.createElement("iframe");
            cross.src = "http://other.example/ping.html";
            document.body.appendChild(cross);

            const sand = document.createElement("iframe");
            sand.id = "sand";
            sand.sandbox = "allow-scripts";
            sand.srcdoc = `<script>
                window.top.postMessage("sand-1", "*");
                window.top.postMessage("sand-2", "*");
            <\/script>`;
            document.body.appendChild(sand);
            globalThis.constructedThrows = constructedThrows;
            "#,
        );
        settle(&mut page);
        // Reload the sandboxed iframe with a new document; its next message must get a distinct opaque origin.
        page.eval(
            r#"
            document.getElementById("sand").srcdoc = `<script>window.top.postMessage("sand-reloaded", "*");<\/script>`;
            "#,
        );
        settle(&mut page);
        page.eval(
            r#"
            const byTag = (t) => events.find(x => x.tag === t)?.origin;
            const pings = events.filter(x => x.tag === "ping").map(x => x.origin);
            const hasSame = pings.some(o => !o.opaque && o.isSameOrigin(Origin.from("http://site.example")));
            const hasCross = pings.some(o => !o.opaque && o.isSameOrigin(Origin.from("http://other.example")));
            const s1 = byTag("sand-1");
            const s2 = byTag("sand-2");
            const s3 = byTag("sand-reloaded");
            JSON.stringify({
                constructedThrows,
                hasSame,
                hasCross,
                s1Opaque: s1.opaque,
                s1SameS2: s1.isSameOrigin(s2),
                s1SameReloaded: s1.isSameOrigin(s3),
            })
            "#,
        )
    });
    assert_eq!(
        answer,
        r#"{"constructedThrows":true,"hasSame":true,"hasCross":true,"s1Opaque":true,"s1SameS2":true,"s1SameReloaded":false}"#,
    );
}

#[test]
fn origin_from_hyperlink_elements_html_svg_and_mathml() {
    let answer = on_page(|| {
        let mut page = open("<!doctype html><body></body>", &[]);
        page.eval(
            r#"
            const throwsType = (fn) => {
                try { fn(); return false; } catch (e) { return e instanceof TypeError; }
            };
            const aEmpty = document.createElement("a");
            const areaEmpty = document.createElement("area");
            const svgEmpty = document.createElementNS("http://www.w3.org/2000/svg", "a");
            const mathEmpty = document.createElementNS("http://www.w3.org/1998/Math/MathML", "a");
            const emptyThrows = [aEmpty, areaEmpty, svgEmpty, mathEmpty].every(el => throwsType(() => Origin.from(el)));

            const a = document.createElement("a");
            a.href = "https://example.org/path";
            const area = document.createElement("area");
            area.href = "data:text/plain,opaque";

            const svgHref = document.createElementNS("http://www.w3.org/2000/svg", "a");
            svgHref.href.baseVal = "https://svg.example:8443/x";
            const svgXlink = document.createElementNS("http://www.w3.org/2000/svg", "a");
            svgXlink.setAttributeNS("http://www.w3.org/1999/xlink", "xlink:href", "about:blank");

            const mathProp = document.createElementNS("http://www.w3.org/1998/Math/MathML", "a");
            mathProp.href = "https://math.example/";
            const mathAttr = document.createElementNS("http://www.w3.org/1998/Math/MathML", "a");
            mathAttr.setAttribute("href", "weird-protocol:whatever");

            const aOrigin = Origin.from(a);
            const areaOrigin = Origin.from(area);
            const svgHrefOrigin = Origin.from(svgHref);
            const svgXlinkOrigin = Origin.from(svgXlink);
            const mathPropOrigin = Origin.from(mathProp);
            const mathAttrOrigin = Origin.from(mathAttr);

            JSON.stringify({
                emptyThrows,
                aOk: !aOrigin.opaque && aOrigin.isSameOrigin(Origin.from("https://example.org")),
                areaOpaqueDistinct: areaOrigin.opaque && !areaOrigin.isSameOrigin(Origin.from(area)),
                svgBaseVal: svgHref.href.baseVal === "https://svg.example:8443/x" && svgHref.href.animVal === "https://svg.example:8443/x",
                svgHrefOk: !svgHrefOrigin.opaque && svgHrefOrigin.isSameOrigin(Origin.from("https://svg.example:8443")),
                svgXlinkOpaqueDistinct: svgXlinkOrigin.opaque && !svgXlinkOrigin.isSameOrigin(Origin.from(svgXlink)),
                mathPropOk: !mathPropOrigin.opaque && mathPropOrigin.isSameOrigin(Origin.from("https://math.example")),
                mathAttrOpaqueDistinct: mathAttrOrigin.opaque && !mathAttrOrigin.isSameOrigin(Origin.from(mathAttr)),
            })
            "#,
        )
    });
    assert_eq!(
        answer,
        r#"{"emptyThrows":true,"aOk":true,"areaOpaqueDistinct":true,"svgBaseVal":true,"svgHrefOk":true,"svgXlinkOpaqueDistinct":true,"mathPropOk":true,"mathAttrOpaqueDistinct":true}"#,
    );
}

#[test]
fn origin_from_page_workers_data_and_blob() {
    let answer = on_page(|| {
        let mut page = open("<!doctype html><body></body>", &[]);
        page.eval(
            r#"
            globalThis.out = {};
            const src = `
                const a = Origin.from(globalThis);
                const b = Origin.from(globalThis);
                self.postMessage({ opaque: a.opaque, same: a.isSameOrigin(b) });
                self.close();
            `;
            const wData = new Worker("data:text/html;base64," + btoa(src));
            wData.onmessage = (e) => { out.data = e.data; };
            const blob = new Blob([src], { type: "application/javascript" });
            const wBlob = new Worker(URL.createObjectURL(blob));
            wBlob.onmessage = (e) => { out.blob = e.data; };
            "#,
        );
        for _ in 0..80 {
            page.runtime.wait_for_workers(Duration::from_millis(50));
            page.runtime.run_workers();
            if page.eval("Boolean(out.data && out.blob)") == "true" {
                break;
            }
        }
        page.eval("JSON.stringify({ data: out.data, blob: out.blob })")
    });
    assert_eq!(
        answer,
        r#"{"data":{"opaque":true,"same":true},"blob":{"opaque":false,"same":true}}"#,
    );
}
