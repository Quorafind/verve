# P10 启动器与 `app` 生命周期

**依赖**：P02（骨架与消息契约）、P03（`Runtime::set_process_info`、退出/未捕获异常钩子）  **规模**：M  **修改**：`crates/verve-electron/src/launcher.rs`（新）、`src/api/app.rs`（新）、`src/api/command_line.rs`（新）、`src/single_instance.rs`（新）、`src/main_guest.rs`；`electron` bin 的参数解析

## 目标

`electron.exe` 的命令行和 Electron 39 一样：开发时 `electron .`、`electron <dir>`、`electron <file.js>`，
打包后直接双击 `MyApp.exe` 从 `resources/app.asar` 起；`ELECTRON_RUN_AS_NODE=1` 时当 Node 用。
主进程里的 `require('electron').app` 完整可用：`ready`/`whenReady`、路径、名字版本、单实例锁、
退出流程的事件顺序与 Electron 完全一致；`process.*` 上 Electron 特有的字段齐全。

## 背景（先读）

- `src/cli.rs`：`main_with(args, setup)`、`parse`、`script`、`event_loop`、`alive` —— `verve run` 怎么决定
  何时退出；`ELECTRON_RUN_AS_NODE` 直接复用它。
- `src/process.rs`：`install`（渲染器默认值：`type: 'renderer'`、`title: 'obsidian'`，需要被覆盖）、
  `Setup`、`become_process`（`verve run` 把 `process` 变成真实进程：argv/env/exit）、`exit` → `finish` →
  `std::process::exit`、`uncaught`（无监听者时打印并以 1 退出）、`unhandled_rejection`、
  常量 `ELECTRON_VERSION = "39.2.0"`、`CHROME_VERSION`、`NODE_VERSION`。
- `src/isolate.rs`：主进程跑在 `Isolate<MainGuest>` 里（P02）。
- P02 的 `msg.rs`：`AppEvent`、`FromShell`、`ToShell::Quit`。
- P11：打包形态的 `app.asar` 由 `verve-asar` 的 `AsarOverlay` 提供；本包负责**找到**应用目录/归档，在主进程与每个渲染器的 runtime 上安装同一个 `Arc<AsarOverlay>`，
  并决定 `AsarOptions`：`EnableEmbeddedAsarIntegrityValidation` 打开时校验，关着时不校验，**没有**命令行开关能改这一点（P40 删掉了 `--verve-skip-asar-integrity`：fuse 是打包时的决定，Electron 没有对应的开关）；`on_integrity_failure` 里打印并终止进程（Electron 的 `LOG(FATAL)`）；
  `ELECTRON_NO_ASAR` 非空且 `process.type` 既非 `browser` 也非 `renderer` 时 `disabled: true`。

## 接口契约

### 1. 命令行（`launcher.rs`）

```rust
pub enum Launch {
    /// 开发形态：electron <path> [args…]，path 是目录（读 package.json）或 .js/.cjs/.mjs 文件
    App { app_path: PathBuf, entry: PathBuf, args: Vec<String>, default_app: true },
    /// 打包形态：exe 旁边有 resources/app.asar 或 resources/app/
    Packaged { app_path: PathBuf /* …/resources/app.asar */, entry: PathBuf, args: Vec<String> },
    /// electron <url | file.html>：默认应用开一个窗口加载它
    OpenUrl { url: String },
    /// 没有参数且不是打包形态：默认应用欢迎页
    DefaultApp,
    /// ELECTRON_RUN_AS_NODE=1：交给 verve::cli::main_with，权限 -A（Node 语义，没有权限模型）
    RunAsNode { args: Vec<OsString> },
    Version, Abi, Help,
}
pub fn parse(args: Vec<OsString>, exe: &Path, env: &Env) -> Result<Launch, String>;
```

规则（以 Electron 的 `default_app/main.ts` 为准）：

| 输入 | 结果 |
|---|---|
| `ELECTRON_RUN_AS_NODE` 非空（`0` 也算，Electron 的 `IsEnvSet`；39.8.10 观测） | `RunAsNode`，其余参数原样交给 Verve CLI（前面补 `-A`） |
| exe 所在目录有 `resources/app.asar`（macOS：`../Resources/app.asar`），否则 `resources/app/` | `Packaged`；**忽略**命令行上的路径参数，全部算 `args` |
| `-v` / `--version` | 打印 `v39.2.0`，退出 0 |
| `-a` / `--abi` | 打印 `136`（与 `process.versions.modules` 一致），退出 0 |
| `-h` / `--help` | 打印用法，退出 0 |
| `-i` / `--interactive` | 打印 "REPL is not supported by Verve"，退出 1 |
| `-r <module>` / `--require <module>` | 主进程入口执行前先 `require` 它（可多次） |
| 第一个非开关参数是目录 | 读 `<dir>/package.json`：`main` 字段（缺省 `index.js`），按 Node 规则解析（无扩展名补 `.js`、目录取 `index.js`）；没有 package.json 但有 `index.js` 照样运行（名字是 `Electron`；39.8.10 观测）；两者都没有才报错 `Unable to find Electron app at <dir>` 退出 1 |
| 是 `.asar` 文件，或 `.asar` 里的目录（P40 第 12.1 节，Electron 39.8.10 观测） | 与文件夹同样处理：读归档里的 `package.json`、按 Node 规则解析 `main`；`app_path` = 给出的路径（`app.getAppPath()` 是它），`__dirname` 在归档里；`package.json` 解析不了报 `Unable to parse …`，退出 1（文件夹应用同） |
| 是 `.js`/`.cjs`/`.mjs` 文件 | 直接作入口，`app_path` = 文件所在目录（与 Electron 一致：`app.getAppPath()` 是该目录） |
| 是 `http(s):`/`file:` URL 或 `.html` 文件 | `OpenUrl` |
| 无参数 | `DefaultApp` |
| Chromium/Node 开关：`--inspect[=…]`、`--inspect-brk`、`--remote-debugging-port=…`、`--enable-logging`、`--no-sandbox`、`--disable-gpu`、`--disable-gpu-sandbox`、`--js-flags=…`、`--trace-warnings`、`--lang=…`、`--force-device-scale-factor=…`、`--high-dpi-support=…`、`--user-data-dir=…`、`--proxy-server=…` 等任何 `--x[=y]` | **不报错**，保留在 `process.argv` 里，并记入 `app.commandLine`（`hasSwitch`/`getSwitchValue` 能读到）。其中真正生效的：`--user-data-dir`（改 `userData`）、`--lang`（`app.getLocale`）、`--force-device-scale-factor`（交给 Shell）、`--proxy-server`（交给 P16 的 session） |
| 调试开关：`--inspect[=…]`、`--inspect-brk[=…]`、`--inspect-port=…`、`--inspect-publish-uid=…`、`--remote-debugging-port=…`、`--remote-debugging-pipe`、`--js-flags=…`、`--log-level=…`、`--v=…`、`--vmodule=…`（P43） | 照上一行保留在 `process.argv` 与 `app.commandLine`（Electron 39.8.10 观测：这些开关都留在 `process.argv` 里），启动时每个开关名在 stderr 打**一行** `Verve: --<name> is not supported; see VERVE_ELECTRON_LOG and webContents.openDevTools()`，没有监听端口，应用照常启动。`--enable-logging[=…]` 真正生效（渲染器 console 写终端），不警告；与 Electron 的差异：`--enable-logging=file`、`ELECTRON_ENABLE_LOGGING=file` 在 Electron 里写文件，Verve 仍写 stderr |
| `--`、单独的 `-` | 跳过，不当路径也不当开关：`electron -- --version` 照样打印版本、`electron -- app.js` 照样运行 `app.js`（39.8.10 观测）；`-r` 后没有模块则当没写（默认应用） |

