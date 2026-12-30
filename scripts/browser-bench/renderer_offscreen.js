// 重叠的红蓝色块共享 opacity 组。离屏期间反复改变透明度，入屏后逐点核对 BGRA。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const html = `<!DOCTYPE html>
<style>
  body { margin:0; background:white; height:11700px }
  #group { position:absolute; left:10px; top:10046px; width:100px; height:80px;
           background:red; opacity:0.5 }
  #front { position:absolute; left:40px; top:10px; width:44px; height:60px; background:blue }
  #effect { position:absolute; top:160px; left:125px; width:64px; height:64px; backdrop-filter:blur(1px) }
</style>
<div id="effect"></div><div id="group"><div id="front"></div></div>`;

setTimeout(() => app.exit(9), 41000);
app.whenReady().then(async () => {
  const win = new BrowserWindow({ show: false, width: 900, height: 600,
    webPreferences: { nodeIntegration: false, contextIsolation: true } });
  win.showInactive();
  await win.loadURL('data:text/html;charset=utf-8,' + encodeURIComponent(html));
  const run = code => win.webContents.executeJavaScript(code);

  async function read(label, alpha) {
    const c = Math.round(255 * (1 - alpha));
    const check = (m, t) => m.length === 4 && m.every((v, i) => Math.abs(v - t[i]) <= 2);
    let actual;
    for (let i = 0; i < 35; ++i) {
      const buf = (await win.capturePage({ x: 0, y: 0, width: 114, height: 82 })).toBitmap();
      const pixel = x => [...buf.slice((114 * 34 + x) * 4, (114 * 34 + x + 1) * 4)];
      actual = [pixel(22), pixel(61)];
      if (check(actual[0], [c,c,255,255]) && check(actual[1], [255,c,c,255])) {
        console.log('PIX', label, JSON.stringify(actual));
        console.log('VERVE_WINDOWS', label, process.pid, win.webContents.getOSProcessId());
        console.log('TIME', label, Date.now());
        await sleep(185);
        return;
      }
      await sleep(45);
    }
    throw Error('pixel ' + label + ' ' + actual);
  }

  await sleep(500);
  await read('ready', 0);
  for (let i = 0; i < 30; ++i) {
    const opacity = (i % 9 + 1) / 10;
    const top = await run(`(() => {
      const el = document.getElementById('group');
      el.style.opacity = '${opacity}';
      return el.getBoundingClientRect().top;
    })()`);
    if (!(top > 9000)) throw Error('position ' + top);
    await sleep(30);
  }
  await sleep(200);
  await read('offscreen', 0);
  await run("window.scrollTo(0,10036);document.getElementById('group').getBoundingClientRect().top");
  await read('scrolled', 0.3);
  await run("document.getElementById('group').style.opacity='0.65';true");
  await read('visible', 0.65);
  await run("window.scrollTo(0,0);true");
  await read('hidden', 0);
  await run("document.getElementById('group').style.opacity='0.45';window.scrollTo(0,10036);true");
  await read('returned', 0.45);
  app.exit(0);
}).catch(error => { console.error(error); app.exit(8); });
