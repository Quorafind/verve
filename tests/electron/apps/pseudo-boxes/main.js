// A window of generated-content boxes, 560 x 800 CSS pixels: 40 cells, one ::before/::after case each (inline-block
// dots, block and float pseudo-elements, flex and grid items, absolute and fixed ones, Obsidian's .list-bullet rules,
// hit-test targets, hover). Shapes are black, anything textual red. Under real Electron, with VERVE_PSEUDO_PNG set
// to a path, it writes a picture of the window to it (`capturePage()` at a device scale factor of 1) and quits.
// The fuller capture (rects, elementFromPoint answers, computed styles of the pseudo-elements, the hover pictures)
// is the script `capture.js` of the P38 scratch directory. Without the variable the window stays open;
// `electron --screenshot <path>` of Verve draws the same page. System fonts only.
const { app, BrowserWindow } = require('electron');
const fs = require('node:fs');

if (app) app.commandLine.appendSwitch('force-device-scale-factor', '1');

function start() {
  const win = new BrowserWindow({ width: 560, height: 800, frame: false, resizable: false, show: !process.env.VERVE_PSEUDO_PNG, useContentSize: true, title: 'pseudo-boxes' });
  win.loadFile('index.html');
  const path = process.env.VERVE_PSEUDO_PNG;
  if (!path) return;
  win.webContents.once('did-finish-load', () => {
    setTimeout(async () => {
      const image = await win.webContents.capturePage();
      fs.writeFileSync(path, image.toPNG());
      console.log('pseudo-boxes: wrote', path, JSON.stringify(image.getSize()));
      app.quit();
    }, 500);
  });
}

if (app) app.whenReady().then(start);
else start();
