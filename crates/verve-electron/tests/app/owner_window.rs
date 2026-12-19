//! `webContents.getOwnerBrowserWindow()`, which `@electron/remote` calls for
//! `remote.getCurrentWindow()`. Electron 39.8.10: the window that shows the page, and
//! `Object has been destroyed` once that window is destroyed.
#![allow(clippy::unwrap_used)]

use crate::support;
#[test]
fn a_page_knows_the_window_that_shows_it() {
    let lines = support::run_main(
        "const win = new BrowserWindow({ show: false });
log('same', win.webContents.getOwnerBrowserWindow() === win);
win.destroy();
try { win.webContents.getOwnerBrowserWindow(); log('no throw'); } catch (e) { log('threw', e.message); }",
    );
    assert_eq!(lines, ["same true", "threw Object has been destroyed"]);
}
