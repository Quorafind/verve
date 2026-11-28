//! What a page's new realms are granted is what the host says, not what the runtime's defaults
//! are (P27). A page's workers have Node only where `Options::workers_node` says so, and a
//! relative `import()` from a script without an address of its own resolves against
//! `document.baseURI`, `<base href>` included, as Electron 39.8.10's does.

#![allow(clippy::unwrap_used)]

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{Page, on_page};
use verve_dom::Options;

/// What a blob worker of `page` says of its own globals.
fn worker_globals(page: &mut Page) -> String {
    page.eval(
        "globalThis.heard = [];
         const body = \"postMessage(['require','process','Buffer','global'].map((k) => k + '=' + typeof self[k]).join(' '))\";
         const w = new Worker(URL.createObjectURL(new Blob([body])));
         w.onmessage = (e) => heard.push(e.data); 1",
    );
    for _ in 0..100 {
        page.runtime.wait_for_workers(Duration::from_millis(100));
        page.runtime.run_workers();
        if page.eval("heard.length") != "0" {
            break;
        }
    }
    page.eval("heard[0]")
}

#[test]
fn the_workers_of_a_page_have_no_node_unless_the_host_says() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(
            worker_globals(&mut page),
            "require=undefined process=undefined Buffer=undefined global=undefined"
        );
    });
}

#[test]
fn the_workers_of_a_page_the_host_gave_node_have_it() {
    on_page(|| {
        let mut page = Page::new(Options {
            workers_node: true,
            ..Options::default()
        });
        assert_eq!(
            worker_globals(&mut page),
            "require=function process=object Buffer=function global=object"
        );
    });
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "verve-dom-realm-grants-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("doc")).unwrap();
    std::fs::create_dir_all(dir.join("based")).unwrap();
    std::fs::write(dir.join("doc/rel.mjs"), "export default 'DOC-DIR';").unwrap();
    std::fs::write(dir.join("based/rel.mjs"), "export default 'BASE';").unwrap();
    dir
}

const IMPORT: &str = "import('./rel.mjs').then((m) => { window.out = 'ok:' + m.default; }, (e) => { window.out = e.name; });";

/// The page at `doc/page.html` of a folder holding `html`, loaded as a `file:` page.
fn local_page(dir: &std::path::Path, html: &str) -> Page {
    let url = url::Url::from_file_path(dir.join("doc/page.html")).unwrap();
    let mut page = Page::new(Options::default());
    page.document
        .load_html(&mut page.runtime, url.as_str(), html);
    page.settle();
    page
}

#[test]
fn a_script_run_from_outside_resolves_against_the_document() {
    on_page(|| {
        let dir = folder("outside");
        let mut page = local_page(&dir, "<!doctype html><title>p</title>");
        page.eval(IMPORT);
        page.settle();
        assert_eq!(page.eval("window.out"), "ok:DOC-DIR");
        std::fs::remove_dir_all(dir).ok();
    });
}

#[test]
fn a_base_element_is_where_an_import_resolves_from() {
    on_page(|| {
        let dir = folder("base");
        let html = format!(
            "<!doctype html><base href=\"../based/\"><title>p</title><script>{IMPORT}</script>"
        );
        let mut page = local_page(&dir, &html);
        // The page's own inline script, and a script run from outside, agree.
        assert_eq!(page.eval("window.out"), "ok:BASE");
        page.eval(&format!("window.out = ''; {IMPORT}"));
        page.settle();
        assert_eq!(page.eval("window.out"), "ok:BASE");
        std::fs::remove_dir_all(dir).ok();
    });
}

#[test]
fn an_import_in_a_world_resolves_against_the_document_too() {
    on_page(|| {
        let dir = folder("world");
        let mut page = local_page(&dir, "<!doctype html><title>p</title>");
        let world = page
            .document
            .create_world(&mut page.runtime)
            .expect("a world");
        let previous = page.runtime.enter_world(world);
        page.eval(IMPORT);
        page.settle();
        let out = page.eval("window.out");
        page.runtime.enter_world(previous);
        assert_eq!(out, "ok:DOC-DIR");
        std::fs::remove_dir_all(dir).ok();
    });
}

