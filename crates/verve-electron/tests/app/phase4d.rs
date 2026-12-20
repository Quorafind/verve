//! Phase 4D integration tests: `capturePage` (with custom `ShellPort` hook & destroyed error
//! contract), `node:sqlite` in main/renderer, `webContents.findInPage` / `stopFindInPage`, and
//! `webContents.setAudioMuted` forwarding to `RendererGuest`.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::json;
use verve_electron::{NativeImage, Representation};

use crate::support::{App, TIMEOUT};

#[test]
fn capture_page_routes_through_shell_port_crops_rect_and_throws_when_destroyed() {
    let main = r#"
const { app, BrowserWindow } = require('electron');
app.on('window-all-closed', () => {});
globalThis.out = null;
globalThis.loaded = false;
app.whenReady().then(async () => {
  globalThis.win = new BrowserWindow({ show: false, width: 100, height: 80, frame: false });
  await globalThis.win.loadURL('data:text/html,<p>hi</p>');
  globalThis.loaded = true;
});
"#;
    let app = App::launch_script(main, &[]);
    assert!(app.run_until(
        |a| a.eval_main("globalThis.loaded === true") == "true",
        TIMEOUT
    ));

    // Inject a custom capture hook producing a deterministic 20x10 red RGBA image, cropped by rect.
    app.shell.set_capture_hook(Some(
        |_contents, rect: Option<verve_electron::hub::CaptureRect>| {
            let (w, h) = (20u32, 10u32);
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for _ in 0..(w * h) {
                rgba.extend_from_slice(&[200, 10, 20, 255]);
            }
            let img = NativeImage::from_rep(Representation {
                scale: 1.0,
                width: w,
                height: h,
                rgba: rgba.into(),
            });
            Some(match rect {
                Some(r) => img.crop(r.x, r.y, r.width, r.height),
                None => img,
            })
        },
    ));

    let script = r#"
(async () => {
  const full = await win.webContents.capturePage();
  const sub = await win.capturePage({ x: 2, y: 1, width: 6, height: 4 });
  const bmp = sub.toBitmap();
  const wc = win.webContents;
  win.destroy();
  await new Promise((r) => setTimeout(r, 80));
  let destroyedErr = null;
  try {
    await wc.capturePage();
  } catch (e) {
    destroyedErr = e.message;
  }
  globalThis.out = {
    full: full.getSize(),
    sub: sub.getSize(),
    pngLen: full.toPNG().length,
    bmpLen: bmp.length,
    destroyedErr,
  };
})();
1
"#;
    app.eval_main(script);
    assert!(
        app.run_until(
            |a| a.eval_main("globalThis.out !== null") == "true",
            TIMEOUT
        ),
        "console: {:?}",
        app.console()
    );
    let out: serde_json::Value = serde_json::from_str(&app.eval_main("out")).unwrap();
    assert_eq!(out["full"], json!({ "width": 20, "height": 10 }));
    assert_eq!(out["sub"], json!({ "width": 6, "height": 4 }));
    assert!(out["pngLen"].as_u64().unwrap() > 0);
    assert_eq!(out["bmpLen"], json!(6 * 4 * 4));
    assert_eq!(out["destroyedErr"], json!("Object has been destroyed"));
}

#[test]
fn node_sqlite_works_in_main_and_node_enabled_renderer() {
    let main = r#"
const { app, BrowserWindow } = require('electron');
const { DatabaseSync } = require('node:sqlite');

const db = new DatabaseSync(':memory:');
db.exec('CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)');
db.prepare('INSERT INTO items (name) VALUES (?)').run('electron-main');
globalThis.mainRows = db.prepare('SELECT name FROM items').all();
db.close();

app.whenReady().then(() => {
  globalThis.win = new BrowserWindow({
    show: false,
    webPreferences: { nodeIntegration: true, sandbox: false, contextIsolation: false },
  });
  win.loadURL('data:text/html,<p>sqlite</p>');
});
"#;
    let app = App::launch_script(main, &[]);
    assert!(app.run_until(|a| !a.shell.windows().is_empty(), TIMEOUT));
    let contents = app.shell.windows()[0].contents;

    let main_rows: serde_json::Value = serde_json::from_str(&app.eval_main("mainRows")).unwrap();
    assert_eq!(main_rows, json!([{ "name": "electron-main" }]));

    let page_out = app.run_page(
        contents,
        r#"
        const { DatabaseSync } = require('node:sqlite');
        const db = new DatabaseSync(':memory:');
        db.exec('CREATE TABLE t (k TEXT)');
        db.prepare('INSERT INTO t (k) VALUES (?)').run('renderer-ok');
        const row = db.prepare('SELECT k FROM t').get();
        db.close();
        return row.k;
        "#,
        TIMEOUT,
    );
    assert_eq!(page_out["value"], json!("renderer-ok"));
}

