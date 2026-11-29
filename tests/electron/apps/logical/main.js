// A window of logical properties, 560 x 800 CSS pixels: 24 rows, each a cell in LTR (left) and RTL (right)
// at a fixed position. Cells hold plain boxes with backgrounds and borders, so that their edges show
// where margins, padding, insets, borders and floats went (`--screenshot` of Verve draws no text). The rows:
// margin/padding/inset/border longhands and shorthands, logical radii, inline-size and block-size, the
// cascade order against the physical names, direction inheritance, text-align, float and clear with
// inline-start/inline-end, `float: left; float: bogus`, the user-agent sheet's ul, ol, menu, blockquote,
// dd and figure, and the dir attribute (bdo, bdi, dir=auto, dir=RTL). Even rows are RTL through the `dir`
// attribute, odd rows through `direction: rtl`. Under real Electron, with VERVE_LOGICAL_PNG set to a path,
// it writes a picture of the window to it (`capturePage()` at a device scale factor of 1) and quits.
// The fuller capture (every box's rect, the computed values and the CSSOM probes as JSON) is the script
// `capture.js` in the P39 scratch directory. System fonts only.
const { app, BrowserWindow } = require('electron');
const fs = require('node:fs');

if (app) app.commandLine.appendSwitch('force-device-scale-factor', '1');

function start() {
  const win = new BrowserWindow({ width: 560, height: 800, frame: false, resizable: false, show: !process.env.VERVE_LOGICAL_PNG, useContentSize: true, title: 'logical' });
  win.loadFile('index.html');
  const path = process.env.VERVE_LOGICAL_PNG;
  if (!path) return;
  win.webContents.once('did-finish-load', () => {
    setTimeout(async () => {
      const image = await win.webContents.capturePage();
      fs.writeFileSync(path, image.toPNG());
      console.log('logical: wrote', path, JSON.stringify(image.getSize()));
      app.quit();
    }, 500);
  });
}

if (app) app.whenReady().then(start);
else start();
