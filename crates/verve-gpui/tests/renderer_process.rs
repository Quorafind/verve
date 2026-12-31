//! 用实际打包入口核对文档进程、跨进程 IPC 和崩溃后的恢复。
#![cfg(feature = "renderer-process")]

mod support;

#[test]
fn each_document_has_its_own_renderer_and_a_crash_spares_the_other_window() {
    let script = r#"
        const { app, BrowserWindow, ipcMain } = require('electron');
        const preload = require('node:path').join(__dirname, 'preload.js');
        require('node:fs').writeFileSync(preload, `
            const { contextBridge, ipcRenderer } = require('electron');
            contextBridge.exposeInMainWorld('probe', {
                pid: process.pid,
                sender: () => ipcRenderer.sendSync('sender'),
                echo: value => ipcRenderer.invoke('echo', value)
            });
        `);
        ipcMain.on('sender', event => { event.returnValue = event.sender.id; });
        ipcMain.handle('echo', (event, value) => [event.sender.id, value]);
        function check(ok, what) {
            if (!ok) throw Error(what);
        }
        async function verify(page, name) {
            // 以预加载脚本看到的真实 PID 独立核对宿主给出的进程号。
            const [pid, sender, node] = await page.executeJavaScript(
                '[probe.pid, probe.sender(), typeof require]'
            );
            check(pid > 0 && pid !== process.pid && pid === page.getOSProcessId(),
                  'unexpected renderer PID ' + [pid, page.getOSProcessId(), process.pid]);
            check(sender === page.id && node === 'undefined', 'sendSync or page isolation');
            const [id, echoed] = await page.executeJavaScript('probe.echo(window.marker)');
            check(id === page.id && echoed === name, 'invoke or document mismatch');
            return pid;
        }
        async function load(page, name) {
            const html = '<p>local</p><script>window.marker = "' + name + '"</script>';
            await page.loadURL('data:text/html,' + encodeURIComponent(html));
            return verify(page, name);
        }
        app.whenReady().then(async () => {
            const options = { show: false, webPreferences: { preload } };
            const first = new BrowserWindow(options).webContents;
            const other = new BrowserWindow(options).webContents;
            const [a, b] = await Promise.all([load(first, 'one'), load(other, 'two')]);
            check(a !== b, 'two windows shared a process');
            const next = await load(first, 'next');
            check(next !== a && next !== b, 'navigation did not replace the renderer');

            let crashes = 0;
            first.on('render-process-gone', () => crashes++);
            const gone = new Promise(resolve =>
                first.once('render-process-gone', (_, details) => resolve(details)));
            first.forcefullyCrashRenderer();
            const details = await gone;
            check(details.reason === 'crashed' && first.isCrashed(), 'missing crash');
            check(await verify(other, 'two') === b, 'surviving window was replaced');
            const recovered = await load(first, 'recovered');
            check(recovered !== next && recovered !== b && !first.isCrashed(), 'no recovery');
            check(crashes === 1, 'duplicate crash event');
            app.exit(31);
        }).catch(error => {
            console.error(error);
            app.exit(7);
        });
    "#;
    run_app("renderer-process", script);
}

