# 多进程架构缺口与扩展沙箱协同重构说明

> **文档状态**：基于当前工作区源码核查（含进行中的 `crates/verve-extensions` 及 `renderer-process` 主干），面向正在开发/重构插件与扩展沙箱的一侧，用于对齐多进程架构边界与排期。
> **核心前提**：Verve 浏览器当前重心已全面迁移至**每文档独立渲染进程（`renderer-process`）**。后续扩展沙箱、OS 进程隔离、网络拦截与存储通信均应以**多进程为第一公民**设计，避免沿用进程内共享内存假设造成二次返工。

---

## 一、与扩展沙箱（`crates/verve-extensions`）直接冲突、建议优先重构的 7 项问题

以下 7 项均已在当前源码中核实，直接影响多进程下的功能可用性与安全边界：

### 1. OS 级进程沙箱双轨重复，且当前在三端均未真正生效（**P0 — 强烈建议统一抽象**）

- **当前源码**：
  - 扩展侧新建了 `crates/verve-extensions/src/sandbox/os.rs`（`OsSandbox` / `PlatformOsSandbox`）。
  - 渲染器侧已有 `crates/verve-page/src/memory.rs` + `crates/verve-page/src/memory/job.rs`（Windows Job Object）。
- **核实到的具体问题**：
  1. **架构分裂**：网页渲染进程（`--verve-renderer`）、Electron 渲染进程（`--verve-electron-renderer`）与扩展后台进程需要的是**同一套跨平台 OS 进程受限层**；目前两处各写各的 Windows Job Object，且扩展侧 `PlatformOsSandbox` 尚未接入任何实际子进程启动路径。
  2. **macOS Seatbelt 未实际生效**：`os.rs:180-182` 与 `214-217` 仅把 `macos_seatbelt_profile()` 生成的 SBPL 字符串放进 `OsSandboxReport.seatbelt_profile`，**从未调用 `sandbox_init` / `sandbox-exec`**。
  3. **Linux 未限制文件与网络系统调用**：`os.rs:206-213` 仅设置了 `PR_SET_NO_NEW_PRIVS` 与 `setrlimit(RLIMIT_CORE/NOFILE/AS)`，**无 seccomp-bpf、无 user/mount/net namespace**，子进程仍可自由读写用户文件与外连网络。
  4. **Windows 未降权**：`os.rs:295-348` 的 `attach_windows_job` 只设置了 `ACTIVE_PROCESS` 与 `PROCESS_MEMORY`（且缺少 `KILL_ON_JOB_CLOSE`），无 **AppContainer / Restricted Token / Job UI Restrictions**。
- **重构建议**：
  - 将 OS 进程沙箱从 `verve-extensions` 抽离为公共基础设施（新建 `crates/verve-sandbox` 或合入 `crates/verve-page`），统一提供：
    - 策略模板：`PageRenderer`（零 FS、零直连网络）、`ExtensionWorker`（零 host FS、仅允许受控 IPC）、`ElectronRenderer`；
    - 真正的内核态强制执行：Windows（AppContainer / Restricted Token + 统一 Job Object 嵌套内存/压力监控）、macOS（`sandbox_init` / `sandbox-exec` + `memorystatus`）、Linux（seccomp-bpf + namespaces + cgroup/rlimit）。

---

### 2. 扩展后台（`BackgroundIsolate`）目前运行在浏览器主进程内，未做进程隔离（**P0**）

- **当前源码**：`crates/verve-extensions/src/sandbox/background.rs` 中 `BackgroundIsolate` 是直接跑在宿主进程 `ExtensionManager` 里的一条 `verve::isolate::Isolate` 线程。
- **多进程风险**：
  - 扩展 MV3 Service Worker / MV2 Background 运行不可信第三方 JS，却与浏览器主进程（持有全部 Profile Cookie、历史、文件权限与窗口控制权）共享同一进程地址空间；原生崩溃、OOM 或 JS 引擎漏洞会直接击穿整个浏览器。
  - `os.rs` 写的 OS 沙箱对进程内线程无法生效。
