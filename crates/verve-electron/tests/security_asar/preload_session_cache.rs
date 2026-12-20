//! Verifies preload bytecode cache hits across renderer lifetimes (in both isolated preload
//! worlds and non-isolated worlds) and `session` preload script registration (`registerPreloadScript`,
//! `unregisterPreloadScript`, `getPreloadScripts`, legacy `setPreloads`/`getPreloads`) combined
//! in order with `webPreferences.preload`.
#![allow(clippy::unwrap_used)]

use std::sync::mpsc;

use serde_json::json;
use verve::CodeCacheStats;
use verve_electron::msg::PageEvent;

use crate::support::{App, TIMEOUT};

fn stats_of(app: &App, contents: u32) -> CodeCacheStats {
    let (tx, rx) = mpsc::channel();
    app.hub.on_renderer(contents, move |guest| {
        let _ = tx.send(guest.code_cache_stats());
    });
    rx.recv_timeout(TIMEOUT)
        .expect("renderer answered code_cache_stats")
        .expect("code cache enabled for launched app")
}

fn assert_preload_hits_code_cache(context_isolation: bool) {
    let preload = r#"
const { contextBridge } = require('electron');
function compute(n) {
  let s = 0;
  for (let i = 1; i <= n; i++) s += i;
  return s;
}
const answer = compute(10);
if (process.contextIsolated) {
  contextBridge.exposeInMainWorld('cachedPreload', { answer });
} else {
  window.cachedPreload = { answer };
}
"#;
    let index = "<!doctype html><html><head><title>p</title></head><body>ok</body></html>";
    let main = format!(
        r#"
const path = require('node:path');
const {{ app, BrowserWindow }} = require('electron');
app.on('window-all-closed', () => {{}});
globalThis.ready = false;

globalThis.openWin = async (name) => {{
  const win = new BrowserWindow({{
    show: false,
    webPreferences: {{
      contextIsolation: {context_isolation},
      preload: path.join(__dirname, 'preload.js'),
    }},
  }});
  globalThis[name] = win;
  await win.loadFile(path.join(__dirname, 'index.html'));
  return win.webContents.id;
}};

app.whenReady().then(() => {{
  globalThis.ready = true;
}});
"#
    );

    let app = App::launch_script(&main, &[("preload.js", preload), ("index.html", index)]);
    assert!(app.run_until(
        |a| a.eval_main("globalThis.ready === true") == "true",
        TIMEOUT
    ));

    // First renderer compiles and stores the preload script.
    app.eval_main("openWin('w1').then((id) => { globalThis.id1 = id; }); 1");
    assert!(app.run_until(
        |a| a.eval_main("typeof globalThis.id1 === 'number'") == "true",
        TIMEOUT
    ));
    let id1: u32 = app.eval_main("id1").parse().unwrap();
    assert_eq!(app.eval_renderer(id1, "window.cachedPreload.answer"), "55");
    let first = stats_of(&app, id1);
    assert!(
        first.script_stored >= 1 && first.script_refused == 0,
        "first load stored preload (isolation={context_isolation}): {first:?}"
    );

    // Destroying w1 shuts down its RendererGuest and flushes the renderer code cache pack.
    app.eval_main("w1.destroy(); 1");
    assert!(app.run_until(|a| !a.hub.has_renderer(id1), TIMEOUT));
    // Give the retired isolate thread a brief moment to complete flush_code_cache on shutdown.
    std::thread::sleep(std::time::Duration::from_millis(120));

    // Second renderer loads the exact same preload and must hit the cached bytecode.
    app.eval_main("openWin('w2').then((id) => { globalThis.id2 = id; }); 1");
    assert!(app.run_until(
        |a| a.eval_main("typeof globalThis.id2 === 'number'") == "true",
        TIMEOUT
    ));
    let id2: u32 = app.eval_main("id2").parse().unwrap();
    assert_eq!(app.eval_renderer(id2, "window.cachedPreload.answer"), "55");
    let second = stats_of(&app, id2);
    assert!(
        second.script_hits >= 1 && second.script_misses == 0 && second.script_refused == 0,
        "second load hit preload cache (isolation={context_isolation}): {second:?}"
    );
}

#[test]
fn preload_code_cache_hits_on_second_load_in_isolated_and_main_worlds() {
    assert_preload_hits_code_cache(true);
    assert_preload_hits_code_cache(false);
}