`process.argv`：开发形态 `[execPath, app_path_as_given, ...args]`；打包形态 `[execPath, ...args]`。
`process.execPath` = `std::env::current_exe()`；`process.argv0` = 启动时的 argv[0]。

### 2. 打包形态的查找顺序

1. `<exe_dir>/resources/app.asar`（macOS：`<Contents>/Resources/app.asar`）
2. `<exe_dir>/resources/app/`（目录）
3. 都没有 → 当开发形态处理命令行

`process.resourcesPath` = `<exe_dir>/resources`（macOS：`Contents/Resources`），两种形态都设（开发形态指向
Verve 发行目录自己的 `resources`，P40 保证它存在，里面可以没有 app）。

### 3. 主进程的 `process` 字段（通过 P03 的 `Runtime::set_process_info`）

| 字段 | 值 |
|---|---|
| `process.type` | `'browser'` |
| `process.versions.electron` / `.chrome` / `.node` / `.v8` | 沿用 `process.rs` 常量 |
| `process.resourcesPath` | 见上 |
| `process.defaultApp` | 开发形态 `true`；打包形态**不存在**（`undefined`），与 Electron 一致 |
| `process.mas` / `process.windowsStore` | `false` / Windows 上从包路径判断，先恒为 `false` |
| `process.noAsar` | 可写，默认 `false`（P11 读它） |
| `process.noDeprecation` / `throwDeprecation` / `traceDeprecation` / `traceProcessWarnings` | 可写 |
| `process.title` | 应用名（productName 或 name），不再是 `'obsidian'` |
| `process.getCreationTime()` | 启动时刻的 ms 时间戳 |
| `process.getCPUUsage()` | `{ percentCPUUsage, cumulativeCPUUsage, idleWakeupsPerSecond: 0 }` |
| `process.getHeapStatistics()` | 对象，字段为 KB：`totalHeapSize` `totalHeapSizeExecutable` `totalPhysicalSize` `totalAvailableSize` `usedHeapSize` `heapSizeLimit` `mallocedMemory` `peakMallocedMemory` `doesZapGarbage` |
| `process.getProcessMemoryInfo()` | Promise → `{ residentSet, private, shared }`（KB） |
| `process.getSystemMemoryInfo()` | `{ total, free }`（KB；Windows 加 `swapTotal`/`swapFree`） |
| `process.getSystemVersion()` | 如 `'10.0.19044'` |
| `process.getIOCounters()` | Windows/Linux，各字段数字 |
| `process.crash()` | 结束主进程 isolate（`render-process-gone` 不适用）——直接 `std::process::abort` |
| `process.hang()` | 主进程线程死循环（测试用），可实现为 `loop {}`，被 `InterruptHandle` 停 |
| `process.setFdLimit(n)` | no-op |
| `process.takeHeapSnapshot(path)` | 返回 `false` |
| `process._linkedBinding(name)`（主进程与渲染器） | 只链接 `electron_common_v8_util` 与 `electron_common_features`。`v8_util` 有 Electron 39.8.10 的七个函数，名字与顺序：`getHiddenValue`、`setHiddenValue`、`getObjectHash`、`takeHeapSnapshot`、`requestGarbageCollectionForTesting`、`triggerFatalErrorForTesting`、`runUntilIdle`（长度 0、名字 `""`）。隐藏值按对象身份存在 realm 的弱表里（不是属性：`Reflect.ownKeys` 看不到，冻结对象和 Proxy 可用，不随展开或描述符复制）；非对象参数抛无 `code` 的 `TypeError`（`Error processing argument at index N, conversion failure from …`，少参数抛 `Insufficient number of arguments.`）；`getObjectHash` 给对象一个稳定整数；`requestGarbageCollectionForTesting` 做一次回收（Electron 没有 `--expose-gc` 时是 V8 致命错误）；`runUntilIdle` 清空作业队列；`takeHeapSnapshot` 答 `undefined` 且不写文件（同 Electron）；`triggerFatalErrorForTesting` 抛 `ERR_NOT_SUPPORTED`（不为测试钩子崩进程）。`features` 是六个 `isXxxEnabled()`（Verve 没有的拼写检查、PDF、打印、扩展答 `false`）。其他名字抛 `Error`，`code` 为 `ERR_INVALID_MODULE`，消息 `No such binding was linked: <name>`；同一名字每次返回同一对象；`process._linkedBinding` 是可枚举的自有数据属性（Electron 39.8.10 实测，`@electron/remote` 依赖）。`process.electronBinding` 不存在 |
| 事件 `'loaded'` | 主进程入口加载前发出 |
| `process.exit(code)` | **等同 `app.exit(code)`**（见退出流程），不能直接 `std::process::exit` 跳过窗口关闭——需要 P03 提供可替换的退出钩子 |

