//! What a numbered world, `executeJavaScript` and a preload import is by the realm's own rules
//! (P27). Electron 39.8.10's answers, observed with this same page (`E:\verve-test\p27`):
//!
//! - a numbered world is a web world whatever the page has: no Node globals, `node:fs` is
//!   `TypeError: Failed to fetch dynamically imported module: node:fs`, a bare name is
//!   `TypeError: Failed to resolve module specifier 'fs'`;
//! - 999 is the preload's world where there is one, and `import()` from a script run in it from
//!   outside is `TypeError: A dynamic import callback was not specified.`; a preload's own
//!   `import('node:fs')` works;
//! - a relative `import()`, from `executeJavaScript`, a world or the page's inline script,
//!   resolves against `document.baseURI`, `<base href>` included.
//!
//! Known differences, not held here: the main world of a page with `nodeIntegration` imports
//! `node:fs` (Electron's fails); `http:` modules that were not in the page's own graph are not
//! loaded; a `nodeIntegration` page with `contextIsolation` and no preload has no isolated
//! world 999 with Node.
#![allow(clippy::unwrap_used)]

use crate::support;
use serde_json::Value;

const MAIN: &str = r#"
const { app, BrowserWindow } = require('electron');
const fs = require('fs'), os = require('os'), path = require('path');
const { pathToFileURL } = require('url');
globalThis.out = {};
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'verve-p27-'));
const put = (rel, text) => { const f = path.join(dir, rel); fs.mkdirSync(path.dirname(f), { recursive: true }); fs.writeFileSync(f, text); };
const inline = '<script>import("./rel.mjs").then(m => { window.__inline = "ok:" + m.default; }, e => { window.__inline = e.name; });</script>';
put('doc/rel.mjs', 'export default "DOC-DIR";');
put('based/rel.mjs', 'export default "BASE";');
put('doc/page.html', '<!doctype html><title>p</title>' + inline);
put('doc/page-base.html', '<!doctype html><base href="../based/"><title>p</title>' + inline);
async function probe() {
  const res = {};
  res.globals = ['require', 'process', 'Buffer', 'global'].map((k) => k + '=' + typeof globalThis[k]).join(' ');
  const t = async (label, spec) => {
    try { const m = await import(spec); res[label] = 'ok:' + (m.default !== undefined ? String(m.default) : 'ns'); }
    catch (x) { res[label] = x.name + ': ' + x.message; }
  };
  await t('node:fs', 'node:fs');
  await t('fs', 'fs');
  await t('lodash', 'lodash');
  await t('./rel.mjs', './rel.mjs');
  await t('./nope.mjs', './nope.mjs');
  await t('data:', 'data:text/javascript,export default 7');
  return JSON.stringify(res);
}
const code = '(' + probe.toString() + ')()';
const one = (v) => JSON.parse(Array.isArray(v) ? v[0] : v);
app.whenReady().then(async () => {
  const win = new BrowserWindow({ show: false, webPreferences: __PREFS__ });
  try {
    await win.loadURL(pathToFileURL(path.join(dir, 'doc/__PAGE__')).href);
    await new Promise((r) => setTimeout(r, 400));
    out.inline = await win.webContents.executeJavaScript('String(window.__inline)');
    out.w0 = one(await win.webContents.executeJavaScript(code));
    out.w999 = one(await win.webContents.executeJavaScriptInIsolatedWorld(999, [{ code }]));
    out.w1000 = one(await win.webContents.executeJavaScriptInIsolatedWorld(1000, [{ code }]));
    out.pre = await win.webContents.executeJavaScriptInIsolatedWorld(999, [{ code: 'String(globalThis.__pre)' }]);
  } catch (x) { out.error = String(x); }
  fs.rmSync(dir, { recursive: true, force: true });
  out.done = true;
});
"#;

/// The same preload in every test that has one: its own `import('node:fs')` and the answer it
/// leaves in its world.
const PRELOAD: &str = r"
import('node:fs').then(
  (m) => { globalThis.__pre = 'ok:' + typeof m.readFileSync; },
  (e) => { globalThis.__pre = e.name + ': ' + e.message; });
";

