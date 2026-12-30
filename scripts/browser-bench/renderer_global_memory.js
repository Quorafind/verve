// 固定按 B、A 输出 PID。关闭 A 后，采样器继续检查 B 和宿主的原始 PID。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
async function stage(name, ...windows) {
  console.log('VERVE_WINDOWS', name, process.pid, ...windows.map(w => w.webContents.getOSProcessId()));
  await sleep(650);
}

async function allocate(win, value, expected) {
  const result = await win.webContents.executeJavaScript(`(() => {
    let buffer;
    try {
      buffer = new ArrayBuffer(96 * 1024 * 1024);
    } catch (e) {
      if (!(e instanceof RangeError)) throw e;
      window.refused = true;
      return 'RangeError';
    }
    window.held = new Uint8Array(buffer);
    window.held.fill(${value});
    return 'allocated';
  })()`);
  if (result !== expected) throw Error('expected ' + expected + ', got ' + result);
}

async function verify(win, value, state) {
  const valid = await win.webContents.executeJavaScript(`(() => {
    const bytes = window.held;
    if (!(${state}) || bytes.length !== 96 * 1024 * 1024) return false;
    for (let i = 0; i < bytes.length; i += 4096) if (bytes[i] !== ${value}) return false;
    return true;
  })()`);
  if (!valid) throw Error('lost live page data');
}

setTimeout(() => app.exit(9), 40000);
app.whenReady().then(async () => {
  const a = new BrowserWindow({ show: false });
  const b = new BrowserWindow({ show: false });
  await a.loadURL('data:text/html,' + encodeURIComponent('<input id="draft">'));
  await b.loadURL('data:text/html,B');
  await sleep(1200);
  await stage('empty', b, a);
  await a.webContents.executeJavaScript("document.getElementById('draft').focus(); true");
  await a.webContents.insertText('unsaved-A');
  const draft = "document.getElementById('draft').value === 'unsaved-A'";
  await allocate(a, 29, 'allocated');
  await verify(a, 29, draft);
  await stage('live', b, a);
  await allocate(b, 73, 'RangeError');
  await verify(a, 29, draft);
  await stage('denied', b, a);
  a.destroy();
  await sleep(600);
  await stage('released', b);
  await allocate(b, 73, 'allocated');
  await verify(b, 73, 'window.refused === true');
  console.log('VERVE_GLOBAL RangeError draft-ok retry-ok');
  await stage('retry', b);
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
