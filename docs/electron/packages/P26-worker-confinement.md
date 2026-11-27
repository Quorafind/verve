# P26 渲染器隔离：worker 不得越过页面的权限

**依赖**：P20（页面加载）、P21（preload/contextBridge 与 `webPreferences`）、P41 的 worker 宿主钩子（`Runtime::set_worker_host`）
**规模**：S–M  **修改**：`src/worker.rs`（内核 worker 的 realm 限制）、`crates/verve-electron/src/renderer_guest.rs` 与
`api/web_preferences.rs`（页面与 worker 的能力）、`crates/verve-dom/src/load/`（worker 宿主）、测试

## 起因

P41 第二轮评审（2026-11-27，`dispatch6/p41-review2.md` 的"这次改动之外"一节）**读代码**发现：没有 Node 的页面——包括
`sandbox: true` 的远程 `https:` 页面——可以起一个 worker（例如 blob worker）在里面 `import('node:fs')` 读写磁盘；worker 的 realm
不继承页面的"仅 Web"与"本地模块"限制；渲染器给没有 Node 的页面留着 `fs_read`/`fs_write = FsAccess::All`。若属实，这是一个沙箱逃逸：
任何加载远程内容的 Verve 应用都会把磁盘交给那个网页。**本包先用测试证实，再修。**

## 目标

一个页面的 worker（专用 worker：`blob:`、`data:`、`file:`、同源地址，classic 与 module）**最多拥有页面自己的能力**，并按 Electron 39
的 `webPreferences.nodeIntegrationInWorker` 决定 worker 里有没有 Node：

| 页面 | worker 里 |
|---|---|
| 没有 Node（`nodeIntegration: false`，或 `sandbox: true`，或只在 preload/隔离世界里有 Node） | 没有 `require`、`process`、`node:*` 内置模块（`import()`、静态 `import`、`importScripts` 都不行），不能读写文件 |
| 有 Node 但 `nodeIntegrationInWorker: false`（默认） | 同上（Electron 的 worker 默认没有 Node） |
| `nodeIntegration: true` 且 `nodeIntegrationInWorker: true`，且没有 `sandbox` | worker 有 Node，权限与页面相同 |

具体行为（报什么错、`self.require` 是否存在、`importScripts('file:...')` 怎样）一律**先在 Electron 39.8.10 上观察**，冻结在测试里。

## 契约（实现按此；内核部分的正文在 P03 §4c-3）

- 内核：`Runtime::set_workers_node(bool)`（默认 `true`）与 `verve::NODE_GLOBALS`。`false` 的 realm 起的 worker 没有 Node 全局、没有 `require`、不能 `import` Node 内置模块或 `file:` 模块、文件系统权限为空。
- 渲染器：`set_workers_node(node_integration && node_integration_in_worker && !sandbox)`。页面自己有没有 Node 先扣 `sandbox`（`page_has_node` 含 `!sandbox`）。
- 没有 Node 的页面（没有 `nodeIntegration` 且没有 preload，或 `sandbox: true`）的 `fs_read`/`fs_write` 为空；有 preload 的未沙箱页面保持 `All`，因为 preload 与页面共用一个 realm，
  它们的 worker 由 `set_workers_node(false)` 单独收紧。
- 编号世界（`executeJavaScriptInIsolatedWorld`、`webFrame`、`exposeInIsolatedWorld` 的世界）：Electron 39.8.10 里只有主世界（无隔离时）和 preload 世界有 Node，其余世界没有；渲染器在建每个编号世界时摘掉 `NODE_GLOBALS`。世界里的 `import()` 规则是 realm 级的，不随世界变（已知缺口）。
- 这一类问题的名字：**能力随 realm 走，而 realm 是新的**。凡是新开一个 realm（worker、iframe、新 world），它的 Node 能力、模块规则、文件权限必须由开关明说，不可以靠"默认全开"。

## 步骤

1. **证实**：写无头测试，在没有 Node 的页面（`nodeIntegration: false`；`sandbox: true`；远程 `http://127.0.0.1` 页面）里分别用
   blob、data、同源 worker 尝试 `import('node:fs')`、`require('fs')`、`fetch('file:///...')`、`importScripts('file:///...')`。
   把今天 Verve 的结果记进 「状态」。
