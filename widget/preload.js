const { contextBridge, ipcRenderer } = require('electron');

contextBridge.exposeInMainWorld('widgetApi', {
  openDashboard: () => ipcRenderer.send('open-dashboard'),
  quit: () => ipcRenderer.send('quit'),
});