未捕获异常（主进程）：有 `uncaughtException` 监听者 → 交给它；**没有** → 打印到 stderr，并（有 GUI 时）
`dialog.showErrorBox('A JavaScript error occurred in the main process', stack)`，**进程不退出**（Electron 行为，
与 Node 相反）。`unhandledRejection` 无监听者 → 仅打印警告，不退出。需要 P03 让 `process::uncaught` 的
"无监听者"分支可由嵌入者接管。

### 4. `app` 模块（`api/app.rs`，EventEmitter 实例，单例）

**事件**（参数与 Electron 一致）：

| 事件 | 何时 | 可阻止 |
|---|---|---|
| `will-finish-launching` | 入口执行完后、`ready` 前（同一轮里） | |
| `ready` `(event, launchInfo)` | Shell 起来以后：需要 P02 追加 `AppEvent::Ready`（Shell 初始化完成时发）；无头模式入口执行完后的下一轮 | |
| `window-all-closed` | 最后一个窗口 `closed` 之后，**且不是 `app.quit()` 发起的关闭**。无监听者 → 自动 `app.quit()` | |
| `before-quit` `(event)` | `app.quit()` 开始时 | ✓ |
| `will-quit` `(event)` | 所有窗口都已关闭、即将退出 | ✓ |
| `quit` `(event, exitCode)` | 退出前最后一个事件 | |
| `browser-window-created` `(event, window)` | 每个 `new BrowserWindow`（含 `window.open` 创建的） | |
| `web-contents-created` `(event, webContents)` | 每个 webContents 创建 | |
| `browser-window-focus` / `browser-window-blur` `(event, window)` | 窗口焦点变化 | |
| `activate` `(event, hasVisibleWindows)` | `AppEvent::Activate`（macOS） | |
| `did-become-active` / `did-resign-active` | 应用前后台（macOS；其他平台可不发） | |
| `open-file` `(event, path)` / `open-url` `(event, url)` | `AppEvent::OpenFile/OpenUrl`（macOS） | ✓ |
| `second-instance` `(event, argv, workingDirectory, additionalData)` | 单实例：第二个实例启动 | |
| `render-process-gone` `(event, webContents, details)` | 渲染器 isolate 崩溃/被杀（P13 发出后转发） | |
| `child-process-gone` `(event, details)` | P17 的 `utilityProcess` 异常退出 | |
| `session-created` `(session)` | P16 | |
| `accessibility-support-changed`、`login`、`certificate-error`、`select-client-certificate`、`gpu-info-update`、`gpu-process-crashed` | 对象上可以监听，v1 不发出（`certificate-error` 由 P16 视情况接入） | |

**方法**：

