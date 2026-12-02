const { contextBridge, ipcRenderer } = require('electron');

contextBridge.exposeInMainWorld('listApp', {
  boot: () => ipcRenderer.invoke('list:boot'),
  report: (data) => ipcRenderer.invoke('list:report', data),
});
