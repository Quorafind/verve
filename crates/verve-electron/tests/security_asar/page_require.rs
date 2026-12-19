//! A page with Node that is not a `file:` page (here `app://`) resolves `require('name')` from
//! the app's folder, so a package in the app's `node_modules` is found. Electron 39.8.10 does the
//! same: `module.paths` of such a page starts at the app's `node_modules`, whatever the working
//! directory is.
#![allow(clippy::unwrap_used)]

use crate::support;
#[test]
fn a_custom_scheme_page_requires_from_the_apps_node_modules() {
    let out = support::report_of(
        r"
const { app, BrowserWindow, protocol, ipcMain } = require('electron');
globalThis.out = {};
protocol.registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true, secure: true } }]);
app.whenReady().then(() => {
  protocol.handle('app', () => new Response(
    '<script>let r; try { r = require(\'fromapp\'); } catch (e) { r = \'ERR \' + e.message; } require(\'electron\').ipcRenderer.send(\'got\', r);</script>',
    { headers: { 'content-type': 'text/html' } }));
  ipcMain.on('got', (event, value) => { out.got = value; out.done = true; });
  const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: true, contextIsolation: false } });
  win.loadURL('app://host/index.html');
});
",
        &[("node_modules/fromapp/index.js", "module.exports = 'found';")],
    );
    assert_eq!(out["got"], "found");
}

/// What Electron 39.8.10 gives a page that is not a `file:` page: `__filename` and `__dirname` in
/// its own renderer init script's place, a `module` with no file, packages from the app's folder
/// and a relative path taken from the working directory (not from the app's folder).
#[test]
fn a_custom_scheme_page_has_electrons_renderer_globals() {
    let out = support::report_of(
        r"
const { app, BrowserWindow, protocol, ipcMain } = require('electron');
globalThis.out = {};
protocol.registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true, secure: true } }]);
app.whenReady().then(() => {
  protocol.handle('app', () => new Response(
    '<script>let r = {}; r.dirname = __dirname.split(String.fromCharCode(92)).join(\'/\'); r.filename = __filename.split(String.fromCharCode(92)).join(\'/\'); r.moduleFilename = module.filename; r.id = module.id; r.paths = module.paths[0].split(String.fromCharCode(92)).join(\'/\'); try { require.resolve(\'./node_modules/fromapp/index.js\'); r.relative = \'found\'; } catch (e) { r.relative = \'missing\'; } r.bare = require(\'fromapp\'); require(\'electron\').ipcRenderer.send(\'got\', r);</script>',
    { headers: { 'content-type': 'text/html' } }));
  ipcMain.on('got', (event, value) => { out.got = value; out.done = true; });
  const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: true, contextIsolation: false } });
  win.loadURL('app://host/index.html');
});
",
        &[("node_modules/fromapp/index.js", "module.exports = 'found';")],
    );
    let got = &out["got"];
    assert!(
        got["dirname"]
            .as_str()
            .unwrap()
            .ends_with("/electron.asar/renderer")
    );
    assert!(
        got["filename"]
            .as_str()
            .unwrap()
            .ends_with("/electron.asar/renderer/init.js")
    );
    assert!(got["moduleFilename"].is_null());
    assert_eq!(got["id"], "electron/js2c/renderer_init");
    assert!(got["paths"].as_str().unwrap().ends_with("/node_modules"));
    assert_eq!(got["bare"], "found");
    assert_eq!(got["relative"], "missing");
}
