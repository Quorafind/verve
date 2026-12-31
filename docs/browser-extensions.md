# Verve Chrome 扩展兼容与多进程沙箱架构

Verve 的 Chrome 扩展兼容与隔离体系由公共 OS 沙箱层 [`crates/verve-sandbox`](../crates/verve-sandbox/)、无 GUI 依赖的扩展运行时 [`crates/verve-extensions`](../crates/verve-extensions/) 以及 [`crates/verve-browser`](../crates/verve-browser/) 多进程宿主管线共同构成，默认以**多进程隔离为第一公民**设计。

## 四层安全沙箱抽象

1. **统一跨平台 OS 进程沙箱层（[`crates/verve-sandbox`](../crates/verve-sandbox/)）**
   - 网页渲染进程（`verve-page` / `--verve-renderer`，启动失败 fail-closed 拒绝降级继续运行）、Electron 渲染进程与扩展后台进程（`--verve-extension`）共用一套 `OsSandbox` trait、[`SandboxProfile`](../crates/verve-sandbox/src/lib.rs) 模板（`PageRenderer` / `ExtensionWorker` / `ElectronRenderer`）、`ChildSandboxGuard` 句柄守卫与内核级强制实现：
     - **macOS**：真正调用 Apple Seatbelt `sandbox_init` / `sandbox_free_error` 强制执行 SBPL 策略，将 `mach-lookup` 按角色收紧到最小必需服务白名单（非全局放行，字体/显示服务仅向 `allow_system_fonts` 开放），叠加 `RLIMIT_CORE=0` / `RLIMIT_NOFILE` 与 `DYLD_*`/`LD_*`/`NODE_OPTIONS` 环境变量清理。
     - **Linux**：强制执行 `PR_SET_NO_NEW_PRIVS`、`PR_SET_DUMPABLE=0`、无 root 权限的 **Landlock LSM** 文件系统只读收口（只允许系统库与策略显式白名单目录）、经典 BPF **seccomp-bpf** 系统调用过滤器（禁用 `ptrace`/`mount`/`execve`/`bpf`/`unshare`/`io_uring_*` 等高危系统调用，禁用 `AF_UNIX`，并在禁网策略下返回 `EPERM` 拒绝 `AF_INET`/`AF_INET6` 套接字）及 `setrlimit`。
     - **Windows**：统一 Win32 Job Object（总池 + 单进程内存上限、`ACTIVE_PROCESS`、`KILL_ON_JOB_CLOSE` 由 `ChildSandboxGuard` 持有至子进程生命周期结束、`JOBOBJECT_BASIC_UI_RESTRICTIONS` 隔离桌面与剪贴板），并在子进程启动后降权至低完整性令牌（Low Integrity `S-1-16-4096` + 禁用全部特权，并提供 `create_restricted_low_integrity_token` 供受限令牌拉起）。

2. **进程级与执行环境隔离层（`sandbox::worker_process`、`sandbox::background`、`sandbox::world`、`sandbox::csp`）**
   - **独立扩展后台子进程（`--verve-extension --ext-id=<id>`）**：在 `renderer-process` 启用时，每个扩展的 MV3 Service Worker / MV2 Background 运行在独立的 OS 沙箱子进程中；浏览器主进程只保留 `ExtensionManager` 权威控制面，负责权限裁决、磁盘存储、VFS 校验与 Tabs/Cookies/DNR 仲裁。子进程崩溃、OOM 或看门狗超时不会影响浏览器主进程。
   - **独立扩展页隔离与完整特权控制面**：`chrome-extension://<id>/...` 顶层页面（Popup / Options）同样路由到受限渲染子进程，通过按单个扩展 ID 绑定的 `RemoteVfsClient` 加载资源，并在非 `sandbox.pages` 页面中通过受宿主鉴权的 `RendererToHost::PrivilegedRpc` 直连宿主权威 `ExtensionHost`（`tabs`/`scripting`/`cookies`/`action`/`contextMenus`/`alarms`）与 `DnrEngine`；普通网页渲染子进程与沙箱扩展页无权调用 `PrivilegedRpc`，普通网页亦无权调用 `VfsRead`，对 `web_accessible_resources` 的访问统一由宿主网络网关按 `CapabilityGate` 授权后返回只读字节。
   - **内容脚本隔离世界（`ContentScriptHost`）**：通过 `verve_dom::create_world` 为同一页面上的每个扩展分配独立 `WorldId`，独立 JS 原型链与 DOM 包装对象，强制 `ModuleRules::Web` 与零 Node 全局变量；首跳匹配的 `ContentScriptBundle` 随 `ToPage::Start` 在 HTML 解析前同步送达，彻底消除 `document_start` 竞态，并携带本地化 `i18n` 消息与双向 `ContentIpcClient`。

