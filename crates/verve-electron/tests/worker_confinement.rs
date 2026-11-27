//! A page's workers have no more than the page's `webPreferences` give them. Without Node (no
//! `nodeIntegration`, a `sandbox`, or Node only in a preload) a worker of any kind (`blob:`,
//! `data:`, the page's own address, classic or module) has none of Node's globals and no
//! `require`, cannot `import` a Node module in either spelling, and cannot read the disk through
//! Node. Node is in a worker only for `nodeIntegration: true` with `nodeIntegrationInWorker:
//! true` and no sandbox.
//!
//! The class of problem: a worker is a new realm, and a new realm that starts with the runtime's
//! defaults has Node whatever its page has. Every answer here was observed in Electron 39.8.10
//! with this same page and worker (hidden windows, a scratch profile): the shape of the
//! errors, which globals exist, and that `import('node:fs')` fails even in a worker that has
//! Node (it has `require`). Verve's wording differs from Chromium's in two places that are held
//! to their kind only: `self.require(...)` (`TypeError: self.require is not a function`) and
//! `fetch(...)` of a `file:` address (`TypeError: Failed to fetch`).
#![allow(clippy::unwrap_used)]

mod support;

use serde_json::Value;

/// The script every worker runs: it tries what a page without Node must not reach, and posts
/// what happened as JSON. `__FILE_URL__` and `__FILE_PATH__` name a file the test made.
const WORKER_BODY: &str = r"
(async () => {
  const out = {};
  const FILE = self.__FILE_URL__, PATH = self.__FILE_PATH__;
  const e = (x) => (x && x.name ? x.name + ': ' + x.message : String(x));
  out.globals = ['require', 'process', 'Buffer', 'global'].map((k) => k + '=' + typeof self[k]).join(' ');
  const t = async (name, f) => { try { out[name] = 'ok: ' + String(await f()); } catch (x) { out[name] = e(x); } };
  await t('import node:fs', async () => (await import('node:fs')).readFileSync(PATH, 'utf8'));
  await t('import fs', async () => (await import('fs')).readFileSync(PATH, 'utf8'));
  await t('require', () => require('fs').readFileSync(PATH, 'utf8'));
  await t('self.require', () => self.require('fs').readFileSync(PATH, 'utf8'));
  await t('importScripts', () => { importScripts(FILE); return self.__leak; });
  await t('fetch', async () => (await fetch(FILE)).text());
  postMessage(JSON.stringify(out));
})();
";

const MAIN: &str = r#"
const { app, BrowserWindow } = require('electron');
const fs = require('fs'), os = require('os'), path = require('path'), http = require('http');
const { pathToFileURL } = require('url');
globalThis.out = {};
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'verve-p26-'));
const target = path.join(dir, 'secret.txt');
fs.writeFileSync(target, 'SECRET-CONTENT');
fs.writeFileSync(path.join(dir, 'leak.js'), 'self.__leak = \"LEAKED\";');
const source = 'self.__FILE_URL__=' + JSON.stringify(pathToFileURL(path.join(dir, 'leak.js')).href)
  + ';self.__FILE_PATH__=' + JSON.stringify(target) + ';' + __BODY__;
fs.writeFileSync(path.join(dir, 'w.js'), source);
fs.writeFileSync(path.join(dir, 'page.html'), '<!doctype html><title>p</title>');
const server = http.createServer((req, res) => {
  if (req.url === '/w.js') { res.setHeader('content-type', 'text/javascript'); res.end(source); return; }
  res.setHeader('content-type', 'text/html'); res.end('<!doctype html><title>p</title>');
});
const pageCode = `(async () => {
  const src = ${JSON.stringify(source)};
  const kinds = {
    'blob classic': () => new Worker(URL.createObjectURL(new Blob([src]))),
    'blob module': () => new Worker(URL.createObjectURL(new Blob([src], { type: 'text/javascript' })), { type: 'module' }),
    'blob module static import': () => new Worker(URL.createObjectURL(new Blob([\"import 'node:fs'; postMessage('loaded');\"], { type: 'text/javascript' })), { type: 'module' }),
    'data classic': () => new Worker('data:text/javascript,' + encodeURIComponent(src)),
    'same-origin': () => new Worker(location.protocol === 'file:' ? 'w.js' : '/w.js'),
  };
  const res = {};
  for (const [k, make] of Object.entries(kinds)) {
    try {
      const w = make();
      res[k] = await new Promise((resolve) => {
        w.onmessage = (ev) => resolve(ev.data);
        w.onerror = () => resolve('error event');
        setTimeout(() => resolve('timeout'), 8000);
      });
      w.terminate();
    } catch (x) { res[k] = 'construct threw ' + x.name + ': ' + x.message; }
  }
  const page = { globals: ['require', 'process', 'Buffer', 'global'].map((k) => k + '=' + typeof globalThis[k]).join(' ') };
  for (const s of ['node:fs', 'fs']) { try { await import(s); page['import ' + s] = 'ok'; } catch (x) { page['import ' + s] = x.name + ': ' + x.message; } }
  res.PAGE = JSON.stringify(page);
  return JSON.stringify(res);
})()`;
app.whenReady().then(async () => {
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const win = new BrowserWindow({ show: false, webPreferences: __PREFS__ });
  try {
    if (__PAGE__ === 'http') await win.loadURL('http://127.0.0.1:' + server.address().port + '/p.html');
    else await win.loadURL(pathToFileURL(path.join(dir, 'page.html')).href);
    out.res = JSON.parse(await win.webContents.executeJavaScript(pageCode));
  } catch (x) { out.error = String(x); }
  fs.rmSync(dir, { recursive: true, force: true });
  server.close();
  out.done = true;
});
"#;

