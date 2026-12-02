// A window of CSS mask cases, 560 x 800 CSS pixels: 54 cells at fixed absolute positions, one case each (image masks
// with mask-size / mask-position / mask-repeat / mask-origin / mask-clip, gradient masks, several layers and
// mask-composite, mask-mode, the mask shorthand, the -webkit- aliases against the standard names, masks on ::before and
// ::after, a masked parent with children, and Obsidian's checked-task tick, search magnifier and clear button copied
// verbatim). Shapes are black. Under real Electron, with VERVE_MASKS_PNG set to a path, it writes a picture of the
// window to it (`capturePage()` at a device scale factor of 1) and quits. The fuller capture (rects, computed mask
// values, elementFromPoint answers) is the script `capture-offscreen.js` of the P45 scratch directory. Without the
// variable the window stays open; `electron --screenshot <path>` of Verve draws the same page. System fonts only.
const { app, BrowserWindow } = require('electron');
const fs = require('node:fs');

if (app) app.commandLine.appendSwitch('force-device-scale-factor', '1');

function start() {
  const win = new BrowserWindow({ width: 560, height: 800, frame: false, resizable: false, show: !process.env.VERVE_MASKS_PNG, useContentSize: true, title: 'masks' });
  win.loadFile('index.html');
  const path = process.env.VERVE_MASKS_PNG;
  if (!path) return;
  win.webContents.once('did-finish-load', () => {
    setTimeout(async () => {
      const image = await win.webContents.capturePage();
      fs.writeFileSync(path, image.toPNG());
      console.log('masks: wrote', path, JSON.stringify(image.getSize()));
      app.quit();
    }, 500);
  });
}

if (app) app.whenReady().then(start);
else start();
