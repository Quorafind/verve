// 仅用于有独立 256 MiB 渲染池的本机测试。A 的内容全程存活，B 逐档施压。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
setTimeout(() => app.exit(9), 35000);

app.whenReady().then(async () => {
  const a = new BrowserWindow({ show: false });
  const b = new BrowserWindow({ show: false });
  const editor = a.webContents;
  const writer = b.webContents;
  await a.loadURL('data:text/html,' + encodeURIComponent('<input id="draft">'));
  await b.loadURL('data:text/html,test');
  await editor.executeJavaScript("document.querySelector('input').focus(); true");
  await editor.insertText('unsaved');
  await editor.executeJavaScript("window.keep = new Uint8Array(72*1048576); keep.fill(83); true");
  await writer.executeJavaScript(`
    window.live = [];
    window.hold = n => live.push(new Uint8Array(n * 1048576).fill(n));
    hold(104)
  `);
  async function sample(phase) {
    const valid = await editor.executeJavaScript(
      "document.querySelector('input').value === 'unsaved' && keep[0] === 83 && keep[72*1048576-1] === 83"
    );
    if (!valid) throw Error('lost draft or live array');
    console.log('VERVE_WINDOWS', phase, process.pid, editor.getOSProcessId(), writer.getOSProcessId());
    await sleep(400);
  }
  await sleep(1000);
  await sample('trim');
  // 保持临时数组到采样结束，随后只让它变成垃圾，两个活页面都不卸载。
  await editor.executeJavaScript("window.temp = new Uint8Array(24*1048576).fill(11); true");
  await sample('held');
  // 在另一页增加提交，避免同一堆分配新数组时先触发其自身的分配前 GC。
  await editor.executeJavaScript("window.temp = null; true");
  await writer.executeJavaScript("hold(12)");
  await sleep(1000);
  await sample('collected');
  await writer.executeJavaScript("hold(44)");
  await sleep(900);
  await sample('critical');
  const ok = await writer.executeJavaScript(`
    live.length === 3 && live.every((a,i) => a.length === [104,12,44][i] * 1048576
      && a[0] === [104,12,44][i] && a[a.length-1] === [104,12,44][i])
  `);
  if (!ok) throw Error('lost writer data');
  console.log('VERVE_PRESSURE draft-ok arrays-ok');
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