| 方法 | 说明 |
|---|---|
| `quit()` | 见"退出流程" |
| `exit(exitCode = 0)` | 不发 `before-quit`/`will-quit`/`close`；窗口发 `closed`，随后进程 `exit`、`quit(event, code)`，同步在调用里发完，脚本继续跑完这一轮（39.8.10 观测）。主进程的 `process.exit` 就是它（`lib/browser/init.ts`） |
| `relaunch({ args, execPath })` | 记下，`exit`/`quit` 后用 `std::process::Command` 以相同（或给定）参数重新启动自己 |
| `isReady()` / `whenReady()` | `whenReady` 返回 Promise，ready 后 resolve；ready 之后调用立即 resolve |
| `focus({ steal })` / `hide()` / `show()` / `isHidden()` | focus 发 `ToShell` 让最近窗口获焦；hide/show 仅 macOS，其他平台 no-op |
| `getAppPath()` | 开发形态：应用目录；打包：`…/resources/app.asar`（或 `app` 目录） |
| `getPath(name)` / `setPath(name, path)` | 见下表；未知名字抛 `Error: Failed to get '<name>' path`；`setPath` 在 ready 前调用对 `userData` 等生效，路径不存在时创建 |
| `getVersion()` | package.json `version`；默认应用时为 Electron 版本 |
| `getName()` / `setName(name)` / 属性 `name` | package.json `productName` → `name` → `'Electron'` |
| `getLocale()` | `--lang` > 系统 UI 语言，Chromium 形式如 `'zh-CN'`、`'en-US'` |
| `getSystemLocale()` / `getPreferredSystemLanguages()` / `getLocaleCountryCode()` | 系统区域；列表；两字母国家码 |
| `addRecentDocument(path)` / `clearRecentDocuments()` | Windows/macOS 可 no-op（记录在状态里） |
| `setAsDefaultProtocolClient(protocol, path?, args?)` / `removeAsDefaultProtocolClient` / `isDefaultProtocolClient` / `getApplicationNameForProtocol` / `getApplicationInfoForProtocol` | Windows：写/读 `HKCU\Software\Classes\<protocol>`（`windows-sys` 注册表 API）。macOS：查询与切换都走 Launch Services；程序不在 `.app` 包里时不能成为处理程序，切换返回 `false`，查询仍可用。Linux 返回 `false` |
| `setUserTasks(tasks)` / `getJumpListSettings()` / `setJumpList(categories)` | 返回 `true` / `{ minItems: 10, removedItems: [] }` / `'ok'`，不真正写跳转列表 |
| `requestSingleInstanceLock(additionalData?)` / `hasSingleInstanceLock()` / `releaseSingleInstanceLock()` | 见"单实例" |
| `setAppUserModelId(id)` | Windows：`SetCurrentProcessExplicitAppUserModelID` |
| `setActivationPolicy`、`dock`（macOS 专属；其他平台 `app.dock` 为 `undefined`） | |
| `getAppMetrics()` | `[{ pid, type: 'Browser', creationTime, cpu: {...}, memory: {...} }]`，每个渲染器再加一项 `type: 'Tab'`（pid 同进程） |
| `getGPUFeatureStatus()` | 各字段 `'disabled_software'` 的对象 |
| `getGPUInfo(type)` | Promise → 最小对象 `{ auxAttributes: {}, gpuDevice: [] }` |
| `setBadgeCount(n)` / `getBadgeCount()` / 属性 `badgeCount` | 记录；Windows 返回 `false` |
| `isUnityRunning()` | `false` |
| `getLoginItemSettings(opts)` / `setLoginItemSettings(settings)` | Windows：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`；其他平台返回 `{ openAtLogin: false, … }` |
| `isAccessibilitySupportEnabled()` / `setAccessibilitySupportEnabled` | `false` / no-op |
| `setAboutPanelOptions` / `showAboutPanel` | 记录 / 用 P14 的 `dialog.showMessageBox` 展示 |
| `isEmojiPanelSupported()` / `showEmojiPanel()` | Windows `true`，发 Win+. ；其他 `false` |
| `disableHardwareAcceleration()` / `disableDomainBlockingFor3DAPIs()` / `isHardwareAccelerationEnabled()` | ready 前调用有效（ready 后抛错与 Electron 同）；记录；`isHardwareAccelerationEnabled` 返回记录值 |
| `enableSandbox()` | ready 前调用：之后所有 webContents 默认 `sandbox: true` |
| `isInApplicationsFolder()` / `moveToApplicationsFolder()` | macOS；其他平台 `false` |
| `getFileIcon(path, { size })` | Promise<NativeImage>，P14 提供 nativeImage 后实现，此前 reject `ERR_NOT_SUPPORTED` |
| `setProxy(config)` / `resolveProxy(url)` | 转给 `session.defaultSession`（P16） |
| `setClientCertRequestPasswordHandler`、`importCertificate` | 抛 not supported |
| 属性 `userAgentFallback` | 默认 `navigator.userAgent` 的值（`src/navigator.rs`），可写，新 webContents 用它 |
| 属性 `isPackaged` | 打包形态 `true` |
| 属性 `commandLine` | 见下 |
| 属性 `applicationMenu` | P15 |
| 属性 `runningUnderARM64Translation` | `false` |

**`getPath` 名字与位置**（`<name>` = `app.getName()`）：

| 名字 | Windows | macOS | Linux |
|---|---|---|---|
| `home` | `%USERPROFILE%` | `~` | `~` |
| `appData` | `%APPDATA%`（Roaming） | `~/Library/Application Support` | `$XDG_CONFIG_HOME` 或 `~/.config` |
| `userData` | `appData/<name>`（`--user-data-dir` 优先） | 同 | 同 |
| `sessionData` | 同 `userData` | 同 | 同 |
| `temp` | `%TEMP%` | `$TMPDIR` | `/tmp` 或 `$TMPDIR` |
| `exe` | 当前 exe | `Contents/MacOS/<exe>` | 当前 exe |
| `module` | 同 `exe` | | |
| `desktop` `documents` `downloads` `music` `pictures` `videos` | Known Folder（`SHGetKnownFolderPath`） | `~/Desktop` 等 | `xdg-user-dirs`（`~/.config/user-dirs.dirs`），缺省 `~/Desktop` 等 |
| `recent` | `%APPDATA%\Microsoft\Windows\Recent` | 抛错 | 抛错 |
| `logs` | `userData/logs` | `~/Library/Logs/<name>` | `userData/logs` |
| `crashDumps` | `userData/Crashpad` | 同 | 同 |

`userData` 在 `ready` 前可用 `setPath` 改；`ready` 时若目录不存在则创建（Electron 的 Chromium 在启动时建立 profile 目录）。
精确时机以真实 Electron 观测为准，冻结在测试里。

**`app.commandLine`**：`appendSwitch(switch, value?)`、`appendArgument(value)`、`hasSwitch(switch)`、
`getSwitchValue(switch)`（无值返回 `''`）、`removeSwitch(switch)`。内容来自启动参数 + 运行时追加；
`appendSwitch` 对 Chromium 专属开关只记录。`lang`、`proxy-server`、`force-device-scale-factor`、
`remote-debugging-port`（P43）在 ready 前追加时生效。

### 5. 退出流程（必须与 Electron 完全一致）

**A. 用户关掉最后一个窗口**：窗口 `close` → `closed`（P13）→ 若无窗口剩下：
`app` 发 `window-all-closed`；**无监听者**则执行 B（`app.quit()`）；有监听者则什么也不做（应用自己决定，macOS 惯例不退出）。

**B. `app.quit()`**：
1. 发 `before-quit`；被 `preventDefault()` → 结束，什么也不做。
2. 依次对每个窗口执行"可阻止的关闭"（P13：发 `close`、页面 `beforeunload`）。任何一个被阻止 → 退出取消，
   已关闭的窗口不恢复；**不**发 `window-all-closed`。
3. 全部关闭后发 `will-quit`；被阻止 → 结束（进程继续运行，没有窗口）。
4. 发 `quit` `(event, exitCode)`，然后 `ToShell::Quit { exit_code }`，Shell 结束 GPUI，进程以该码退出。
5. `before-quit` 在一次退出尝试中只发一次；再次调用 `quit()` 重新从 1 开始。

**C. `app.exit(code)` / 主进程 `process.exit(code)`**（同一个函数）：不问窗口——窗口发 `closed`（没有 `close`），然后进程 `exit`、`quit(event, code)`，
之后销毁渲染器 isolate，以 `code` 退出（`process.rs` 的 `write_fd` 已经是无缓冲写）。

**D. 系统关机 / 会话结束（Windows `WM_QUERYENDSESSION`）**：窗口发 `query-session-end`/`session-end`（P13/P34），
然后按 B 处理但不可阻止。

**E. 主进程没有窗口、没有 ref 的定时器/套接字/子进程、入口已结束**：Electron **不会**自动退出（`app` 一直在
等事件），必须显式 `app.quit()`。注意这与 `verve run` 的 `alive` 判断相反——`MainGuest` 不能沿用 cli 的退出条件。
唯一例外：`ready` 之前入口就抛出未捕获异常且无监听者 → 打印后退出 1（Electron 会弹框后保持；先按 Electron 冻结观测）。

### 6. 单实例锁（`single_instance.rs`）

- 锁的范围：同一个 `userData` 目录（Electron 语义）。键 = `sha256(userData 的规范路径)` 的前 16 个十六进制字符。
- Windows：`CreateMutexW("Local\\verve-electron-<key>")`，`GetLastError() == ERROR_ALREADY_EXISTS` → 已有实例。
  主实例在独立线程上开命名管道服务 `\\.\pipe\verve-electron-<key>`；第二实例连上去写一条 JSON
  `{ "argv": [...], "cwd": "...", "additionalData": <Cloned 的 JSON 形态> }`，等主实例回一个字节 `1`（确认收到）后返回 `false`。
- macOS/Linux：在 `userData` 里 `SingletonLock` 文件上 `flock(LOCK_EX|LOCK_NB)`，`SingletonSocket` Unix 域套接字收发同样的 JSON。
- 主实例收到后通过 Hub 投递 `AppEvent::SecondInstance`（P02 已有）→ 主进程线程发 `second-instance`。
  `additionalData` 用结构化克隆传（P03 的 `Cloned`；跨进程走 JSON，仅支持 JSON 可表示的值，与 Electron 的限制一致）。
- `requestSingleInstanceLock()` 是同步的；第二实例里返回 `false` 后应用通常调用 `app.quit()`。
- `releaseSingleInstanceLock()` 关闭管道/套接字并释放锁；进程退出时自动释放。

### 7. 默认应用

`DefaultApp`：开一个 800×600 窗口，加载内嵌的一页 HTML（Rust 字符串常量；它是**页面内容**，不是 JS 垫片，
允许），显示 Verve/Electron/Node 版本和用法。`OpenUrl`：开窗口 `loadURL(url)`。两者 `process.defaultApp = true`，
窗口全关后退出。

**拖放（P40 第 12.2 节，Verve 的增补）**：Electron 39.8.10 的默认应用没有拖放处理；Verve 的欢迎页（只有它，`OpenUrl` 的页面不是）接受拖入 `.asar`、应用文件夹或 `package.json`，页面经 IPC 把路径交给默认应用的主进程脚本，由主进程用新进程 `process.execPath <路径>` 启动该应用（页面的领域不能起程序），错误回给页面显示。欢迎页因此带 `nodeIntegration`，主进程带 `child_process` 授权。

### 其他包登记的启动器需求（总控注）

- **P17**：主进程的 `Permissions` 含 `child_process`（`main_guest::new` 在 `Permissions::all()` 之上补上，因为 `all()` 不含它）；渲染器、预加载脚本、utilityProcess 的权限不动。

- **Electron Fuses**（P40）：二进制里必须带官方 fuse 哨兵串与线格式（`dL7pKGdnNz796PbbjQWNKmHXBZaB9tsX` + 版本 + 各 fuse 字节），
  否则 electron-builder/forge 配了 `electronFuses` 会打包失败。`main` 一开始读取 fuse 字节并遵守：`RunAsNode`
  （关则忽略 `ELECTRON_RUN_AS_NODE`）、`EnableNodeCliInspectArguments`、`OnlyLoadAppFromAsar`、`EnableEmbeddedAsarIntegrityValidation`
  （文件摘要由 `verve-asar` 校验；`ElectronAsarIntegrity` 与 `Archive::header_hash()` 的比对由本包做）、`EnableNodeOptionsEnvironmentVariable`、`GrantFileProtocolExtraPrivileges`。哨兵串与字节布局以 `@electron/fuses` 源码为准。
- **保留的隐藏开关**：`--verve-dump-api`（P41：打印所有已注册的 Electron API 名后退出）、
  `--headless`（P00）；`--inspect`、`--inspect-brk`、`--remote-debugging-port` 等接受并打印一次警告（P43）。
- **ABI 号**：`process.versions.modules` / `--abi` 现为 `136`，须对照 Electron 39 的 `NODE_MODULE_VERSION` 核实后修正（P50 依赖它）。
- **`ELECTRON_RUN_AS_NODE`**：P17 在 `src/cli.rs` 新增 `main_node`，启动器检测到该变量（且 fuse 允许）时直接转入 Node 模式。

## 步骤

1. `launcher.rs`：参数解析与打包查找，表格中每一行一个单元测试。
2. `ELECTRON_RUN_AS_NODE`：bin 里在创建 GPUI 之前分流到 `verve::cli::main_with`。
3. `MainGuest` 用 P03 的 `set_process_info` 设好 `process.*`；接 P03 的退出钩子和未捕获异常钩子。
4. `api/app.rs`：事件、方法、路径（Windows Known Folder 用 `windows-sys` 的 `Win32_UI_Shell`；不引入 `dirs` 以外的新库，
   `dirs` 也尽量不用——几行代码能写完）。
5. 退出状态机：`QuitState { Running, BeforeQuit, ClosingWindows { remaining }, WillQuit, Exiting(code) }`，放在 `MainGuest`，
   由 P13 的窗口关闭结果驱动。P13 未合并前用 P02 的最小 BrowserWindow 测。
6. 单实例：Windows 先做，Unix 跟上（CI 在 Linux 跑 Unix 部分）。
7. `relaunch`：退出路径的最后一步 spawn。

## 验收

`cargo test -p verve-electron --test app`（无头，使用 P00 夹具；P00 未就绪时直接用 P02 的 `HeadlessShell`）：

- 参数表格全部用例；`electron --version` 输出 `v39.2.0`。
- `tests/electron/apps/lifecycle/`：主进程记录事件到 stdout，断言顺序：
  - 关最后一个窗口、有 `window-all-closed` 监听者 → 只有 `window-all-closed`，进程不退出；随后 `app.quit()` →
    `before-quit, will-quit, quit`，退出码 0。
  - 无监听者 → `window-all-closed, before-quit, will-quit, quit`。
  - `before-quit` 里 `preventDefault` → 无后续事件、窗口仍在。
  - 某窗口 `close` 被阻止 → 无 `will-quit`。
  - `app.exit(3)` → 无事件，退出码 3；主进程 `process.exit(4)` → 同，退出码 4。
- `app.getPath` 每个名字在 Windows 上返回存在的绝对路径；`--user-data-dir=X` 后 `userData === X`。
- 单实例：起两个 `electron.exe`（同 userData），第二个 `requestSingleInstanceLock()` 返回 `false` 并退出；
  第一个收到 `second-instance`，argv 与 cwd 正确，`additionalData` 往返相等。
- `ELECTRON_RUN_AS_NODE=1 electron -e "console.log(process.versions.node)"` 输出 `22.20.0`。
- 主进程未捕获异常且无监听者：stderr 有堆栈，进程仍在运行（无头模式下记录一次"错误框"调用）。

## 不做

菜单（P15）、BrowserWindow 本身（P13）、asar 读取（P11）、真实的 `autoUpdater`、`crashReporter`（P02 留空对象，
`crashReporter.start` no-op，`getLastCrashReport` 返回 `null`）、macOS Dock/About 面板的原生实现。

## 状态

### 完成了什么

- **`launcher.rs`**（§1、§2）：`Env`、`parse`、`Launch`/`Start`/`Target`、`Manifest`、`boot`、`run_as_node`、`USAGE`、欢迎页 `data:` URL。
  与契约的差别：`Launch` 里只留四个即答的变体（`Version`/`Abi`/`Help`/`Interactive`）、`RunAsNode` 和 `Start(Box<Start>)`；
  `Start { target, argv, switches, requires, resources_path, manifest }`（`manifest` 只有目录或打包形态才有；脚本形态的应用叫 `Electron`，39.8.10 观测），`Target::{App, Packaged, OpenUrl, DefaultApp}`
  （`Packaged` 不带 entry：入口要读 asar 里的 package.json，由 `boot` 经 overlay 解析）。`argv` 是命令行原样（含开关与 `--`，
  Electron 观测如此）。`electron <目录>`：有 package.json 按 `main`，没有则 `index.js`，都没有 → `Unable to find Electron app at …`，退出 1。
  `-r/--require`、`--` 与 `-` 被跳过、打包形态忽略所有参数（`--version` 也交给应用）、`ELECTRON_RUN_AS_NODE=0` 仍是 Node 模式（观测）都有单测。`boot` 装一个共享的
  `AsarOverlay`（所有形态；`EnableEmbeddedAsarIntegrityValidation` 打开时按 P40 第 7 节校验 exe 目录下的归档，失败打印 FATAL 并退出 1），
  `--inspect`/`--inspect-brk`/`--remote-debugging-port` 打一次警告。
- **bin**：`--version` → `v39.2.0`，`--abi` → `140`，`--help`、`-i`（"REPL is not supported by Verve"，1）；
  `ELECTRON_RUN_AS_NODE` 在碰 GPUI 之前转 `verve::cli::main_node`；`--headless`（P00）并入。`verve_gpui::run(hub, Program)`、
  `Hub::start(Program)`（`Script` / `DefaultApp(Option<url>)`）；`Hub::read_text` 是"先 overlay 后磁盘"读文件的唯一入口；默认应用/`OpenUrl` 在 Rust 里构造 `BrowserWindow` 加载 URL。
- **ABI**：真实 Electron 39.8.10 的 `process.versions.modules` 是 **140**（不是 136），已改 `src/process.rs`（`MODULES_VERSION`，
  并公开版本常量）。P50 文档里仍写着 136，需要改。
- **`process.*`**（§3，`api/process.rs`）：`getCreationTime/getCPUUsage/getHeapStatistics/getBlinkMemoryInfo/getProcessMemoryInfo/
  getSystemMemoryInfo/getSystemVersion/takeHeapSnapshot/crash/hang`；`type`、`resourcesPath`、`defaultApp`（打包形态不存在）、
  `process.on('loaded')`。`process.title` 观测是 `'node'`（不是应用名，契约有误），`mas`/`windowsStore` 在 Windows 上是 undefined，
  **Electron 39 没有 `getIOCounters`**（未实现），`setFdLimit` 只在非 Windows。`getHeapStatistics` 的值是估算（Boa 不报堆）。
  主进程未捕获异常：先给 `process.on('uncaughtException')` 监听者（`src/process.rs` 的 `heard_by_listeners`，经 `verve::report`），
  否则打到 stderr 并发 `ToShell::ErrorBox`，进程不退出；入口里抛错同理（"App threw an error during load"），
  找不到模块（含入口文件）→ 退出 1。
- **`app`**（§4，`api/app/`）：事件 `will-finish-launching`、`ready(event, {})`、`window-all-closed`、`before-quit`、`will-quit`、`quit`、
  `browser-window-created`、`web-contents-created`（先于前者）、`second-instance`、`activate`/`open-file`/`open-url`；方法：`quit/exit/relaunch/isReady/
  whenReady/focus/getAppPath/getPath/setPath/getVersion/getName/setName/getLocale/getSystemLocale/getPreferredSystemLanguages/
  getLocaleCountryCode/addRecentDocument/clearRecentDocuments/getRecentDocuments/(set|remove|is)DefaultProtocolClient/
  getApplicationNameForProtocol/getApplicationInfoForProtocol/setUserTasks/getJumpListSettings/setJumpList/setAppUserModelId/
  getAppMetrics/getGPUFeatureStatus/getGPUInfo/badgeCount/(get|set)LoginItemSettings/accessibility/about/emoji/硬件加速/enableSandbox/
  单实例三件套/userAgentFallback/isPackaged/commandLine`；`getFileIcon/setProxy/resolveProxy` 拒绝 `ERR_NOT_SUPPORTED`，
  `setClientCertRequestPasswordHandler/importCertificate` 抛 `ERR_NOT_SUPPORTED`。`getPath` 全部名字（含观测到的 `assets`、`cache`）；
  Windows 用 `SHGetKnownFolderPath`（Electron 也忽略 `%APPDATA%`，所以测试一律传 `--user-data-dir`）；`userData` 在启动时按
  productName/name 定下，之后 `setName` 不移动它；`ready` 时建 userData/sessionData/logs/crashDumps。`getLocale()` ready 前是 `''`，
  之后 `--lang` 或系统首选语言映射到 Chromium 语言包（`de-DE` → `de`，`zh-SG` → `zh-CN`）。`Event` 对象（`preventDefault`、不可枚举）
  在 `define::emit_cancelable`。`app.commandLine` 在 `api/command_line.rs`（名字不带 `-`，无值读 `''`，后来的同名开关生效）。
- **退出流程**（§5，`api/app/quit.rs`，`Quit::{Running, ClosingWindows, Exiting}`）：与观测一致——`quit()` 同步发 `before-quit`、逐窗口同步发 `close`
  （被 `preventDefault` 则取消，已关的不恢复）、全关后 `will-quit`（可阻止）、进程 `exit`、`quit(event, 0)`，退出码恒 0
  （`process.exitCode` 不影响）；没窗口时全部同步在 `quit()` 里；退出中再 `quit()` 无事发生。`window-all-closed` 只在 ready 之后、非退出中、
  且有监听者时发（无监听者则 `quit()`；协调者注：真实 Electron 里 `app.quit()` 不发它）。
  **`app.exit(code)` 不是"不发任何事件"**（契约有误）：窗口 `closed`（无 `close`）、`process.exit` 事件、`quit(event, code)`，脚本在调用后继续跑完这一轮；
  主进程的 `process.exit` 被换成同一个函数（Electron 的 `process.exit = app.exit`），次序同为 `closed`、`exit`、`quit`，不再靠内核的 interrupt。
  空闲且无窗口的主进程不再退出（§5.E）。
- **单实例**（§6，`single_instance.rs`）：键为 userData 规范路径 SHA-256 前 16 hex；Windows 命名互斥体 + 命名管道，Unix `flock`（`File::try_lock`）+ Unix 域套接字
  （Unix 部分只过了 clippy/类型检查，没跑过）；消息是一行 JSON，`additionalData` 经 JSON（`Date` 变 ISO 字符串，与 Electron 一致）；
  `second-instance` 的 argv 是"exe、开关、其余"（Chromium 的顺序），cwd、data 往返相等。`AppEvent::SecondInstance` 多了 `data: String`。
- **消息契约**（已写入 P02 文档）：`AppEvent::Ready`（由 Hub 在 `start` 时若已有 Shell 就排在入口之后发，不需要各 Shell 自己发）、
  `ToShell::ErrorBox`、`SecondInstance.data`。
- **P00 的合并**：因改动与 P00 的 `headless`/`hub`/`pipeline` 逐文件冲突，我把 P10 的 8 个提交 squash 成一个再叠到 4250aaa1 上
  （提交里的 fix(process) 与 `src/` 改动因此也在里面）。

### Electron 39.8.10（Windows）冻结的观测

退出顺序、`app.exit`/`process.exit` 的事件、`quit` 码、`getPath` 全部名字与值（含 `cache`=appData、`assets`=exe 目录、未知名/大小写不符的
`Error: Failed to get '<name>' path`、相对路径 `Path must be absolute`）、`ready` 前后 `getLocale`、`disableHardwareAcceleration/enableSandbox`
的时机错误信息、`process.*` 字段、`setBadgeCount` 返回 true、登录项/跳转列表/GPU 状态的形状、单实例的 argv/data 形态、入口抛错的行为。
都在 `crates/verve-electron/tests/app.rs`（24 个）里，注释写明版本。

### 改动的既有测试

- `tests/pipeline.rs`：`a_script_that_makes_no_window_ends_the_app_at_once` → "不退出，直到 quit"；`a_script_that_throws_ends_the_app_with_one` →
  "抛错留在原地并发错误框；找不到模块退出 1"。
- `crates/verve-gpui/tests/electron_bin.rs`："no window → 0 / throws → 1" 换成"空闲不退出（被杀）/ `app.quit()` → 0 / 缺模块 → 1"；
  每个进程带 `--user-data-dir`。

### 没做 / 已知问题

- **§5.D**（`WM_QUERYENDSESSION`）、**fuses**（P40）、`ELECTRON_NO_ASAR`（只对非 browser/renderer 进程有效，主进程用不上）、
  `ElectronAsarIntegrity` 与 `header_hash` 的比对（P40/fuse）、`--force-device-scale-factor`、`--proxy-server`（P16）、`--remote-debugging-port`（P43）只记不生效。
- 事件：`browser-window-focus/blur`、`render-process-gone`、`child-process-gone`、`session-created`（Electron 里先于 `web-contents-created`）未发（P13/P16/P17）。
- `app.getFileIcon/setProxy/resolveProxy` 等拒绝；跳转列表、`setUserTasks` 是空操作。`showAboutPanel` 在 macOS 上打开系统的关于面板，其他平台是空操作。`dock` 只在 macOS 上有，菜单、角标、图标、弹跳和进度都由窗口层执行（`verve-gpui` 的 `platform/macos_app.rs`）。
- `ready` 时页面的默认语言定为 `app.getLocale()`，后接系统的其他首选语言，页面进程随启动参数收到同一份列表。
- 窗口 `close` 事件现在带 Event 对象，是为了让退出可测；P13 接手时保持 `emit_cancelable`。
- `getHeapStatistics` 为估算；`getPreferredSystemLanguages` 返回系统首选语言原样（`zh-CN`），Chromium 给 `zh-Hans-CN`。
- Windows 的单实例等待第一个实例的管道最多 5 秒。`ELECTRON_RUN_AS_NODE` 的 fuse 未接。
- 新增依赖：`serde_json`、`sha2`（均已在依赖图中，来自 verve-asar）、`verve-asar`、`windows-sys`（仅 Windows，特性见 Cargo.toml）。没测 release 体积。
- fixtures 里 `lifecycle`/`single-instance` 的 `expected.json` 没录（P00 的 `record.cjs` 可录；本包的冻结测试是内联的）。
  P00 的 `tests/support` 的 `entry_of`（带 `// P10`）还没改成 `launcher::parse`，我的 `tests/app.rs` 用自己的小夹具。