- **重构建议**：
  - 参照 `--verve-renderer`，增加专用子进程模式（如 `--verve-extension --ext-id=<id>`，或同 Profile 按扩展独立子进程），将 `BackgroundIsolate` 与该扩展的 `chrome-extension://` 页面放进同一受沙箱约束的扩展子进程，宿主只保留 `ExtensionManager` 权威控制面（权限门禁、持久化、Tabs/Cookies/DNR 仲裁）。

---

### 3. 多进程下 Content Scripts 处于“断联（Detached）”状态，回行 IPC 完全未接通（**P0**）

- **当前源码**：
  - `crates/verve-browser/src/page_guest/tab_session/extensions.rs:22-39`：在 `renderer-process` 模式下，子进程不持有宿主扩展，宿主通过 `Job::Extension(SetContentScripts)` 下发脚本包。
  - `crates/verve-browser/src/page_guest/extensions.rs:76-82`：子进程收到后查本地 `self.extensions.manager().context_of(...)` 必返回 `None`。
  - `crates/verve-extensions/src/sandbox/world.rs:292, 333-376`：于是落入 `build_detached_content_context`，装入：
    - `router: Arc::new(NullMessageRouter)` → **`chrome.runtime.sendMessage` / `chrome.runtime.connect` 从内容脚本发出直接丢失**；
    - `storage: ExtensionStorage::in_memory()` → **内容脚本的 `chrome.storage.*` 是进程私有内存，与后台及磁盘完全割裂**；
    - `i18n: I18nCatalog::empty(...)` → **`chrome.i18n.getMessage()` 永远返回空**；
    - `vfs: empty` → 无法访问扩展包内资源。
  - `crates/verve-extensions/src/ipc.rs:392` 虽然定义了 `RendererToHost` 枚举，但**在 `verve-browser` 管道协议（`wire::ToHost`）中零处接入**；同时 `page_guest/extensions.rs:125-131` 中 `HostToRenderer::MessageResponse(_)` 是空实现，`HostToRenderer::Port` 也只处理了 `Connect`，丢弃了 `Message` 和 `Disconnect`。
- **重构建议**：
  - 在 `verve-browser` 的 `wire::{ToHost, ToPage}`（或独立扩展通道）中完整接通 `RendererToHost` / `HostToRenderer`（涵盖 `SendMessage`、`MessageResponse`、`Port::{Connect, Message, Disconnect}`、`StorageRequest`、`StorageChanged`）。
  - 为 `build_detached_content_context` 注入基于 IPC 的 `IpcMessageRouter`、`IpcExtensionStorage` 代理，以及在 `ContentScriptBundle` 中携带按需裁剪的 `i18n` 消息子集（或代理读取）。
  - **强制安全校验（宿主侧）**：宿主处理 `RendererToHost` 时，**严禁信任子进程自报的 `extension_id` 与 `sender.tab`/`sender.url`**；宿主必须维护每个 `(tab_id, generation)` 当前实际注入的 `allowed_extensions` 白名单，并由宿主覆盖填写真实的 `MessageSender`（`tab`、`url`、`origin`），防止被攻破的普通网页渲染进程伪造 `StorageRequest` 或 `SendMessage` 冒充已安装扩展。

---

### 4. Host → Renderer 扩展派发未绑定调度器，且 `document_start` 存在时序竞态（**P0**）

- **当前源码**：
  - `crates/verve-browser/src/page_guest/tab_session/extensions.rs:17` 调用 `extensions.host().upsert_tab(snapshot.clone(), None)`，**传入的 `dispatch` 恒为 `None`**（全仓库无处传入 `Some(...)`）。导致后台调用 `chrome.scripting.executeScript`、`insertCSS`、`removeCSS`、`chrome.tabs.sendMessage` 全部命中 `BrowserExtensionHost` 的 `"Tab X is not available"` 错误（`crates/verve-browser/src/extensions.rs:205-265`）。
  - `tab_session/extensions.rs:25-39` 在收到子进程 commit 通知**之后**才异步发 `SetContentScripts`，且 `page_guest/extensions.rs:84-85` 收到后立刻同时执行 `DocumentStart` 与 `DocumentEnd`——结果是：
    1. `document_start` 晚于网页自身 HTML 解析和 `<head>` 脚本执行（失去拦截页面初始化的能力）；
    2. 动态下发场景下 `document_idle`（`load` 后）与实际文档生命周期脱节。
