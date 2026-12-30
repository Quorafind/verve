// 仅显示第二窗，不抢焦点。首窗始终隐藏，作为关闭第二窗后的存活对照。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const url = html => 'data:text/html,' + encodeURIComponent('<!doctype html>' + html);
const before = '#2460c0', after = '#d04e24';

async function pixels(win, phase, expected) {
  // Windows 的 toBitmap() 是 BGRA。检查文字外的实色块，捕获只发生在采样之后。
  const image = await win.capturePage({ x: 300, y: 160, width: 4, height: 4 });
  const bitmap = image.toBitmap();
  if (bitmap.length !== 64) throw Error(phase + ' missing capture');
  const rgb = parseInt(expected.slice(1), 16);
  for (let i = 0; i < bitmap.length; i += 4) {
    if (bitmap[i + 3] !== 255 || bitmap[i] !== (rgb & 255) ||
        bitmap[i + 1] !== ((rgb >> 8) & 255) || bitmap[i + 2] !== (rgb >> 16)) {
      throw Error(phase + ' stale capture ' + bitmap.slice(i, i + 4).toString('hex'));
    }
  }
  console.log('VERVE_CAPTURE', phase, expected);
}

async function update(win, throttled) {
  if (win.isVisible() || win.webContents.getBackgroundThrottling() !== throttled) {
    throw Error('Unexpected background settings');
  }
  const result = await win.webContents.executeJavaScript(`(() => {
    const panel = document.getElementById('panel');
    panel.style.backgroundColor = '${after}';
    return document.hidden + ' ' + getComputedStyle(panel).backgroundColor;
  })()`);
  if (result !== throttled + ' rgb(208, 78, 36)') throw Error('Unexpected DOM after update ' + result);
  console.log('VERVE_DOM', result);
}

setTimeout(() => app.exit(9), 40000);
app.whenReady().then(async () => {
  const page = '<style>body{margin:0}#panel{height:1800px;background:' + before + '}</style><div id=panel>';
  const first = new BrowserWindow({ show: false, width: 420, height: 300,
    webPreferences: { backgroundThrottling: false } });
  await first.loadURL(url(page + '<p id=keep>survivor</p></div>'));
  const win = new BrowserWindow({ show: false, width: 900, height: 600 });
  await win.loadURL(url(page + '<div>Verve</div>'.repeat(50) + '</div>'));

  async function stage(phase, visible) {
    // 留出空闲回收窗口。标记到下一次动作之间不触摸页面，供驱动读取 Job 和客户区色点。
    await sleep(visible ? 650 : 3500);
    if (win.isVisible() !== visible || first.isVisible()) throw Error(phase + ' visibility');
    console.log('VERVE_HANDLE', phase, win.getMediaSourceId());
    console.log('VERVE_WINDOWS', phase, process.pid,
      first.webContents.getOSProcessId(), win.webContents.getOSProcessId());
    await sleep(600);
  }

  await stage('initial', false);
  win.showInactive();
  await stage('shown', true);
  await pixels(win, 'shown', before);
  win.hide();
  await stage('hidden', false);
  win.showInactive();
  await stage('unchanged', true);
  await pixels(win, 'unchanged', before);

  win.hide();
  await sleep(3500);
  await update(win, true);
  await update(first, false);
  await stage('updated', false);
  // 默认隐藏文档暂停发布，截图取最后绘制帧。首窗允许后台绘制，截图必须已变色。
  await pixels(win, 'updated', before);
  await pixels(first, 'background', after);
  win.showInactive();
  await stage('restored', true);
  await pixels(win, 'restored', after);

  win.destroy();
  await sleep(3500);
  if (!win.isDestroyed() || BrowserWindow.getAllWindows().length !== 1 ||
      await first.webContents.executeJavaScript("document.getElementById('keep').textContent") !== 'survivor') {
    throw Error('Unexpected surviving window');
  }
  console.log('VERVE_WINDOWS', 'closed', process.pid, first.webContents.getOSProcessId());
  await sleep(600);
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