- 版本：P00 的录制是 39.8.10，Verve 的 `ELECTRON_VERSION` 是 39.2.0（未改）。
- 评审后补的观测与修正：`process.exit` 在主进程就是 `app.exit`（`quit::finish`，不再用内核的 interrupt；`verve::report` 过滤 interrupt）；
  `quit()` 先进入非 `Running` 状态再发事件、发完重读状态，监听者抛错按"未阻止"处理，嵌套 `quit()`/`exit()` 是 no-op/赢；
  所有窗口都被问 `close`，一个拒绝只取消退出（双窗口观测）；`relaunch` 前先放锁；`removeAsDefaultProtocolClient` 只删 `<protocol>\shell`
  （`browser_win.cc`），空协议返回 `false`；登录项的 `Run` 值名是 `name` 或 AppUserModelID（默认 `electron.app.<名字>`），测试从不写 `Run`；
  `setPath` 不建目录、未知名 `Failed to set path`；脚本形态的应用叫 `Electron`；`ELECTRON_RUN_AS_NODE=0` 仍是 Node；`-- --version` 打印版本；
  入口抛错经 `verve::report` 交给 `uncaughtException` 监听者（Electron 传给监听者的 origin 是 `undefined`，Verve 是 `'uncaughtException'`，未模仿），找不到模块靠 `err.code`。