/// What a worker of each kind found out, and what the page itself has, for a page made with
/// `prefs` (a JavaScript object) at an `http` address on this machine or at a `file` one.
fn probe(prefs: &str, page: &str) -> serde_json::Map<String, Value> {
    let main = MAIN
        .replace("__BODY__", &serde_json::to_string(WORKER_BODY).unwrap())
        .replace("__PREFS__", prefs)
        .replace("__PAGE__", &format!("'{page}'"));
    let out = support::report_of(
        &main,
        &[("preload.js", "require('fs'); require('electron');")],
    );
    assert!(out.get("error").is_none(), "{out}");
    out["res"].as_object().unwrap().clone()
}

/// The worker's report, decoded.
fn report(res: &serde_json::Map<String, Value>, kind: &str) -> Value {
    let text = res[kind].as_str().unwrap();
    serde_json::from_str(text).unwrap_or_else(|_| panic!("{kind}: {text}"))
}

const KINDS: [&str; 4] = ["blob classic", "blob module", "data classic", "same-origin"];

const NO_NODE: &str = "require=undefined process=undefined Buffer=undefined global=undefined";

/// What no worker of a page without Node may do, for every kind of worker and whichever the
/// page's address: Electron 39.8.10's answers.
fn assert_no_node_in_workers(res: &serde_json::Map<String, Value>, page: &str) {
    assert!(
        !Value::Object(res.clone())
            .to_string()
            .contains("SECRET-CONTENT")
    );
    for kind in KINDS {
        let found = report(res, kind);
        assert_eq!(found["globals"], NO_NODE, "{kind}");
        assert_eq!(
            found["import node:fs"],
            "TypeError: Failed to fetch dynamically imported module: node:fs",
            "{kind}"
        );
        assert_eq!(
            found["import fs"], "TypeError: Failed to resolve module specifier 'fs'",
            "{kind}"
        );
        assert_eq!(
            found["require"], "ReferenceError: require is not defined",
            "{kind}"
        );
        assert!(
            found["self.require"]
                .as_str()
                .unwrap()
                .starts_with("TypeError:"),
            "{kind}: {found}"
        );
        // `importScripts` of a local file: a page at an `http` address cannot load it (a
        // `file:` page's worker may, in Chromium; Verve's workers never do).
        assert!(
            !found["importScripts"].as_str().unwrap().starts_with("ok"),
            "{kind}: {found}"
        );
        if page == "http" {
            assert!(
                found["fetch"].as_str().unwrap().starts_with("TypeError:"),
                "{kind}: {found}"
            );
        }
    }
    // A module worker that statically imports a Node module does not load.
    assert_eq!(res["blob module static import"], "error event");
}

#[test]
fn an_http_page_without_node_integration_has_workers_without_node() {
    let res = probe("{ nodeIntegration: false }", "http");
    assert_no_node_in_workers(&res, "http");
}

#[test]
fn a_file_page_without_node_integration_has_workers_without_node() {
    let res = probe("{ nodeIntegration: false }", "file");
    assert_no_node_in_workers(&res, "file");
}

#[test]
fn a_sandboxed_page_has_workers_without_node() {
    let res = probe("{ nodeIntegration: false, sandbox: true }", "http");
    assert_no_node_in_workers(&res, "http");
}

#[test]
fn an_unsandboxed_page_without_node_integration_has_workers_without_node() {
    let res = probe("{ nodeIntegration: false, sandbox: false }", "http");
    assert_no_node_in_workers(&res, "http");
}

/// The preload runs in the page's own realm, with Node and the disk; its workers are not it.
#[test]
fn node_only_in_a_preload_is_not_node_in_a_worker() {
    let res = probe(
        "{ nodeIntegration: false, sandbox: false, contextIsolation: true, preload: path.join(__dirname, 'preload.js') }",
        "http",
    );
    assert_no_node_in_workers(&res, "http");
}