const SESSION_PRELOAD_MAIN: &str = r#"
const path = require('node:path');
const { app, BrowserWindow, session } = require('electron');
globalThis.done = false;

app.whenReady().then(async () => {
  const s = session.defaultSession;
  const pLegacy = path.join(__dirname, 'legacy.js');
  const pA = path.join(__dirname, 'regA.js');
  const pB = path.join(__dirname, 'regB.js');
  const pPage = path.join(__dirname, 'page.js');

  s.setPreloads([pLegacy]);
  const idA = s.registerPreloadScript({ type: 'frame', filePath: pA, id: 'custom-a' });
  const idB = s.registerPreloadScript({ type: 'frame', filePath: pB });

  globalThis.beforeList = {
    legacy: s.getPreloads().map((p) => path.basename(p)),
    scripts: s.getPreloadScripts().map((x) => ({ id: x.id, type: x.type, base: path.basename(x.filePath) })),
    idA,
    idB,
  };

  const w1 = new BrowserWindow({ show: false, webPreferences: { preload: pPage } });
  await w1.loadFile(path.join(__dirname, 'index.html'));
  globalThis.c1 = w1.webContents.id;

  // Unregister regB and clear legacy preloads; next window should only run regA + page.
  s.unregisterPreloadScript(idB);
  s.setPreloads([]);
  globalThis.afterList = s.getPreloadScripts().map((x) => x.id);

  const w2 = new BrowserWindow({ show: false, webPreferences: { preload: pPage } });
  await w2.loadFile(path.join(__dirname, 'index.html'));
  globalThis.c2 = w2.webContents.id;
  globalThis.done = true;
});
"#;

const SESSION_PRELOAD_FILES: &[(&str, &str)] = &[
    (
        "legacy.js",
        "globalThis.__order = globalThis.__order || [];\n\
         globalThis.__order.push('legacy:' + typeof process + ':' + typeof Buffer);",
    ),
    (
        "regA.js",
        "globalThis.__order = globalThis.__order || [];\n\
         globalThis.__order.push('regA:' + typeof process + ':' + typeof Buffer);",
    ),
    (
        "regB.js",
        "globalThis.__order = globalThis.__order || [];\n\
         globalThis.__order.push('regB');",
    ),
    (
        "page.js",
        "const { contextBridge } = require('electron');\n\
         globalThis.__order = globalThis.__order || [];\n\
         globalThis.__order.push('page:' + typeof process + ':' + typeof Buffer);\n\
         contextBridge.exposeInMainWorld('preloadOrder', globalThis.__order.slice());",
    ),
    (
        "index.html",
        "<!doctype html><html><head><title>ord</title></head><body>ok</body></html>",
    ),
];

#[test]
fn session_preloads_run_in_order_before_web_preferences_preload_and_unregister() {
    let app = App::launch_script(SESSION_PRELOAD_MAIN, SESSION_PRELOAD_FILES);
    assert!(
        app.run_until(
            |a| a.eval_main("globalThis.done === true") == "true",
            TIMEOUT
        ),
        "console: {:?}",
        app.console()
    );
    let c1: u32 = app.eval_main("c1").parse().unwrap();
    let c2: u32 = app.eval_main("c2").parse().unwrap();
    assert!(app.run_until(
        |a| {
            a.hub
                .page_events(c2)
                .iter()
                .any(|e| matches!(e, PageEvent::DidFinishLoad))
        },
        TIMEOUT
    ));

    let order1: serde_json::Value =
        serde_json::from_str(&app.eval_renderer(c1, "window.preloadOrder")).unwrap();
    assert_eq!(
        order1,
        json!([
            "legacy:object:function",
            "regA:object:function",
            "regB",
            "page:object:function"
        ])
    );

    let order2: serde_json::Value =
        serde_json::from_str(&app.eval_renderer(c2, "window.preloadOrder")).unwrap();
    assert_eq!(
        order2,
        json!(["regA:object:function", "page:object:function"])
    );

    let before: serde_json::Value = serde_json::from_str(&app.eval_main("beforeList")).unwrap();
    assert_eq!(before["idA"], json!("custom-a"));
    assert_eq!(before["legacy"], json!(["legacy.js"]));
    assert_eq!(before["scripts"].as_array().unwrap().len(), 2);

    let after: serde_json::Value = serde_json::from_str(&app.eval_main("afterList")).unwrap();
    assert_eq!(after, json!(["custom-a"]));
}
