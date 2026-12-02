const { contextBridge, ipcRenderer } = require('electron');

contextBridge.exposeInMainWorld('notesApi', {
  boot: () => ipcRenderer.invoke('notes:boot'),
  saveTemp: (content) => ipcRenderer.invoke('notes:save-temp', content),
  saveDialog: (content) => ipcRenderer.invoke('notes:save-dialog', content),
  openDialog: () => ipcRenderer.invoke('notes:open-dialog'),
  report: (data) => ipcRenderer.invoke('notes:report', data),
});
