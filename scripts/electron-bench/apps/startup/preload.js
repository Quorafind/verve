// electron-quick-start's preload, plus the first-frame report: the time of the first
// requestAnimationFrame callback after DOMContentLoaded goes to the main process.
const { ipcRenderer } = require('electron')

window.addEventListener('DOMContentLoaded', () => {
  const replaceText = (selector, text) => {
    const element = document.getElementById(selector)
    if (element) element.innerText = text
  }

  for (const type of ['chrome', 'node', 'electron']) {
    replaceText(`${type}-version`, process.versions[type])
  }

  requestAnimationFrame(() => ipcRenderer.send('bench:first-frame', Date.now()))
})
