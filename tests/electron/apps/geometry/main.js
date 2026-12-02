// A window of one of each case `client*`, `offset*` and `offsetParent` have a rule for, 600 x 400 CSS
// pixels: the page P36 reads. Under real Electron, with VERVE_GEOMETRY_OUT set to a folder, it writes
// `expected.json` (what `measure.js` answers on `index.html`; another page, named by VERVE_GEOMETRY_PAGE, gets `expected-<name>.json`) there and quits: that is how the file next to
// this one was made, with Electron 39.8.10 on Windows. Without it the window stays open.
const { app, BrowserWindow } = require('electron');
const fs = require('node:fs');
const path = require('node:path');

if (app) {
  app.commandLine.appendSwitch('force-device-scale-factor', '1');
  app.commandLine.appendSwitch('lang', 'en-US');
}

function start() {
  const out = process.env.VERVE_GEOMETRY_OUT;
  const win = new BrowserWindow({ width: 600, height: 400, frame: false, resizable: false, show: !out, useContentSize: true, title: 'geometry' });
  win.loadFile(process.env.VERVE_GEOMETRY_PAGE || 'index.html');
  if (!out) return;
  win.webContents.once('did-finish-load', () => {
    setTimeout(async () => {
      const page = process.env.VERVE_GEOMETRY_PAGE || 'index.html';
      const source = fs.readFileSync(path.join(__dirname, 'measure.js'), 'utf8');
      const measured = await win.webContents.executeJavaScript(`${source}\nmeasure()`);
      const name = page === 'index.html' ? 'expected.json' : `expected-${path.basename(page, '.html')}.json`;
      fs.writeFileSync(path.join(out, name), JSON.stringify(measured, null, 1));
      console.log('geometry: wrote', out, Object.keys(measured).length, 'elements');
      app.quit();
    }, 500);
  });
}

if (app) app.whenReady().then(start);
else start();
