// 每个阶段在同一个宿主内执行。记录真实 PID，以便驱动将每个窗口关联到 Job。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const windows = [];

function mark(phase) {
  const pids = windows.map(w => w.webContents.getOSProcessId());
  console.log('VERVE_WINDOWS', phase, process.pid, ...pids);
}

setTimeout(() => app.exit(9), 40000);
app.whenReady().then(async () => {
  for (const [phase, count] of [['first', 1], ['two', 2], ['six', 6], ['closed', 1]]) {
    while (windows.length > count) windows.pop().destroy();
    while (windows.length < count) {
      const w = new BrowserWindow({ show: false, width: 900, height: 600 });
      windows.push(w);
      const html = '<!doctype html><title>window</title><style>p{color:purple}</style>' +
        '<p>Verve</p>'.repeat(50);
      await w.loadURL('data:text/html,' + encodeURIComponent(html));
    }
    await sleep(300);
    for (const w of windows) {
      const n = await w.webContents.executeJavaScript("document.querySelectorAll('p').length");
      if (n !== 50) throw Error('Unexpected page content');
    }
    mark(phase);
    if (phase === 'six' || phase === 'closed') {
      // 跨过两秒空闲清理时间。此间不能再在页面执行脚本。
      await sleep(2800);
      mark(phase + '_idle');
    }
    await sleep(550);
  }
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
