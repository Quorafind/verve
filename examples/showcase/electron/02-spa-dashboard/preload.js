const { contextBridge, ipcRenderer } = require('electron');

contextBridge.exposeInMainWorld('dashboard', {
  boot: () => ipcRenderer.invoke('dashboard:boot'),
  report: (data) => ipcRenderer.invoke('dashboard:report', data),
});
