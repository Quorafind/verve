// 活对象图只由 window.graph 持有，草稿和恢复检查不捕获对象图。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));

async function stage(win, name, visible) {
  if (win.isVisible() !== visible) throw Error('visibility ' + name);
  console.log('VERVE_WINDOWS', name, process.pid, win.webContents.getOSProcessId());
  await sleep(250);
}

async function resume(win, name, pass) {
  const start = Date.now();
  win.showInactive();
  do {
    const result = await win.webContents.executeJavaScript('window.probe(' + pass + ')');
    if (result === 'ok') {
      console.log('VERVE_HEAP', name, Date.now() - start);
      return;
    }
    if (result !== 'hidden') throw Error(name + ' ' + result);
    await sleep(15);
  } while (Date.now() - start < 3000);
  throw Error('visibility timeout ' + name);
}

async function cycle(win, phase, ms, pass) {
  win.hide();
  await sleep(ms);
  await stage(win, phase, false);
  await resume(win, phase + '_back', pass);
  await stage(win, phase + '_back', true);
}

setTimeout(() => app.exit(9), 40000);
app.whenReady().then(async () => {
  const win = new BrowserWindow({ show: false, width: 380, height: 220 });
  const wc = win.webContents;
  await win.loadURL('data:text/html,' + encodeURIComponent('<input id="draft">'));
  win.showInactive();
  await sleep(600);
  await stage(win, 'empty', true);
  await wc.executeJavaScript("document.getElementById('draft').focus(); true");
  await wc.insertText('unsaved draft');
  const valid = await wc.executeJavaScript(`(() => {
    const field = document.getElementById('draft');
    field.setSelectionRange(2, 9);
    let nextPass = 0;
    window.probe = pass => {
      if (document.hidden) return 'hidden';
      if (pass !== nextPass++ || field !== document.getElementById('draft') ||
          field.value !== 'unsaved draft' || field.selectionStart !== 2 ||
          field.selectionEnd !== 9) return 'draft';
      const nodes = window.graph;
      if (pass === 4) return nodes === null ? 'ok' : 'retained';
      if (nodes.length !== 600000) return 'size';
      for (let i = 0; i < nodes.length; i += 997) {
        const n = nodes[i];
        if (n.id !== i || n.label !== 'node-' + i ||
            n.next !== nodes[(i + 1) % nodes.length] ||
            n.peer !== nodes[(i * 7919 + 41) % nodes.length] ||
            n.version !== pass) return 'node ' + i;
        ++n.version;
      }
      return nodes[nodes.length - 1].next === nodes[0] ? 'ok' : 'cycle';
    };
    return true;
  })()`);
  if (!valid) throw Error('draft setup');
  const check = await wc.executeJavaScript(`(() => {
    const nodes = new Array(600000);
    for (let i = 0; i < nodes.length; ++i)
      nodes[i] = { id: i, label: 'node-' + i, next: null, peer: null, version: 0 };
    for (let i = 0; i < nodes.length; ++i) {
      nodes[i].next = nodes[(i + 1) % nodes.length];
      nodes[i].peer = nodes[(i * 7919 + 41) % nodes.length];
    }
    window.graph = nodes;
    return window.probe(0);
  })()`);
  if (check !== 'ok') throw Error('setup ' + check);
  await stage(win, 'live', true);
  await cycle(win, 'first', 3000, 1);
  await cycle(win, 'short', 1400, 2);
  await cycle(win, 'long', 5000, 3);
  await wc.executeJavaScript('window.graph = null; true');
  await stage(win, 'dropped', true);
  await cycle(win, 'dead', 5000, 4);
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