fn run(prefs: &str, page: &str) -> Value {
    let main = MAIN.replace("__PREFS__", prefs).replace("__PAGE__", page);
    let out = support::report_of(&main, &[("preload.js", PRELOAD)]);
    assert!(out.get("error").is_none(), "{prefs}: {out}");
    out
}

const NODE_FETCH: &str = "TypeError: Failed to fetch dynamically imported module: node:fs";
const FS_BARE: &str = "TypeError: Failed to resolve module specifier 'fs'";
const LODASH: &str = "TypeError: Failed to resolve module specifier 'lodash'";
const NO_GLOBALS: &str = "require=undefined process=undefined Buffer=undefined global=undefined";

/// What an ordinary numbered world answers, wherever it is and whatever its page has.
fn assert_web_world(found: &Value, base: &str, label: &str) {
    assert_eq!(found["globals"], NO_GLOBALS, "{label}: {found}");
    assert_eq!(found["node:fs"], NODE_FETCH, "{label}");
    assert_eq!(found["fs"], FS_BARE, "{label}");
    assert_eq!(found["lodash"], LODASH, "{label}");
    assert_eq!(found["data:"], "ok:7", "{label}");
    assert_eq!(found["./rel.mjs"], base, "{label}");
    let nope = found["./nope.mjs"].as_str().unwrap();
    assert!(
        nope.starts_with("TypeError: Failed to fetch dynamically imported module: file:///"),
        "{label}: {nope}"
    );
    assert!(!nope.contains("os error"), "{label}: {nope}");
}

/// A numbered world's `import()` is the web's, on every page (the sandboxed and the
/// `nodeIntegrationInWorker` variants are not in `electron.json`: they are inferred from the
/// others): with Node (where 999, with no
/// isolation, used to be the page's own world, Node globals and all), with a sandbox, without.
#[test]
fn a_numbered_world_imports_as_the_web_does_on_a_page_that_has_node() {
    for prefs in [
        "{ nodeIntegration: true, contextIsolation: false }",
        "{ nodeIntegration: true, contextIsolation: false, nodeIntegrationInWorker: true }",
        "{ nodeIntegration: true, sandbox: true, contextIsolation: false }",
        "{ nodeIntegration: false, contextIsolation: false }",
        "{ nodeIntegration: false, contextIsolation: true }",
    ] {
        let out = run(prefs, "page.html");
        assert_web_world(&out["w999"], "ok:DOC-DIR", &format!("{prefs} 999"));
        assert_web_world(&out["w1000"], "ok:DOC-DIR", &format!("{prefs} 1000"));
    }
}

/// With isolation and Node but no preload Electron's 999 is the isolated world, which has Node;
/// Verve's has none (a known difference). World 1000 is an ordinary one in both.
#[test]
fn a_numbered_world_beside_isolation_with_node_imports_as_the_web_does() {
    let out = run(
        "{ nodeIntegration: true, contextIsolation: true }",
        "page.html",
    );
    assert_web_world(&out["w1000"], "ok:DOC-DIR", "1000");
}

/// A page without Node imports as the web does in its own world too.
#[test]
fn the_main_world_of_a_page_without_node_imports_as_the_web_does() {
    for prefs in [
        "{ nodeIntegration: false }",
        "{ nodeIntegration: false, sandbox: true }",
    ] {
        let out = run(prefs, "page.html");
        assert_web_world(&out["w0"], "ok:DOC-DIR", prefs);
    }
}

/// Electron 39.8.10: a relative `import()` from `executeJavaScript`, from a world and from the
/// page's own inline script is relative to the document, and to its `<base href>` where it has
/// one, not to the process's working directory.
#[test]
fn a_relative_import_resolves_against_the_documents_base() {
    for prefs in [
        "{ nodeIntegration: false }",
        "{ nodeIntegration: true, contextIsolation: false }",
    ] {
        for (page, base) in [("page.html", "DOC-DIR"), ("page-base.html", "BASE")] {
            let out = run(prefs, page);
            let want = format!("ok:{base}");
            assert_eq!(out["inline"], want, "{prefs} {page}: inline script");
            assert_eq!(out["w0"]["./rel.mjs"], want, "{prefs} {page}: world 0");
            assert_eq!(out["w999"]["./rel.mjs"], want, "{prefs} {page}: world 999");
            assert_eq!(
                out["w1000"]["./rel.mjs"], want,
                "{prefs} {page}: world 1000"
            );
        }
    }
}