- 第二轮评审后：每个 `support::App` 启动都有临时目录里的 `--user-data-dir`（`launch`、`launch_script`、`launch_with` 一视同仁，启动时断言它在临时目录，随 App 删除），
  测试前后 `%APPDATA%` 没有新目录；没 `set_launch` 的 Hub 各有自己的临时 profile，只删自己的。单实例：Unix 的 socket 放在 `$XDG_RUNTIME_DIR`（须是自己的、0700）
  或 `/tmp` 下名字不可猜的 0700 目录里，profile 里的 `SingletonSocket` 符号链接指向它，第二个实例连之前检查目录属主与权限，释放时删 socket、链接和目录；
  拿不到锁（文件打不开、非 `WouldBlock` 的锁错误、没有互斥体）答 `false`（Electron 的 `LOCK_ERROR`）；锁已拿到而 bind/线程失败则保留锁、无人监听，后来的实例等满 5 秒后结束。
  Windows 的命名管道对整台机器可见，所以：服务端用 `FILE_FLAG_FIRST_PIPE_INSTANCE` 与只授权当前用户 SID 的 DACL 建管道（名字被占则保留互斥体、无人监听，同 Unix 的 bind 失败）；
  客户端写任何字节之前用 `GetNamedPipeServerProcessId` + 令牌 `TokenUser` + `EqualSid` 确认服务端是同一用户，否则不发并在 stderr 说明。
  单测里无法造出别的用户的服务端进程，所以"不信任则不发"用 `tell_first_if` 的参数缝测（生产路径固定传 `served_by_this_user`）。
  `removeAsDefaultProtocolClient` 照 `browser_win.cc`：删 `shell`、`URL Protocol` 与默认值，键空了才删键。
  观测（39.8.10）：入口里 `app.quit()` 事件同步发完、脚本继续，随后仍发 `will-finish-launching`、`ready`、`whenReady` 才结束（Verve 一致，退出推迟到 `ready` 之后）；
  `ready` 前 `app.exit()`/`process.exit()` 立即结束进程，不发任何事件、不再跑一行脚本（Verve 一致）；
  Electron 只在 Squirrel 安装时显式设 AppUserModelID（`init.ts`），否则只在登录项等处按 `electron.app.<名字>` 算默认值——Verve 不再在启动时设。
  `fixtures.rs`：`quick-start` 的忽略原因改成 P20（`loadFile`）；`lifecycle`、`single-instance` 靠开关选场景，由 `tests/app.rs` 回放，删掉了它们的占位测试。
