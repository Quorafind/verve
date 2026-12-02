// A window of lists, 560 x 800 CSS pixels: the page P37 draws (every supported list-style-type, inside
// and outside, nesting, <ol start>, <ol reversed>, <li value>, ::marker with color, font-size and content,
// a '\200B' string marker beside Obsidian's floated .list-bullet, an RTL list). Under real Electron, with
// VERVE_LISTS_PNG set to a path, it writes a picture of the window to it (`capturePage()` at a device
// scale factor of 1) and quits. The fuller capture, with the JSON of boxes and markers, is the script
// `capture.js` in the P37 scratch directory. Without the variable the window stays open;
// `electron --screenshot <path>` of Verve draws the same page. System fonts only.
const { app, BrowserWindow } = require('electron');
const fs = require('node:fs');

if (app) app.commandLine.appendSwitch('force-device-scale-factor', '1');

function start() {
  const win = new BrowserWindow({ width: 560, height: 800, frame: false, resizable: false, show: !process.env.VERVE_LISTS_PNG, useContentSize: true, title: 'lists' });
  win.loadFile('index.html');
  const path = process.env.VERVE_LISTS_PNG;
  if (!path) return;
  win.webContents.once('did-finish-load', () => {
    setTimeout(async () => {
      const image = await win.webContents.capturePage();
      fs.writeFileSync(path, image.toPNG());
      console.log('lists: wrote', path, JSON.stringify(image.getSize()));
      app.quit();
    }, 500);
  });
}

if (app) app.whenReady().then(start);
else start();
