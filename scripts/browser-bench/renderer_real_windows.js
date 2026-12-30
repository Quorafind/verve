// 只使用公开首页。页面保留原有脚本与动画；每次启动由驱动给出全新 profile。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const sites = ['https://github.com/', 'https://www.python.org/', 'https://en.wikipedia.org/wiki/Main_Page'];
const windows = [];
const keepGitHub = process.env.VERVE_BENCH_KEEP_GITHUB === '1';

async function stage(name, visible) {
  if (windows.some((win, i) => win.isVisible() !== (visible || (keepGitHub && i === 0)))) {
    throw Error(name + ' visibility');
  }
  console.log('VERVE_WINDOWS', name, process.pid, ...windows.map(w => w.webContents.getOSProcessId()));
  await sleep(450);
}

async function inspect(win, i, phase) {
  const result = await win.webContents.executeJavaScript(`(() => {
    if (document.hidden) return 'hidden';
    const images = Array.from(document.querySelectorAll('img'));
    const loaded = images.filter(img => img.complete && img.naturalWidth > 0 && img.naturalHeight > 0);
    if ('${phase}' === 'visible') {
      // 使用独立字段，既不修改现有表单，也不把草稿提交到站点。
      const field = document.createElement('textarea');
      field.hidden = true;
      field.value = 'verve-local-draft-${i}';
      document.body.appendChild(field);
      field.setSelectionRange(2, 5);
      const page = document;
      const changes = [];
      page.addEventListener('visibilitychange', () => changes.push(page.hidden));
      window.__verveLocalProbe = () => ({
        draft: page === document && field.isConnected && field.value === 'verve-local-draft-${i}' &&
          field.selectionStart === 2 && field.selectionEnd === 5,
        changes
      });
    }
    return JSON.stringify({
      url: location.origin + location.pathname, title: document.title, state: document.readyState,
      elements: document.querySelectorAll('*').length, links: document.querySelectorAll('a').length,
      scripts: document.querySelectorAll('script').length, images: images.length, loaded: loaded.length,
      pixels: loaded.reduce((sum, img) => sum + img.naturalWidth * img.naturalHeight, 0),
      ...window.__verveLocalProbe()
    });
  })()`);
  if (result === 'hidden') return false;
  console.log('VERVE_PAGE', phase, i, result);
  return true;
}

async function check(phase) {
  const start = Date.now();
  for (const [i, win] of windows.entries()) {
    while (!await inspect(win, i, phase)) {
      if (Date.now() - start > 3000) throw Error('visibility ' + phase);
      await sleep(50);
    }
  }
  if (phase === 'awake') console.log('VERVE_AWAKE_MS', Date.now() - shown);
}

let shown;
setTimeout(() => app.exit(9), 42000);
app.whenReady().then(async () => {
  console.log('VERVE_KEEP_GITHUB', Number(keepGitHub));
  for (const url of sites) {
    const win = new BrowserWindow({ show: false, width: 900, height: 600,
      webPreferences: { nodeIntegration: false, contextIsolation: true } });
    windows.push(win);
    win.showInactive();
  }
  await Promise.all(windows.map(async (win, i) => {
    const start = Date.now();
    await win.loadURL(sites[i]);
    console.log('VERVE_LOADED', i, Date.now() - start);
  }));
  await sleep(3000);
  await check('visible');
  await stage('visible', true);
  const background = windows.slice(keepGitHub ? 1 : 0);
  for (const win of background) win.hide();
  await sleep(2500);
  await stage('hidden', false);
  await sleep(2500);
  await stage('idle', false);
  shown = Date.now();
  for (const win of background) win.showInactive();
  await check('awake');
  await sleep(1500);
  await stage('awake', true);
  for (const win of windows.slice(1)) win.destroy();
  windows.length = 1;
  await sleep(900);
  await stage('closed', true);
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
