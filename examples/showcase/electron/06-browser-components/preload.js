const { contextBridge, ipcRenderer } = require('electron');

// 只向本地画册暴露这几种操作，不暴露 IPC 对象、文件路径或任意导航。
contextBridge.exposeInMainWorld('coast', {
  customize: () => ipcRenderer.send('coast:edit'),
  toggle: () => ipcRenderer.send('coast:toggle'),
  reset: () => ipcRenderer.send('coast:reset'),
  next: () => ipcRenderer.send('coast:next'),
  onUpdate: (render) => {
    ipcRenderer.on('coast:update', (_event, state) => render(state));
  },
});
