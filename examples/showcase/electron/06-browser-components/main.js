const { app, BrowserWindow, ipcMain, net, protocol } = require('electron');
const path = require('node:path');
const { pathToFileURL } = require('node:url');

const autoExit = process.env.SHOWCASE_AUTO_EXIT === '1';
const fullCheck = process.argv.includes('--check') || process.argv.includes('--check-disabled');
const checking = autoExit || fullCheck;
const layout = {
  left: ['navigation', 'address', 'favorites', 'pinned', 'spaces'],
  right: ['tools', 'tabs'],
  top: ['tabBar'],
  leftWidth: 220,
  rightWidth: 208,
};
const catalog = [
  ['mist', '雾中灯塔'], ['bay', '白沙湾'], ['cape', '北岬'],
  ['moon', '月升'], ['amber', '琥珀湾'], ['rain', '雨后'],
].map(([id, title]) => ({ id, title, url: 'verve://coast/' + id }));

// 页面、历史和地址栏共用作品地址。相对资源只从固定清单读取，不拼接请求路径。
protocol.registerSchemesAsPrivileged([{ scheme: 'verve', privileges: { standard: true } }]);
const resources = new Map([
  ...catalog.map(({ url }) => [url, 'index.html']),
  ['verve://coast/styles.css', 'styles.css'],
  ['verve://coast/renderer.js', 'renderer.js'],
]);

