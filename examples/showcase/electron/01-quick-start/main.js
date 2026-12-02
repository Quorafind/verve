const { app, BrowserWindow, ipcMain } = require('electron');
const path = require('node:path');
const fs = require('node:fs');

const autoExit = process.env.SHOWCASE_AUTO_EXIT === '1';
const resultFile = process.env.SHOWCASE_RESULT_FILE || '';

function createWindow() {
  const win = new BrowserWindow({
    width: 820,
    height: 600,
    title: 'Verve Showcase 01 — Quick Start & IPC',
    backgroundColor: '#0f172a',
    webPreferences: {
      preload: path.join(__dirname, 'preload.js'),
      contextIsolation: true,
      nodeIntegration: false,
    },
  });
  win.loadFile(path.join(__dirname, 'index.html'));
}

const isVerve = Boolean(process.versions.verve || process.versions.openssl === '0.0.0');

ipcMain.handle('showcase:info', () => ({
  appPath: app.getAppPath(),
  platform: process.platform,
  arch: process.arch,
  isVerve,
  versions: {
    electron: process.versions.electron || 'unknown',
    node: process.versions.node || 'unknown',
    verve: process.versions.verve || (isVerve ? 'Verve (Boa + GPUI)' : null),
    chrome: process.versions.chrome || null,
  },
  autoExit,
}));

ipcMain.handle('showcase:ping', (_event, payload) => payload);

ipcMain.handle('showcase:report', (_event, report) => {
  if (resultFile) {
    fs.writeFileSync(resultFile, JSON.stringify(report, null, 2), 'utf8');
  }
  if (autoExit) {
    setTimeout(() => app.quit(), 40);
  }
  return { ok: true };
});

app.whenReady().then(() => {
  createWindow();
  app.on('activate', () => {
    if (BrowserWindow.getAllWindows().length === 0) createWindow();
  });
});

app.on('window-all-closed', () => {
  if (process.platform !== 'darwin') app.quit();
});
