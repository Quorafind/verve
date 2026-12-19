//! `new Worker(url)` on an `app://` page: the script is resolved against the page, fetched
//! through `protocol.handle`, and run; a script that is not there fires an `error` event, a
//! script of another origin throws `SecurityError` at once, and a worker terminated before its
//! script arrives never runs. Held to what Electron 39.8.10 answered (probed with the same page
//! on `electron.exe`): `SecurityError: Failed to construct 'Worker': Script at '<url>' cannot be
//! accessed from origin 'app://host'.`, an `Event` of type `error` for the 404, messages posted
//! before the script arrived delivered in order.
#![allow(clippy::unwrap_used)]

use crate::support;
const PAGE: &str = r"
const out = [];
(async () => {
  try { new Worker('http://other.test/w.js'); out.push('cross: no throw'); }
  catch (e) { out.push('cross: ' + e.name + ': ' + e.message); }
  const w404 = new Worker('app://host/nope.js');
  const ev = await new Promise((resolve) => { w404.onerror = resolve; setTimeout(() => resolve(null), 5000); });
  out.push('404: ' + (ev && ev.constructor.name) + ' ' + (ev && ev.type));
  const w = new Worker('/w.js');
  const got = [];
  w.postMessage(1); w.postMessage(2); w.postMessage(3);
  await new Promise((resolve) => { w.onmessage = (e) => { got.push(e.data); if (got.length === 3) resolve(); }; });
  out.push('order: ' + got.join(','));
  const t = new Worker('w.js');
  t.onmessage = () => out.push('MESSAGE AFTER TERMINATE');
  t.postMessage('x');
  t.terminate();
  await new Promise((resolve) => setTimeout(resolve, 500));
  out.push('terminated');
  require('electron').ipcRenderer.send('done', out);
})();
";

#[test]
fn an_app_page_starts_a_worker_from_a_relative_url() {
    let main = format!(
        r#"
const {{ app, BrowserWindow, protocol, ipcMain }} = require('electron');
globalThis.out = {{}};
protocol.registerSchemesAsPrivileged([{{ scheme: 'app', privileges: {{ standard: true, secure: true, supportFetchAPI: true }} }}]);
app.whenReady().then(() => {{
  protocol.handle('app', (request) => {{
    const path = new URL(request.url).pathname;
    if (path === '/w.js') return new Response('onmessage = (e) => postMessage(e.data);', {{ headers: {{ 'content-type': 'text/javascript' }} }});
    if (path === '/index.html') return new Response({page}, {{ headers: {{ 'content-type': 'text/html' }} }});
    return new Response('missing', {{ status: 404 }});
  }});
  ipcMain.on('done', (event, lines) => {{ out.lines = lines; out.done = true; }});
  const win = new BrowserWindow({{ show: false, webPreferences: {{ nodeIntegration: true, contextIsolation: false }} }});
  win.loadURL('app://host/index.html');
}});
"#,
        page = serde_json::to_string(&format!("<script>{PAGE}</script>")).unwrap()
    );
    let out = support::report_of(&main, &[]);
    assert_eq!(
        out["lines"],
        serde_json::json!([
            "cross: SecurityError: Failed to construct 'Worker': Script at 'http://other.test/w.js' cannot be accessed from origin 'app://host'.",
            "404: Event error",
            "order: 1,2,3",
            "terminated"
        ])
    );
}

const PAGE_STATUS: &str = r"
const out = [];
(async () => {
  const w201 = new Worker('/w201.js');
  out.push('201: ' + await new Promise((resolve) => { w201.onmessage = (e) => resolve(e.data); w201.onerror = () => resolve('error'); setTimeout(() => resolve('timeout'), 5000); }));
  const w500 = new Worker('/w500.js');
  const seen = [];
  const never = () => seen.push('removed listener ran');
  w500.addEventListener('error', never);
  w500.removeEventListener('error', never);
  // Read inside the listener: `currentTarget` is null again once the dispatch is over.
  const shape = await new Promise((resolve) => {
    w500.addEventListener('error', (e) => resolve([e.type, e.target === w500, e.currentTarget === w500, e.isTrusted].join(',')));
    setTimeout(() => resolve('timeout'), 5000);
  });
  out.push('500: ' + shape + ' ' + seen.length);
  const upper = new Worker('app://HOST/w201.js');
  out.push('host case: ' + await new Promise((resolve) => { upper.onmessage = (e) => resolve(e.data); upper.onerror = () => resolve('error'); setTimeout(() => resolve('timeout'), 5000); }));
  require('electron').ipcRenderer.send('done', out);
})();
";

