// 运行在示例主进程中，校验真实窗口 API、隔离桥和本地页面。原生鼠标交互另由窗口测试覆盖。
module.exports = async function check(win, { disabled, smoke }) {
  const contents = win.webContents;
  const page = (code) => contents.executeJavaScript(code);
  const expect = (value, message) => {
    if (!value) throw new Error(message);
  };
  const until = async (code) => {
    for (let i = 0; i < 100; i++) {
      if (await page(code)) return;
      await new Promise((resolve) => setTimeout(resolve, 30));
    }
    throw new Error('页面未就绪 ' + code);
  };

  await until("document.body.dataset.ready === 'yes'");
  expect(contents.getURL() === 'verve://coast/mist', '首页必须使用实际的本地作品地址');
  expect(await page("typeof require === 'undefined'"), '页面不应获得 Node 权限');
  expect(await page("document.querySelector('h1').textContent === '雾中灯塔'"), '首页标题');
  expect(await page("document.querySelectorAll('#palette li').length === 6"), '色板加载');
  const navigate = async (go, title) => {
    const ready = new Promise((resolve) => contents.once('did-finish-load', resolve));
    await go();
    await ready;
    await until("document.body.dataset.ready === 'yes'");
    const actual = await page("document.querySelector('h1').textContent");
    expect(actual === title, '应切换到 ' + title + '，实际显示 ' + actual + '，当前地址为 ' + contents.getURL());
  };
  if (disabled) {
    expect(await page("!document.getElementById('unavailable').hidden"), '未开启特性时应显示构建提示');
    expect(await page("document.getElementById('controls').hidden"), '降级模式不应显示布局操作');
    await navigate(() => page("setTimeout(() => document.getElementById('next').click(), 30); true"), '白沙湾');
    if (smoke) return;
    await navigate(() => contents.navigationHistory.goBack(), '雾中灯塔');
  } else {
    expect(typeof win.getBrowserComponents === 'function', '请使用启用 browser-components 的 Verve Electron');
    const layout = () => win.getBrowserComponents();
    expect(layout().top.includes('tabBar') && layout().right.includes('tabs'), '双栏和顶部标签');
    win.setBrowserControlVisible('home', false);
    expect(layout().hiddenControls.includes('home') && !layout().hidden.includes('navigation'),
      '单独隐藏主页按钮时应保留导航面板');
    win.setBrowserControlVisible('home', true);
    expect(!layout().hiddenControls.includes('home'), '恢复主页按钮');
    await page("document.getElementById('toggle').click(); true");
    await until("document.getElementById('toggle').textContent === '显示横向标签'");
    expect(layout().hidden.includes('tabBar'), '隐藏标签栏');
    await page("document.getElementById('reset').click(); true");
    await until("document.getElementById('toggle').textContent === '隐藏横向标签'");
    expect(!layout().hidden.includes('tabBar'), '恢复演示布局');
    if (smoke) return;
  }

  // 注入与桌面按钮同形的应用事件，实际导航和回退仍通过 WebContents。
  const action = (details) => win.emit('browser-component-action', {}, details);
  await navigate(() => action({ type: 'select-tab', id: 'bay' }), '白沙湾');
  await navigate(() => action({ type: 'new-tab' }), '琥珀湾');
  await navigate(() => action({ type: 'close-tab', id: 'amber' }), '月升');
  await navigate(() => contents.navigationHistory.goBack(), '琥珀湾');
  await navigate(() => action({ type: 'navigate', url: 'verve://coast/cape' }), '北岬');
  const before = contents.getURL();
  expect(before === 'verve://coast/cape', '地址栏应跟随已提交的作品');
  action({ type: 'navigate', url: 'https://example.invalid/' });
  await until("document.getElementById('message').textContent.includes('仅支持')");
  expect(contents.getURL() === before, '外部地址不能进入工作区');
  // 宽屏并排、窄屏上下排列，第一幅始终应与色板一致。点画笔必须改变实际画面。
  const skies = "Array.from(document.querySelectorAll('#prints svg'), image => image.querySelector('path').getAttribute('fill'))";
  action({ type: 'command', command: 'split-view' });
  await until(`${skies}.length === 2`);
  const [original, variation] = await page(skies);
  expect(original && variation && original !== variation, '对照模式应显示两种不同配色');
  action({ type: 'command', command: 'edit-boost' });
  await until(`${skies}.join() === ${JSON.stringify([variation, original].join())}`);
  expect(await page("document.querySelector('#palette li').textContent") === variation, '色板跟随第一幅');
  expect(await page("document.getElementById('message').textContent.includes('第一幅')"), '对照提示应适用于上下排列');
  action({ type: 'command', command: 'save-snapshot' });
  await until("document.getElementById('message').textContent.includes('已加入本次收藏')");
  await navigate(() => action({ type: 'select-tab', id: 'mist' }), '雾中灯塔');
  await navigate(() => action({ type: 'select-tab', id: 'cape' }), '北岬');
  await until(`${skies}.join() === ${JSON.stringify([variation, original].join())}`);
  action({ type: 'command', command: 'split-view' });
  await until(`${skies}.join() === ${JSON.stringify(variation)}`);
};