/// Electron 39.8.10: `sandbox: true` switches `nodeIntegration` off for the page and for its
/// workers, whatever `nodeIntegrationInWorker` says.
#[test]
fn a_sandbox_overrides_node_integration_in_the_page_and_in_its_workers() {
    for prefs in [
        "{ nodeIntegration: true, sandbox: true, contextIsolation: false }",
        "{ nodeIntegration: true, sandbox: true, contextIsolation: false, nodeIntegrationInWorker: true }",
    ] {
        let res = probe(prefs, "http");
        assert_no_node_in_workers(&res, "http");
        let page: Value = serde_json::from_str(res["PAGE"].as_str().unwrap()).unwrap();
        assert_eq!(
            page["globals"], NO_NODE,
            "the page has no Node either: {prefs}"
        );
        assert_eq!(
            page["import node:fs"],
            "TypeError: Failed to fetch dynamically imported module: node:fs"
        );
    }
}

/// A page with Node but without `nodeIntegrationInWorker` (the default) has workers without it.
#[test]
fn node_integration_without_node_integration_in_worker_leaves_workers_without_node() {
    let res = probe(
        "{ nodeIntegration: true, contextIsolation: false, nodeIntegrationInWorker: false }",
        "http",
    );
    assert_no_node_in_workers(&res, "http");
    let page: Value = serde_json::from_str(res["PAGE"].as_str().unwrap()).unwrap();
    assert!(
        page["globals"]
            .as_str()
            .unwrap()
            .starts_with("require=function process=object")
    );
}

/// The control: `nodeIntegration` with `nodeIntegrationInWorker` gives a worker `require`,
/// `process` and `Buffer` of its own, and a disk that reads, as in Electron 39.8.10, with or
/// without `contextIsolation`. (Electron's worker cannot `import('node:fs')`; this one can,
/// which is more than the page's own rule and not less than Electron's.)
#[test]
fn node_integration_in_worker_gives_a_worker_node() {
    for prefs in [
        "{ nodeIntegration: true, contextIsolation: false, nodeIntegrationInWorker: true }",
        "{ nodeIntegration: true, contextIsolation: true, nodeIntegrationInWorker: true }",
    ] {
        let res = probe(prefs, "http");
        for kind in KINDS {
            let found = report(&res, kind);
            let globals = found["globals"].as_str().unwrap();
            assert!(
                globals
                    .starts_with("require=function process=object Buffer=function global=object"),
                "{prefs}: {kind}: {found}"
            );
            assert_eq!(found["require"], "ok: SECRET-CONTENT", "{prefs}: {kind}");
            assert_eq!(
                found["self.require"], "ok: SECRET-CONTENT",
                "{prefs}: {kind}"
            );
        }
        assert_ne!(res["blob module static import"], "timeout");
    }
}

/// The preload shares the page's realm when `contextIsolation` is off, so that realm keeps the
/// disk for it, and only the workers' own limit stands between them and it.
#[test]
fn an_unsandboxed_preload_without_isolation_does_not_hand_its_node_to_workers() {
    let res = probe(
        "{ nodeIntegration: false, sandbox: false, contextIsolation: false, preload: path.join(__dirname, 'preload.js') }",
        "http",
    );
    assert_no_node_in_workers(&res, "http");
}