- **重构建议**：
  - 在 `TabSession` 注册/更新 Tab 时向 `BrowserExtensionHost::upsert_tab` 绑定真实的 `TabExtensionDispatch`（转发到 `TabSession::send_extension_command`，并注意避免在持有 `HostState` 锁期间阻塞等待子进程回复，防止与子进程回调宿主的同步 RPC 产生死锁）。
  - **消除 `document_start` 竞态**：将匹配首跳 URL 的 `ContentScriptBundle` 随 `ToPage::Start`（或导航提交握手阶段）**在页面开始解析 HTML 之前**随启动配置同步带给子进程；重定向导致 URL 变化时，由宿主在导航响应头提交阶段（`CommitNavigation`）随响应一起下发最终匹配的脚本包，并按真实 `DocumentStart` / `DOMContentLoaded` (`DocumentEnd`) / `load` (`DocumentIdle`) 节点执行。

---

### 5. `DnrEngine` 与 `chrome.webRequest` 未下沉到多进程宿主网络网关（**P0**）

- **当前源码**：
  - `crates/verve-browser/src/page_guest/protection.rs:39-49`：`PageFilter::blocks` 仅在**进程内**模式挂到 `Runtime`，且只处理了 `DnrDecision::Block` / `Allow`，**`Redirect` 与 `ModifyHeaders` 均为空分支**。
  - `crates/verve-browser/src/page_guest/process/worker.rs:455`：在 **`renderer-process`** 模式下，`runtime.set_request_filter(Some(profile.clone()))` 只走了 `Protection` 规则，**完全绕过了 `DnrEngine` 和 `chrome.webRequest`**。
  - `crates/verve-browser/src/net/renderer/server.rs`：宿主网络代理目前不做 DNR / `webRequest` / `Protection` 强制判定。
- **安全与架构问题**：
  - 把 DNR / `webRequest` / 广告拦截留在渲染进程侧，不仅多进程下失效，而且一旦网页攻破渲染进程即可直接绕过；同时 `ModifyHeaders`（如改 `Cookie`/`Authorization`/`Origin`）和 `Redirect` 本就应当在宿主网络层（`net/renderer/server.rs` 与 `verve-net` 交界处）执行。
- **重构建议**：
  - 将 `DnrEngine`（完整支持 `Block`、`Allow`、`Redirect`、`ModifyHeaders`）、`chrome.webRequest` 钩子以及 `Protection` 的**权威拦截层统一放在宿主侧**（`crates/verve-browser/src/net/renderer/server.rs` 及宿主的共享 `Transport` 包装层），子进程侧至多保留只读快速预过滤提示（不可作为安全边界）。

---

### 6. `chrome-extension://` 页面在多进程下的归属与加载未打通（**P1**）

- **当前源码**：`crates/verve-browser/src/page_guest/extensions.rs:14-18, 141-173` 在 `WebPageGuest` 内直接读取 `self.extensions.manager().context_of(&id)` 安装完整特权 `chrome.*` API；`crates/verve-browser/src/extensions.rs:459` 的 `chrome-extension://` VFS Loader 也仅存在于宿主侧。
- **多进程断裂点**：
  - 若 `chrome-extension://` 留在宿主进程跑（`Renderer::Local`），则违反扩展隔离原则；
  - 若放入普通 `--verve-renderer`，子进程内 `self.extensions` 为空，既读不到包内资源也拿不到特权 API；且不应让普通网页渲染进程拥有加载任意 `chrome-extension://` 特权页面的能力。