2. **观察 Electron 39.8.10**：上面每种组合，加 `nodeIntegrationInWorker: true` 的组合，记下 worker 里看到什么、抛什么。
3. **实现**：worker 的 realm 继承页面的 realm 限制（仅 Web、本地模块、文件访问）；Node 只在上表第三行给；没有 Node 的页面的
   `fs_read`/`fs_write` 为无。内核的接口改动先进 P03 文档（`docs(electron)` 单独提交）。
4. **测试**：第 1 步的测试全部翻转为 Electron 的答案；再加有 Node 的页面不受影响的对照。

## 验收

- 没有 Node 的页面的任何 worker 都不能加载 Node 内置模块、不能读写文件；结果与 Electron 39.8.10 一致。
- `nodeIntegrationInWorker` 按上表生效。
- 现有 worker 测试与 Obsidian（P41）的四个里程碑不退步。

## 状态

### 证实（第 1 步）

问题的类别：worker 是新 realm，新 realm 用运行时的默认值起步（`verve run` 的：有 Node 全局、可 `import` Node 内置模块、文件系统全开），所以它比造它的页面拥有更多——页面没有 Node 也不行；
渲染器还给没有 Node 的页面留着 `fs_read`/`fs_write = All`，使这条缺口没有第二道防线。受影响的是每一种没有 Node 的 `webPreferences`（无 `nodeIntegration`、`sandbox`、只在 preload 有 Node、
`sandbox` 盖过的 `nodeIntegration`），不论页面是远程的还是本地的、worker 是哪一种。用同一个探针页面在 Electron 39.8.10 与本分支基线已有的 Verve `electron.exe` 上对照，**属实**；
基线上 `require` 在 worker 里则从来没有，所以带 Node 的 worker 反而缺 Electron 的 `require`。探针在仓库之外（`E:\verve-test\p26\`），不进仓库；这里不记步骤。
基线结果来自当时已有的 `target/debug/electron.exe`（本任务不得 `cargo build`）。改动后的行为由 `worker_confinement` 的测试断言；协调者的中央运行（第一轮）结果见各自的日志。

### Electron 39.8.10 的观察（已冻结进 `crates/verve-electron/tests/worker_confinement.rs` 与 `tests/worker_confinement.rs`）

- 没有 Node 的 worker（`nodeIntegration:false`、`sandbox:true` 与 `sandbox:false`、`nodeIntegration:true` + `sandbox:true`（即使 `nodeIntegrationInWorker:true`）、
  只在 preload 有 Node、`nodeIntegration:true` 但 `nodeIntegrationInWorker:false`），对 `blob:` 经典/模块、`data:`、同源四类 worker 完全一样：
  `require/process/module/exports/Buffer/global/__dirname` 全是 `undefined`；`import('node:fs')` → `TypeError: Failed to fetch dynamically imported module: node:fs`；
  `import('fs')` → `TypeError: Failed to resolve module specifier 'fs'`；`require('fs')` → `ReferenceError: require is not defined`；`self.require('fs')` → `TypeError: self.require is not a function`；
  模块 worker 的 `import 'node:fs'` 静态依赖：`Worker` 上收到 `error` 事件。`http` 页面里：`importScripts('file:///…')` → `NetworkError: Failed to execute 'importScripts' on 'WorkerGlobalScope': The script at '<url>' failed to load.`
  （模块 worker：`TypeError: …Module scripts don't support importScripts().`），`fetch('file:///…')` → `TypeError: Failed to fetch`。
  `file:` 页面里 Chromium 允许 worker `importScripts`/`fetch` 同一份本地文件（页面自己也可以）：这一点 Verve 不照做，worker 一律不加载 `file:` 脚本（更严，登记在下面）。
- 有 Node 的 worker（`nodeIntegration:true` + `nodeIntegrationInWorker:true` + 无 `sandbox`，`contextIsolation` 为 `true` 或 `false` 都一样）：`require`=function、`process`=object、`module`=object、
  `exports`=undefined、`Buffer`=function、`global`=object、`__dirname`=string；`require('fs')` 与 `self.require('fs')` 读出文件；**`import('node:fs')` 与 `import('fs')` 仍然失败**（同上两条消息）。
- 页面本身：`nodeIntegration:true` + `sandbox:true` 的页面没有 `require/process/Buffer/global`，`import('node:fs')` 同样失败（`sandbox` 盖过 `nodeIntegration`）。
  `nodeIntegration:true`、`contextIsolation:false` 的页面有 `require`、`process`（`import('node:fs')` 照样失败）；`contextIsolation:true` 的页面没有。