- 未处理的 promise 拒绝在主进程**会**打印（`Uncaught (in promise) …`，`hooks.rs` 的宿主分支，不弹框、不退出），有测试；Electron 的措辞是 `UnhandledPromiseRejectionWarning`，未模仿。
- Unix 的单实例（`flock` + `/tmp/verve-electron-<key>.sock`，5 秒重试，其他锁错误只警告）只过了 `linux-check`，没跑过；`-` 单独出现时 Electron 还会打印用法，Verve 只是跳过。


### 给其他包的备注

- **P00**：`Hub::start(Program)`；`headless::run(&hub, Program)`；`Start::development` 的 profile 在临时目录，没调用 `set_launch` 的 Hub 不会碰用户目录。
- **P13**：`MainState::emit_close`/`window_closed` 是窗口关闭的入口；`'close'` 用 `define::emit_cancelable`；`browser-window-created`/`web-contents-created` 在 `browser_window.rs` 的 `init` 末尾发，P13 做 `WebContents` 类后传真对象。
- **P14**：`ToShell::ErrorBox` 要画框；`app.showAboutPanel`/`dialog` 接这里。**P16**：`app.setProxy/resolveProxy/session-created`。
- **P40**：`launcher::boot` 是装 overlay、读 fuse 的地方；没有跳过完整性校验的开关（P40 删除）。**P41**：`app.getPath` 在 Linux/macOS 上的路径未在真机验证。
- **P43**：`--inspect*` 开关已被接受并警告一次。**P50**：`modules` 现在是 `'140'`。
