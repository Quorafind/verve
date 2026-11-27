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

（实现者完成后填写）
