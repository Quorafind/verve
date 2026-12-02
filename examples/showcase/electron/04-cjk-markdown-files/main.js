const { app, BrowserWindow, ipcMain, dialog } = require('electron');
const path = require('node:path');
const fs = require('node:fs');
const os = require('node:os');

const autoExit = process.env.SHOWCASE_AUTO_EXIT === '1';
const resultFile = process.env.SHOWCASE_RESULT_FILE || '';

let mainWin = null;

function createWindow() {
  mainWin = new BrowserWindow({
    width: 1020,
    height: 700,
    title: 'Verve Showcase 04 — CJK Markdown & Async Files',
    backgroundColor: '#0f172a',
    webPreferences: {
      preload: path.join(__dirname, 'preload.js'),
      contextIsolation: true,
      nodeIntegration: false,
    },
  });
  mainWin.loadFile(path.join(__dirname, 'index.html'));
}

ipcMain.handle('notes:boot', () => ({
  autoExit,
  runtime: process.versions.verve || process.versions.openssl === '0.0.0' ? 'verve' : 'electron',
}));

ipcMain.handle('notes:save-temp', async (_event, content) => {
  const filePath = path.join(os.tmpdir(), `verve-showcase-note-${process.pid}.md`);
  await fs.promises.writeFile(filePath, content, 'utf8');
  const readBack = await fs.promises.readFile(filePath, 'utf8');
  await fs.promises.unlink(filePath);
  return { bytes: Buffer.byteLength(readBack, 'utf8'), matches: readBack === content };
});

ipcMain.handle('notes:save-dialog', async (_event, content) => {
  const { canceled, filePath } = await dialog.showSaveDialog(mainWin, {
    title: 'Save Markdown Note',
    defaultPath: 'verve-note.md',
    filters: [{ name: 'Markdown', extensions: ['md', 'txt'] }],
  });
  if (canceled || !filePath) return { saved: false };
  await fs.promises.writeFile(filePath, content, 'utf8');
  return { saved: true, filePath };
});

ipcMain.handle('notes:open-dialog', async () => {
  const { canceled, filePaths } = await dialog.showOpenDialog(mainWin, {
    title: 'Open Markdown Note',
    properties: ['openFile'],
    filters: [{ name: 'Markdown', extensions: ['md', 'txt'] }],
  });
  if (canceled || !filePaths.length) return { opened: false };
  const content = await fs.promises.readFile(filePaths[0], 'utf8');
  return { opened: true, filePath: filePaths[0], content };
});

ipcMain.handle('notes:report', (_event, report) => {
  if (resultFile) fs.writeFileSync(resultFile, JSON.stringify(report, null, 2), 'utf8');
  if (autoExit) setTimeout(() => app.quit(), 40);
  return { ok: true };
});

app.whenReady().then(createWindow);
app.on('window-all-closed', () => {
  if (process.platform !== 'darwin') app.quit();
});