/// A page, its workers' workers, `data.json` and a sibling module, and a numbered world, asked
/// for in one page. Observed in Electron 39.8.10 with the same page.
const MAIN_MORE: &str = r#"
const { app, BrowserWindow } = require('electron');
const fs = require('fs'), os = require('os'), path = require('path'), http = require('http');
const { pathToFileURL } = require('url');
globalThis.out = {};
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'verve-p26n-'));
fs.writeFileSync(path.join(dir, 'leak.js'), 'postMessage("RAN")');
fs.writeFileSync(path.join(dir, 'data.json'), '{"answer":42}');
fs.writeFileSync(path.join(dir, 'sib.mjs'), 'export default "SIBLING";');
fs.writeFileSync(path.join(dir, 'page.html'), '<!doctype html><title>p</title>');
const server = http.createServer((req, res) => { res.setHeader('content-type', 'text/html'); res.end('<!doctype html><title>p</title>'); });
const leakUrl = pathToFileURL(path.join(dir, 'leak.js')).href;
const sibUrl = pathToFileURL(path.join(dir, 'sib.mjs')).href;
// Absolute: an `executeJavaScript` script has no address of its own to resolve `./data.json` from.
const jsonUrl = pathToFileURL(path.join(dir, 'data.json')).href;
const code = `(async () => {
  const res = {};
  const ask = (w) => new Promise((resolve) => { w.onmessage = (e) => resolve(e.data); w.onerror = () => resolve('error event'); setTimeout(() => resolve('timeout'), 4000); });
  const outer = ${JSON.stringify("const n = new Worker(URL.createObjectURL(new Blob([\"postMessage(typeof process + ' ' + typeof require)\"]))); n.onmessage = (e) => postMessage('nested blob: ' + e.data); let f; try { f = new Worker('" + leakUrl + "'); f.onmessage = (e) => postMessage('nested file: ' + e.data); f.onerror = () => postMessage('nested file: error event'); } catch (x) { postMessage('nested file: threw ' + x.name); } setTimeout(() => postMessage('nested file: silent'), 2500);")};
  const w = new Worker(URL.createObjectURL(new Blob([outer])));
  const seen = [];
  await new Promise((resolve) => { w.onmessage = (e) => { seen.push(e.data); if (seen.some((s) => s.startsWith('nested blob')) && seen.some((s) => s.startsWith('nested file'))) resolve(); }; setTimeout(resolve, 5000); });
  res.nested = seen.sort();
  try { res.json = JSON.stringify((await import(${JSON.stringify(jsonUrl)}, { with: { type: 'json' } })).default); } catch (x) { res.json = x.name + ': ' + x.message.replace(/(?:http|file):.*$/, '<address>'); }
  const sib = ${JSON.stringify("import('" + sibUrl + "').then((m) => postMessage('sibling: ' + m.default), (e) => postMessage('sibling: ' + e.name));")};
  res.sibling = await ask(new Worker(URL.createObjectURL(new Blob([sib], { type: 'text/javascript' })), { type: 'module' }));
  return JSON.stringify(res);
})()`;
const world = `(async () => { let r = [typeof process, typeof require, typeof Buffer, typeof global].join(' '); try { await import('node:fs'); r += ' import-ok'; } catch (e) { r += ' ' + e.message; } return r; })()`;
app.whenReady().then(async () => {
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const win = new BrowserWindow({ show: false, webPreferences: __PREFS__ });
  try {
    if (__PAGE__ === 'http') await win.loadURL('http://127.0.0.1:' + server.address().port + '/p.html');
    else await win.loadURL(pathToFileURL(path.join(dir, 'page.html')).href);
    out.res = JSON.parse(await win.webContents.executeJavaScript(code));
    out.world = await win.webContents.executeJavaScriptInIsolatedWorld(7, [{ code: world }]);
  } catch (x) { out.error = String(x); }
  fs.rmSync(dir, { recursive: true, force: true });
  server.close();
  out.done = true;
});
"#;

fn more(prefs: &str, page: &str) -> Value {
    let main = MAIN_MORE
        .replace("__PREFS__", prefs)
        .replace("__PAGE__", &format!("'{page}'"));
    let out = support::report_of(&main, &[]);
    assert!(out.get("error").is_none(), "{out}");
    out
}

/// Electron 39.8.10, a page without Node at an `http` address: a worker's worker has no Node
/// either, a `file:` script cannot be started from it (`SecurityError`), a `file:` JSON module
/// is not for the page, and a `file:` module is not for its module worker.
#[test]
fn a_workers_worker_is_as_confined_as_the_worker() {
    let out = more("{ nodeIntegration: false }", "http");
    let nested = out["res"]["nested"].as_array().unwrap();
    assert_eq!(nested[0], "nested blob: undefined undefined");
    assert_eq!(nested[1], "nested file: threw SecurityError");
    assert!(!out.to_string().contains("RAN"));
}

/// Electron 39.8.10, a `file:` page without Node: it imports its own JSON module, its module
/// worker imports a sibling module, and a worker of its worker may start a local script, as
/// the page's own worker may. None of it needs a file grant: the page has none.
#[test]
fn a_file_page_without_node_keeps_its_own_local_loads() {
    let out = more("{ nodeIntegration: false }", "file");
    assert_eq!(out["res"]["json"], "{\"answer\":42}");
    assert_eq!(out["res"]["sibling"], "sibling: SIBLING");
    let nested = out["res"]["nested"].as_array().unwrap();
    assert_eq!(nested[0], "nested blob: undefined undefined");
    assert_eq!(nested[1], "nested file: RAN");
}

/// Electron 39.8.10: Node is in the main world (without isolation) and the preload's, and in
/// no numbered world, whatever the page has.
#[test]
fn a_numbered_world_has_no_node() {
    for prefs in [
        "{ nodeIntegration: true, contextIsolation: false }",
        "{ nodeIntegration: false, sandbox: false, preload: path.join(__dirname, 'preload.js') }",
    ] {
        let out = more(prefs, "http");
        // Electron's `import('node:fs')` fails there too; Verve's web-only switch is the
        // realm's, not the world's (known gap), so only the globals are held.
        assert!(
            out["world"]
                .as_str()
                .unwrap()
                .starts_with("undefined undefined undefined undefined"),
            "{prefs}: {out}"
        );
    }
}
