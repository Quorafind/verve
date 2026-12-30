// 用固定离线编辑页面分开观察已解码图片和普通 JS 数组。PNG 是上下双色的 1 位索引图。
const { app, BrowserWindow } = require('electron');
const windows = [];
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const png = 'iVBORw0KGgoAAAANSUhEUgAABAAAAAMAAQMAAACAdIdOAAAABlBMVEUSTGf3qCQ63dfIAAABC0lEQVR4nO3OMQEAAAwCIPuX3mJ4CAlIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACAeVcmICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgIFAPPPIjSzL4reoeAAAAAElFTkSuQmCC';
const rows = Array.from({length: 64}, (_, n) =>
  `<li><b>Note ${n}</b><span>Local draft</span></li>`).join('');
const url = 'data:text/html,' + encodeURIComponent(`<!doctype html><meta charset="utf-8">
<title>Local notes</title><style>
body{font:14px Arial;background:#f1f4f7;color:#124c67;margin:14px}
ul{width:145px;float:left;padding:0;margin:0;list-style:none}
li{padding:6px;border-bottom:1px solid #d4dde3}
li:nth-child(odd){background:white}span{display:block}
main{margin-left:162px}img{width:240px;height:180px}
textarea{display:block;width:220px;height:48px}
</style><ul>${rows}</ul><main><img src="data:image/png;base64,${png}"><textarea></textarea></main>`);

async function stage(phase, visible) {
  if (windows.some(win => win.isVisible() !== visible)) throw Error('visibility ' + phase);
  console.log('VERVE_WINDOWS', phase, process.pid, ...windows.map(w => w.webContents.getOSProcessId()));
  await sleep(450);
}

async function prepare(win, i) {
  const wc = win.webContents;
  if (wc.getBackgroundThrottling() !== (i < 3)) throw Error('background settings');
  await wc.executeJavaScript("document.querySelector('textarea').focus(); true");
  await wc.insertText('note-' + i);
  const result = await wc.executeJavaScript(`(() => {
    const field = document.querySelector('textarea');
    const image = document.querySelector('img');
    const item = document.querySelector('li');
    const checkImage = () => {
      if (!image.complete || image.naturalWidth !== 1024 || image.naturalHeight !== 768) return 'size';
      const canvas = document.createElement('canvas');
      canvas.width = 1;
      canvas.height = 2;
      const ctx = canvas.getContext('2d');
      ctx.drawImage(image, 0, 0, 1, 2);
      return ctx.getImageData(0, 0, 1, 2).data.join(',');
    };
    if (field.value !== 'note-${i}') return 'input:' + field.value;
    field.setSelectionRange(1, 4);
    const changes = [];
    document.addEventListener('visibilitychange', () => changes.push(document.hidden));
    const data = new Array(1048576).fill(17);
    data[0] = 20 + ${i};
    data[data.length - 1] = -99;
    const bytes = new Uint8Array(1024);
    bytes.fill(93);
    const refs = [data, {field, data, item, image, bytes}, item, bytes];
    let calls = 0;
    field.addEventListener('probe', () => ++calls);
    window.verifyHeap = () => {
      if (document.hidden) return 'hidden';
      if (changes.join(',') !== (${i} < 3 ? 'true,false' : '')) return 'events:' + changes;
      field.dispatchEvent(new Event('probe'));
      if (calls !== 1 || field !== document.querySelector('textarea') ||
          field.value !== 'note-${i}' || field.selectionStart !== 1 || field.selectionEnd !== 4)
        return 'draft';
      if (refs[0] !== data || refs[1].data !== data || refs[1].field !== field ||
          refs[1].item !== refs[2] || refs[2] !== document.querySelector('li') ||
          refs[1].image !== document.querySelector('img') || document.querySelectorAll('li').length !== 64 ||
          refs[1].bytes !== refs[3] || refs[3] !== bytes || bytes.length !== 1024) return 'alias';
      if (!Array.isArray(data) || data.length !== 1048576 || data[0] !== 20 + ${i} ||
          data[524288] !== 17 || data[1048575] !== -99) return 'data';
      refs[0][524288] = 31;
      if (data[524288] !== 31) return 'write';
      data[524288] = 17;
      return checkImage();
    };
    window.verifyAll = () => {
      for (let j = 1; j < data.length - 1; ++j) if (data[j] !== 17) return 'array:' + j;
      for (let j = 0; j < bytes.length; ++j) if (bytes[j] !== 93) return 'byte:' + j;
      return 'ok';
    };
    return checkImage();
  })()`);
  if (result !== '18,76,103,255,247,168,36,255') throw Error('prepare ' + i + ' ' + result);
}

setTimeout(() => app.exit(9), 42000);
app.whenReady().then(async () => {
  for (let i = 0; i < 4; ++i) {
    const win = new BrowserWindow({ show: false, width: 520, height: 360,
      webPreferences: i === 3 ? { backgroundThrottling: false } : {} });
    windows.push(win);
    await win.loadURL(url);
    win.showInactive();
  }
  await sleep(900);
  await stage('loaded', true);
  for (const [i, win] of windows.entries()) await prepare(win, i);
  await sleep(500);
  await stage('written', true);
  for (const win of windows) win.hide();
  await sleep(3000);
  await stage('hidden', false);
  const start = Date.now();
  for (const win of windows) win.showInactive();
  for (const [i, win] of windows.entries()) {
    let result;
    do {
      result = await win.webContents.executeJavaScript('window.verifyHeap()');
      if (result !== 'hidden') break;
      await sleep(50);
    } while (Date.now() - start < 2500);
    if (result !== '18,76,103,255,247,168,36,255') throw Error('restore ' + i + ' ' + result);
  }
  console.log('VERVE_HEAP_AWAKE', Date.now() - start);
  await sleep(450);
  await stage('awake', true);
  for (const [i, win] of windows.entries()) {
    const result = await win.webContents.executeJavaScript('window.verifyAll()');
    if (result !== 'ok') throw Error('corrupt ' + i + ' ' + result);
  }
  console.log('VERVE_HEAP_OK', windows.length);
  for (const win of windows.slice(1)) win.destroy();
  windows.length = 1;
  await sleep(600);
  await stage('closed', true);
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
