// The startup benchmark (the ES module variant: index.html also loads page.mjs, so a second run can show the renderer's modules hitting the code cache): electron-quick-start's window and page (copied from
// tests/electron/apps/quick-start, CC0), with the stages of the start written to BENCH_OUT as
// epoch milliseconds (`Date.now()`, which both Electron and Verve read from the same system clock
// as the script that launched the process). The page sends its first requestAnimationFrame time
// over IPC; the main process writes the file when it arrives and quits BENCH_HOLD_MS later, which
// is how the memory and idle-CPU scripts keep the window up. Nothing here is specific to Verve.
const { app, BrowserWindow, ipcMain } = require('electron')
const fs = require('node:fs')
const path = require('node:path')

const marks = { main_script: Date.now() }
const out = process.env.BENCH_OUT
const hold = Number(process.env.BENCH_HOLD_MS) || 0
const mark = (name) => {
  if (!(name in marks)) marks[name] = Date.now()
}

ipcMain.once('bench:first-frame', (_event, pageNow) => {
  mark('first_frame_main')
  marks.first_frame_page = pageNow
  if (out) {
    fs.writeFileSync(out + '.tmp', JSON.stringify(marks))
    fs.renameSync(out + '.tmp', out)
  }
  setTimeout(() => app.quit(), hold)
})

app.whenReady().then(() => {
  mark('ready')
  const win = new BrowserWindow({
    width: 800,
    height: 600,
    webPreferences: { preload: path.join(__dirname, 'preload.js') }
  })
  mark('window_created')
  win.webContents.on('dom-ready', () => mark('dom_ready'))
  win.webContents.on('did-finish-load', () => mark('did_finish_load'))
  win.once('ready-to-show', () => mark('ready_to_show'))
  win.loadFile('index.html')
})

app.on('window-all-closed', () => app.quit())

// A run that never reaches its first frame must still end.
setTimeout(() => app.exit(2), 60000 + hold)