/// Chromium compiles the document's scripts and content-attribute handlers in the main world,
/// whoever put them in the document: what a script of an isolated world inserts is the page's,
/// with the page's globals and not the isolated world's.
#[test]
fn what_an_isolated_world_inserts_runs_in_the_main_world() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.document.load_html(
            &mut page.runtime,
            "https://example.test/",
            "<!doctype html><title>t</title>",
        );
        page.settle();
        let world = page
            .document
            .create_world(&mut page.runtime)
            .expect("a world");
        let previous = page.runtime.enter_world(world);
        page.eval(
            "globalThis.mark = 'isolated';
             const s = document.createElement('script');
             s.textContent = 'globalThis.scriptSaw = typeof mark';
             document.head.appendChild(s);
             const d = document.createElement('div');
             d.id = 'h';
             d.setAttribute('onclick', 'globalThis.handlerSaw = typeof mark');
             document.body.appendChild(d);",
        );
        page.runtime.enter_world(previous);
        // Both ran in the main world, where `mark` is the isolated world's own.
        assert_eq!(page.eval("typeof scriptSaw"), "string");
        assert_eq!(page.eval("scriptSaw"), "undefined");
        page.eval("document.getElementById('h').click()");
        assert_eq!(page.eval("handlerSaw"), "undefined");
        let previous = page.runtime.enter_world(world);
        assert_eq!(
            page.eval("typeof scriptSaw + typeof handlerSaw"),
            "undefinedundefined"
        );
        page.runtime.enter_world(previous);
    });
}

/// A content-attribute handler is a script of the document: its `import()` resolves against
/// the document's base, whoever calls it and whatever script is running when it is compiled.
#[test]
fn a_handler_imports_against_the_document_base() {
    on_page(|| {
        let dir = folder("handler");
        let html = "<!doctype html><base href=\"../based/\"><title>p</title>\
            <div id=x onclick=\"import('./rel.mjs').then((m) => { window.out = 'ok:' + m.default; }, (e) => { window.out = e.name; })\"></div>";
        let mut page = local_page(&dir, html);
        // Called from a module of another folder, which is the script running when it is
        // called: the handler resolves against the document's base, not against `lib/`.
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        let caller = url::Url::from_file_path(dir.join("lib/app.mjs")).unwrap();
        page.runtime
            .load_esm(
                std::path::Path::new(caller.as_str()),
                "document.getElementById('x').click();",
            )
            .expect("the module runs");
        page.settle();
        assert_eq!(page.eval("window.out"), "ok:BASE");
        std::fs::remove_dir_all(dir).ok();
    });
}

/// Chromium resolves a handler's import against the document's current address and its
/// `<base>`: after `history.replaceState` too, whichever address the handler was compiled
/// under. The same handler is called before and after, two answers for one specifier.
#[test]
fn a_handler_imports_against_the_document_base_after_the_address_changes() {
    on_page(|| {
        let dir = folder("moved");
        let html = "<!doctype html><base href=\"../based/\"><title>p</title>\
            <div id=x onclick=\"import('./rel.mjs').then((m) => { window.out = 'ok:' + m.default; }, (e) => { window.out = e.name; })\"></div>\
            <script>history.replaceState(null, '', location.pathname + '?v=2');</script>";
        let mut page = local_page(&dir, html);
        for _ in 0..2 {
            page.eval("window.out = 'pending'; document.getElementById('x').click()");
            page.settle();
            assert_eq!(page.eval("window.out"), "ok:BASE");
        }
        // An inline script of the document, named after the address it had, too.
        page.eval("history.pushState(null, '', location.pathname + '?v=3')");
        page.eval("document.getElementById('x').click()");
        page.settle();
        assert_eq!(page.eval("window.out"), "ok:BASE");
        std::fs::remove_dir_all(dir).ok();
    });
}

/// A document that cannot be a base resolves no relative import, and says so as a browser
/// does, with no path of the process's.
#[test]
fn a_document_that_is_no_base_resolves_no_relative_import() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.runtime.set_web_modules(true);
        page.eval("import('./x.mjs').catch((e) => { window.out = e.name + ': ' + e.message; })");
        page.settle();
        assert_eq!(
            page.eval("window.out"),
            "TypeError: Failed to resolve module specifier './x.mjs'"
        );
    });
}
