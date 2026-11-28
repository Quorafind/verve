// The IPC benchmark: the page invokes this process 10,000 times for each of three payloads and
// sends back the timings, which are written to BENCH_OUT. In process only: no sockets.
const { app, BrowserWindow, ipcMain } = require('electron')
const fs = require('node:fs')
const path = require('node:path')

ipcMain.handle('bench:echo', (_event, payload) => payload)

ipcMain.once('bench:result', (_event, result) => {
  fs.writeFileSync(process.env.BENCH_OUT + '.tmp', JSON.stringify(result))
  fs.renameSync(process.env.BENCH_OUT + '.tmp', process.env.BENCH_OUT)
  app.quit()
})

app.whenReady().then(() => {
  const win = new BrowserWindow({
    show: false,
    webPreferences: { nodeIntegration: true, contextIsolation: false }
  })
  win.loadFile(path.join(__dirname, 'index.html'))
})

// A run that hangs must still end.
setTimeout(() => app.exit(2), 180000)
