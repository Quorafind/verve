const { contextBridge, ipcRenderer } = require('electron');

contextBridge.exposeInMainWorld('showcase', {
  getInfo: () => ipcRenderer.invoke('showcase:info'),
  ping: (payload) => ipcRenderer.invoke('showcase:ping', payload),
  report: (data) => ipcRenderer.invoke('showcase:report', data),
});
