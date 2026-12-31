// Opens a real window, waits for its page and closes it, then ends with a code of its own. A shell
// that cannot start, that loses the window, or that drops the app's exit code ends with another.
const { app, BrowserWindow, screen } = require('electron');

const fail = (what) => {
  console.error(`window-smoke: ${what}`);
  app.exit(1);
};
setTimeout(() => fail('timed out'), 30000);
process.on('unhandledRejection', (error) => fail(error));

app.on('window-all-closed', () => app.exit(7));
app.whenReady().then(async () => {
  if (screen.getAllDisplays().length === 0) return fail('no display');
  const window = new BrowserWindow({ width: 480, height: 320 });
  let closing = false;
  window.on('closed', () => closing || fail('the window closed by itself'));
  await window.loadURL('data:text/html,<title>smoke</title><body>hello</body>');
  const width = await window.webContents.executeJavaScript('innerWidth');
  if (!(width > 0 && width <= 480)) return fail(`the page is ${width} wide`);
  // The page runs in a process of its own, which has to be told of the app's language.
  const language = await window.webContents.executeJavaScript('navigator.languages[0]');
  if (language !== app.getLocale()) return fail(`the page asks for ${language}, not ${app.getLocale()}`);
  closing = true;
  window.close();
});
