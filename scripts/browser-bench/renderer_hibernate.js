// 四个默认节流的编辑窗口和一个允许后台运行的对照窗。页面不保存到任何持久存储。
const { app, BrowserWindow } = require('electron');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const windows = [];
const noisy = process.env.VERVE_BENCH_DATA_PATTERN === 'noise';
const url = 'data:text/html,' + encodeURIComponent('<!doctype html><title>Draft</title><input id="draft">');

async function stage(name, visible) {
  if (windows.some(win => win.isVisible() !== visible)) throw Error(name + ' visibility');
  console.log('VERVE_WINDOWS', name, process.pid, ...windows.map(w => w.webContents.getOSProcessId()));
  await sleep(450);
}

async function writeDraft(win, i) {
  const wc = win.webContents;
  if (wc.getBackgroundThrottling() !== (i < 4)) throw Error('background settings');
  await wc.executeJavaScript("document.getElementById('draft').focus(); true");
  await wc.insertText('draft-' + i);
  // 故意在 loadURL 之后注入。重载后不能借助初始 HTML 重建测试状态。
  const result = await wc.executeJavaScript(`(() => {
    const field = document.getElementById('draft');
    if (field.value !== 'draft-${i}') return 'insert:' + field.value;
    field.setSelectionRange(1, 4);
    const undo = ['initial-${i}', field.value];
    let calls = 0;
    field.addEventListener('probe', () => ++calls);

    const bytes = new Uint8Array(16 * 1024 * 1024);
    const block = 65536;
    const code = n => 33 + (n * 17 + ${i}) % 90;
    const noise = ${noisy} ? new Uint8Array(block) : null;
    if (noise) {
      // 周期略大于 LZ4 的最大回溯距离，使用固定种子，保留同一组视图检查。
      let seed = ${i} + 1;
      for (let j = 0; j < block; ++j) {
        seed = (seed * 16807) % 2147483647;
        noise[j] = 33 + seed % 90;
      }
      noise[0] = code(1);
      noise[block - 1] = code(0);
    }
    for (let n = 0; n < 256; ++n) {
      if (noise) bytes.set(noise, n * block);
      else bytes.fill(code(n), n * block, (n + 1) * block);
    }
    const alias = new DataView(bytes.buffer, block - 1, 2);
    window.checkDraft = pass => {
      if (document.hidden) return 'hidden';
      if (field !== document.getElementById('draft')) return 'field';
      if (field.value !== 'draft-${i}' || field.selectionStart !== 1 || field.selectionEnd !== 4)
        return 'selection:' + [field.value, field.selectionStart, field.selectionEnd];
      if (undo.join('|') !== 'initial-${i}|draft-${i}') return 'undo';
      field.dispatchEvent(new Event('probe'));
      if (calls !== pass) return 'closure:' + calls;
      if (bytes.length !== block * 256 || alias.buffer !== bytes.buffer ||
          alias.getUint8(0) !== code(0) || alias.getUint8(1) !== code(1)) return 'alias';
      alias.setUint8(1, 255);
      if (bytes[block] !== 255) return 'write';
      bytes[block] = code(1);
      return 'ok';
    };
    // 按块比较所有 ASCII 字节，不把大数组通过 IPC 送到宿主，不在取样前分配解码临时区。
    window.checkPayload = () => {
      const decoder = new TextDecoder();
      for (let n = 0; n < 256; ++n) {
        const part = bytes.subarray(n * block, (n + 1) * block);
        const expected = noise ? decoder.decode(noise) : String.fromCharCode(code(n)).repeat(block);
        if (decoder.decode(part) !== expected) return n;
      }
      return -1;
    };
    return 'ok';
  })()`);
  if (result !== 'ok') throw Error('write ' + i + ' ' + result);
}

async function cycle(pass) {
  for (const w of windows) w.hide();
  await sleep(4000);
  await stage(pass === 1 ? 'cold' : 'cold_again', false);
  const start = Date.now();
  for (const w of windows) w.showInactive();
  for (const [i, win] of windows.entries()) {
    let result;
    do {
      result = await win.webContents.executeJavaScript('window.checkDraft(' + pass + ')');
      if (result !== 'hidden') break;
      await sleep(50);
    } while (Date.now() - start < 1500);
    if (result !== 'ok') throw Error('restore ' + i + ' ' + result);
  }
  const elapsed = Date.now() - start;
  // 暂不解码大数组，先取恢复后状态。完整性复核在采样之后进行。
  await sleep(400);
  await stage(pass === 1 ? 'awake' : 'awake_again', true);
  for (const [i, win] of windows.entries()) {
    const block = await win.webContents.executeJavaScript('window.checkPayload()');
    if (block !== -1) throw Error('corrupt payload in window ' + i + ' block ' + block);
  }
  console.log('VERVE_RESTORED', pass, windows.length, elapsed);
}

setTimeout(() => app.exit(9), 40000);
app.whenReady().then(async () => {
  console.log('VERVE_PATTERN', noisy ? 'noise' : 'repeat');
  for (let i = 0; i < 5; ++i) {
    const win = new BrowserWindow({ show: false, width: 380, height: 220,
      webPreferences: i === 4 ? { backgroundThrottling: false } : {} });
    windows.push(win);
    await win.loadURL(url);
    win.showInactive();
  }
  await sleep(600);
  await stage('empty', true);
  for (const [i, win] of windows.entries()) await writeDraft(win, i);
  await stage('written', true);
  await cycle(1);
  await cycle(2);
  for (const win of windows.slice(1)) win.destroy();
  windows.length = 1;
  await sleep(500);
  await stage('closed', true);
  app.exit(0);
}).catch(error => {
  console.error(error);
  app.exit(8);
});