#[test]
fn a_zoomed_page_is_laid_out_smaller_and_hears_the_window_in_its_own_pixels() {
    let script = r##"
        const { app, BrowserWindow } = require('electron');
        const same = (got, want, what) => {
            [got, want] = [JSON.stringify(got), JSON.stringify(want)];
            if (got !== want) throw Error(what + ': ' + got + ' instead of ' + want);
        };
        const page = 'data:text/html,' + encodeURIComponent(`<body style="margin:0">
            <div id="box" style="position:absolute;left:100px;top:60px;width:40px;height:40px"></div>
            <script>
                window.clicks = [];
                addEventListener('click', e => clicks.push([e.target.id, e.clientX, e.clientY]));
            </` + `script>`);
        app.whenReady().then(async () => {
            const win = new BrowserWindow({
                show: false, useContentSize: true, width: 800, height: 600,
                webPreferences: { zoomFactor: 2, contextIsolation: false, nodeIntegration: true,
                                  sandbox: false }
            });
            const wc = win.webContents;
            const run = code => wc.executeJavaScript(code);
            const size = '[innerWidth, innerHeight, devicePixelRatio]';
            const until = async (code, want, what) => {
                let got;
                for (let i = 0; i < 100; i++) {
                    got = await run(code);
                    if (JSON.stringify(got) === JSON.stringify(want)) return;
                    await new Promise(resolve => setTimeout(resolve, 20));
                }
                same(got, want, what);
            };
            await wc.loadURL(page);
            const density = await run('devicePixelRatio') / 2;
            await until(size, [400, 300, 2 * density], 'zoomFactor preference');
            same(await run("require('electron').webFrame.getZoomFactor()"), 2, 'webFrame');

            wc.setZoomFactor(1.25);
            await until(size, [640, 480, 1.25 * density], 'setZoomFactor');
            same(await run("require('electron').webFrame.getZoomFactor()"), 1.25, 'webFrame');
            const at = { x: 150, y: 100, button: 'left', clickCount: 1 };
            wc.sendInputEvent({ type: 'mouseDown', ...at });
            wc.sendInputEvent({ type: 'mouseUp', ...at });
            await until('clicks', [['box', 120, 80]], 'click');
            const menu = new Promise(resolve => wc.once('context-menu', (_, p) => resolve(p)));
            const right = { x: 150, y: 100, button: 'right', clickCount: 1 };
            wc.sendInputEvent({ type: 'mouseDown', ...right });
            wc.sendInputEvent({ type: 'mouseUp', ...right });
            const { x, y } = await menu;
            same([x, y], [150, 100], 'context-menu');

            // 下一份文档沿用当前比例。网页自己设置后，主进程读到同一个值。
            await wc.loadURL(page + '%20');
            await until(size, [640, 480, 1.25 * density], 'next document');
            await run("require('electron').webFrame.setZoomFactor(1)");
            await until(size, [800, 600, density], 'webFrame.setZoomFactor');
            same(wc.getZoomFactor(), 1, 'getZoomFactor');
            app.exit(31);
        }).catch(error => {
            console.error(error);
            app.exit(7);
        });
    "##;
    run_app("page-zoom", script);
}

#[test]
fn a_queued_message_and_a_nested_port_cross_the_document_pipe() {
    let script = r#"
        const { app, BrowserWindow, MessageChannelMain } = require('electron');
        app.whenReady().then(async () => {
            const win = new BrowserWindow({ show: false, webPreferences: {
                nodeIntegration: true, contextIsolation: false
            } });
            const page = win.webContents;
            await win.loadURL('data:text/html,ports');
            if (!(page.getOSProcessId() > 0) || page.getOSProcessId() === process.pid) throw Error('no renderer process');
            await page.executeJavaScript(`
                require('electron').ipcRenderer.on('connect', ({ ports: [incoming] }) => {
                    incoming.onmessage = ({ data }) => {
                        const { port1, port2 } = new MessageChannel();
                        port1.onmessage = e => incoming.postMessage(e.data + 1);
                        incoming.postMessage(data + 1, [port2]);
                    };
                });
                true
            `);
            const { port1, port2 } = new MessageChannelMain();
            const read = () => new Promise(resolve => port1.once('message', resolve));
            const first = read();
            port1.start();
            // 转交前排队的消息也必须送达，嵌套端口沿相反方向转交。
            port1.postMessage(40);
            page.postMessage('connect', null, [port2]);
            const reply = await first;
            if (reply.data !== 41 || reply.ports.length !== 1) throw Error('bad transfer');
            const second = read();
            reply.ports[0].postMessage(reply.data);
            if ((await second).data !== 42) throw Error('bad nested port response');
            app.exit(31);
        }).catch(error => {
            console.error(error);
            app.exit(7);
        });
    "#;
    run_app("renderer-process-ports", script);
}

