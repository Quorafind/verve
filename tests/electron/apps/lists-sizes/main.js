const { app, BrowserWindow } = require('electron');
app.whenReady().then(() => {
  const win = new BrowserWindow({ width: 560, height: 800, frame: false, resizable: false, useContentSize: true, title: 'obs2' });
  win.loadFile('index.html');
});
