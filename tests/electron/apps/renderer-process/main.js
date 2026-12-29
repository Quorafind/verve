// 用打包后的运行时检查实际执行页面脚本的进程，避免仅凭编译参数判定隔离成功。
const { app, BrowserWindow, ipcMain } = require('electron');

setTimeout(() => {
  console.error('Timed out waiting for the renderer PID');
  process.exit(1);
}, 15000);

app.whenReady().then(async () => {
  const win = new BrowserWindow({
    show: false,
    webPreferences: { nodeIntegration: true, contextIsolation: false },
  });
  const message = new Promise(resolve => {
    ipcMain.once('renderer-pid', (_event, pid) => resolve(pid));
  });
  const page = `<script>require('electron').ipcRenderer.send('renderer-pid', process.pid)</script>`;
  await win.loadURL('data:text/html,' + encodeURIComponent(page));
  const pid = await message;
  const reported = win.webContents.getOSProcessId();
  console.log('host', process.pid, 'renderer', pid, 'webContents', reported);
  process.exit(Number.isInteger(pid) && pid > 0 && pid !== process.pid && pid === reported ? 0 : 1);
}).catch(error => {
  console.error(error);
  process.exit(1);
});