#[test]
fn a_live_partition_serves_multiple_chunks_and_observes_permission_changes() {
    let script = r#"
        const { app, BrowserWindow, protocol } = require('electron');
        protocol.registerSchemesAsPrivileged([{
            scheme: 'app', privileges: { standard: true, secure: true, supportFetchAPI: true }
        }]);
        app.whenReady().then(async () => {
            const win = new BrowserWindow({ show: false, webPreferences: { partition: 'private' } });
            const page = win.webContents;
            const session = page.session;
            session.protocol.handle('app', request => {
                if (request.url === 'app://bundle/index') {
                    return new Response('<p>local</p>', { headers: { 'content-type': 'text/html' } });
                }
                if (request.url === 'app://bundle/body')
                    return new Response('x'.repeat(70000) + 'done');
                return new Response('not found', { status: 404 });
            });
            await page.loadURL('app://bundle/index');
            const pid = page.getOSProcessId();
            if (!(pid > 0) || pid === process.pid) throw Error('no renderer process');
            const content = await page.executeJavaScript(
                "fetch('./body').then(r => r.text()).then(s => [s.length, s.slice(-4)])"
            );
            if (content[0] !== 70004 || content[1] !== 'done') throw Error('truncated response');
            // 文档已加载，修改同一分区的权限处理器应即时生效。
            let asked;
            session.setPermissionRequestHandler((wc, name, reply) => {
                asked = [wc.id, name];
                reply(false);
            });
            const ask = () => page.executeJavaScript('Notification.requestPermission()');
            if (await ask() !== 'denied' || asked[0] !== page.id || asked[1] !== 'notifications')
                throw Error('permission handler was bypassed');
            session.setPermissionRequestHandler(null);
            if (await ask() !== 'granted' || page.getOSProcessId() !== pid)
                throw Error('stale permission handler');
            app.exit(31);
        }).catch(error => {
            console.error(error);
            app.exit(7);
        });
    "#;
    run_app("renderer-process-session", script);
}

#[test]
fn a_committed_indexed_db_write_survives_immediate_navigation() {
    let script = r#"
        const { app, BrowserWindow } = require('electron');
        const path = require('node:path');
        const index = path.join(__dirname, 'index.html');
        require('node:fs').writeFileSync(index, '<p>storage</p>');
        app.whenReady().then(async () => {
            const win = new BrowserWindow({ show: false, webPreferences: { partition: 'persist:notes' } });
            const page = win.webContents;
            if (!page.session.getStoragePath().startsWith(__dirname)) throw Error('unexpected profile');
            await win.loadFile(index);
            const pid = page.getOSProcessId();
            const open = `new Promise((ok, no) => {
                const req = indexedDB.open('notes', 1);
                req.onupgradeneeded = () => req.result.createObjectStore('entries');
                req.onsuccess = () => ok(req.result);
                req.onerror = () => no(req.error);
            })`;
            await page.executeJavaScript(open + `.then(db => new Promise((ok, no) => {
                const tx = db.transaction('entries', 'readwrite');
                tx.oncomplete = () => { db.close(); ok(true); };
                tx.onabort = () => no(tx.error);
                tx.objectStore('entries').put('latest', 'draft');
            }))`);
            // 事务完成就换文档，不等后台定时写盘。
            await win.loadFile(index);
            if (page.getOSProcessId() === pid) throw Error('no process swap');
            const value = await page.executeJavaScript(open + `.then(db => new Promise((ok, no) => {
                const req = db.transaction('entries').objectStore('entries').get('draft');
                req.onsuccess = () => ok(req.result);
                req.onerror = () => no(req.error);
            }))`);
            if (value !== 'latest') throw Error('missing committed value: ' + value);
            app.exit(31);
        }).catch(error => {
            console.error(error);
            app.exit(7);
        });
    "#;
    run_app("renderer-process-idb", script);
}

fn run_app(name: &str, script: &str) {
    // 进程号可能重用。每次单独分配应用和用户数据目录，防止读回上次的数据库。
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    let name = format!("{name}-{unique}");
    let script = format!("setTimeout(() => require('electron').app.exit(8), 35000);\n{script}");
    let output = support::run_window(&name, Some(&script), &["--headless"], &[], 45);
    // 只有完成全部断言才返回这个退出码，避免意外关窗被视作成功。
    let trace = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.code() == Some(31) && trace.lines().any(|line| line == "[app] quit 31"),
        "Electron {:?}: {trace}",
        output.status
    );
}