- **重构建议**：
  - `chrome-extension://<id>/...` 顶层页面（Popup、Options、扩展 Tab）路由到**该扩展专属的扩展进程**（与第 2 项对齐）；
  - 普通网页对 `web_accessible_resources` 的引用通过宿主网络/资源代理按 `CapabilityGate` 校验后按需返回只读字节，不把整个扩展 VFS 暴露给网页渲染进程。

---

### 7. JSON 扩展 IPC 缺乏大小上限与协议统一（**P1**）

- **当前源码**：`HostToRenderer` / `RendererReply` 通过 `Job::Extension(String)` 走 `serde_json` 编码，未像 `net/renderer.rs` 那样对数组长度/单条载荷设置硬上限（如 `bounded_vec`），也未与二进制 `postcard` 帧协议对齐。
- **重构建议**：在 `wire.rs` 中将扩展 IPC 改为原生强类型枚举（`postcard` 序列化 + 严格反序列化边界限制），并限制单次脚本注入/消息载荷字节数与并发在途请求数。

---

## 二、多进程主线全量缺口清单（供整体统筹排期）

下表列出除上述扩展专属问题外，整个浏览器内核迁移至多进程后的全部缺口（标注 `[与扩展共用]` 的项建议双方协同一次做对）：

### A. 安全边界与隔离

| 编号 | 缺口项 | 优先级 | 源码锚点 | 现状与影响 |
|---|---|---|---|---|
| MP-1 | **统一 OS 进程沙箱落地** `[与扩展共用]` | **P0** | `crates/verve-page/src/memory.rs:96`<br>`crates/verve-extensions/src/sandbox/os.rs` | 渲染进程与扩展进程尚无真实生效的 AppContainer / Seatbelt / seccomp + namespaces 隔离。 |
| MP-2 | **WebSocket 迁入宿主网络代理** `[与扩展共用]` | **P0** | `crates/verve-browser/src/page_guest/process/worker.rs:451`<br>`crates/verve/src/network/websocket.rs` | WebSocket 仍在子进程内直接开 TCP/TLS 套接字并私自探测代理；上 OS 网络沙箱后必断，且绕过宿主 Cookie/DNR/Protection。 |
| MP-3 | **宿主 Profile / Network IPC 补 Site Lock** `[与扩展共用]` | **P0** | `crates/verve-browser/src/cookies/renderer.rs:56-78`<br>`crates/verve-browser/src/net/renderer/server.rs:211-246` | 宿主 `cookies::renderer::Server` 未校验请求 `origin` 是否属于该渲染进程已提交站点，被攻破的渲染进程可越权读写同 Profile 任意站点 Cookie/`localStorage`；网络层亦缺宿主侧 CORB/ORB 与站点权限复核。 |
| MP-4 | **跨源 `<iframe>` OOPIF（Site Isolation）** | P2 | `crates/verve-dom/src/load/frames.rs` | 跨源子 frame 仍与主文档共用同一 `Document` Arena 与渲染进程，仅靠 `WorldId` 隔离，无法隔离崩溃与侧信道。 |

### B. 多进程下的跨标签 Web 平台语义（拆进程后直接断裂）

| 编号 | 缺口项 | 优先级 | 源码锚点 | 现状与影响 |
|---|---|---|---|---|
| MP-5 | **`IndexedDB` 宿主存储 Broker 与持久化** | **P1** | `crates/verve-browser/src/sandbox.rs:65`<br>`crates/verve/src/indexeddb/storage.rs` | 渲染进程零文件权限且未接宿主代理，浏览器标签 `indexedDB` 退化为进程私有临时内存，跨标签不共享、刷新即失。 |
| MP-6 | **`localStorage` 跨进程 `storage` 事件广播** | **P1** | `crates/verve-browser/src/cookies/renderer.rs` | 宿主更新 `localStorage` 后未向同 Profile 同源的其他渲染进程推送 `StorageEvent`，多标签登录态/主题同步失效。 |
| MP-7 | **`BroadcastChannel` 跨进程宿主 Broker** | **P1** | `crates/verve/src/messaging/broadcast.rs:57` | `BroadcastHub` 仅进程内共享，同源不同标签分属不同进程后完全收不到彼此消息。 |
| MP-8 | **`window.open` / `opener` 跨进程通信桥** | P1/P2 | `crates/verve-browser/src/page_guest/tab_session.rs:1042` | 弹窗拆成独立进程后缺少跨进程 `WindowProxy` 与 `window.opener.postMessage` / `close()` 桥接，影响 OAuth 弹窗登录流。 |

