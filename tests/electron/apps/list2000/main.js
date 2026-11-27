// A list of 2000 rows (an icon and three spans each) in a 1280 x 720 window that scrolls itself for
// 300 frames, for measuring what scrolling a long page costs Verve:
//   VERVE_FRAME_STATS=1 electron --trace=list2000.json tests/electron/apps/list2000
// logs, every 240 frames, the median and the 95th percentile of how long a frame took to build, and
// writes the trace of the run. The app ends by itself after VERVE_LIST_MS (10 seconds).
const { app, BrowserWindow } = require('electron');

function start() {
  const win = new BrowserWindow({ width: 1280, height: 720, frame: false, resizable: false, title: 'list2000' });
  win.loadFile('index.html');
  setTimeout(() => (app ? app.quit() : process.exit(0)), Number(process.env.VERVE_LIST_MS) || 10000);
}

if (app) app.whenReady().then(start);
else start();
