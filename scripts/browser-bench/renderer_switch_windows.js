// 只用公开首页和临时配置。每次重显切换左上角色块，区分新画面与上次的截图。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const sites = ['https://github.com/', 'https://www.python.org/', 'https://en.wikipedia.org/wiki/Main_Page'];
const wins = [];
const generations = [0, 0, 0];
const colors = [0x2460c0, 0xd04e24];

async function sample(name, visible, delay = 250) {
  if (wins.some((w, i) => w.isVisible() !== visible.includes(i))) throw Error(name + ' visibility');
  console.log('VERVE_WINDOWS', name, process.pid, ...wins.map(w => w.webContents.getOSProcessId()));
  await sleep(delay);
}

async function install(win, i) {
  const result = await win.webContents.executeJavaScript(`(() => {
    const doc = document;
    const field = doc.createElement('textarea');
    field.hidden = true;
    doc.body.appendChild(field);
    field.value = 'verve-unsaved-${i}';
    field.setSelectionRange(2, 5);
    const marker = doc.createElement('div');
    marker.style.cssText = 'display:block!important;position:fixed!important;left:0!important;top:0!important;width:54px!important;height:54px!important;z-index:2147483647!important;pointer-events:none!important;transition:none!important;background:#2460c0!important';
    doc.body.appendChild(marker);
    const changes = [];
    let seq = 0;
    doc.addEventListener('visibilitychange', () => {
      changes.push(doc.hidden);
      if (!doc.hidden) {
        seq++;
        marker.style.setProperty('background-color', seq % 2 ? '#d04e24' : '#2460c0', 'important');
      }
    });
    window.__verveSwitchCheck = () => {
      if (doc.hidden) return 'hidden';
      const images = Array.from(doc.querySelectorAll('img'));
      const loaded = images.filter(img => img.complete && img.naturalWidth > 0 && img.naturalHeight > 0);
      return JSON.stringify({
        url: location.origin + location.pathname, title: doc.title, state: doc.readyState,
        elements: doc.querySelectorAll('*').length, links: doc.querySelectorAll('a').length,
        scripts: doc.querySelectorAll('script').length, images: images.length, loaded: loaded.length,
        pixels: loaded.reduce((n, img) => n + img.naturalWidth * img.naturalHeight, 0),
        draft: doc === document && field.isConnected && field.value === 'verve-unsaved-${i}' &&
          field.selectionStart === 2 && field.selectionEnd === 5,
        changes, seq
      });
    };
    return window.__verveSwitchCheck();
  })()`);
  console.log('VERVE_PAGE visible', i, result);
}

async function fresh(win, i, start, phase) {
  const seq = generations[i];
  let result;
  do {
    result = await win.webContents.executeJavaScript('window.__verveSwitchCheck()');
    if (result !== 'hidden' && JSON.parse(result).seq === seq) break;
    if (Date.now() - start >= 3500) throw Error(phase + ' visibility ' + result);
    await sleep(10);
  } while (true);
  const script = Date.now() - start;
  const rgb = colors[seq % 2];
  let count = 0;
  for (;;) {
    const image = await win.capturePage({ x: 18, y: 18, width: 3, height: 3 });
    const buf = image.toBitmap();
    count++;
    let ok = buf.length === 36;
    for (let j = 0; ok && j < buf.length; j += 4) {
      ok = buf[j + 3] === 255 && Math.abs(buf[j] - (rgb & 255)) <= 2 &&
        Math.abs(buf[j + 1] - ((rgb >> 8) & 255)) <= 2 && Math.abs(buf[j + 2] - (rgb >> 16)) <= 2;
    }
    if (ok) break;
    if (Date.now() - start >= 4000) {
      throw Error(phase + ' stale marker ' + i + '/' + seq + ' bytes=' + buf.slice(0,4).toString('hex'));
    }
    await sleep(16);
  }
  console.log('VERVE_SWAP', phase, i, script, Date.now() - start, count, result);
}

setTimeout(() => app.exit(9), 43000);
app.whenReady().then(async () => {
  for (let i = 0; i < 3; ++i) {
    const win = new BrowserWindow({ show: false, width: 900, height: 600,
      webPreferences: { nodeIntegration: false, contextIsolation: true } });
    wins.push(win);
    win.showInactive();
  }
  await Promise.all(wins.map((w,i) => w.loadURL(sites[i])));
  await sleep(3000);
  for (const [i, win] of wins.entries()) await install(win, i);
  await sleep(350);
  for (const [i, win] of wins.entries()) await fresh(win, i, Date.now(), 'ready');
  await sample('ready', [0,1,2]);
  wins[1].hide();
  wins[2].hide();
  await sleep(400);
  await sample('single', [0]);
  let from = 0;
  for (const pass of ['first','second','third']) {
    for (const i of [1,2,0]) {
      const start = Date.now();
      wins[from].hide();
      generations[i]++;
      wins[i].showInactive();
      const name = ['github','python','wiki'][i] + '_' + pass;
      await fresh(wins[i], i, start, name);
      await sleep(Math.max(0, 500 - (Date.now() - start)));
      await sample(name, [i], 150);
      from = i;
    }
  }
  wins[0].hide();
  await sleep(5000);
  await sample('cold', []);
  const shown = Date.now();
  for (const [i, win] of wins.entries()) {
    generations[i]++;
    win.showInactive();
  }
  for (const [i, win] of wins.entries()) await fresh(win, i, shown, 'awake');
  await sleep(1000);
  await sample('awake', [0,1,2]);
  app.exit(0);
}).catch(error => { console.error(error); app.exit(8); });