### C. 多进程渲染、合成、性能与交互

| 编号 | 缺口项 | 优先级 | 源码锚点 | 现状与影响 |
|---|---|---|---|---|
| MP-9 | **跨进程硬件视频 Surface 直通** | **P1** | `crates/verve-browser/src/page_guest/process/worker/media.rs` | 多进程下强制回落软件帧，丢失单进程已有的 Windows Media Foundation D3D11/D3D12 NV12 零拷贝路径。 |
| MP-10 | **帧像素从 Pipe 拷贝升级为 SHM / 跨进程 GPU Surface** | **P1** | `crates/verve-browser/src/page_guest/process/wire.rs`<br>`crates/verve-browser/src/page_guest/process/frame.rs` | 256×256 CPU 瓦片经匿名管道拷贝且限 1 帧在途，全程 CPU 普遍高于单进程基线；高刷/4K/全屏动画易撞天花板。 |
| MP-11 | **WebGL / WebGPU 消除每帧 CPU 读回与二次上传** | **P1** | `crates/verve-gpu/src/surface.rs`<br>`crates/verve-dom/src/canvas/gpu_store.rs` | 每帧 `MAP_READ` 读回 CPU 后在多进程下再拼入瓦片走管道，应与 MP-9/MP-10 统一收口到跨进程共享 GPU Surface（DXGI Handle / IOSurface / DMA-BUF）。 |
| MP-12 | **投影帧恢复宿主侧交互预测** | P2 | `crates/verve-browser/src/page_guest/process/frame/interaction.rs`<br>`crates/verve-webview/src/dom_view.rs` | 投影帧仅传静态 `Hit` 框与 `<select>`，不含 `Scroller` 信息，导致 `DomView` 的乐观滚轮滑动预测与单行输入 `Echo` 失效。 |
| MP-13 | **预热备用渲染进程（Spare Renderer）** | P2 | `crates/verve-browser/src/page_guest/process/host.rs` | 每次导航/新标签现拉进程付 ~60+ ms CPU，预热 1 个空闲干净子进程可明显压低首访/复访启动毛刺。 |
| MP-14 | **Electron 与 Browser 多进程基础层统一** | P2 | `crates/verve-electron/src/hub/process.rs` | 目前仅共享 `FramePacket` 编解码，启动/沙箱/SHM/管道层宜下沉公共模块避免双份维护。 |

### D. 跨平台资源治理与可靠性

| 编号 | 缺口项 | 优先级 | 源码锚点 | 现状与影响 |
|---|---|---|---|---|
| MP-15 | **macOS / Linux 渲染进程内存硬限、压力监控与冷页回收** `[与扩展共用]` | **P0/P1** | `crates/verve-page/src/memory.rs:39-54, 138-150`<br>`crates/verve-page/src/memory/cold.rs:17-44` | `limit_renderer_process()`、`Monitor::poll()`（70/85/93% 分级回收）、`park()`（大 ArrayBuffer 原地 LZ4 压缩）和 `trim_unused()` 目前**仅 Windows 实现**，macOS/Linux 全为空实现。 |
| MP-16 | **渲染进程崩溃恢复页（Sad Tab）** | **P1** | `crates/verve-browser/src/page_guest/tab_session/freeze.rs:147`<br>`docs/renderer-process.zh-CN.md` | 子进程崩溃/OOM 后直接移除关闭普通标签，丢失页面上下文；需保留标签、展示崩溃占位页并支持一键重载。 |
| MP-17 | **Linux Profile 加密持久化** | P2 | `crates/verve-browser/src/cookies/persistence.rs:11-20` | Linux 走 `unsupported.rs`（拒绝明文落盘），无法保存登录态，需接入 Secret Service / libsecret / KWallet。 |