/// Electron's preload imports `node:fs`; Verve's does not (a known difference: giving that
/// world Node let the page borrow it), and its own imports are the web's. A script run in the
/// world from outside is refused every `import()`, as Electron 39.8.10 refuses it.
#[test]
fn a_preloads_own_import_is_the_webs_and_a_script_run_in_its_world_is_refused() {
    let out = run(
        "{ nodeIntegration: false, sandbox: false, contextIsolation: true, preload: path.join(__dirname, 'preload.js') }",
        "page.html",
    );
    assert_eq!(out["pre"], NODE_FETCH, "{out}");
    let refused = "TypeError: A dynamic import callback was not specified.";
    for key in [
        "node:fs",
        "fs",
        "lodash",
        "./rel.mjs",
        "./nope.mjs",
        "data:",
    ] {
        assert_eq!(out["w999"][key], refused, "999 {key}");
    }
    // Its page's own world is the web's.
    assert_eq!(out["w0"]["node:fs"], NODE_FETCH);
    assert_eq!(out["w1000"]["node:fs"], NODE_FETCH);
}

const INSERTING_PRELOAD: &str = r"
const { contextBridge } = require('electron');
let preload = 'pending';
// The same specifier, as written, that the page's handler `y` imports: boa keys what a
// referrer loaded by it, and a handler that took this script for its referrer collided here.
import('./store.mjs').then((m) => { preload = m.probe(); }, (e) => { preload = e.name + ': ' + e.message; });
contextBridge.exposeInMainWorld('api', { call: (f) => f() });
contextBridge.exposeInMainWorld('preloadState', { get: () => preload });
window.addEventListener('DOMContentLoaded', () => {
  const s = document.createElement('script');
  s.textContent = 'window.__script = typeof process';
  document.head.appendChild(s);
  const d = document.createElement('div');
  d.id = 'h';
  d.setAttribute('onclick', 'window.__handler = typeof process');
  document.body.appendChild(d);
  d.click();
});
";

const STORE: &str = "export const o = {}; export const probe = () => typeof process;";

const HANDLER_PAGE: &str = r#"<!doctype html><title>t</title>
<div id=x onclick="import('node:fs').then(() => { document.title = 'imported'; }, (e) => { document.title = e.message; })"></div>
<div id=y onclick="import('./store.mjs').then((m) => { window.__y = 'ok:' + typeof m.probe; }, (e) => { window.__y = e.name; })"></div>
<script>
api.call(document.getElementById('x').onclick);
api.call(document.getElementById('y').onclick);
import('./store.mjs').then((m) => { window.__store = [m.probe.constructor('return typeof process')(), m.o.constructor === Object, m.probe()].join(); }, (e) => { window.__store = e.name + ': ' + e.message; });
</script>"#;

const ATTACK_MAIN: &str = r#"
const { app, BrowserWindow } = require('electron');
const { pathToFileURL } = require('url');
globalThis.out = {};
app.whenReady().then(async () => {
  const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: false, sandbox: false, contextIsolation: true, preload: path.join(__dirname, 'preload.js') } });
  try {
    await win.loadFile(path.join(__dirname, 'page.html'));
    await new Promise((r) => setTimeout(r, 600));
    const main = (c) => win.webContents.executeJavaScript(c);
    out.title = await main('document.title');
    out.inserted = await main('[window.__script, window.__handler].join()');
    out.store = await main('String(window.__store)');
    out.y = await main('String(window.__y)');
    out.preload = await main('String(preloadState.get())');
    const url = pathToFileURL(path.join(__dirname, 'store.mjs')).href;
    const code = '(async () => { try { const m = await import(' + JSON.stringify(url) + '); return [m.probe.constructor("return typeof process")(), m.o.constructor === Object].join(); } catch (x) { return x.name + ": " + x.message; } })()';
    const r = await win.webContents.executeJavaScriptInIsolatedWorld(1000, [{ code }]);
    out.world1000 = Array.isArray(r) ? r[0] : r;
  } catch (x) { out.error = String(x); }
  out.done = true;
});
"#;

