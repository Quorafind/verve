//! `<iframe>`s in a page of the app, and what `webPreferences` and the main process see of them
//! (`docs/frames.md`, step 7). The pages below are written from scratch for the tests; what they
//! expect was seen in Electron 39.8.10 (`E:/verve-test/frames-probe`).
#![allow(clippy::unwrap_used)]

mod support;

/// The app of the tests: `app://one/top` frames `app://two/child` (`#f`), the same refusing to be
/// framed (`#g`), and `app://one/child` saying `sameorigin` (`#h`); once it has loaded it sends
/// what it reached into, and whether it read a file of the app. `run(webSecurity)` answers that.
const APP: &str = r##"
const { app, BrowserWindow, protocol, ipcMain } = require('electron');
const path = require('path');
const { pathToFileURL } = require('url');
globalThis.out = {};
protocol.registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true, secure: true } }]);
const note = pathToFileURL(path.join(__dirname, 'note.txt')).href;
const top = `<iframe id=f src="app://two/child"></iframe>
<iframe id=g src="app://two/child?xfo=deny"></iframe>
<iframe id=h src="app://one/child?xfo=sameorigin"></iframe>
<script>
addEventListener('load', async () => {
  const reach = (step) => { try { return String(step()); } catch (e) { return e.name; } };
  let file;
  try { file = await (await fetch(${JSON.stringify(note)})).text(); } catch (e) { file = e.name; }
  const seen = [
    reach(() => f.contentDocument && f.contentDocument.body.textContent),
    reach(() => f.contentWindow.location.href),
    reach(() => f.contentWindow.eval('frameElement.id')),
    reach(() => g.contentDocument && g.contentDocument.title),
    reach(() => h.contentDocument && h.contentDocument.body.textContent),
    file,
  ];
  require('electron').ipcRenderer.send('seen', seen.join('|'));
});
</script>`;
const run = (webSecurity) => new Promise((resolve) => {
  const win = new BrowserWindow({
    show: false,
    webPreferences: { nodeIntegration: true, contextIsolation: false, webSecurity },
  });
  ipcMain.once('seen', (event, value) => resolve(value));
  win.loadURL('app://one/top');
});
app.whenReady().then(async () => {
  protocol.handle('app', (request) => {
    const url = new URL(request.url);
    const headers = { 'content-type': 'text/html' };
    if (url.searchParams.get('xfo')) headers['x-frame-options'] = url.searchParams.get('xfo');
    const body = url.pathname === '/top' ? top : '<p>child</p>';
    return new Response(body, { headers });
  });
  out.secure = await run(true);
  out.open = await run(false);
  out.done = true;
});
"##;

#[test]
fn without_web_security_a_page_reaches_into_its_frames_and_reads_files() {
    let out = support::report_of(APP, &[("note.txt", "note")]);
    // Another origin is closed to the page, a refused frame's document too, and the app's files.
    assert_eq!(
        out["secure"],
        "null|SecurityError|SecurityError|null|child|TypeError"
    );
    // `webSecurity: false` opens every frame and the files; `X-Frame-Options` still holds.
    assert_eq!(
        out["open"],
        "child|app://two/child|f|two refused to be framed|child|note"
    );
}