3. **能力门禁、宿主权威导航校验、白名单与只读 VFS 层（`sandbox::capability`、`sandbox::vfs`、`host::extensions`）**
   - **默认拒绝门禁（`CapabilityGate`）**：严格校验 API 权限、主机权限、`activeTab`、敏感标签元数据脱敏、`web_accessible_resources`、`externally_connectable`，禁止访问 `verve://`、`chrome://` 等内部协议。
   - **宿主权威导航校验与 `(tab_id, generation)` 白名单**：宿主网络网关记录当前进程实际观测到的 `MainFrame` 导航及 3xx / 拦截重定向目标；`TabEvent::Committed` 必须落在宿主观测集合内，否则宿主直接断开不可信子进程，`TabEvent::InPageUrl` 强制校验与当前文档同源；主帧重定向提交时以新匹配集合**覆盖替换**（而非追加）`allowed_extensions`，收回仅属于跳转前站点的旧扩展权限；所有回行消息的 `MessageSender`（`tab`、`url`、`origin`）均由宿主按权威已提交地址覆盖填写。
   - **只读扩展 VFS（`ExtensionVfs`）**：拒绝 `..`、反斜杠、NUL、盘符、百分号编码穿越及符号链接逃逸，并支持跨进程 `RemoteVfsClient` 代理。

4. **宿主权威网络拦截网关与有界 IPC 边界（`net::renderer::intercept`、`wire::BoundedExtBytes`）**
   - **宿主网络网关**：[`crates/verve-browser/src/net/renderer/intercept.rs`](../crates/verve-browser/src/net/renderer/intercept.rs) 与 [`server.rs`](../crates/verve-browser/src/net/renderer/server.rs) 在宿主侧统一执行 `Protection`、`chrome.declarativeNetRequest`（完整支持 `Block`、`Allow`、`Redirect` 合成 `307`、`ModifyHeaders` 请求头/响应头改写并过滤危险逐跳头）、`chrome.webRequest`（`onBeforeRequest` / `onBeforeSendHeaders` / `onHeadersReceived`，响应头重定向或取消时原子移除 `pending`、取消上游 `NetService` 并闭合 `Response::End` 防止响应体串流）以及 `chrome-extension://` `web_accessible_resources` 网关服务。
   - **有界 IPC 与存量标签实时调度**：所有跨进程扩展消息受 `MAX_EXTENSION_IPC_BYTES`（4 MiB）、`BoundedExtBytes` 分配前长度校验与 `MAX_INFLIGHT_EXTENSION_CALLS`（64）并发上限约束；`TabSession` 无论当前是否已安装扩展都会注册轻量元数据与真实无死锁 `TabExtensionDispatch` / `TabPushSink`（销毁时自动注销），确保先开标签、后装首个扩展时存量标签立即可用 `chrome.tabs.*`、`chrome.scripting.*` 与 `Port` 通信。

## Manifest、打包与 Chrome API 兼容范围

- **Manifest & 包格式**：支持 Manifest V3（Service Worker 含 `"type": "module"` 原生 ES 模块加载与相对 `fetch()`、`action`、`scripting`、`declarative_net_request` 懒加载静态规则集与域名/发起源索引、`UrlTransform` 参数剥离、`host_permissions`、`web_accessible_resources`、`content_security_policy`、`options_ui`、`sandbox.pages`）与常用 MV2 兼容字段（含带真实 DOM + VFS Loader 的 `background.page`）；支持解压目录、`.zip`（含单层根目录自动解包）、`.crx`（CRX2 / CRX3 及防 Zip Slip 解压）以及 32 位 `a`–`p` 扩展 ID 派生。
- **JS API 命名空间**（MV3 回调 + Promise 双形态、`chrome.runtime.lastError`、`globalThis.browser` 别名）：`runtime`、`extension`、`storage`（`local`/`sync`/`session`/`managed`、`getKeys` 与跨进程 IPC 代理）、`tabs`、`scripting`、`action`（+ `browserAction`/`pageAction`）、`declarativeNetRequest`、`permissions`、`alarms`、`i18n`、`cookies`、`contextMenus`、`webRequest`、`commands`、`windows`、`webNavigation`、`privacy`。
- **真实扩展验证**：已直接加载官方未修改的 **uBlock Origin Lite（MV3 `2026.1228.1533` `.zip`）**（0 启动报错、20,198 条实时 DNR 规则、广告替身重定向与 `fbclid` 参数剥离、`popupPanelData` 通信及 4 套动态内容脚本网页注入）与 **uBlock Origin（MV2 `1.78.2` `.zip` / `.crx`）**（0 启动报错、`µBlock`/`vAPI`/`webRequest.onBeforeRequest` 正常注册）。

## 验证命令

```sh
cargo test --offline -p verve-sandbox
cargo test --offline -p verve-extensions
cargo test --offline -p verve-page --features renderer-process memory::tests
cargo clippy --offline -p verve-sandbox -p verve-extensions --all-targets --no-deps -- -D warnings
cargo check --offline -p verve-browser --no-default-features --features rune,web,devtools,renderer-process --lib --bin verve-browser-rune
```