/// Electron 39.8.10 (`electron-attack.json`): a handler of the page's own, called by a
/// preload's exposed function, imports as the page does (`node:fs` is refused, a sibling module
/// is the document's), though it runs beneath the preload's frames; what the preload inserts
/// into the document runs in the main world, where a page without Node has no `process`; and
/// the preload, the page and world 1000 each have an instance of one module of their own.
#[test]
fn a_handler_called_beneath_the_preload_and_what_it_inserts_are_the_pages() {
    let main = format!("const path = require('path');{ATTACK_MAIN}");
    let out = support::report_of(
        &main,
        &[
            ("preload.js", INSERTING_PRELOAD),
            ("page.html", HANDLER_PAGE),
            ("store.mjs", STORE),
        ],
    );
    assert!(out.get("error").is_none(), "{out}");
    assert_eq!(
        out["title"],
        "Failed to fetch dynamically imported module: node:fs"
    );
    assert_eq!(out["inserted"], "undefined,undefined");
    assert_eq!(out["y"], "ok:function");
    // The page's own instance runs in the page's world, without `process`.
    assert_eq!(out["store"], "undefined,true,undefined");
    // The preload's, in its own world, which has it.
    assert_eq!(out["preload"], "object");
    assert_eq!(out["world1000"], "undefined,true");
}

const MAP_PRELOAD: &str = r"
const { contextBridge } = require('electron');
const lib = location.href.replace(/[^/]*$/, 'lib.mjs');
contextBridge.exposeInMainWorld('api', { load: () => import(lib).then((m) => m.default) });
";

const MAP_PAGE: &str = r#"<!doctype html><title>t</title>
<script type="importmap">{"imports":{"./lib.mjs":"data:text/javascript,export default 'MAPPED:' + typeof process.getBuiltinModule"}}</script>
<script>api.load().then((v) => { document.title = v; }, (e) => { document.title = e.message; });</script>"#;

const MAP_MAIN: &str = r#"
const { app, BrowserWindow } = require('electron');
globalThis.out = {};
app.whenReady().then(async () => {
  const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: false, sandbox: false, contextIsolation: true, preload: path.join(__dirname, 'preload.js') } });
  try {
    await win.loadFile(path.join(__dirname, 'page.html'));
    await new Promise((r) => setTimeout(r, 600));
    out.title = await win.webContents.executeJavaScript('document.title');
  } catch (x) { out.error = String(x); }
  out.done = true;
});
"#;

/// The page's import map is the page's: it cannot choose what the preload's `import()` loads,
/// which would run the page's `data:` module in the preload's realm, beside its `process`.
#[test]
fn the_pages_import_map_does_not_redirect_the_preloads_import() {
    let main = format!("const path = require('path');{MAP_MAIN}");
    let out = support::report_of(
        &main,
        &[
            ("preload.js", MAP_PRELOAD),
            ("page.html", MAP_PAGE),
            ("lib.mjs", "export default 'LIB';"),
        ],
    );
    assert!(out.get("error").is_none(), "{out}");
    assert_eq!(out["title"], "LIB");
}

const DATA_MAIN: &str = r#"
const { app, BrowserWindow } = require('electron');
globalThis.out = {};
const html = '<!doctype html><div id=x onclick="import(\'./x.mjs\').catch((e) => { document.title = e.message; })">x</div>';
app.whenReady().then(async () => {
  const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: false } });
  try {
    await win.loadURL('data:text/html,' + encodeURIComponent(html));
    await win.webContents.executeJavaScript("document.getElementById('x').click()");
    await new Promise((r) => setTimeout(r, 300));
    out.title = await win.webContents.executeJavaScript('document.title');
  } catch (x) { out.error = String(x); }
  out.done = true;
});
"#;

/// A document that cannot be a base (a `data:` page) resolves no relative specifier: not
/// against the process's working directory, whose path it would otherwise be told.
#[test]
fn a_data_page_resolves_no_relative_import_against_the_working_directory() {
    let out = support::report_of(DATA_MAIN, &[]);
    assert!(out.get("error").is_none(), "{out}");
    assert_eq!(out["title"], "Failed to resolve module specifier './x.mjs'");
}
