// 配合 renderer_memory.py。两页的有效载荷合计达到单页上限，检验各自独立计账。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

async function stage(phase, ...windows) {
  console.log('VERVE_WINDOWS', phase, process.pid, ...windows.map(w => w.webContents.getOSProcessId()));
  await sleep(600);
}

async function fill(win, value) {
  // 触碰每个 4 KiB 页。不要把缓冲本身复制到 IPC 或宿主中。
  const written = await win.webContents.executeJavaScript(`(() => {
    const bytes = new Uint8Array(64 * 1024 * 1024);
    for (let i = 0; i < bytes.length; i += 4096) bytes[i] = ${value};
    window.held = bytes;
    return bytes.length;
  })()`);
  if (written !== 64 * 1024 * 1024) throw Error('small buffer allocation failed');
}

async function verify(win, value) {
  const count = await win.webContents.executeJavaScript(`(() => {
    const bytes = window.held;
    let n = 0;
    for (let i = 0; i < bytes.length; i += 4096) if (bytes[i] === ${value}) ++n;
    return n;
  })()`);
  if (count !== 16384) throw Error('live data changed');
}

async function oversize(page, mib) {
  let reason;
  page.once('render-process-gone', (_, details) => { reason = details.reason; });
  let result;
  try {
    result = await page.executeJavaScript(`(() => {
      try {
        window.oversize = new ArrayBuffer(${mib} * 1024 * 1024);
        return 'allocated';
      } catch (e) {
        return e.name + ' ' + e.message;
      }
    })()`);
  } catch (error) {
    // 渲染进程退出会拒绝正在等结果的 executeJavaScript。
    result = String(error);
  }
  if (result === 'allocated') throw Error(mib + ' MiB allocation unexpectedly succeeded');
  if (page.isCrashed() && ['crashed', 'oom', 'abnormal-exit', 'killed'].includes(reason)) {
    return 'gone-' + reason;
  }
  if (!/RangeError|out of memory|heap memory limit|allocation failed/i.test(result)) {
    throw Error('unexpected failure: ' + result);
  }
  if (await page.executeJavaScript('6 * 7') !== 42) throw Error('renderer did not recover');
  return 'denied';
}

setTimeout(() => app.exit(9), 40000);
app.whenReady().then(async () => {
  const keep = new BrowserWindow({ show: false });
  const test = new BrowserWindow({ show: false });
  await keep.loadURL('data:text/html,keep');
  await test.loadURL('data:text/html,test');
  await sleep(2500);
  await stage('empty', keep, test);
  await fill(keep, 29);
  await fill(test, 73);
  await sleep(2500);
  await verify(keep, 29);
  await verify(test, 73);
  await stage('live', keep, test);
  await test.webContents.executeJavaScript('window.held = null; true');
  await sleep(3500);
  await stage('released', keep, test);
  await verify(keep, 29);
  const outcome = await oversize(test.webContents, 192);
  console.log('VERVE_MEMORY', outcome);
  if (outcome === 'denied') {
    // 两次申请各自都小于 96 MiB，但总和超过 128 MiB。拒绝第二次后检查第一块的内容。
    await fill(test, 73);
    const cumulative = await oversize(test.webContents, 80);
    if (cumulative === 'denied') await verify(test, 73);
    console.log('VERVE_CUMULATIVE', cumulative);
  }
  if (!test.isDestroyed()) test.destroy();
  await sleep(600);
  await verify(keep, 29);
  await stage('survivor', keep);
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
