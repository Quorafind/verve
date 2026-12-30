// 三窗各有独立的 1920 × 1080 像素表面。重显只换 DOM 标记，不重绘画布。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const wins = [];
const colors = ['#1468bc', '#29925a', '#7b43a6'];
const markers = ['#2460c0', '#d04e24'];
const page = 'data:text/html,' + encodeURIComponent(`<!doctype html>
  <style>body{margin:0}canvas{display:block;width:768px;height:432px}
  #mark{position:fixed;left:0;top:0;width:48px;height:48px;z-index:5;background:#2460c0}</style>
  <canvas width="1920" height="1080"></canvas><div id="mark"></div><textarea></textarea>`);

async function draw(win, i) {
  await win.loadURL(page);
  await win.webContents.executeJavaScript(`(() => {
    const doc = document, canvas = doc.querySelector('canvas');
    const field = doc.querySelector('textarea'), ctx = canvas.getContext('2d');
    ctx.fillStyle = '${colors[i]}';
    ctx.fillRect(0, 0, 1920, 1080);
    ctx.fillStyle = '#e69323';
    ctx.fillRect(0, 540, 1920, 540);
    field.value = 'draft-${i}';
    field.setSelectionRange(1, 4);
    const changes = [];
    doc.addEventListener('visibilitychange', () => {
      changes.push(doc.hidden);
      if (!doc.hidden) doc.getElementById('mark').style.backgroundColor = '${markers[1]}';
    });
    window.verifyCanvas = () => {
      if (doc.hidden) return 'hidden';
      const point = (x, y) => Array.from(ctx.getImageData(x, y, 1, 1).data);
      return JSON.stringify({
        draft: doc === document && field === doc.querySelector('textarea') &&
          field.value === 'draft-${i}' && field.selectionStart === 1 && field.selectionEnd === 4,
        original: canvas === doc.querySelector('canvas') && ctx === canvas.getContext('2d'),
        size: [canvas.width, canvas.height], changes,
        top: point(150, 45), bottom: point(1919, 1079)
      });
    };
    return true;
  })()`);
}

// 一次截图同时检查当前一代的 DOM 标记和画布可见区域，防止旧帧误通过。
function matches(buf, offset, color) {
  const rgb = parseInt(color.slice(1), 16);
  return buf[offset + 3] === 255 &&
    [0, 1, 2].every(c => Math.abs(buf[offset + c] - ((rgb >> (8 * c)) & 255)) <= 2);
}

async function check(win, i, phase, start) {
  const generation = phase === 'awake' ? 1 : 0;
  let raw;
  for (;;) {
    raw = await win.webContents.executeJavaScript('window.verifyCanvas()');
    if (raw !== 'hidden' && JSON.parse(raw).changes.length === generation * 2) break;
    if (Date.now() - start > 3200) throw Error(phase + ' visibility ' + i + ' ' + raw);
    await sleep(10);
  }
  const script = Date.now() - start;
  let attempts = 0;
  for (;;) {
    const image = await win.capturePage({ x: 16, y: 18, width: 60, height: 2 });
    const buf = image.toBitmap();
    attempts++;
    if (buf.length === 480 && matches(buf, 0, markers[generation]) &&
        matches(buf, 56 * 4, colors[i])) break;
    if (Date.now() - start > 3500) {
      throw Error(phase + ' stale pixels ' + i + ' ' + buf.slice(0,4).toString('hex') +
        '/' + buf.slice(224,228).toString('hex') + ' ' + raw);
    }
    await sleep(16);
  }
  console.log('VERVE_CANVAS', phase, i, script, Date.now() - start, attempts, raw);
}

async function stage(name) {
  if (wins.some(win => win.isVisible() !== (name !== 'hidden'))) throw Error(name + ' visibility');
  console.log('VERVE_WINDOWS', name, process.pid, ...wins.map(w => w.webContents.getOSProcessId()));
  await sleep(300);
}

setTimeout(() => app.exit(9), 14500);
app.whenReady().then(async () => {
  for (let i = 0; i < 3; ++i) {
    const win = new BrowserWindow({ show: false, width: 900, height: 600,
      webPreferences: { nodeIntegration: false, contextIsolation: true } });
    wins.push(win);
    win.showInactive();
  }
  await Promise.all(wins.map(draw));
  const ready = Date.now();
  for (const [i, win] of wins.entries()) await check(win, i, 'ready', ready);
  await sleep(500);
  await stage('ready');
  wins.forEach(w => w.hide());
  await sleep(3500);
  await stage('hidden');
  const start = Date.now();
  wins.forEach(w => w.showInactive());
  for (const [i, win] of wins.entries()) await check(win, i, 'awake', start);
  await sleep(500);
  await stage('awake');
  app.exit(0);
}).catch(error => { console.error(error); app.exit(8); });