### 做了什么

- `fix(worker)`：`Runtime::set_workers_node(bool)`（默认 `true`）与 `verve::NODE_GLOBALS`。`false` 时，worker 与它的 worker：摘掉 Node 全局、无 `require`、`set_web_modules(true)`、`set_local_modules(false)`、
  `fs_read`/`fs_write` 为空；`true` 时文件系统同页面、继承页面的 `file:` 模块拒绝、并有全局 `require`。Web 模块解析的 realm 读 `file:` 模块不再另过 fs 读权限（闸门是 `set_local_modules`）。
  模块 worker 加载失败（静态依赖被拒、或顶层抛错）时，页面的 `Worker` 收到 `error` 事件（以前只有 worker 控制台一行）。
- `fix(electron)`：`page_has_node` 先扣 `sandbox`；`workers_have_node` = `nodeIntegration && nodeIntegrationInWorker && !sandbox`；没有 Node 的页面 `fs_read`/`fs_write` 为 `Only([])`；
  有 preload 的未沙箱页面保持 `All`（preload 与页面共用一个 realm），它的 worker 由 `set_workers_node(false)` 收紧。渲染器摘 Node 全局用内核的 `NODE_GLOBALS`。
- 为什么这是一类问题：worker 是新 realm，新 realm 用运行时的默认值起步（`verve run` 的：全开），比造它的页面拥有更多。以后凡是新开 realm（iframe、新 world、`window.open` 的子窗口）都要把 Node、模块规则、文件权限显式写出来。

### 没做 / 已知问题

- `module`、`__dirname` 不在带 Node 的 worker 里（Electron 有）；带 Node 的 worker 里 `import('node:fs')` 能成功（Electron 失败；Verve 的有 Node 页面本来也这样，是超集）。
- `importScripts` 在所有 Verve worker 里都只抛错（`TypeError`），措辞与 Electron 的 `NetworkError` 不同；`self.require(...)` 与 `fetch('file:…')` 的错误措辞也与 Chromium 不同（测试只断言类别）。
- `file:` 页面的 worker 在 Chromium 里可以 `importScripts`/`fetch` 本地文件；这里不能（更严）。
- `verve-dom` 单独运行（非 Electron）的页面没有调用 `set_workers_node`，worker 仍是默认的 `true`：它不是渲染器；若以后要把 `verve-dom` 当浏览器用，需要它自己决定。
- 评审第二轮补上的：嵌套 worker（worker 的 worker）的本地读取曾因"网页式 realm 跳过读检查"而没有闸门；现在只有"没有 Node 且页面可加载本地文件"（`file:` 页）的 realm 才跳过，
  其余照常过授权，`set_local_modules(false)` 的 realm 里 `file:` 脚本直接 `SecurityError`。`file:` 页的 JSON 模块、worker 的兄弟模块、嵌套的本地 worker 与 Electron 一致（已观察）。
- 编号世界（`executeJavaScriptInIsolatedWorld` 等）现在没有 Node 全局（Electron 同）；但 Web 模块解析是 realm 级的：有 Node 的页面里编号世界的 `import('node:fs')` 仍能成功（Electron 失败）。
- 未做：把内核的默认值翻成"关"（`set_workers_node` 默认 `true`）。内核里几十个测试和 `verve-dom` 单独运行依赖开的默认值，在不能运行测试时翻它风险太大；渲染器每次都显式声明，`Grant` 现在带着页面的本地规则。留给后续：给 `verve_dom::Options` 一个必填项。
- `executeJavaScript` 跑的脚本没有自己的地址：里面相对的 `import()` 在 Verve 里按进程工作目录解析，Electron 39.8.10 按文档的 URL 解析（P26 第三轮观察）。没有 Node 的远程页面仍拿不到本地文件（本地模块的闸门照常），但解析基准不同，留给 P20/P21。
- `N1`：模块 worker 在顶层 `await` 之后才失败的图不触发 `error`；`N2`：运行时抛错的模块被记为"did not run"。
- 第一轮中央运行（`29ea08983`）：`worker_confinement`（verve-electron 8 个）、`preload`、`worker`、`worker_source`、`permission`、`esm`、verve-dom、verve-gpui、clippy、linux-check 通过；`verve` 的 `worker_confinement` 两个测试失败（测试自身的错：`Permissions::none()` 的 `worker: false`，以及并行测试共用一个临时目录名），第二轮已修。