/// Electron 39.8.10 runs a script answered with any 2xx status (a 201 ran), fires `error` at the
/// `Worker` itself, trusted, for a 500, honours `removeEventListener('error', f)`, and takes the
/// host of a standard scheme in either case.
#[test]
fn a_worker_script_needs_a_success_status_and_an_error_event_is_the_workers_own() {
    let main = format!(
        r#"
const {{ app, BrowserWindow, protocol, ipcMain }} = require('electron');
globalThis.out = {{}};
protocol.registerSchemesAsPrivileged([{{ scheme: 'app', privileges: {{ standard: true, secure: true, supportFetchAPI: true }} }}]);
app.whenReady().then(() => {{
  protocol.handle('app', (request) => {{
    const path = new URL(request.url).pathname;
    const js = {{ 'content-type': 'text/javascript' }};
    if (path === '/w201.js') return new Response('postMessage("ran")', {{ status: 201, headers: js }});
    if (path === '/w500.js') return new Response('postMessage("ran")', {{ status: 500, headers: js }});
    if (path === '/index.html') return new Response({page}, {{ headers: {{ 'content-type': 'text/html' }} }});
    return new Response('missing', {{ status: 404 }});
  }});
  ipcMain.on('done', (event, lines) => {{ out.lines = lines; out.done = true; }});
  const win = new BrowserWindow({{ show: false, webPreferences: {{ nodeIntegration: true, contextIsolation: false }} }});
  win.loadURL('app://host/index.html');
}});
"#,
        page = serde_json::to_string(&format!("<script>{PAGE_STATUS}</script>")).unwrap()
    );
    let out = support::report_of(&main, &[]);
    assert_eq!(
        out["lines"],
        serde_json::json!(["201: ran", "500: error,true,true,true 0", "host case: ran"])
    );
}

const PAGE_REDIRECT: &str = r"
const out = [];
const heard = (w) => new Promise((resolve) => {
  w.onmessage = (e) => resolve('ran ' + e.data);
  w.onerror = () => resolve('error');
  setTimeout(() => resolve('timeout'), 5000);
});
(async () => {
  out.push('same origin: ' + await heard(new Worker('/go-same')));
  out.push('other origin: ' + await heard(new Worker('/go-other')));
  require('electron').ipcRenderer.send('done', out);
})();
";

/// Electron 39.8.10 runs a worker script that a redirect moved within the page's origin and
/// fires `error` for one that a redirect moved to another origin.
#[test]
fn a_redirect_to_another_origin_fails_the_worker_script() {
    let main = r#"
const { app, BrowserWindow, ipcMain } = require('electron');
const http = require('http');
globalThis.out = {};
const listen = (handler) => new Promise((resolve) => {
  const server = http.createServer(handler);
  server.listen(0, '127.0.0.1', () => resolve(server));
});
app.whenReady().then(async () => {
  let other;
  const first = await listen((req, res) => {
    if (req.url === '/index.html') { res.writeHead(200, { 'content-type': 'text/html' }); return res.end(__PAGE__); }
    if (req.url === '/go-same') { res.writeHead(302, { location: '/w.js' }); return res.end(); }
    if (req.url === '/go-other') { res.writeHead(302, { location: 'http://127.0.0.1:' + other.address().port + '/w.js' }); return res.end(); }
    if (req.url === '/w.js') { res.writeHead(200, { 'content-type': 'text/javascript' }); return res.end('postMessage("here")'); }
    res.writeHead(404); res.end();
  });
  other = await listen((req, res) => { res.writeHead(200, { 'content-type': 'text/javascript' }); res.end('postMessage("elsewhere")'); });
  ipcMain.on('done', (event, lines) => { out.lines = lines; out.done = true; });
  const win = new BrowserWindow({ show: false, webPreferences: { nodeIntegration: true, contextIsolation: false } });
  win.loadURL('http://127.0.0.1:' + first.address().port + '/index.html');
});
"#
    .replace(
        "__PAGE__",
        &serde_json::to_string(&format!("<script>{PAGE_REDIRECT}</script>")).unwrap(),
    );
    let out = support::report_of(&main, &[]);
    assert_eq!(
        out["lines"],
        serde_json::json!(["same origin: ran here", "other origin: error"])
    );
}
