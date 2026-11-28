// The scroll benchmark: list2000 (2000 rows, as tests/electron/apps/list2000) in a 1280 x 720
// window, scrolled from outside by wheel input. The page writes its scrollTop into the window's
// title (the script reads it to see that the input arrived) and, from its first scroll event,
// records the time of every requestAnimationFrame callback for five seconds, then sends them
// here; they are written to BENCH_OUT.
const { app, BrowserWindow, ipcMain } = require('electron')
const fs = require('node:fs')

ipcMain.once('bench:frames', (_event, result) => {
  fs.writeFileSync(process.env.BENCH_OUT + '.tmp', JSON.stringify(result))
  fs.renameSync(process.env.BENCH_OUT + '.tmp', process.env.BENCH_OUT)
  app.quit()
})

app.whenReady().then(() => {
  const win = new BrowserWindow({
    width: 1280,
    height: 720,
    resizable: false,
    title: 'top 0',
    webPreferences: { nodeIntegration: true, contextIsolation: false }
  })
  // Keep the page's title on the window, as Electron does by default.
  win.on('page-title-updated', () => {})
  win.loadFile('index.html')
})

// A run that hangs must still end.
setTimeout(() => app.exit(2), 90000)
