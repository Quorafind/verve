//! `<iframe>`s in a page of the app, and what `webPreferences` and the main process see of them
//! (`docs/frames.md`, step 7). The pages below are written from scratch for the tests; what they
//! expect was seen in Electron 39.8.10 (`E:/verve-test/frames-probe`).
#![allow(clippy::unwrap_used)]

use crate::support;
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

/// `app://one/top` frames `app://one/child` (named `same`), `app://two/child` (`crossname`) and
/// the same refusing to be framed; each child frames `app://one/leaf`. The main process looks at
/// the frames, runs a script in one, then takes it out of the page and looks again.
const TREE: &str = r##"
const { app, BrowserWindow, protocol, webFrameMain } = require('electron');
globalThis.out = { events: [] };
protocol.registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true, secure: true } }]);
app.whenReady().then(async () => {
  protocol.handle('app', (request) => {
    const url = new URL(request.url);
    const headers = { 'content-type': 'text/html' };
    if (url.searchParams.get('xfo')) headers['x-frame-options'] = url.searchParams.get('xfo');
    const body = url.pathname === '/top'
      ? '<iframe id=same name=same src="app://one/child"></iframe><iframe id=cross name=crossname src="app://two/child"></iframe><iframe id=denied src="app://two/child?xfo=deny"></iframe>'
      : url.pathname === '/child' ? '<p>child</p><iframe src="app://one/leaf"></iframe>' : '<p>leaf</p>';
    return new Response(body, { headers });
  });
  const win = new BrowserWindow({ show: false });
  const contents = win.webContents;
  const heard = out.events;
  contents.on('frame-created', (event, details) => heard.push('created ' + details.frame.name));
  contents.on('did-frame-navigate', (event, url, code, text, main) => { if (!main) heard.push(`navigate ${url} ${code} ${text}`); });
  contents.on('did-frame-finish-load', (event, main) => { if (!main) heard.push('finish'); });
  contents.on('did-fail-load', (event, code, description, url, main) => { if (!main) heard.push(`fail ${code} ${description} ${url}`); });
  await win.loadURL('app://one/top');
  const main = contents.mainFrame;
  const describe = (frame) => [
    frame.url, frame.origin, frame.name, frame.parent === main, frame.top === main,
    frame.frames.length, frame.processId === main.processId, typeof frame.routingId,
    frame.frameTreeNodeId === frame.routingId,
    webFrameMain.fromId(frame.processId, frame.routingId) === frame,
  ].join(' ');
  out.frames = main.frames.map(describe);
  out.kept = main.frames[0] === main.frames[0];
  out.subtree = main.framesInSubtree.map((frame) => frame.url).join(' ');
  out.leaf = main.frames[0].frames[0].parent === main.frames[0];
  out.ran = await main.frames[1].executeJavaScript('location.href + " " + document.body.textContent');
  const cross = main.frames[1];
  await contents.executeJavaScript('cross.remove(), 1');
  for (let i = 0; i < 50 && main.frames.length !== 2; i++) await new Promise((r) => setTimeout(r, 20));
  out.gone = [cross.detached, cross.isDestroyed(), main.frames.length].join(' ');
  try { out.url = cross.url; } catch (error) { out.url = error.message; }
  try { await cross.executeJavaScript('1'); out.after = 'ran'; } catch (error) { out.after = error.message; }
  out.done = true;
});
"##;

#[test]
fn the_main_process_sees_each_frame_of_a_page_until_it_is_gone() {
    let out = support::report_of(TREE, &[]);
    assert_eq!(
        out["frames"],
        serde_json::json!([
            "app://one/child app://one same true true 1 true number true true",
            "app://two/child app://two crossname true true 1 true number true true",
            "app://two/child?xfo=deny null  true true 0 true number true true",
        ])
    );
    assert_eq!(out["kept"], true);
    // The frames in the main frame, then theirs.
    assert_eq!(
        out["subtree"],
        "app://one/top app://one/child app://two/child app://two/child?xfo=deny app://one/leaf \
         app://one/leaf"
    );
    assert_eq!(out["leaf"], true);
    assert_eq!(out["ran"], "app://two/child child");
    let heard: Vec<&str> = out["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event.as_str().unwrap())
        .collect();
    let count = |prefix: &str| {
        heard
            .iter()
            .filter(|event| event.starts_with(prefix))
            .count()
    };
    // `frame-created` is said of the main frame too, first.
    let counts = (
        count("created"),
        count("navigate"),
        count("finish"),
        count("fail"),
    );
    assert_eq!(counts, (6, 4, 5, 1), "{heard:?}");
    assert_eq!(heard[0], "created ");
    for said in [
        "created same",
        "created crossname",
        "navigate app://two/child 200 OK",
        "fail -27 ERR_BLOCKED_BY_RESPONSE app://two/child?xfo=deny",
    ] {
        assert!(heard.contains(&said), "{said}: {heard:?}");
    }
    // A frame taken out is disposed of, as Electron's is.
    assert_eq!(out["gone"], "true true 2");
    let disposed = "Render frame was disposed before WebFrameMain could be accessed";
    assert_eq!(out["url"], disposed);
    assert_eq!(out["after"], disposed);
}

/// A page on a loopback server frames a document of its own that answers `X-Frame-Options: deny`;
/// the second time, the session's `onHeadersReceived` takes the header away first, as apps do to
/// frame a site that refuses it.
const STRIPPED: &str = r##"
const { app, BrowserWindow, session } = require('electron');
const http = require('http');
globalThis.out = {};
// The first window is destroyed before the second is made.
app.on('window-all-closed', () => {});
app.whenReady().then(async () => {
  const server = http.createServer((request, response) => {
    if (request.url === '/top') {
      response.writeHead(200, { 'content-type': 'text/html' });
      response.end('<iframe id=f src="/child"></iframe>');
    } else {
      response.writeHead(200, { 'content-type': 'text/html', 'x-frame-options': 'deny' });
      response.end('<p>child</p>');
    }
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));
  const top = `http://127.0.0.1:${server.address().port}/top`;
  const framed = async () => {
    const win = new BrowserWindow({ show: false });
    await win.loadURL(top);
    const seen = await win.webContents.executeJavaScript('f.contentDocument ? f.contentDocument.body.textContent : "null"');
    win.destroy();
    return seen;
  };
  out.kept = await framed();
  session.defaultSession.webRequest.onHeadersReceived((details, callback) => {
    const headers = details.responseHeaders;
    for (const name of Object.keys(headers)) {
      if (name.toLowerCase() === 'x-frame-options') delete headers[name];
    }
    callback({ responseHeaders: headers });
  });
  out.stripped = await framed();
  server.close();
  out.done = true;
});
"##;

#[test]
fn an_app_that_takes_x_frame_options_away_frames_the_page() {
    let out = support::report_of(STRIPPED, &[]);
    // Refused: the frame shows Verve's page that says why, of an opaque origin.
    assert_eq!(out["kept"], "null");
    assert_eq!(out["stripped"], "child");
}