#[test]
fn find_in_page_searches_dom_text_cycles_matches_and_resets_on_stop() {
    let main = r#"
const { app, BrowserWindow } = require('electron');
globalThis.results = [];
globalThis.done = false;
app.whenReady().then(async () => {
  const win = new BrowserWindow({ show: false });
  const wc = win.webContents;
  wc.on('found-in-page', (_event, res) => {
    globalThis.results.push({
      id: res.requestId,
      active: res.activeMatchOrdinal,
      matches: res.matches,
      final: res.finalUpdate,
    });
  });
  await wc.loadURL('data:text/html,' + encodeURIComponent(
    '<p>Alpha beta ALPHA</p><script>const hidden = "alpha";</script><div>alpha!</div>'
  ));
  let emptyErr = null;
  try { wc.findInPage(''); } catch (e) { emptyErr = e.message; }
  globalThis.emptyErr = emptyErr;
  const r1 = wc.findInPage('alpha');
  const r2 = wc.findInPage('alpha', { findNext: true, forward: true });
  const r3 = wc.findInPage('alpha', { findNext: true, forward: false });
  const r4 = wc.findInPage('ALPHA', { matchCase: true });
  wc.stopFindInPage('clearSelection');
  const r5 = wc.findInPage('alpha', { forward: false });
  globalThis.reqIds = [r1, r2, r3, r4, r5];
});
"#;
    let app = App::launch_script(main, &[]);
    assert!(
        app.run_until(|a| a.eval_main("results.length >= 5") == "true", TIMEOUT),
        "results: {}, console: {:?}",
        app.eval_main("results"),
        app.console()
    );
    let results: serde_json::Value = serde_json::from_str(&app.eval_main("results")).unwrap();
    let req_ids: serde_json::Value = serde_json::from_str(&app.eval_main("reqIds")).unwrap();
    let ids = req_ids.as_array().unwrap();
    assert_eq!(
        results,
        json!([
            { "id": ids[0], "active": 1, "matches": 3, "final": true },
            { "id": ids[1], "active": 2, "matches": 3, "final": true },
            { "id": ids[2], "active": 1, "matches": 3, "final": true },
            { "id": ids[3], "active": 1, "matches": 1, "final": true },
            { "id": ids[4], "active": 3, "matches": 3, "final": true },
        ])
    );
    assert!(app.eval_main("emptyErr").contains("non-empty"));
}

#[test]
fn set_audio_muted_forwards_to_renderer_guest_and_survives_navigation() {
    let main = r#"
const { app, BrowserWindow } = require('electron');
globalThis.ready = false;
globalThis.nav2 = false;
app.whenReady().then(async () => {
  globalThis.win = new BrowserWindow({ show: false });
  await win.loadURL('data:text/html,<p>one</p>');
  globalThis.ready = true;
});
"#;
    let app = App::launch_script(main, &[]);
    assert!(app.run_until(
        |a| a.eval_main("globalThis.ready === true") == "true",
        TIMEOUT
    ));
    let contents = app.shell.windows()[0].contents;

    let renderer_muted = |app: &App| -> bool {
        let flag = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (f, d) = (Arc::clone(&flag), Arc::clone(&done));
        app.hub.on_renderer(contents, move |guest| {
            f.store(guest.is_audio_muted(), Ordering::SeqCst);
            d.store(true, Ordering::SeqCst);
        });
        assert!(app.run_until(|_| done.load(Ordering::SeqCst), TIMEOUT));
        flag.load(Ordering::SeqCst)
    };

    assert_eq!(app.eval_main("win.webContents.isAudioMuted()"), "false");
    assert!(!renderer_muted(&app));

    app.eval_main("win.webContents.setAudioMuted(true); 1");
    assert_eq!(app.eval_main("win.webContents.isAudioMuted()"), "true");
    assert!(app.run_until(|a| renderer_muted(a), TIMEOUT));

    // Navigating replaces the renderer isolate; mute state must propagate to the new isolate.
    app.eval_main(
        "win.loadURL('data:text/html,<p>two</p>').then(() => { globalThis.nav2 = true; }); 1",
    );
    assert!(app.run_until(
        |a| a.eval_main("globalThis.nav2 === true") == "true",
        TIMEOUT
    ));
    assert_eq!(app.eval_main("win.webContents.isAudioMuted()"), "true");
    assert!(app.run_until(|a| renderer_muted(a), TIMEOUT));

    app.eval_main("win.webContents.audioMuted = false; 1");
    assert_eq!(app.eval_main("win.webContents.isAudioMuted()"), "false");
    assert!(app.run_until(|a| !renderer_muted(a), TIMEOUT));
}
