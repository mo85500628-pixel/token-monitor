const { app, BrowserWindow, ipcMain, shell } = require('electron');

app.disableHardwareAcceleration();

let win = null;

app.whenReady().then(() => {
  win = new BrowserWindow({
    width: 380,
    height: 220,
    alwaysOnTop: true,
    frame: false,
    resizable: false,
    backgroundColor: '#070b16',
    webPreferences: { contextIsolation: true, nodeIntegration: false, preload: require('path').join(__dirname, 'preload.js') },
  });
  win.loadFile('index.html');
  win.on('closed', () => { win = null; });
});

ipcMain.on('open-dashboard', () => shell.openExternal('http://127.0.0.1:8640/'));
ipcMain.on('quit', () => app.quit());

app.on('window-all-closed', () => app.quit());
