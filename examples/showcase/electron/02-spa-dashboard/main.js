const { app, BrowserWindow, ipcMain } = require('electron');
const path = require('node:path');
const fs = require('node:fs');

const autoExit = process.env.SHOWCASE_AUTO_EXIT === '1';
const resultFile = process.env.SHOWCASE_RESULT_FILE || '';

function createWindow() {
  const win = new BrowserWindow({
    width: 960,
    height: 680,
    title: 'Verve Showcase 02 — SPA Dashboard',
    backgroundColor: '#111827',
    webPreferences: {
      preload: path.join(__dirname, 'preload.js'),
      contextIsolation: true,
      nodeIntegration: false,
    },
  });
  win.loadFile(path.join(__dirname, 'index.html'));
}

ipcMain.handle('dashboard:boot', () => ({
  autoExit,
  runtime: process.versions.verve || process.versions.openssl === '0.0.0' ? 'verve' : 'electron',
}));

ipcMain.handle('dashboard:report', (_event, report) => {
  if (resultFile) fs.writeFileSync(resultFile, JSON.stringify(report, null, 2), 'utf8');
  if (autoExit) setTimeout(() => app.quit(), 40);
  return { ok: true };
});

app.whenReady().then(createWindow);
app.on('window-all-closed', () => {
  if (process.platform !== 'darwin') app.quit();
});
