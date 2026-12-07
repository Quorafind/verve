//! WHATWG HTML `Origin` global interface: constructor, `opaque`, `isSameOrigin`, `isSameSite`,
//! `Origin.from()` for strings, `URL`, `Origin`, invalid values, and Worker global scopes.

use std::time::Duration;

use verve::Runtime;

fn js(rt: &mut Runtime, source: &str) -> String {
    let value = rt.eval(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    verve::print(&value)
}

#[test]
fn constructor_and_opaque_comparisons() {
    let mut rt = Runtime::new();
    assert_eq!(
        js(
            &mut rt,
            r#"
            const a = new Origin();
            const b = new Origin();
            const copy = Origin.from(a);
            let calledBare = false;
            try { Origin(); } catch (e) { calledBare = e instanceof TypeError; }
            JSON.stringify({
                length: Origin.length,
                fromLength: Origin.from.length,
                tag: Object.prototype.toString.call(a),
                aOpaque: a.opaque,
                bOpaque: b.opaque,
                copyOpaque: copy.opaque,
                copyDistinctObj: copy !== a,
                aSameA: a.isSameOrigin(a),
                aSameSiteA: a.isSameSite(a),
                aSameB: a.isSameOrigin(b),
                aSameSiteB: a.isSameSite(b),
                aSameCopy: a.isSameOrigin(copy),
                aSameSiteCopy: a.isSameSite(copy),
                calledBare,
            })
            "#,
        ),
        r#"{"length":0,"fromLength":1,"tag":"[object Origin]","aOpaque":true,"bOpaque":true,"copyOpaque":true,"copyDistinctObj":true,"aSameA":true,"aSameSiteA":true,"aSameB":false,"aSameSiteB":false,"aSameCopy":true,"aSameSiteCopy":true,"calledBare":true}"#,
    );
}

#[test]
fn origin_from_strings_urls_and_invalid_values() {
    let mut rt = Runtime::new();
    assert_eq!(
        js(
            &mut rt,
            r#"
            const invalid = [null, undefined, 1, 1.1, true, {}, Object, Origin, Origin.from, "", "not-valid"];
            const allThrew = invalid.every(v => {
                try { Origin.from(v); return false; } catch (e) { return e instanceof TypeError; }
            });

            const opaqueUrls = [
                "about:blank",
                "data:text/plain,opaque",
                "file:///path/to/a/file.txt",
                "weird-protocol:whatever",
                "weird-hierarchical-protocol://host/path?etc",
                "blob:weird-protocol:whatever",
            ];
            const opaqueOk = opaqueUrls.every(u => {
                const o1 = Origin.from(u);
                const o2 = Origin.from(new URL(u));
                const o3 = Origin.from(o1);
                return o1.opaque && o2.opaque && o3.opaque
                    && !o1.isSameOrigin(o2) && !o1.isSameSite(o2)
                    && o1.isSameOrigin(o3) && o1.isSameSite(o3);
            });

            const tupleUrls = [
                "http://site.example",
                "https://site.example:123",
                "https://ümlauted.example",
                "https://xn--mlauted-m2a.example",
                "blob:https://example.com/some-guid",
                "https://127.0.0.1/",
                "https://[::1]/",
                "ws://ws.example",
                "wss://wss.example",
                "ftp://example.com/",
            ];
            const tupleOk = tupleUrls.every(u => {
                const o1 = Origin.from(u);
                const o2 = Origin.from(new URL(u));
                const o3 = Origin.from(o1);
                return !o1.opaque && !o2.opaque && !o3.opaque
                    && o1.isSameOrigin(o2) && o1.isSameOrigin(o3);
            });

            const punySame = Origin.from("https://ümlauted.example")
                .isSameOrigin(Origin.from("https://xn--mlauted-m2a.example"));
            const defaultPortSame = Origin.from("https://site.example")
                .isSameOrigin(Origin.from("https://site.example:443"));
            const diffPort = Origin.from("https://site.example")
                .isSameOrigin(Origin.from("https://site.example:123"));
            const diffPortSameSite = Origin.from("https://site.example")
                .isSameSite(Origin.from("https://site.example:123"));

            JSON.stringify({ allThrew, opaqueOk, tupleOk, punySame, defaultPortSame, diffPort, diffPortSameSite })
            "#,
        ),
        r#"{"allThrew":true,"opaqueOk":true,"tupleOk":true,"punySame":true,"defaultPortSame":true,"diffPort":false,"diffPortSameSite":true}"#,
    );
}

#[test]
fn same_site_is_schemeful_and_respects_public_suffixes_and_ips() {
    let mut rt = Runtime::new();
    assert_eq!(
        js(
            &mut rt,
            r#"
            const a = Origin.from("https://a.example");
            const a_a = Origin.from("https://a.a.example");
            const b_a = Origin.from("https://b.a.example");
            const b = Origin.from("https://b.example");
            const httpA = Origin.from("http://a.example");
            const uk1 = Origin.from("https://x.foo.co.uk");
            const uk2 = Origin.from("https://y.foo.co.uk");
            const uk3 = Origin.from("https://bar.co.uk");
            const gh1 = Origin.from("https://alice.github.io");
            const gh2 = Origin.from("https://bob.github.io");
            const ip1 = Origin.from("https://127.0.0.1");
            const ip2 = Origin.from("https://127.0.0.2");
            const ip1Port = Origin.from("https://127.0.0.1:8443");

            let badArgThrows = false;
            try { a.isSameOrigin("https://a.example"); } catch (e) { badArgThrows = e instanceof TypeError; }
            let badThisThrows = false;
            try { Object.getOwnPropertyDescriptor(Origin.prototype, "opaque").get.call({}); } catch (e) { badThisThrows = e instanceof TypeError; }

            JSON.stringify({
                subSameSite: a.isSameSite(a_a) && a_a.isSameSite(b_a),
                diffDomain: a.isSameSite(b),
                schemeful: httpA.isSameSite(a) || a.isSameSite(httpA),
                ukSame: uk1.isSameSite(uk2),
                ukDiff: uk1.isSameSite(uk3),
                ghDiff: gh1.isSameSite(gh2),
                ipDiff: ip1.isSameSite(ip2),
                ipSameHost: ip1.isSameSite(ip1Port),
                badArgThrows,
                badThisThrows,
            })
            "#,
        ),
        r#"{"subSameSite":true,"diffDomain":false,"schemeful":false,"ukSame":true,"ukDiff":false,"ghDiff":false,"ipDiff":false,"ipSameHost":true,"badArgThrows":true,"badThisThrows":true}"#,
    );
}

#[test]
fn worker_global_scope_origin_matches_script_url() {
    let mut rt = Runtime::new();
    js(
        &mut rt,
        r#"
        globalThis.results = [];
        const src = `
            const a = Origin.from(globalThis);
            const b = Origin.from(globalThis);
            self.postMessage({ opaque: a.opaque, same: a.isSameOrigin(b) });
            self.close();
        `;
        const dataUrl = 'data:text/javascript;base64,' + btoa(src);
        globalThis.w = new Worker(dataUrl);
        w.onmessage = (e) => results.push(e.data);
        'started'
        "#,
    );
    for _ in 0..50 {
        rt.wait_for_workers(Duration::from_millis(100));
        rt.run_workers();
        if js(&mut rt, "results.length") != "0" {
            break;
        }
    }
    assert_eq!(
        js(&mut rt, "JSON.stringify(results)"),
        r#"[{"opaque":true,"same":true}]"#,
    );
}