---

## 三、内核通用缺口备忘（非多进程特有，独立排期）

1. **跨平台多媒体与字形光栅**：
   - macOS / Linux 原生 HTML5 音视频解码后端缺失（`crates/verve-page/src/media/mod.rs` 目前仅 Windows Media Foundation）。
   - 非 Windows GPUI 离屏烘焙缺少软件字形光栅（`crates/verve-webview/src/glyph_raster.rs` 仅接入 DirectWrite）。
2. **国际化与排版**：
   - 缺少独立 UAX #9 Bidi 段落重排引擎（阿语/希伯来语混排、`unicode-bidi`、`dir="auto"`）。
   - 缺少 Scroll Anchoring（`overflow-anchor` 仅解析未生效）。
   - `iframe` 内 `vw/vh` 错按顶层视口求值、`ex`/`ch` 硬编码 `0.5 * font_size`、`font-feature-settings` 未接入渲染。
3. **现代网页高频视觉/控件缺陷**（详见 `docs/css-compat-survey.md`）：
   - `backdrop-filter` 与 `mix-blend-mode` 离屏烘焙（`crates/verve-webview/src/effects_bake.rs:299`）硬编码白底，暗色毛玻璃发灰露白且不捕获底层视频/WebGL。
   - 滚动条忽略 `scrollbar-color` / `thin` / `::-webkit-scrollbar*`；原生表单控件未响应 `color-scheme: dark`，缺 `::selection` 与 `field-sizing: content`。
   - 缺同文档 SVG `url(#id)` 滤镜/裁剪/遮罩引用，data-URI SVG 不继承宿主 `currentColor`，渐变 `mask-image` 缺平铺。
4. **CSS 标准长尾**（17 核心 WPT 规范 89.2%，非实验标准余 ~8.6%）：Grid 隐式轨道序列化与正交基线、块轴 `min/max-height` 内在尺寸、Flexbox 负方向溢出、`preserve-3d`、`:has()` 复杂嵌套失效、`@container style()` 类型比较、`position: sticky` 过约束与表头粘性、Web Animations API 构造器长尾。
5. **密码学边缘缺口**：加密私钥 PEM / PKCS#12 (`.pfx`) 导入。

---

## 四、给扩展沙箱一侧的协同重构检查表（建议立即对齐）

在两边继续写代码之前，建议先拍板以下 4 条架构约定，避免合并时大面积重写：

1. **收口 OS 沙箱到单一公共模块**：不要在 `verve-extensions/src/sandbox/os.rs` 与 `verve-page/src/memory/job.rs` 各维护一套 OS 限制；抽出统一 `OsSandbox`（带 Windows AppContainer/Job、macOS Seatbelt 真调用、Linux seccomp+namespaces+rlimit），网页渲染进程和扩展子进程共用。
2. **明确网络拦截权威面在宿主**：扩展的 `DnrEngine`（含 `Redirect`/`ModifyHeaders`）与 `chrome.webRequest` 直接接入宿主 `net::renderer::Server` / 共享 `Transport`，不要再往渲染进程内的 `PageFilter` 堆逻辑；同时协同把 WebSocket 迁入同一宿主网络代理。
3. **以多进程 IPC 作为扩展通信的唯一默认路径**：补齐 `RendererToHost` / `HostToRenderer`（含 `MessageResponse`、完整 `Port`、受宿主白名单校验的 `StorageRequest` / `SendMessage`），绑定 `BrowserExtensionHost` 的真实 Tab 调度器，并将首跳匹配的 `ContentScriptBundle` 前置到导航提交/启动参数以修复 `document_start` 竞态。
4. **规划扩展独立进程模型**：将 `BackgroundIsolate` 和 `chrome-extension://` 页面从宿主进程拆到按扩展隔离的子进程，避免未来给宿主提权或上 OS 沙箱时再次大改 `ExtensionManager`。