async function start() {
  protocol.handle('verve', ({ url }) => {
    const file = resources.get(url);
    if (!file) return new Response('作品不存在', { status: 404 });
    return net.fetch(pathToFileURL(path.join(__dirname, file)).href);
  });
  const win = new BrowserWindow({
    show: !checking,
    width: 1232, height: 802, minWidth: 480, minHeight: 480,
    title: 'Verve 色彩志', backgroundColor: '#f7f8f2',
    browserComponents: layout,
    webPreferences: {
      preload: path.join(__dirname, 'preload.js'),
      sandbox: true, contextIsolation: true, nodeIntegration: false,
    },
  });
  const page = win.webContents;
  const enabled = typeof win.getBrowserComponents === 'function' && !!win.getBrowserComponents();
  const tabs = catalog.slice(0, 4);
  const favorites = new Map([['mist', { alternate: false, compare: false }]]);
  let active = tabs[0];
  let alternate = false;
  let compare = false;

  function syncTabs() {
    if (!enabled) return;
    win.setBrowserTabs(tabs.map((sheet) => ({
      ...sheet, favorite: favorites.has(sheet.id),
      pinned: sheet.id === 'bay' && !favorites.has(sheet.id),
    })), active.id);
  }

  function paletteHint() {
    if (!compare) return alternate ? '正在预览另一种配色。' : '';
    return alternate
      ? '第一幅为另一种配色，第二幅为原色。点画笔可交换顺序。'
      : '第一幅为原色，第二幅为另一种配色。点画笔可交换顺序。';
  }

  const state = (message = paletteHint()) => ({
    enabled, alternate, compare, message,
    number: catalog.indexOf(active), title: active.title,
    hidden: enabled && win.getBrowserComponents().hidden.includes('tabBar'),
  });
  const update = (message) => page.send('coast:update', state(message));

  // 每次只加载固定模板和目录中的编号。历史记录回到已关闭的作品时，恢复对应标签。
  function open(sheet) {
    return win.loadURL(sheet.url)
      .catch((error) => {
        if (error.code !== 'ERR_ABORTED') throw error;
      });
  }
  page.on('did-navigate', (_event, url) => {
    const sheet = catalog.find((item) => item.url === url);
    if (!sheet) return;
    if (!tabs.includes(sheet)) tabs.push(sheet);
    active = sheet;
    const saved = favorites.get(active.id);
    alternate = !!saved?.alternate;
    compare = !!saved?.compare;
    syncTabs();
  });
  // 在提交后送出这一页的数据。页面脚本执行时上一页仍可能是主进程看到的活动标签。
  page.on('did-finish-load', () => update());
  page.on('will-navigate', (event) => event.preventDefault());
  page.setWindowOpenHandler(() => ({ action: 'deny' }));

  function add() {
    const next = catalog.find((sheet) => !tabs.includes(sheet));
    if (next) return open(next);
    update('六幅作品已全部打开。关闭任一标签后可再添加。');
  }

  function close(id) {
    const index = tabs.findIndex((sheet) => sheet.id === id);
    if (index === -1) return;
    if (tabs.length === 1) return update('已是最后一幅作品。');
    const [closed] = tabs.splice(index, 1);
    if (closed === active) return open(tabs[index] || tabs[index - 1]);
    syncTabs();
  }

  function command(name) {
    switch (name) {
      case 'home': return open(catalog[0]);
      case 'create': return add();
      case 'spaces': return win.setBrowserCustomizing(true);
      case 'library':
        win.setBrowserComponentVisible('favorites', true);
        return update('从收藏面板选择作品。点相机可把当前画面加入本次收藏。');
      case 'save-snapshot':
        favorites.set(active.id, { alternate, compare });
        syncTabs();
        return update('《' + active.title + '》已加入本次收藏。');
      case 'edit-boost':
        alternate = !alternate;
        return update(paletteHint() || '已恢复原色。');
      case 'split-view':
        compare = !compare;
        return update(compare ? paletteHint() : '已退出对照，保留第一幅的配色。');
      case 'privacy-shield': return update('画册只打开本地作品，不加载外部网页。');
    }
  }

  win.on('browser-component-action', (_event, action) => {
    switch (action.type) {
      case 'command': return command(action.command);
      case 'new-tab': return add();
      case 'close-tab': return close(action.id);
      case 'select-tab': {
        const sheet = tabs.find((item) => item.id === action.id);
        if (sheet && sheet !== active) return open(sheet);
        break;
      }
      case 'navigate': {
        const sheet = catalog.find((item) => item.url === action.url || item.title === action.url);
        if (sheet) return open(sheet);
        update('仅支持画册内的作品。试试 verve://coast/cape');
      }
    }
  });
  win.on('browser-components-changed', () => update('已应用新的窗口布局。'));

  // 页面只控制自己所在的窗口。启动与手动刷新都从主进程读取同一份状态。
  const local = (event) => event.sender === page && event.senderFrame === page.mainFrame;
  ipcMain.on('coast:next', (event) => {
    if (local(event)) open(catalog[(catalog.indexOf(active) + 1) % catalog.length]);
  });
  if (enabled) {
    ipcMain.on('coast:edit', (event) => {
      if (local(event)) win.setBrowserCustomizing(true);
    });
    ipcMain.on('coast:toggle', (event) => {
      if (!local(event)) return;
      win.setBrowserComponentVisible('tabBar', state().hidden);
      update();
    });
    ipcMain.on('coast:reset', (event) => {
      if (!local(event)) return;
      win.setBrowserComponents(layout);
      update('已恢复双侧栏与顶部标签。');
    });
  }

  await open(active);
  if (checking) {
    const disabled = fullCheck ? process.argv.includes('--check-disabled') : !enabled;
    await require('./check')(win, { disabled, smoke: !fullCheck });
    if (autoExit && process.env.SHOWCASE_RESULT_FILE) {
      // 只在主进程使用运行器给定的临时结果路径，页面不能指定或覆盖文件。
      const report = {
        scenario: '06-browser-components',
        runtime: enabled || process.versions.verve || process.versions.openssl === '0.0.0' ? 'verve' : 'electron',
        browserComponents: enabled,
        ok: true,
      };
      require('node:fs').writeFileSync(process.env.SHOWCASE_RESULT_FILE, JSON.stringify(report), { flag: 'wx' });
    }
    console.log('Verve coast OK, browser components:', enabled);
    app.quit();
  }
}

app.whenReady().then(start).catch((error) => {
  console.error(error.stack || error);
  app.exit(1);
});
app.on('window-all-closed', () => app.quit());
if (checking) setTimeout(() => app.exit(9), 20000);
