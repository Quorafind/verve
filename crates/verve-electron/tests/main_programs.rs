//! Electron's main process has all of Node, `child_process` included. Verve's page realms do not
//! start programs, and still do not: the main process's permissions are its own.

mod support;

use support::{TIMEOUT, report_of};

/// The main process runs a program and reads what it printed; a page with `nodeIntegration` asks
/// for the same and is refused.
#[test]
fn the_main_process_starts_programs_and_a_page_realm_does_not() {
    let main = r#"
        const { BrowserWindow } = require('electron');
        const cp = require('child_process');
        const [file, args] = process.platform === 'win32'
            ? ['cmd', ['/c', 'echo', 'spawned']]
            : ['sh', ['-c', 'echo spawned']];
        globalThis.out = { main: cp.execFileSync(file, args).toString().trim() };
        const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: true, contextIsolation: false } });
        win.webContents.on('page-title-updated', (event, title) => {
            if (title.startsWith('R:')) { out.page = title; out.done = true; }
        });
        const page = "<script>let r; try { const cp = require('child_process'); const run = process.platform === 'win32' ? cp.spawnSync('cmd', ['/c', 'echo', 'x']) : cp.spawnSync('sh', ['-c', 'echo x']); r = run.error ? 'denied' : 'spawned'; } catch (e) { r = 'denied'; } document.title = 'R:' + r;</script>";
        win.loadURL('data:text/html,' + page);
    "#;
    let out = report_of(main, &[]);
    assert_eq!(out["main"], "spawned");
    assert_eq!(out["page"], "R:denied", "{out} (timeout {TIMEOUT:?})");
}
